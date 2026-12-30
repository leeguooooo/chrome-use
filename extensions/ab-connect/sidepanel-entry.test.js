import './test-i18n.js';
import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { configureAgentPanel, watchAgentPanel } from './sidepanel-entry.js';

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

test('warm gestures are synchronous, a cold gesture waits for the profile preference', async () => {
  let opened = 0;
  const disabled = toolbar(async () => ({ ab_agent_panel: false }));
  await disabled.mode.whenEnabled(() => opened++);
  assert.equal(opened, 0);
  const normal = toolbar(async () => ({}));
  await normal.mode.loaded;
  normal.mode.whenEnabled(() => opened++);
  assert.equal(opened, 1);
  normal.set(false);
  normal.mode.whenEnabled(() => opened++);
  assert.equal(opened, 1);
});

test('the worker rejects panel requests while off but keeps approvals and host status', async () => {
  // Exercise the actual message router, including requests from a panel left open.
  const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
  const handler = source.slice(source.indexOf('const panelMessages ='), source.indexOf('// Hot-path keepalive:'));
  let receive;
  const { mode: panelMode, set } = toolbar(async () => ({ ab_agent_panel: false }));
  vm.runInNewContext(handler, {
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
