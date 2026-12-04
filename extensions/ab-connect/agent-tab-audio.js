import { withRelayTimeout } from './relay-timeout.js';

export const MUTE_TASK_TABS = 'ab_mute_task_tabs';

export async function shouldMuteTaskTabs(storage) {
  return (await storage.get({ [MUTE_TASK_TABS]: true }))[MUTE_TASK_TABS] !== false;
}

const audioKey = (tabId) => `ab_task_audio_${tabId}`;

// Session storage keeps track of which mutes the worker applied. Chrome's
// extension ID alone cannot distinguish an automatic mute from a direct API call.
export function createTaskTabAudio(tabs, storage, extensionId) {
  const pending = new Map();
  const handingOff = new Map();

  function mute(tabId) {
    if (pending.has(tabId)) return pending.get(tabId);
    const operation = applyMute(tabId).finally(() => pending.delete(tabId));
    pending.set(tabId, operation);
    return operation;
  }

  async function applyMute(tabId) {
    const tab = await tabs.get(tabId);
    if (tab.mutedInfo?.muted === true || await wasKept(tabId)) return;
    const key = audioKey(tabId);
    // Record the intent before asking Chrome to change the tab.
    await storage.set({ [key]: 'automatic' });
    let confirmed = false;
    try {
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
export async function navigateMutedTaskTab(tabs, mute, tabId, url) {
  await withRelayTimeout(mute(tabId), 'mute new task tab');
  if (url !== 'about:blank') {
    await withRelayTimeout(tabs.update(tabId, { url }), 'navigate muted task tab');
  }
}
