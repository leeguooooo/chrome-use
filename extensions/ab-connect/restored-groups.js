// Agent tab groups that come back when Chrome restores the last session (#692).
//
// Chrome keeps every tab group that is still open when its window closes or the
// browser quits as a saved tab group, and no extension API can delete one. When
// the browser restores the last session, an agent group comes back open, with
// tabs no session owns any more (tab ids change across a restart). Taking its
// tabs out of the group deletes the saved group too. No tab is closed: what
// stays is the user's to keep or close, like any tab chrome-use left for them.
//
// The setting `closeRestoredAgentTabs` changes the last part: the tabs are
// closed once they are out of the group. It is meant for a browser an agent
// works in unattended, where every restart would otherwise leave one more
// agent tab among the person's tabs. The person turns it on in the options
// page; a managed policy that sets it decides instead.

/** The managed policy key, and the copy of it the worker keeps in
 * chrome.storage.local: the policy's boolean, or null for no policy. */
export const CLOSE_RESTORED_POLICY = 'closeRestoredAgentTabs';
export const CLOSE_RESTORED_COPY = 'ab_close_restored_policy';
/** Where versions before the options switch kept the copy. They wrote false
 * there for no policy as well, so only its true tells what a policy set. */
export const CLOSE_RESTORED_EARLIER_COPY = 'ab_close_restored_agent_tabs';
/** The person's choice in the options page (chrome.storage.sync), used while no policy sets it. */
export const CLOSE_RESTORED_CHOICE = 'ab_close_restored_agent_tabs_choice';

/** Whether a tab group title is one chrome-use gave an agent session's group
 * (`agent_group_title` in cli/src/group_lifecycle.rs). */
export function isAgentGroupTitle(title) {
  const t = String(title || '').trim();
  if (t.startsWith('✦') || t.startsWith('⬉') || t.endsWith('🤖')) return true;
  // A derived session name, `cu-<repo>-<6 hex>` or `cu-<6 hex>`.
  return /^cu-(?:[a-z0-9-]*-)?[0-9a-f]{6}$/.test(t);
}

/**
 * Ungroup the tabs of every open agent group. `env` supplies `groups.query`,
 * `tabs.query` and `tabs.ungroup` (chrome.tabGroups / chrome.tabs), and
 * `inUse(tabId)`: a tab a session already drives keeps its group. With
 * `closeTabs` true it also needs `tabs.remove`, and closes the tabs it took
 * out of a group. Returns the titles of the groups it emptied.
 */
export async function ungroupRestoredAgentGroups(env) {
  const emptied = [];
  let groups = [];
  try { groups = await env.groups.query({}); } catch { return emptied; }
  for (const group of groups) {
    if (!isAgentGroupTitle(group.title)) continue;
    let tabs = [];
    try { tabs = await env.tabs.query({ groupId: group.id }); } catch { continue; }
    if (!tabs.length || tabs.some(t => env.inUse(t.id))) continue;
    try {
      await env.tabs.ungroup(tabs.map(t => t.id));
      emptied.push(group.title);
    } catch { continue; }
    if (env.closeTabs) await closeUngroupedTabs(env, tabs.map(t => t.id));
  }
  return emptied;
}

// The tabs leave their group before they close: closing a group's tabs
// deletes the saved group only while their window stays open, and these may
// be the last tabs of a window (remove-agent-tab.js). Closing every tab the
// normal windows hold would end the browser, so then the tabs stay, ungrouped,
// as without the policy. A failure leaves them ungrouped too. A session can
// take one of the tabs (ABExt.adoptByUrl) while the windows are read, so the
// tabs are checked again just before they close.
async function closeUngroupedTabs(env, ids) {
  let open = [];
  try { open = await env.tabs.query({ windowType: 'normal' }); } catch { return false; }
  if (!open.some(t => !ids.includes(t.id))) return false;
  // A user may have regrouped or pinned a tab while ungroup was pending.
  const current = new Map(open.map(tab => [tab.id, tab]));
  if (ids.some(id => current.get(id)?.groupId !== -1 || current.get(id).pinned || env.inUse(id))) return false;
  try {
    await env.tabs.remove(ids);
    return true;
  } catch {
    return false;
  }
}

/**
 * The startup passes. onInstalled (after a Chrome update) and onStartup can both
 * ask for them in one launch; `schedule()` sets up one chain per worker start
 * and returns false for every later call. `pass(ms)` runs `delays` ms after the
 * first call, one pass at a time: a pass whose timer fires while the previous
 * one still runs waits for it, so each sees what the earlier passes closed
 * before it applies the last-window guard. A pass that fails does not stop the
 * next. `setTimer` is setTimeout.
 */
export function createStartupPasses({ delays, setTimer, pass }) {
  let scheduled = false;
  let previous = Promise.resolve();
  return function schedule() {
    if (scheduled) return false;
    scheduled = true;
    for (const ms of delays) {
      setTimer(() => {
        previous = previous.then(() => pass(ms)).catch(() => {});
      }, ms);
    }
    return true;
  };
}

// The startup passes do not wait for chrome.storage.managed. On Chrome 158 it
// answered {} for about two seconds after the extension loaded, and only then
// the policy, while the first pass runs at two seconds; Chromium also holds
// managed reads until its policy service has initialized
// (ManagedValueStoreCache). Waiting would delay the ungroup that runs without
// the policy, so the worker keeps the last value it saw in
// chrome.storage.local and the passes read that copy. A policy changed while
// Chrome is not running can therefore take one more browser start to apply.

/**
 * The copy's next value after a read of chrome.storage.managed, or undefined
 * to keep it: the policy's boolean, or null for no policy. An answer without
 * the key clears the copy only when `settled`, that is, read once Chrome has
 * had time to deliver the policy.
 */
export function closeRestoredCopyFrom(managed, settled) {
  const value = managed && typeof managed === 'object' ? managed[CLOSE_RESTORED_POLICY] : undefined;
  if (typeof value === 'boolean') return value;
  return settled ? null : undefined;
}

/** The copy's next value after a chrome.storage.onChanged event, or undefined to keep it. */
export function closeRestoredCopyFromChange(changes, area) {
  if (area !== 'managed' || !changes || !(CLOSE_RESTORED_POLICY in changes)) return undefined;
  const value = changes[CLOSE_RESTORED_POLICY]?.newValue;
  return typeof value === 'boolean' ? value : null;
}

/** Whether the passes close restored tabs: a policy the copy holds wins over the person's choice. */
export function closeRestoredEnabled(copy, choice) {
  return typeof copy === 'boolean' ? copy : choice === true;
}

/**
 * The policy as the worker last saw it, from what chrome.storage.local holds:
 * the copy, else an earlier version's true. An earlier version's false can
 * mean no policy as well as a policy set to false, so it gives undefined:
 * `enabled()` then reports the switch, and a startup pass with the switch on
 * waits for the policy (`forPass`).
 */
export function closeRestoredCopyIn(stored) {
  const copy = stored?.[CLOSE_RESTORED_COPY];
  if (copy !== undefined) return copy;
  return stored?.[CLOSE_RESTORED_EARLIER_COPY] === true ? true : undefined;
}

/** What the options page's switch shows: a policy that sets the key, locked, else the person's choice. */
export function closeRestoredSwitchView(managed, choice) {
  const pinned = managed && typeof managed === 'object' ? managed[CLOSE_RESTORED_POLICY] : undefined;
  return typeof pinned === 'boolean' ? { checked: pinned, locked: true } : { checked: choice === true, locked: false };
}

/**
 * The worker's side of the setting. `storage` is chrome.storage (`local`,
 * `managed` and `sync`). `refresh(settled)` reads the policy into the copy; a
 * read that fails or never answers changes nothing. `changed(changes, area)`
 * follows storage.onChanged. `enabled()` reads the copy and, while it holds
 * no policy, the person's choice: false when neither is set or readable.
 * `forPass(last)` is what a startup pass does: true closes the tabs of
 * restored agent groups, false only ungroups them, undefined leaves the groups
 * for a later pass.
 */
export function createRestoredTabsSetting(storage) {
  const readCopy = async () => {
    const stored = await storage.local.get([CLOSE_RESTORED_COPY, CLOSE_RESTORED_EARLIER_COPY]);
    return { copy: closeRestoredCopyIn(stored), earlierFalse: stored?.[CLOSE_RESTORED_EARLIER_COPY] === false };
  };
  // The copy and the switch as one decision sees them; a read that fails
  // throws. A policy saved while the switch is read changes the copy, so the
  // copy is read again after the switch: a decision never pairs an old copy
  // with a newer switch. `changed` says the copy moved without a policy.
  const readSetting = async () => {
    const first = await readCopy();
    if (typeof first.copy === 'boolean') return first;
    const choice = (await storage.sync?.get(CLOSE_RESTORED_CHOICE))?.[CLOSE_RESTORED_CHOICE];
    const again = await readCopy();
    return { ...again, choice, changed: again.copy !== first.copy || again.earlierFalse !== first.earlierFalse };
  };
  // What a startup pass decides on: `closeTabs`, or `wait` while the decision
  // needs a value that is not known (see forPass).
  const passState = async () => {
    let read;
    try {
      read = await readSetting();
    } catch {
      return { wait: true };
    }
    if (typeof read.copy === 'boolean') return { closeTabs: read.copy };
    if (read.changed || (read.choice === true && read.copy === undefined && read.earlierFalse)) return { wait: true };
    return { closeTabs: read.choice === true };
  };
  const save = async value => {
    if (value === undefined) return;
    await storage.local.set({ [CLOSE_RESTORED_COPY]: value });
    await storage.local.remove(CLOSE_RESTORED_EARLIER_COPY);
  };
  return {
    async refresh(settled = false) {
      let managed;
      try { managed = await storage.managed.get(CLOSE_RESTORED_POLICY); } catch { return; }
      await save(closeRestoredCopyFrom(managed, settled));
    },
    async changed(changes, area) {
      await save(closeRestoredCopyFromChange(changes, area));
    },
    async enabled() {
      let read;
      try {
        read = await readSetting();
      } catch {
        return false;
      }
      return closeRestoredEnabled(read.copy, read.choice);
    },
    // After an update the copy can be an earlier version's false, which is
    // either no policy or a policy set to false. With the switch on, the pass
    // reads the policy first rather than close tabs a policy keeps; so it
    // does when the copy or the switch cannot be read. Without an answer the
    // early passes leave the groups as Chrome restored them, since ungrouped
    // tabs cannot be found again to close; the last pass takes an empty answer
    // for no policy and, if a read still fails, only ungroups. A read that
    // never answers holds the passes, and the groups stay.
    async forPass(last) {
      let state = await passState();
      if (state.wait) {
        await this.refresh(last);
        state = await passState();
      }
      if (!state.wait) return state.closeTabs;
      return last ? false : undefined;
    },
  };
}
