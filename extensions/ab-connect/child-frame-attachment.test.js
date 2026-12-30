import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import { UNFORWARDED_EVENTS, shouldForwardEvent, sseForwarding } from './cdp-event-filter.js';
import { isExtensionPage } from './own-pages.js';
import { aliasSessionsOfTab } from './tab-replacement.js';

// Exercise the real event handler, including its routing and stale-tab guards.
const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
const start = source.indexOf('chrome.debugger.onEvent.addListener(');
const end = source.indexOf('// Tabs `ABExt.releaseTab`', start);
assert.ok(start >= 0 && end > start);

function fixture({ denied = false } = {}) {
  const calls = [], events = [], pending = [];
  const tabs = new Map([[12, { sessionId: 'cb-tab-12' }]]);
  const childSessionToTab = new Map();
  let readyCalls = 0;
  let handler;
  vm.runInNewContext(source.slice(start, end), {
    onExtensionPage: url => isExtensionPage(url, 'chrome-extension://own/'),
    chrome: { debugger: { onEvent: { addListener(fn) { handler = fn; } } } },
    whenReady: fn => { readyCalls++; return fn(); }, tabs, childSessionToTab, shouldForwardEvent,
    sessionToTab: new Map([['cb-tab-12', 12]]), aliasSessionsOfTab,
    postToHost: value => events.push(JSON.parse(JSON.stringify(value))),
    trackedDebuggerCommand: (target, method, params) => {
      calls.push(JSON.parse(JSON.stringify({ target, method, params })));
      const result = denied ? Promise.reject(Error('child target unavailable')) : Promise.resolve({});
      pending.push(result.catch(() => {}));
      return result;
    },
  });
  return { calls, events, tabs, childSessionToTab,
    get readyCalls() { return readyCalls; },
    dispatch(source, method, params) { handler(source, method, params); },
    async emit(source, method, params) {
      handler(source, method, params);
      await Promise.all(pending);
    },
  };
}

test('each newly attached iframe arms its children using its own flat session', async () => {
  const f = fixture();
  await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'child', targetInfo: { type: 'iframe' } });
  await f.emit({ tabId: 12, sessionId: 'child' }, 'Target.attachedToTarget', { sessionId: 'grandchild', targetInfo: { type: 'iframe' } });
  assert.deepEqual(f.calls, ['child', 'grandchild'].map(sessionId => ({
    target: { tabId: 12, sessionId }, method: 'Target.setAutoAttach',
    params: { autoAttach: true, flatten: true, waitForDebuggerOnStart: false,
      filter: [{ type: 'iframe', exclude: false }] },
  })));
  assert.deepEqual([...f.childSessionToTab], [['child', 12], ['grandchild', 12]]);
  assert.deepEqual(f.events.map(e => e.params.sessionId), ['cb-tab-12', 'child']);
  await f.emit({ tabId: 12, sessionId: 'grandchild' }, 'Page.frameNavigated', { frame: { id: 'inner' } });
  assert.equal(f.events.at(-1).params.sessionId, 'grandchild');
});

test('workers, detached sessions and unknown tabs do not initiate frame attachment', async () => {
  const f = fixture();
  await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'worker', targetInfo: { type: 'worker' } });
  await f.emit({ tabId: 12 }, 'Target.detachedFromTarget', { sessionId: 'worker' });
  assert.equal(f.childSessionToTab.size, 0);
  await f.emit({ tabId: 13 }, 'Target.attachedToTarget', { sessionId: 'foreign', targetInfo: { type: 'iframe' } });
  f.tabs.delete(12);
  await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'stale', targetInfo: { type: 'iframe' } });
  assert.deepEqual(f.calls, []);
  assert.equal(f.childSessionToTab.size, 0);
});

test('an extension frame is neither announced nor addressable', async () => {
  const f = fixture();
  for (const url of ['chrome-extension://own/inspect-frame.html', 'chrome-extension://1f0e6a34-0000/x.html'])
    await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'ext', targetInfo: { type: 'iframe', url } });
  assert.deepEqual([f.calls, f.events, f.childSessionToTab.size], [[], [], 0]);
  await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'web', targetInfo: { type: 'iframe', url: 'https://pay.example/' } });
  assert.equal(f.childSessionToTab.get('web'), 12);
});

test('a child setup rejection does not suppress the attached event or stop sibling routing', async () => {
  const f = fixture({ denied: true });
  await f.emit({ tabId: 12 }, 'Target.attachedToTarget', { sessionId: 'denied', targetInfo: { type: 'iframe' } });
  await f.emit({ tabId: 12 }, 'Page.frameNavigated', { frame: { id: 'top' } });
  assert.deepEqual(f.events.map(e => e.params.method), ['Target.attachedToTarget', 'Page.frameNavigated']);
  assert.equal(f.childSessionToTab.get('denied'), 12);
  await f.emit({ tabId: 12 }, 'Target.detachedFromTarget', { sessionId: 'denied' });
  assert.equal(f.childSessionToTab.size, 0);
});

test('high-volume unforwarded events bypass worker work while required events still route', async () => {
  const f = fixture();
  const eventSource = { tabId: 12 };
  for (const method of UNFORWARDED_EVENTS) {
    for (let i = 0; i < 10000; i++) f.dispatch(eventSource, method, {});
  }
  assert.equal(f.readyCalls, 0);
  assert.equal(f.events.length, 0);
  assert.equal(f.childSessionToTab.size, 0);

  await f.emit(eventSource, 'Page.frameNavigated', { frame: { id: 'top' } });
  assert.equal(f.readyCalls, 1);
  assert.equal(f.events.at(-1).params.method, 'Page.frameNavigated');
});

test('bodyless Network.dataReceived skips worker work while streamed payload events forward', async () => {
  const f = fixture();
  const eventSource = { tabId: 12 };
  for (let i = 0; i < 1000; i++) {
    f.dispatch(eventSource, 'Network.dataReceived', { requestId: 'r1', dataLength: 64 });
  }
  assert.equal(f.readyCalls, 0);
  assert.equal(f.events.length, 0);

  sseForwarding.set('a', 'test', true);
  sseForwarding.arm('a', 'test', eventSource, 'r1');
  await f.emit(eventSource, 'Network.dataReceived', { requestId: 'r1', data: 'ZGF0YTo=' });
  assert.equal(f.readyCalls, 1);
  assert.equal(f.events.at(-1).params.method, 'Network.dataReceived');
  assert.equal(f.events.at(-1).params.params.data, 'ZGF0YTo=');
  sseForwarding.set('a', 'test', false);
  f.dispatch(eventSource, 'Network.dataReceived', { requestId: 'r1', data: 'YQ==' });
  assert.equal(f.readyCalls, 1);
});
