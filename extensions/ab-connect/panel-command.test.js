import assert from 'node:assert/strict';
import test from 'node:test';
import { TOGGLE_PANEL_COMMAND, panelPortFor, runPanelCommand } from './panel-command.js';

const port = () => ({ posted: [], postMessage(message) { this.posted.push(message); } });

test('a closed panel opens on the tab the key was pressed in', () => {
  const opened = [];
  assert.equal(runPanelCommand(TOGGLE_PANEL_COMMAND, { id: 5, windowId: 1 }, { panels: new Map(), open: id => opened.push(id) }), true);
  assert.deepEqual(opened, [5]);
  assert.equal(runPanelCommand('inspect-element', { id: 5, windowId: 1 }, { panels: new Map(), open: id => opened.push(id) }), false);
  assert.deepEqual(opened, [5]);
});

test('an open panel in view is told to take focus instead', () => {
  const other = port(), mine = port(), hidden = port(), windowPanel = port();
  const panels = new Map([[other, { windowId: 1, tabId: 9, visible: true }], [hidden, { windowId: 1, tabId: 5, visible: false }], [mine, { windowId: 1, tabId: 5, visible: true }]]);
  const opened = [];
  runPanelCommand(TOGGLE_PANEL_COMMAND, { id: 5, windowId: 1 }, { panels, open: id => opened.push(id) });
  assert.deepEqual(mine.posted, [{ type: 'panelCommand' }]);
  assert.deepEqual(other.posted, []); assert.deepEqual(opened, []);
  assert.equal(panelPortFor(new Map([[windowPanel, { windowId: 2, tabId: null, visible: true }]]), { id: 3, windowId: 2 }), windowPanel);
});
