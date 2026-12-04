import { withRelayTimeout } from './relay-timeout.js';
import { isUntouchedPlaceholder } from './agent-window.js';

export const MUTE_TASK_TABS = 'ab_mute_task_tabs';

export async function shouldMuteTaskTabs(storage) {
  return (await storage.get({ [MUTE_TASK_TABS]: true }))[MUTE_TASK_TABS] !== false;
}

const audioKey = (tabId) => `ab_task_audio_${tabId}`;

// Observe changes even before a queued Chrome create call returns its tab ID.
// A tab that navigated away and back is no longer the original blank tab.
export function createTaskTabNavigation() {
  const active = new Set();
  return {
    begin() {
      const changed = new Set();
      active.add(changed);
      return {
        unchanged: (tabId) => active.has(changed) && !changed.has(tabId),
        finish: () => active.delete(changed),
      };
    },
    invalidate(tabId) {
      for (const changed of active) changed.add(tabId);
    },
  };
}

export function isBlankTaskTab(tab, original) {
  // tabs.create can return while the initial about:blank is still pending.
  if (!tab?.url && tab?.pendingUrl === 'about:blank') {
    return isUntouchedPlaceholder({ ...tab, url: 'about:blank' }, original);
  }
  return isUntouchedPlaceholder(tab, original);
}

// Session storage keeps track of which mutes the worker applied. Chrome's
// extension ID alone cannot distinguish an automatic mute from a direct API call.
export function createTaskTabAudio(tabs, storage, extensionId) {
  const pending = new Map();
  const handingOff = new Map();

  function mute(tabId, assertBlank) {
    if (pending.has(tabId)) return pending.get(tabId);
    const operation = applyMute(tabId, assertBlank).finally(() => pending.delete(tabId));
    pending.set(tabId, operation);
    return operation;
  }

  async function applyMute(tabId, assertBlank) {
    const tab = await tabs.get(tabId);
    if (tab.mutedInfo?.muted === true || await wasKept(tabId)) return;
    const key = audioKey(tabId);
    // Record the intent before asking Chrome to change the tab.
    await storage.set({ [key]: 'automatic' });
    let confirmed = false;
    try {
      if (assertBlank) assertBlank(await tabs.get(tabId));
      if (handingOff.has(tabId)) return;
      const updated = await tabs.update(tabId, { muted: true });
      confirmed = updated?.id === tabId && updated.mutedInfo?.muted === true;
      if (!confirmed) throw new Error(`Chrome did not confirm mute for task tab ${tabId}`);
    } finally {
      if (!confirmed) await storage.remove(key);
    }
  }

  function leaveForUser(tabId) {
    if (handingOff.has(tabId)) return handingOff.get(tabId);
    const operation = finishHandoff(tabId).finally(() => handingOff.delete(tabId));
    handingOff.set(tabId, operation);
    return operation;
  }

  async function finishHandoff(tabId) {
    // A mute that already reached Chrome can settle during handoff.
    await pending.get(tabId)?.catch(() => {});
    const key = audioKey(tabId);
    const record = (await storage.get(key))[key];
    if (record === 'automatic') {
      const { mutedInfo } = await tabs.get(tabId);
      if (mutedInfo?.muted === true && mutedInfo.reason === 'extension' && mutedInfo.extensionId === extensionId) {
        const updated = await tabs.update(tabId, { muted: false });
        if (updated?.id !== tabId || updated.mutedInfo?.muted !== false) {
          throw new Error(`Chrome did not confirm audio restoration for task tab ${tabId}`);
        }
      }
    }
    await storage.set({ [key]: 'kept' });
  }

  async function wasKept(tabId) {
    if (handingOff.has(tabId)) return true;
    const key = audioKey(tabId);
    return (await storage.get(key))[key] === 'kept';
  }

  async function forget(tabId, replacementId) {
    await pending.get(tabId)?.catch(() => {});
    await handingOff.get(tabId)?.catch(() => {});
    const key = audioKey(tabId);
    if (Number.isInteger(replacementId)) {
      const record = (await storage.get(key))[key];
      if (record) await storage.set({ [audioKey(replacementId)]: record });
    }
    await storage.remove(key);
  }

  return { mute, leaveForUser, wasKept, forget };
}

// Confirm the browser's output mute while the new task tab is still blank.
export async function navigateMutedTaskTab(tabs, mute, tabId, url, assertBlank) {
  if (assertBlank) assertBlank(await withRelayTimeout(tabs.get(tabId), 'check new task tab'));
  await withRelayTimeout(mute(tabId, assertBlank), 'mute new task tab');
  if (url !== 'about:blank') {
    if (assertBlank) assertBlank(await withRelayTimeout(tabs.get(tabId), 'check muted task tab before navigation'), true);
    await withRelayTimeout(tabs.update(tabId, { url }), 'navigate muted task tab');
  }
}
