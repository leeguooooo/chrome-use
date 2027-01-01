import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
function section(start, end) {
  const from = source.indexOf(start);
  const to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, start);
  return source.slice(from, to);
}

// Run the real dispatcher, eligibility filter and grant check with synthetic tabs.
const dispatcher = new vm.Script([
  section('const SKIP_URL =', '\n'),
  section('function eligible(tab)', 'const BLANK_URL ='),
  section('function guardTab(', 'async function dispatchToTab('),
  'handleForwardCdpCommand',
].join('\n'));

function fixture({ inventory = [], attached = new Map(), queryError, refusal } = {}) {
  const calls = { attach: [], guard: [], identity: 0, markOwned: [] };
  const forward = dispatcher.runInNewContext({
    tabs: attached,
    tabGrants: {
      load: async () => {},
      refusal(id, session) {
        calls.guard.push([id, session]);
        return refusal;
      },
    },
    attachTab: async (id) => {
      calls.attach.push(id);
      return { targetId: `target-${id}` };
    },
    markOwned: (id) => calls.markOwned.push(id),
    letGoOfRestored: async () => {},
    buildHelloIdentity: async () => {
      calls.identity++;
      return { profileId: 'profile-123', profileEmail: 'person@example.org' };
    },
    chrome: {
      tabs: {
        query: async () => {
          if (queryError) throw queryError;
          return inventory;
        },
      },
    },
  });
  const request = (params) => forward({
    params: { method: 'ABExt.adoptByUrl', params, agentSession: 'agent-a' },
  });
  return {
    calls,
    run: (spec) => request({ spec, acceptsCandidateCount: true }),
    legacy: (spec) => request({ spec }),
  };
}

const tab = (id, url, title = `Tab ${id}`) => ({ id, url, title });

test('a miss returns only the eligible candidate count', async () => {
  const f = fixture({
    inventory: [
      tab(1, 'https://mail.example/inbox'),
      tab(2, 'https://bank.example/account'),
      tab(3, 'chrome://settings/', 'Settings'),
      tab(4, 'about:blank', 'Blank'),
      { id: 5, title: 'No URL' },
    ],
  });

  const result = await f.run('nothing-like-this.example');

  assert.deepEqual({ ...result }, { targetId: null, candidateCount: 2 });
  assert.equal(f.calls.identity, 0, 'a miss must not read profile identity');
  assert.deepEqual(f.calls.attach, []);
});

test('an empty inventory is a miss with a zero count', async () => {
  const f = fixture();
  const result = await f.run('anything.example');
  assert.deepEqual({ ...result }, { targetId: null, candidateCount: 0 });
});

test('an older daemon gets the actual count through its error path', async () => {
  const f = fixture({ inventory: [tab(1, 'https://private.example/')] });
  await assert.rejects(f.legacy('missing.example'), {
    message: 'no open tab matching the request (eligible tabs: 1)',
  });
  assert.equal(f.calls.identity, 0);
  assert.deepEqual(f.calls.attach, []);
  assert.equal((await f.legacy('private.example')).targetId, 'target-1');
});

test('a blank search never matches the first tab', async () => {
  const f = fixture({
    inventory: [tab(1, 'https://first.example/'), tab(2, 'https://second.example/')],
  });

  for (const spec of ['', '   ', undefined, null]) {
    const result = await f.run(spec);
    assert.deepEqual({ ...result }, { targetId: null, candidateCount: 2 });
  }
  assert.deepEqual(f.calls.attach, []);
  assert.deepEqual(f.calls.guard, []);
});

test('an exact targetId wins over a URL substring on another tab', async () => {
  const f = fixture({
    inventory: [
      tab(1, 'https://exact.example/target-2', 'URL match'),
      tab(2, 'https://other.example/page', 'Exact target'),
    ],
    attached: new Map([[2, { targetId: 'target-2' }]]),
  });

  const result = await f.run('target-2');

  assert.deepEqual({ ...result }, {
    targetId: 'target-2',
    url: 'https://other.example/page',
    title: 'Exact target',
  });
  assert.deepEqual(f.calls.attach, [2]);
  assert.deepEqual(f.calls.guard, [[2, 'agent-a']]);
  assert.deepEqual(f.calls.markOwned, [], 'an adopted user tab is not marked owned');
});

test('a URL substring match attaches only that eligible tab', async () => {
  const f = fixture({
    inventory: [
      tab(1, 'chrome://settings/', 'Settings'),
      tab(2, 'https://shop.example/checkout?step=2', 'Checkout'),
      tab(3, 'https://other.example/', 'Other'),
    ],
  });

  const result = await f.run('SHOP.EXAMPLE/CHECKOUT');

  assert.deepEqual({ ...result }, {
    targetId: 'target-2',
    url: 'https://shop.example/checkout?step=2',
    title: 'Checkout',
  });
  assert.deepEqual(f.calls.attach, [2]);
  assert.deepEqual(f.calls.guard, [[2, 'agent-a']]);
  assert.deepEqual(f.calls.markOwned, []);
});

test('an ineligible tab cannot match a URL substring', async () => {
  const f = fixture({
    inventory: [tab(1, 'chrome://settings/', 'Settings'), tab(2, 'https://ok.example/', 'OK')],
  });

  const result = await f.run('chrome://settings');

  assert.deepEqual({ ...result }, { targetId: null, candidateCount: 1 });
  assert.deepEqual(f.calls.attach, []);
});

test('a grant refusal stops adoption before attach', async () => {
  const f = fixture({
    inventory: [tab(1, 'https://lent.example/')],
    refusal: 'tab is lent to another conversation',
  });

  await assert.rejects(f.run('lent.example'), /lent to another conversation/);
  assert.deepEqual(f.calls.attach, []);
  assert.deepEqual(f.calls.markOwned, []);
});

test('failed and malformed tab queries return a fixed error', async () => {
  for (const f of [fixture({ queryError: new Error('private detail') }), fixture({ inventory: null })]) {
    await assert.rejects(f.run('anything.example'), { message: 'tab search failed' });
    assert.equal(f.calls.identity, 0);
    assert.deepEqual(f.calls.attach, []);
  }
});
