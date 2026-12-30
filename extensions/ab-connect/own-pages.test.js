import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import { extensionPageError, isExtensionPage } from './own-pages.js';

const ID = 'ciiljdlhdpfckdcfkphgmfalanpdejep';
const BASE = `chrome-extension://${ID}/`;
const isPage = url => isExtensionPage(url, BASE);

const PAGES = [
  `${BASE}options.html`,
  `CHROME-EXTENSION://${ID}/popup.html`,
  `  ${BASE}options.html`,
  `chrome-ext\nension://${ID}/options.html`,
  `view-source:${BASE}options.html`,
  `view-\tsource:${BASE}options.html`,
  `blob:${BASE}0b1c`,
  `filesystem:${BASE}temporary/x.html`,
  'chrome-extension://1f0e6a34-0000-4000-8000-000000000000/inspect-frame.html',
  // chrome.tabs resolves these against the extension.
  'options.html',
  '/options.html',
  '?x',
];

test('extension pages are recognised however they are written', () => {
  for (const url of PAGES) assert.equal(isPage(url), true, JSON.stringify(url));
  for (const url of [
    undefined, '', 'about:blank', 'https://example.com/', 'http://localhost:3000/options.html',
    `https://example.com/?u=${BASE}options.html`, 'data:text/html,hi', 'chrome://version/',
    'view-source:https://example.com/', 'blob:https://example.com/1',
  ]) assert.equal(isPage(url), false, JSON.stringify(url));
});

// The rest runs the worker's own code, cut out of background.js.
const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
const part = (from, to) => {
  const start = source.indexOf(from), end = source.indexOf(to, start);
  assert.ok(start >= 0 && end > start, from);
  return source.slice(start, end);
};
const permanent = part('function isPermanentAttachError(', '// Ensure the debugger is attached to a');

test('a refusal is permanent, so attaching is not retried', () => {
  const check = vm.runInNewContext(`${permanent}; isPermanentAttachError`);
  assert.equal(check(extensionPageError('opening this page')), true);
});

function dispatcher(extra = {}) {
  const sent = [];
  const context = {
    chrome: { tabs: { update: async (id, p) => sent.push(['update', p.url]) } },
    onExtensionPage: isPage, extensionPageError,
    guardTab() {}, isAttachmentCleanup: () => false, tabs: new Map(),
    conversationWindows: { observe: async () => {} },
    maybeDriveCursor() {}, markerWatchdog: { observe() {} },
    canUseBrowserNavigationFallback: method => method === 'Page.navigate',
    navigateTabWithBrowserFallback: (params, deps) => deps.updateTab(params.url),
    withRelayTimeout: p => p,
    blankTargetRecovery: { pageEnable: (a, b, run) => run() },
    sendCdpToTab: async (tabId, method) => { sent.push([method]); },
    trackedDebuggerCommand: async () => ({ targetInfo: { url: extra.childUrl } }),
    extensionFrameTabs: new Set(extra.frameTabs || []),
    ...extra.context,
  };
  const dispatch = vm.runInNewContext(`${part('async function dispatchToTab(', '// ---- attach / detach')}; dispatchToTab`, context);
  return { sent, dispatch };
}

test('Page.navigate to an extension page is refused on every path', async () => {
  for (const url of PAGES) {
    for (const params of [{ url }, { url, frameId: 'F' }]) {
      const f = dispatcher();
      await assert.rejects(f.dispatch(7, 'Page.navigate', params), /extension page/);
      assert.deepEqual(f.sent, []);
    }
  }
  const f = dispatcher();
  await f.dispatch(7, 'Page.navigate', { url: 'https://example.com/' });
  assert.deepEqual(f.sent, [['update', 'https://example.com/']]);
});

test('a child frame that became an extension page is not driven', async () => {
  const inFrame = dispatcher({ frameTabs: [7], childUrl: 'chrome-extension://1f0e6a34/inspect-frame.html' });
  await assert.rejects(inFrame.dispatch(7, 'Runtime.evaluate', {}, 'child'), /extension page/);
  assert.deepEqual(inFrame.sent, []);
  // The page's other frames, and the page itself, still are.
  const sibling = dispatcher({ frameTabs: [7], childUrl: 'https://pay.example/' });
  await sibling.dispatch(7, 'Runtime.evaluate', {}, 'child');
  await inFrame.dispatch(7, 'DOM.enable', {});
  assert.deepEqual([sibling.sent.at(-1), inFrame.sent], [['Runtime.evaluate'], [['DOM.enable']]]);
});

function relay() {
  const created = [], calls = [];
  const context = {
    chrome: { tabs: { create: async p => { created.push(p.url); return { id: 5 }; } } },
    onExtensionPage: isPage, extensionPageError, created, calls,
  };
  const create = part("  if (method === 'Target.createTarget') {", '    // `dedicatedWindow` (opt-in');
  const call = part("  if (method === 'ABExt.call') {", '    return await executeCall(params, {');
  const run = vm.runInNewContext(
    `(async (method, params) => { const loadOwnedTabs = async () => {}, userTouched = { agentActivating() {} };
      ${create} created.push(url); return; }
      ${call} calls.push(params); return; } })`, context);
  return { created, calls, run };
}

test('createTarget and ABExt.call tabs.update refuse extension pages', async () => {
  for (const url of PAGES) {
    const f = relay();
    await assert.rejects(f.run('Target.createTarget', { url }), /extension page/);
    await assert.rejects(f.run('ABExt.call', { namespace: 'tabs', method: 'update', args: [5, { url }] }), /extension page/);
    assert.deepEqual([f.created, f.calls], [[], []]);
  }
  const f = relay();
  await f.run('Target.createTarget', { url: 'https://example.com/' });
  await f.run('Target.createTarget', {});
  await f.run('ABExt.call', { namespace: 'tabs', method: 'update', args: [5, { url: 'https://example.com/' }] });
  await f.run('ABExt.call', { namespace: 'tabs', method: 'update', args: [5, { muted: true }] });
  assert.deepEqual(f.created, ['https://example.com/', 'about:blank']);
  assert.equal(f.calls.length, 2);
});

function navigation(attached) {
  const detached = [], dropped = [], listeners = {};
  const tabs = new Map(attached.map(id => [id, {}]));
  const extensionFrameTabs = new Set();
  const on = name => ({ addListener: fn => { listeners[name] = fn; } });
  vm.runInNewContext(part('const extensionFrameTabs = new Set();', '// ---- bootstrap + keepalive').replace('const extensionFrameTabs = new Set();', ''), {
    chrome: {
      webNavigation: { onBeforeNavigate: on('before'), onCommitted: on('committed') },
      tabs: { get: async () => null },
      debugger: { detach: async ({ tabId }) => { detached.push(tabId); } },
    },
    onExtensionPage: isPage, extensionPageError, tabs, extensionFrameTabs, withRelayTimeout: p => p,
    detachTab: (id, notify) => { dropped.push([id, notify]); tabs.delete(id); },
  });
  return { detached, dropped, listeners, extensionFrameTabs };
}

test('an attached tab that reaches an extension page is let go of', () => {
  for (const event of ['before', 'committed']) {
    const f = navigation([7]);
    f.listeners[event]({ tabId: 7, frameId: 0, url: 'https://example.com/' });
    f.listeners[event]({ tabId: 8, frameId: 0, url: `${BASE}options.html` });
    assert.deepEqual(f.dropped, []);
    f.listeners[event]({ tabId: 7, frameId: 0, url: `${BASE}options.html` });
    assert.deepEqual([f.dropped, f.detached], [[[7, true]], [7]], event);
  }
});

test('a tab with an extension frame is marked until its page changes', () => {
  const f = navigation([7]);
  f.listeners.before({ tabId: 7, frameId: 3, url: `${BASE}inspect-frame.html` });
  assert.deepEqual([[...f.extensionFrameTabs], f.dropped], [[7], []]);
  f.listeners.committed({ tabId: 7, frameId: 0, url: 'https://example.com/' });
  assert.deepEqual([...f.extensionFrameTabs], []);
});

test('an attach that lands on an extension page registers nothing and sends nothing', async () => {
  const run = async (code, call) => {
    const calls = [], entry = { attached: false, replay: new Map([['Network.enable', { method: 'Network.enable' }]]) };
    const context = {
      calls, entry, console, tabs: new Map(), port: {}, removedTabs: new Set(), sessionToTab: new Map(), sessionTargets: new Map(),
      createTabAttachmentQueue: attach => attach,
      tabGrants: { load: async () => {}, isRefused: () => false, get: () => null },
      withRelayTimeout: promise => promise, targetInfoForTab: () => ({ targetId: 'T1' }), tabScopeHints: async () => ({}),
      newTabEntry: () => ({}), rememberSessionTarget() {}, setBadge() {}, stealthBlockReason: () => null, cursorSettings: {},
      announceAttachedTab: async () => calls.push('announce'), cursorOverlay: { attached: async () => {} },
      trackedDebuggerCommand: async (_dbg, method) => calls.push(method),
      chrome: { debugger: { attach: async () => {}, getTargets: async () => [] } },
      requireNoExtensionPage: async id => { calls.push(['checked', id]); throw new Error('extension page'); },
    };
    vm.createContext(context);
    vm.runInContext(code, context);
    await assert.rejects(vm.runInContext(call, context), /extension page/);
    assert.deepEqual(calls, [['checked', 1]]);
    assert.deepEqual([context.tabs.size, entry.attached], [0, false]);
  };
  await run(part('const attachTab = createTabAttachmentQueue', 'function newTabEntry('), 'attachTab(1)');
  await run(part('async function reattachTab(', '\n}\n') + '\n}', 'reattachTab(1, entry)');
});
