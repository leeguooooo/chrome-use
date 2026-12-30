export const MUTE_TASK_TABS = 'ab_mute_task_tabs';

export async function shouldMuteTaskTabs(storage) {
  return (await storage.get({ [MUTE_TASK_TABS]: true }))[MUTE_TASK_TABS] !== false;
}

const audioKey = (tabId) => `ab_task_audio_${tabId}`;

// Chrome did not supply enough evidence to confirm the automatic mute or
// its restoration. Retain the record so another handoff can check again.
export class UnverifiedTaskAudioError extends Error {}

// Session storage keeps track of which mutes the worker applied. Chrome's
// extension ID alone cannot distinguish an automatic mute from a direct API call.
export function createTaskTabAudio(tabs, storage, extensionId) {
  const pending = new Map();
  const handingOff = new Map();

  function mute(tab) {
    const tabId = tab.id;
    if (pending.has(tabId)) return pending.get(tabId);
    const operation = applyMute(tab).finally(() => pending.delete(tabId));
    pending.set(tabId, operation);
    return operation;
  }

  async function applyMute(tab) {
    const tabId = tab.id;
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
      const tab = await tabs.get(tabId);
      const mutedInfo = tab?.mutedInfo;
      if (tab?.id !== tabId || typeof mutedInfo?.muted !== 'boolean' ||
          (mutedInfo.muted && (!mutedInfo.reason || (mutedInfo.reason === 'extension' && !mutedInfo.extensionId)))) {
        throw new UnverifiedTaskAudioError(`Chrome did not identify the mute for task tab ${tabId}`);
      }
      if (mutedInfo.muted && mutedInfo.reason === 'extension' && mutedInfo.extensionId === extensionId) {
        const updated = await tabs.update(tabId, { muted: false });
        if (updated?.id !== tabId || typeof updated.mutedInfo?.muted !== 'boolean') {
          throw new UnverifiedTaskAudioError(`Chrome did not confirm audio restoration for task tab ${tabId}`);
        }
        if (updated.mutedInfo.muted) throw new Error(`Chrome left task tab ${tabId} muted`);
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
