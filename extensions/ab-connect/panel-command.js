// The keyboard command that brings up the side panel (manifest "commands").
// A closed panel opens on the tab the key was pressed in; an open one is told
// to take focus, or to close when it already has it.

export const TOGGLE_PANEL_COMMAND = 'toggle-side-panel';

/** The port of the panel showing `tab`, if one is open and in view. */
export function panelPortFor(panels, tab) {
  for (const [port, presence] of panels) {
    if (presence.windowId !== tab.windowId || !presence.visible) continue;
    // A tab's own panel is in view only on that tab; a window panel on any.
    if (Number.isInteger(presence.tabId) && presence.tabId !== tab.id) continue;
    return port;
  }
  return null;
}

/**
 * Handle the command. `open(tabId)` must call `sidePanel.open` before it
 * awaits anything: the key press is the user gesture it needs.
 */
export function runPanelCommand(command, tab, { panels, open }) {
  if (command !== TOGGLE_PANEL_COMMAND || !Number.isInteger(tab?.id)) return false;
  const port = panelPortFor(panels, tab);
  if (port) {
    try { port.postMessage({ type: 'panelCommand' }); return true; } catch {}
  }
  void Promise.resolve(open(tab.id)).catch(error => console.warn('Open the side panel:', String(error?.message || error)));
  return true;
}
