// Chrome replaces a tab's id when it discards the tab (Memory Saver, or
// chrome.tabs.discard) and when it swaps in a prerendered page. The relay's
// sessions are keyed on the tab id (`cb-tab-<id>`), so without following the
// replacement a session's tab just "disappears" (upstream agent-browser #1543
// fixed the same symptom another way).

/** How many replacements to follow before giving up (a loop guard). */
const MAX_HOPS = 16

/**
 * The tab id now standing in for `tabId`, following old -> new replacements,
 * or `tabId` itself when it was never replaced. Pure.
 */
export function followReplacement(replaced, tabId) {
  let current = tabId
  for (let i = 0; i < MAX_HOPS; i++) {
    const next = replaced.get(current)
    if (next == null || next === current) return current
    current = next
  }
  return current
}

/**
 * Bring a discarded tab back without activating it: chrome.tabs.reload loads
 * it in the background (the agent never brings a tab to the front), then wait
 * for it to finish loading, bounded. `api` is chrome.tabs-shaped for tests.
 */
export async function reviveDiscardedTab(api, tabId, { timeoutMs = 8000, stepMs = 200 } = {}) {
  await api.reload(tabId)
  const until = Date.now() + timeoutMs
  for (;;) {
    const tab = await api.get(tabId).catch(() => null)
    if (!tab) return false
    if (!tab.discarded && tab.status === 'complete') return true
    if (Date.now() >= until) return !tab.discarded
    await new Promise((r) => setTimeout(r, stepMs))
  }
}

/** How many replacements to remember; the oldest go first. */
export const MAX_REMEMBERED = 64

/**
 * Record that `added` replaced `removed`, in place. Chains are flattened (an
 * entry that pointed at `removed` now points at `added`) and the map keeps at
 * most `limit` entries, dropping the oldest. Pure apart from mutating `replaced`.
 */
export function recordReplacement(replaced, removed, added, limit = MAX_REMEMBERED) {
  for (const [from, to] of replaced) if (to === removed) replaced.set(from, added)
  replaced.delete(removed)
  replaced.set(removed, added)
  while (replaced.size > limit) replaced.delete(replaced.keys().next().value)
}

/**
 * Chrome replaced `removed`, a tab some sessions already reach through an alias
 * (they followed it as a replacement before). Record `added` as the next hop for
 * each such session's own tab id, in place: detaching `removed` drops the alias,
 * and the chain from the session's own tab was forgotten when it followed the
 * first replacement, so without this the session's next command finds no tab.
 * `sessionToTab` maps `cb-tab-<id>` sessions to the tab now serving them.
 */
export function carryAliasedSessions(sessionToTab, replaced, removed, added, limit = MAX_REMEMBERED) {
  for (const [sessionId, tabId] of sessionToTab) {
    if (tabId !== removed) continue
    const own = /^cb-tab-(\d+)$/.exec(sessionId)
    const ownTab = own ? Number(own[1]) : null
    if (ownTab == null || ownTab === removed || ownTab === added) continue
    recordReplacement(replaced, ownTab, added, limit)
  }
}

/**
 * The sessions a top-level debugger event of `tabId` belongs to: the tab's own
 * session first, then every session that followed this tab as a replacement
 * (an alias in `sessionToTab`). A daemon waits for events such as
 * Page.loadEventFired under the session it holds, which for a followed
 * replacement is the old tab's.
 */
export function eventSessionsForTab(sessionToTab, tabId, ownSessionId) {
  const sessions = [ownSessionId]
  for (const [sessionId, mapped] of sessionToTab) {
    if (mapped === tabId && sessionId !== ownSessionId) sessions.push(sessionId)
  }
  return sessions
}

/** Forget the chain starting at `tabId` once a session has followed it. */
export function forgetReplacement(replaced, tabId) {
  for (let i = 0; i < MAX_HOPS; i++) {
    const next = replaced.get(tabId)
    if (next == null) return
    replaced.delete(tabId)
    tabId = next
  }
}

// Read only. Do not consume the chain: the next command still has to attach.
export async function inspectReplacement(replaced, oldId, getTab, getTargets) {
  if (!Number.isSafeInteger(oldId) || oldId <= 0) return null
  const id = followReplacement(replaced, oldId)
  if (id === oldId || replaced.has(id) || !Number.isSafeInteger(id) || id <= 0) return null
  try {
    const targets = (await getTargets()).filter(t => t.type === 'page' && t.tabId === id && t.id)
    if (targets.length !== 1) return null
    const tab = await getTab(id)
    if (tab?.id !== id || followReplacement(replaced, oldId) !== id) return null
    return { tabId: id, tab, replacementTarget: targets[0].id }
  } catch {
    return null
  }
}
