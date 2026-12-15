import { installI18n } from './test-i18n.js';
import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';

const settle = async (rounds = 4) => { for (let i = 0; i < rounds; i++) await new Promise(resolve => setImmediate(resolve)); };

// The options page is a module that runs against `document` on import: give it
// elements parsed from options.html and a chrome.storage whose managed area
// holds a closeRestoredAgentTabs policy, then change the policy while the page
// stays open.
test("the options page's switch follows a policy added, changed or removed while it is open", async () => {
  const elements = [];
  const element = attributes => ({
    attributes, listeners: {}, textContent: '', value: '', style: {}, dataset: {},
    classList: { add() {}, remove() {}, toggle() {} },
    addEventListener(type, fn) { (this.listeners[type] ??= []).push(fn); },
    append() {}, replaceChildren() {},
    getAttribute(name) { return this.attributes[name] ?? null; }, setAttribute(name, value) { this.attributes[name] = value; },
  });
  const html = readFileSync(new URL('./options.html', import.meta.url), 'utf8');
  for (const m of html.matchAll(/<([a-z0-9]+)\b([^>]*)>/g)) {
    elements.push(element(Object.fromEntries([...m[2].matchAll(/([\w-]+)="([^"]*)"/g)].map(a => [a[1], a[2]]))));
  }
  const byId = new Map(elements.filter(e => e.attributes.id).map(e => [e.attributes.id, e]));
  const document = {
    documentElement: elements.find(e => e.attributes.lang !== undefined),
    getElementById: id => byId.get(id) ?? elements[elements.push(element({ id })) - 1],
    querySelectorAll: selector => { const name = /^\[([\w-]+)\]$/.exec(selector)?.[1]; return name ? elements.filter(e => name in e.attributes) : []; },
    createElement: () => element({}),
  };
  const synced = [];
  const changeListeners = [];
  const target = { chrome: {
    storage: {
      sync: { get(defaults, callback) { callback({ ...defaults, ab_close_restored_agent_tabs_choice: true }); }, set(patch) { synced.push(patch); } },
      local: { get(_key, callback) { callback({}); }, set() {} },
      managed: { get(_key, callback) { callback({ closeRestoredAgentTabs: false }); } },
      onChanged: { addListener(fn) { changeListeners.push(fn); } },
    },
    runtime: { getManifest: () => ({ version: '0.5.116' }), sendMessage(_request, callback) { callback?.({ connected: false }); } },
    commands: { getAll(callback) { callback([]); } },
  } };
  installI18n('en', target);
  const saved = { document: globalThis.document, chrome: globalThis.chrome, setTimeout: globalThis.setTimeout };
  Object.assign(globalThis, { document, chrome: target.chrome, setTimeout: () => 0 });
  try {
    await import('./options.js');
    await settle();
    const box = byId.get('optCloseRestored'), locked = byId.get('closeRestoredLocked');
    const managedChange = changes => { for (const fn of changeListeners) fn(changes, 'managed'); };
    const syncChange = changes => { for (const fn of changeListeners) fn(changes, 'sync'); };
    // Opened under a policy: its value, locked, whatever the person chose.
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [false, true, false]);
    // The choice changes elsewhere (another options page, Chrome sync): the policy still shows.
    syncChange({ ab_close_restored_agent_tabs_choice: { oldValue: true, newValue: false } });
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [false, true, false]);
    // The policy is removed: the person's latest saved choice, which they can change again.
    managedChange({ closeRestoredAgentTabs: { oldValue: false } });
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [false, false, true]);
    syncChange({ ab_close_restored_agent_tabs_choice: { oldValue: false, newValue: true } });
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [true, false, true]);
    box.checked = false;
    for (const fn of box.listeners.change) fn();
    assert.deepEqual(synced.at(-1), { ab_close_restored_agent_tabs_choice: false });
    // A policy arrives: its value, locked; removed again: the choice just saved.
    managedChange({ closeRestoredAgentTabs: { newValue: true } });
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [true, true, false]);
    managedChange({ closeRestoredAgentTabs: { oldValue: true } });
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [false, false, true]);
    // A change of another managed key, or of another area, leaves the switch alone.
    managedChange({ disabledAgents: { newValue: ['opencode'] } });
    for (const fn of changeListeners) fn({ closeRestoredAgentTabs: { newValue: true } }, 'local');
    assert.deepEqual([box.checked, box.disabled, locked.hidden], [false, false, true]);
  } finally {
    Object.assign(globalThis, saved);
  }
});
