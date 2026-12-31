import { t } from './i18n.js';

// Register before the initial read so a change while waking the worker wins.
export function watchPanelPreference(storage, apply) {
  let current;
  function choose(enabled) {
    if (enabled === current) return;
    current = enabled;
    apply(enabled);
  }
  storage.onChanged.addListener((changes, area) => {
    if (area !== 'local' || !changes.ab_agent_panel) return;
    choose(changes.ab_agent_panel.newValue !== false);
  });
  return storage.local.get('ab_agent_panel').then(
    saved => { if (current === undefined) choose(saved.ab_agent_panel !== false); },
    () => { if (current === undefined) choose(false); },
  );
}

export function watchAgentPanel(chromeApi, onDisable) {
  const entry = { ready: false, error: null };
  let updates = Promise.resolve();
  function apply(enabled) {
    Object.assign(entry, { enabled, ready: false, error: null });
    if (!enabled) onDisable();
    // A late setPopup from one change must never win over the next change.
    updates = updates.then(async () => {
      if (entry.enabled !== enabled) return;
      const result = enabled ? await configureAgentPanel(chromeApi) : await useConnectionPopup(chromeApi);
      if (entry.enabled === enabled) Object.assign(entry, result);
    });
  }
  const initial = watchPanelPreference(chromeApi.storage, apply);
  return {
    entry,
    get loaded() { return initial.then(() => updates); },
    whenEnabled(fn) {
      if (entry.enabled !== undefined) {
        if (entry.enabled) fn();
        return;
      }
      // The startup read was issued outside this gesture. Make a fresh Chrome
      // call inside the click and open directly in its native callback, not
      // from a continuation of the startup promise. Never assume opt-in.
      chromeApi.storage.local.get('ab_agent_panel', saved => {
        if (chromeApi.runtime.lastError || !saved || saved.ab_agent_panel === false || entry.enabled === false) return;
        fn();
      });
    },
  };
}

async function useConnectionPopup({ action, sidePanel, tabs }) {
  try {
    await action.setPopup({ popup: 'popup.html' });
    // Changing the global default doesn't remove overrides from earlier clicks.
    if (sidePanel?.setOptions) {
      await sidePanel.setOptions({ enabled: false });
      const open = await tabs.query({});
      await Promise.all(open.map(async ({ id: tabId }) => {
        if (!Number.isInteger(tabId)) return;
        try {
          if ((await sidePanel.getOptions({ tabId })).enabled) await sidePanel.setOptions({ tabId, enabled: false });
        } catch {} // Tab closed during the switch.
      }));
    }
    return { ready: false, error: null };
  } catch (error) { return { ready: false, error: String(error?.message || error) }; }
}

// Configure only Chrome's packaged extension surfaces. No page script is used.
// One panel per tab (0.5.63): the global panel is switched off and the toolbar
// button no longer opens it; background.js answers the button's click by
// opening a panel for that tab only (panel-tabs.js).
export async function configureAgentPanel(chromeApi) {
  try {
    if (!chromeApi.sidePanel?.setPanelBehavior || !chromeApi.sidePanel?.getPanelBehavior || !chromeApi.sidePanel?.setOptions || !chromeApi.action?.onClicked) {
      throw new Error(t('entry_error_side_panel_unsupported'));
    }
    await chromeApi.sidePanel.setPanelBehavior({ openPanelOnActionClick: false });
    await chromeApi.sidePanel.setOptions({ enabled: false });
    const behavior = await chromeApi.sidePanel.getPanelBehavior();
    if (behavior?.openPanelOnActionClick !== false) throw new Error(t('entry_error_side_panel_unconfirmed'));
    await chromeApi.action.setPopup({ popup: '' });
    return { ready: true, error: null };
  } catch (failure) {
    let error = String(failure?.message || failure);
    try { await chromeApi.action.setPopup({ popup: 'popup.html' }); }
    catch (fallback) { error += ` ${t('entry_error_popup_unavailable', fallback?.message || fallback)}`; }
    return { ready: false, error };
  }
}
