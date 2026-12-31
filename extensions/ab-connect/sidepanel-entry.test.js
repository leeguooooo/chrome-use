import './test-i18n.js';
import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { configureAgentPanel, watchAgentPanel, watchPanelPreference } from './sidepanel-entry.js';
import { openTabPanel, panelTabKey, tabForConversation } from './panel-tabs.js';
import { runPanelCommand } from './panel-command.js';
import { openFromNotification } from './turn-notifications.js';

test('toolbar entry is enabled only after Chrome confirms the behavior', async () => {
  const calls = [];
  const result = await configureAgentPanel({
    sidePanel: {
      async setPanelBehavior(value) { calls.push(value); },
      async setOptions(value) { calls.push(['options', value]); },
      async getPanelBehavior() { calls.push('readback'); return { openPanelOnActionClick: false }; },
    },
    action: { async setPopup(value) { calls.push(value); }, onClicked: { addListener() {} } },
  });
  // The button opens one tab's panel (background.js); no panel is global.
  assert.deepEqual(calls, [{ openPanelOnActionClick: false }, ['options', { enabled: false }], 'readback', { popup: '' }]);
  assert.equal(result.ready, true);
});

test('unsupported or unconfirmed entry preserves the connection popup', async () => {
  for (const sidePanel of [undefined, { async setPanelBehavior() {}, async setOptions() {} }, { async setPanelBehavior() {}, async setOptions() {}, async getPanelBehavior() { return { openPanelOnActionClick: true }; } }]) {
    const calls = [];
    const result = await configureAgentPanel({ sidePanel, action: { async setPopup(value) { calls.push(value); }, onClicked: { addListener() {} } } });
    assert.equal(result.ready, false);
    assert.deepEqual(calls, [{ popup: 'popup.html' }]);
    assert.ok(result.error);
  }
});

function toolbar(read) {
  let change;
  const popups = [], options = [];
  const chrome = {
    storage: { local: { get: read }, onChanged: { addListener(fn) { change = fn; } } },
    action: { async setPopup({ popup }) { popups.push(popup); }, onClicked: {} },
    tabs: { async query() { return [{ id: 12 }, { id: 13 }]; } },
    sidePanel: {
      async setPanelBehavior() {}, async getPanelBehavior() { return { openPanelOnActionClick: false }; },
      async getOptions({ tabId }) { return { enabled: tabId === 12 }; },
      async setOptions(value) { options.push(value); },
    },
  };
  let disabled = 0;
  const mode = watchAgentPanel(chrome, () => { disabled++; });
  return { mode, popups, options, disabled: () => disabled,
    set(value, area = 'local') { change({ ab_agent_panel: { newValue: value } }, area); } };
}

test('the default stays on; opting out closes tab-specific entries and restores the popup', async () => {
  const t = toolbar(async () => ({}));
  await t.mode.loaded;
  assert.equal(t.mode.entry.ready, true);
  t.set(false, 'sync');
  assert.equal(t.mode.entry.enabled, true);
  t.set(false);
  assert.equal(t.mode.entry.enabled, false, 'block new panel work before doing asynchronous cleanup');
  await t.mode.loaded;
  assert.equal(t.disabled(), 1);
  assert.deepEqual(t.options, [{ enabled: false }, { enabled: false }, { tabId: 12, enabled: false }]);
  t.set(undefined);
  await t.mode.loaded;
  assert.equal(t.mode.entry.ready, true);
  assert.deepEqual(t.popups, ['', 'popup.html', '']);
});

test('a disabled profile stays on the popup after a worker restart', async () => {
  const t = toolbar(async () => ({ ab_agent_panel: false }));
  await t.mode.loaded;
  assert.deepEqual(t.popups, ['popup.html']);
  assert.equal(t.mode.entry.enabled, false);
  assert.equal(t.mode.entry.ready, false);
  assert.equal(t.mode.entry.error, null);
});

test('a stale startup read cannot undo an opt-out', async () => {
  let resolve;
  const t = toolbar(() => new Promise(done => { resolve = done; }));
  t.set(false);
  resolve({ ab_agent_panel: true });
  await t.mode.loaded;
  assert.deepEqual(t.popups, ['popup.html']);
  assert.equal(t.mode.entry.enabled, false);
});

test('warm gestures are synchronous and respect the local setting', async () => {
  let opened = 0;
  const normal = toolbar(async () => ({}));
  await normal.mode.loaded;
  normal.mode.whenEnabled(() => opened++);
  assert.equal(opened, 1);
  normal.set(false);
  normal.mode.whenEnabled(() => opened++);
  assert.equal(opened, 1);
});

// A cold worker's startup read predates the gesture. Exercise the shipped
// handlers without resolving that read, and check actual open calls, not just
// whether the preference callback eventually ran.
function coldWorker() {
  const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
  const part = (a, b) => source.slice(source.indexOf(a), source.indexOf(b, source.indexOf(a)));
  const listeners = {}, opens = [], reads = [];
  const event = name => ({ addListener(fn) { listeners[name] = fn; } });
  const tab = { id: 12, windowId: 3, active: true };
  const startup = Promise.withResolvers();
  const chrome = {
    runtime: {},
    storage: {
      local: { get(key, cb) { if (!cb) return startup.promise; reads.push(cb); }, set: async () => {} },
      session: { set: async () => {} }, onChanged: event('changed'),
    },
    action: { onClicked: event('toolbar'), async setPopup() {} },
    commands: { onCommand: event('command') },
    notifications: { onClicked: event('notification'), clear: async () => {} },
    tabs: { query(_filter, cb) { if (cb) cb([tab]); else return Promise.resolve([]); } },
    windows: { update: async () => {} },
    sidePanel: {
      async setPanelBehavior() {}, async getPanelBehavior() { return { openPanelOnActionClick: false }; },
      async setOptions() {}, async open({ tabId }) { opens.push(tabId); },
    },
  };
  const panelMode = watchAgentPanel(chrome, () => {});
  vm.runInNewContext([
    part('// The toolbar button opens', '// A closed tab'),
    part('const notificationPanels =', 'async function panelShowing'),
    part('chrome.notifications.onClicked.addListener', '\ntry {'),
  ].join('\n'), {
    chrome, panelMode, agentPanelEntry: panelMode.entry, openTabPanel, runPanelCommand, openFromNotification,
    panelPresence: new Map(), activeTabs: new Map(), panelTabs: new Map(), tabForConversation, panelTabKey,
    lastFocusedWindowId: null, SITE_ACCESS_NOTIFICATION: 'site-access', panelEnabled: () => !!panelMode.entry.enabled,
  });
  return { chrome, listeners, tab, opens, reads, startup, panelMode };
}

for (const [name, click] of [
  ['toolbar', ({ listeners, tab }) => listeners.toolbar(tab)],
  ['shortcut', ({ listeners, tab }) => listeners.command('toggle-side-panel', tab)],
  ['reply notification', ({ listeners }) => listeners.notification('inspect-reply:reply')],
  ['turn notification', ({ listeners }) => listeners.notification('panel-turn:aaaaaaaa-2222-4333-8444-555555555555')],
]) {
  test(`cold ${name} opens the tab within the gesture callback only if enabled`, async () => {
    for (const saved of [{}, { ab_agent_panel: true }, { ab_agent_panel: false }]) {
      const w = coldWorker();
      click(w);
      assert.deepEqual(w.opens, [], 'do not guess before reading the setting');
      assert.equal(w.reads.length, 1);
      w.reads[0](saved);
      const expected = saved.ab_agent_panel === false ? [] : [w.tab.id];
      assert.deepEqual(w.opens, expected, 'open before yielding the interaction');
      w.startup.resolve(saved);
      await w.panelMode.loaded;
      assert.deepEqual(w.opens, expected, 'no delayed or duplicate open');
    }
  });
}

test('a failed or stale cold read never enables chat', () => {
  const w = coldWorker();
  w.listeners.toolbar(w.tab);
  w.chrome.runtime.lastError = { message: 'storage unavailable' };
  w.reads[0]({});
  delete w.chrome.runtime.lastError;
  w.listeners.command('toggle-side-panel', w.tab);
  w.listeners.changed({ ab_agent_panel: { newValue: false } }, 'local');
  w.reads[1]({ ab_agent_panel: true });
  assert.deepEqual(w.opens, []);
});

for (const first of ['preference', 'tab']) {
  test(`cold notification starts both Chrome calls in the click (${first} returns first)`, () => {
    const w = coldWorker();
    let found;
    w.chrome.tabs.query = (_filter, cb) => { found = cb; };
    w.listeners.notification('inspect-reply:reply');
    // A callback can consume the interaction, but cannot forward it to another callback.
    assert.equal(typeof found, 'function');
    assert.equal(w.reads.length, 1);
    const results = [() => w.reads[0]({}), () => found([w.tab])];
    if (first === 'tab') results.reverse();
    results[0]();
    assert.deepEqual(w.opens, []);
    results[1]();
    assert.deepEqual(w.opens, [w.tab.id]);
  });
}

test('an opt-out while locating a notification tab prevents opening it', () => {
  const w = coldWorker();
  let found;
  w.chrome.tabs.query = (_filter, cb) => { if (cb) found = cb; else return Promise.resolve([]); };
  w.listeners.notification('inspect-reply:reply');
  w.reads[0]({});
  w.listeners.changed({ ab_agent_panel: { newValue: false } }, 'local');
  found([w.tab]);
  assert.deepEqual(w.opens, []);
});

test('the worker rejects panel requests while off but keeps approvals and host status', async () => {
  // Exercise the actual message router, including requests from a panel left open.
  const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
  const handler = source.slice(source.indexOf('const panelMessages ='), source.indexOf('// Hot-path keepalive:'));
  let receive;
  const { mode: panelMode, set } = toolbar(async () => ({ ab_agent_panel: false }));
  const restored = Promise.withResolvers();
  let paused = false;
  vm.runInNewContext(handler, {
    teachReady: restored.promise,
    teachController: { isRecording: () => false, isPaused: () => paused },
    chrome: { runtime: { onMessage: { addListener(fn) { receive = fn; } } } },
    panelMode, agentPanelEntry: panelMode.entry, panelEnabled: () => panelMode.entry.enabled,
    isAgentPanelSender: () => true, pageOperationAllowed: () => true,
    agentPanelBridge: { request: async () => 'forwarded' },
    sitePermissions: { onMessage: async () => ({ approved: true }) },
    port: {}, HOST_NAME: 'test', hostStatusForUi: () => ({ connected: true }), tabs: new Map(),
    cursorOverlay: { pendingTabs: () => [] }, versionState: () => ({}),
  });
  const send = (type, fields) => new Promise(resolve => receive({ type, ...fields }, {}, resolve));
  assert.equal((await send('ab-agent-request')).success, false);
  for (const type of ['ab-inspect-start', 'ab-inspect-pick', 'ab-teach-start', 'ab-tab-grant', 'ab-conversation-window']) {
    assert.equal((await send(type, { action: 'grant' })).success, false, type);
  }
  assert.equal((await send('ab-site-permission')).approved, true);
  assert.equal((await send('ab-status')).connected, true);
  set(true);
  await panelMode.loaded;
  assert.equal((await send('ab-agent-request')).result, 'forwarded');
  // An early status request should not mistake a still-restoring recording for idle.
  const pending = send('ab-teach-status', { tabId: 12 });
  paused = true;
  restored.resolve();
  const status = await pending;
  assert.equal(status.paused, true);
  assert.equal(status.recording, false);
});

test('store screenshots can read the default setting from both the panel and options page', async () => {
  // Run the same mock that store-screenshots.sh loads ahead of the extension.
  const context = { location: { search: '' }, URLSearchParams,
    XMLHttpRequest: class { open() {} send() { this.responseText = '{}'; } } };
  vm.runInNewContext(readFileSync(new URL('../store/screenshots/mock.js', import.meta.url), 'utf8'), context);
  const { storage } = context.chrome;
  const starts = [];
  await watchPanelPreference(storage, enabled => starts.push(enabled));
  assert.deepEqual(starts, [true]);
  let checked;
  storage.local.get('ab_agent_panel', saved => { checked = saved.ab_agent_panel !== false; });
  assert.equal(checked, true);
});

test('packaged entry requires no webpage injection or new host permissions', () => {
  const manifest = JSON.parse(readFileSync(new URL('./manifest.json', import.meta.url), 'utf8'));
  assert.equal(manifest.side_panel.default_path, 'sidepanel.html');
  assert.ok(manifest.permissions.includes('sidePanel'));
  assert.equal(manifest.action.default_popup, 'popup.html');
  assert.equal(manifest.content_scripts, undefined);
  assert.equal(manifest.host_permissions, undefined);
  assert.match(readFileSync(new URL('./sidepanel.html', import.meta.url), 'utf8'), /src="sidepanel.js"/);
});
