import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import { createBlankTargetRecovery } from './blank-target.js';
import { createTaskTabNavigation, isBlankTaskTab, navigateMutedTaskTab } from './agent-tab-audio.js';
import { removeAgentTab } from './remove-agent-tab.js';
import { isRelayTimeoutError, RELAY_TIMEOUT_ERROR_NAME } from './relay-timeout.js';

const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
const start = source.indexOf("  if (method === 'ABExt.initializeBlankTarget') {");
const end = source.indexOf('  // Whether the tab holding a target', start);
assert.ok(start > 0 && end > start);
test.beforeEach(t => t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 1000 }));

function fixture(preexisting = true) {
  const id = 17, session = 'cb-tab-17', target = 'T17', owner = 'original';
  const params = { chromeTabId: id, targetId: target, deadlineMs: Date.now() + 1200 };
  const recovery = createBlankTargetRecovery();
  const record = preexisting ? recovery.remember(id, owner) : null;
  if (record) {
    record.targetId = target;
    record.stalled = true;
  }
  const updates = [];
  const targets = [{ id: target, tabId: id, type: 'page', attached: true, url: '' }];
  const tab = { id, active: false, discarded: false, frozen: false, url: '', pendingUrl: 'about:blank' };
  const state = {
    blankTargetRecovery: recovery, ownedTabs: new Set([id]), userTouched: { list: () => [] },
    sessionToTab: new Map([[session, id]]), childSessionToTab: new Map(),
    tabs: new Map([[id, { sessionId: session, targetId: target, attached: true }]]),
    guardTab() {}, tabGrants: { get: () => null }, loadOwnedTabs: async () => {}, userTouchedLoaded: Promise.resolve(),
    attachmentHealth: { isUnhealthy: () => true, isRecovering: () => false }, withRelayTimeout: value => value,
    chrome: {
      storage: { sync: {} },
      debugger: { getTargets: async () => targets },
      tabs: {
        get: async () => tab,
        update: async (tabId, options) => { updates.push([tabId, { ...options }]); return { ...tab, url: options.url }; },
      },
    },
  };
  const handler = vm.runInNewContext(
    '(async (params, sessionId, agentSession) => { const method = "ABExt.initializeBlankTarget";\n' +
    source.slice(start, end) + '\n})', state,
  );
  return { id, tab, params, state, record, recovery, targets, updates, run: (sid = session, who = owner) => handler(params, sid, who) };
}

test('an exact fresh stalled tab gets one background blank navigation even with concurrent requests', async () => {
  const f = fixture();
  const results = await Promise.allSettled([f.run(), f.run()]);
  assert.deepEqual(results.map(r => r.status).sort(), ['fulfilled', 'rejected']);
  assert.equal(results.find(r => r.status === 'fulfilled').value.id, f.id);
  assert.deepEqual(f.updates, [[f.id, { url: 'about:blank' }]]);
});

test('a child, another agent, or a former creation cannot initialize the target', async () => {
  const f = fixture();
  for (const args of [['child', 'original'], ['cb-tab-17', 'different']]) {
    await assert.rejects(f.run(...args), /blank_target_recovery_refused/);
  }
  f.state.childSessionToTab.set('cb-tab-17', f.id);
  await assert.rejects(f.run(), /blank_target_recovery_refused/);
  f.state.childSessionToTab.clear();
  f.recovery.forget(f.id);
  await assert.rejects(f.run(), /blank_target_recovery_refused/);
  assert.deepEqual(f.updates, []);
});

test('missing, contradictory or dirty browser state never authorizes the write', async () => {
  for (const alter of [
    f => f.targets.splice(0), f => f.targets.push({ ...f.targets[0] }),
    f => { f.targets[0].type = 'iframe'; }, f => { f.targets[0].tabId++; },
    f => { f.targets[0].attached = false; }, f => { f.targets[0].url = 'https://local.invalid/'; },
    f => { f.tab.id++; }, f => { f.tab.active = true; }, f => { f.tab.discarded = true; },
    f => { f.tab.frozen = true; }, f => { delete f.tab.frozen; }, f => { delete f.tab.url; },
    f => { f.tab.pendingUrl = 'https://local.invalid/'; }, f => { f.tab.url = 'about:blank#fragment'; },
    f => f.state.ownedTabs.clear(), f => { f.state.attachmentHealth.isUnhealthy = () => false; },
    f => { f.state.tabGrants.get = () => ({ conversationId: 'original' }); },
  ]) {
    const f = fixture(); alter(f);
    await assert.rejects(f.run(), /blank_target_recovery_refused/);
    assert.deepEqual(f.updates, []);
  }
});

test('ownership, attachment, user intervention and deadlines are checked again after the last async read', async t => {
  for (const alter of [
    f => { f.state.guardTab = () => { throw new Error('tab taken back'); }; },
    f => f.state.ownedTabs.clear(), f => { f.state.userTouched.list = () => [f.id]; },
    f => { f.state.tabGrants.get = () => ({}); },
    f => { f.state.tabs.get(f.id).attached = false; }, f => f.state.sessionToTab.clear(),
    f => { f.state.tabs.get(f.id).targetId = 'another-target'; },
    f => { f.state.attachmentHealth.isRecovering = () => true; },
    f => f.recovery.forget(f.id), f => f.recovery.navigated(f.id, 'https://local.invalid/'),
    () => t.mock.timers.tick(1200),
  ]) {
    const f = fixture();
    f.state.chrome.tabs.get = async () => { const snapshot = { ...f.tab }; alter(f); return snapshot; };
    await assert.rejects(f.run(), /blank_target_recovery_refused|tab taken back/);
    assert.deepEqual(f.updates, []);
  }
});

test('a stale or unbounded request cannot extend the window for an old blank tab', async t => {
  const f = fixture();
  for (const value of [0, '2200', Date.now() + 2001]) {
    f.params.deadlineMs = value;
    await assert.rejects(f.run(), /deadline/);
  }
  t.mock.timers.tick(30_001);
  f.params.deadlineMs = Date.now() + 1200;
  await assert.rejects(f.run(), /blank_target_recovery_refused/);
  assert.deepEqual(f.updates, []);
});

test('only the creating session’s actual Page.enable relay timeout authorizes the recovery', async () => {
  const timeout = Object.assign(new Error('timeout'), { name: 'RelayTimeoutError' });
  for (const [owner, error] of [
    ['different', timeout], ['original', new Error('permission denied')], ['original', null],
  ]) {
    const f = fixture();
    f.record.stalled = false;
    await assert.rejects(f.run(), /Page.enable has not timed out/);
    if (error) {
      await assert.rejects(f.recovery.pageEnable(f.id, owner, async () => { throw error; }), e => e === error);
    } else {
      await f.recovery.pageEnable(f.id, owner, async () => ({}));
    }
    await assert.rejects(f.run(), /blank_target_recovery_refused/);
    assert.deepEqual(f.updates, []);
  }
  const f = fixture();
  f.record.stalled = false;
  await assert.rejects(f.recovery.pageEnable(f.id, 'original', async () => { throw timeout; }), e => e === timeout);
  assert.equal((await f.run()).id, f.id);
});

function eventListeners(recovery, taskTabNavigation = createTaskTabNavigation()) {
  const start = source.indexOf('chrome.tabs.onActivated.addListener(({ tabId }) => blankTargetRecovery.forget');
  const end = source.indexOf('// Which agent tabs the user switched', start);
  assert.ok(start > 0 && end > start);
  const listeners = {};
  const hooks = names => Object.fromEntries(names.map(name => [name, { addListener(fn) { listeners[name] = fn; } }]));
  vm.runInNewContext(source.slice(start, end), { blankTargetRecovery: recovery, taskTabNavigation, chrome: {
    tabs: hooks(['onActivated', 'onRemoved', 'onReplaced', 'onUpdated']),
    debugger: hooks(['onDetach']), webNavigation: hooks(['onBeforeNavigate']),
  } });
  return listeners;
}

test('Chrome events seen while retrieving tab metadata revoke the outstanding creation', async () => {
  for (const [event, args] of [
    ['onActivated', [{ tabId: 17 }]], ['onRemoved', [17]], ['onReplaced', [18, 17]], ['onDetach', [{ tabId: 17 }]],
    ['onBeforeNavigate', [{ tabId: 17, frameId: 0, url: 'https://local.invalid/' }]], ['onUpdated', [17, { discarded: true }]],
    ['onUpdated', [17, { status: 'loading' }, { pendingUrl: 'https://local.invalid/' }]],
  ]) {
    const f = fixture(), listeners = eventListeners(f.recovery);
    f.state.chrome.tabs.get = async () => { const snapshot = { ...f.tab }; listeners[event](...args); return snapshot; };
    await assert.rejects(f.run(), /blank_target_recovery_refused/);
    assert.deepEqual(f.updates, []);
  }
});

function createTargetHandler(f, createAgentTab, overrides = {}) {
  const start = source.indexOf("  if (method === 'Target.createTarget') {");
  const end = source.indexOf("  if (method === 'Target.closeTarget') {", start);
  assert.ok(start > 0 && end > start);
  return vm.runInNewContext(
    '(async params => { const method = "Target.createTarget";\n' + source.slice(start, end) + '\n})',
    {
      ...f.state, agentSession: 'original', createAgentTab, creatingTabGroups: new Map(),
      shouldMuteTaskTabs: async () => false,
      taskTabNavigation: createTaskTabNavigation(),
      isBlankTaskTab,
      isRelayTimeoutError,
      conversationWindows: { observe: async () => {} }, markOwned: async () => {},
      attachCreatedTab: async id => f.state.tabs.get(id), attachTab() {}, isPermanentAttachError: () => false,
      ...overrides,
    },
  );
}

function reportPageEnableTimeout(f) {
  const error = Object.assign(new Error('timeout'), { name: 'RelayTimeoutError' });
  return assert.rejects(f.recovery.pageEnable(f.id, 'original', async () => { throw error; }), e => e === error);
}

for (const event of ['activate', 'navigate']) {
  test('a dedicated-window tab cannot regain blank recovery after ' + event + ' during queued creation', async () => {
    const f = fixture(false), listeners = eventListeners(f.recovery);
    const initial = { ...f.tab };
    let completeQueue, queueStarted;
    const enteredQueue = new Promise(resolve => { queueStarted = resolve; });
    const create = createTargetHandler(f, () => new Promise(resolve => {
      completeQueue = resolve;
      queueStarted();
    }));
    const pending = create({ url: 'about:blank', dedicatedWindow: true });
    await Promise.race([enteredQueue, pending]);
    if (event === 'activate') {
      f.tab.active = true;
      listeners.onActivated({ tabId: f.id });
      f.tab.active = false;
    } else {
      listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'https://local.invalid/' });
      listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'about:blank' });
    }
    completeQueue(initial);
    assert.equal((await pending).targetId, 'T17');
    await reportPageEnableTimeout(f);
    await assert.rejects(f.run(), /blank_target_recovery_refused/);
    assert.deepEqual(f.updates, []);
  });
}

test('direct background creation registers the blank tab before later attach work', async () => {
  const f = fixture(false);
  f.state.chrome.tabs.create = async options => {
    assert.deepEqual({ ...options }, { url: 'about:blank', active: false });
    return f.tab;
  };
  const create = createTargetHandler(f, () => assert.fail('unexpected dedicated queue'));
  assert.equal((await create({ url: 'about:blank' })).targetId, 'T17');
  await reportPageEnableTimeout(f);
  assert.equal((await f.run()).id, f.id);
  assert.deepEqual(f.updates, [[f.id, { url: 'about:blank' }]]);
});

test('default audio policy prepares a blank relay tab before it attaches', async () => {
  const f = fixture();
  const stages = [];
  f.state.chrome.tabs.create = async (options) => {
    assert.equal(options.url, 'about:blank');
    stages.push('create');
    return f.tab;
  };
  const create = createTargetHandler(f, () => assert.fail('unexpected dedicated queue'), {
    shouldMuteTaskTabs: async () => true,
    taskTabAudio: { mute: () => {} },
    navigateMutedTaskTab: async (tabs, mute, id, url) => {
      assert.equal(id, f.id);
      assert.equal(url, 'https://example.test/video');
      stages.push('prepare muted navigation');
    },
    attachCreatedTab: async (id) => {
      stages.push('attach');
      return f.state.tabs.get(id);
    },
  });
  await create({ url: 'https://example.test/video' });
  assert.deepEqual(stages, ['create', 'prepare muted navigation', 'attach']);
});

test('failed audio setup removes only the original untouched blank tab', async () => {
  for (const [pendingUrl, dispatched, timedOut, shouldRemove] of [
    ['about:blank', false, false, true],
    ['https://example.test/video', false, false, false],
    ['about:blank', true, false, true],
    ['about:blank', true, true, false],
  ]) {
    const f = fixture();
    Object.assign(f.tab, { windowId: 9, url: 'about:blank', pendingUrl });
    f.state.chrome.tabs.create = async () => f.tab;
    const removed = [];
    const create = createTargetHandler(f, () => assert.fail('unexpected dedicated queue'), {
      shouldMuteTaskTabs: async () => true,
      taskTabAudio: { mute: () => {} },
      navigateMutedTaskTab: async (tabs, mute, id, url, checkBlank) => {
        if (dispatched) checkBlank(f.tab, true);
        const error = new Error('Chrome audio error');
        if (timedOut) error.name = RELAY_TIMEOUT_ERROR_NAME;
        throw error;
      },
      removeAgentTab,
      agentTabRemoval: {
        isAgentTab: () => true,
        ungroup: async () => {},
        remove: async (id) => removed.push(id),
      },
      logTaskAudioError: (error) => assert.fail(error),
    });
    await assert.rejects(create({ url: 'https://example.test/video' }), /tab 17: Chrome audio error/);
    assert.deepEqual(removed, shouldRemove ? [f.id] : []);
  }
});

test('failed creation preserves a tab that navigates during cleanup ungrouping', async () => {
  const f = fixture();
  Object.assign(f.tab, { windowId: 9, url: 'about:blank' });
  f.state.chrome.tabs.create = async () => f.tab;
  const navigation = createTaskTabNavigation();
  const listeners = eventListeners(f.recovery, navigation);
  const released = [];
  const create = createTargetHandler(f, () => assert.fail('unexpected dedicated queue'), {
    shouldMuteTaskTabs: async () => true,
    taskTabNavigation: navigation,
    taskTabAudio: { mute: () => {} },
    navigateMutedTaskTab: async () => { throw new Error('Chrome audio error'); },
    removeAgentTab,
    agentTabRemoval: {
      isAgentTab: () => true,
      ungroup: async () => {
        await Promise.resolve();
        listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'https://example.test/user' });
        listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'about:blank' });
      },
      remove: () => assert.fail('The delayed removal must preserve the user-modified tab'),
    },
    releaseTaskTab: async (id) => released.push(id),
    logTaskAudioError: (error) => assert.fail(error),
  });
  await assert.rejects(create({ url: 'https://example.test/video' }), /Chrome audio error/);
  assert.deepEqual(released, [f.id]);
});

test('a dedicated creation never overwrites a tab that left and returned to blank while queued', async () => {
  const f = fixture();
  Object.assign(f.tab, { windowId: 9, url: 'about:blank' });
  const navigation = createTaskTabNavigation();
  const listeners = eventListeners(f.recovery, navigation);
  const released = [];
  const create = createTargetHandler(f, async () => {
    listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'https://example.test/user' });
    listeners.onBeforeNavigate({ tabId: f.id, frameId: 0, url: 'about:blank' });
    return f.tab;
  }, {
    shouldMuteTaskTabs: async () => true,
    taskTabNavigation: navigation,
    taskTabAudio: { mute: () => assert.fail('A user-modified tab must not be muted') },
    navigateMutedTaskTab,
    releaseTaskTab: async (id) => released.push(id),
    logTaskAudioError: (error) => assert.fail(error),
    removeAgentTab: () => assert.fail('A user-modified tab must not be removed'),
  });
  await assert.rejects(create({ url: 'https://example.test/video', dedicatedWindow: true }), /blank task tab changed/);
  assert.deepEqual(f.updates, []);
  assert.deepEqual(released, [f.id]);
});
