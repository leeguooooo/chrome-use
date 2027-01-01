// Tabs of a session that asked for no tab group (`tabGroup: false` beside
// `agentGroup`, from the CLI's `--no-tab-group`).
//
// For a grouped tab, Chrome answers two questions. The title of its group is
// the name the relay files the session's tabs under, whenever the tab is
// announced again after a worker restart or under a new tab id. And a pop-up
// joins the group of the tab that opened it. A tab outside any group answers
// neither: a pop-up of a background tab names the window's front tab as its
// opener, and joins that tab's group if it has one. So the worker records both
// here: the name, and for a pop-up the tab webNavigation named as its source.
//
// Kept in chrome.storage.local like the owned tabs, so the records outlive a
// worker restart and an extension update. They also outlive the browser by one
// start: a tab Chrome restores has a new id, and without a group nothing but
// its page and its place in the window says which session's it was.
// Kept free of `chrome.*` globals so it is unit-testable.

export const UNGROUPED_TABS_KEY = 'ab_ungrouped_tabs'
/** How many dropped records are kept for a tab that comes back under a new id. */
const DROPPED_LIMIT = 16

/**
 * Where every tab with this page stands, each in its window. The places can be
 * others once Chrome has restored its tabs: it puts them behind the tab of a
 * window an extension opened, it leaves out a tab that had not loaded anything,
 * and a window closed just before the last one does not come back.
 */
const placesOf = (tabs, page) =>
  tabs.filter(({ url, incognito }) => url === page && !incognito).map(({ index }) => index).sort().join()

/** `storage` is chrome.storage.local. Call `load()` before reading or changing a record. */
export function createUngroupedTabs(storage) {
  const records = new Map() // tabId -> { scope, source, url, index, places, was }
  const dropped = new Map()
  const save = () => storage.set({ [UNGROUPED_TABS_KEY]: [...records] }).catch(() => {})
  const drop = (tabId) => {
    const record = records.get(tabId)
    if (!record) return
    records.delete(tabId)
    dropped.set(tabId, record)
    if (dropped.size > DROPPED_LIMIT) dropped.delete(dropped.keys().next().value)
    return record
  }
  const isRestored = (tabId) => Array.isArray(records.get(tabId)?.was)
  const withSource = (tab) => {
    const source = records.get(tab?.id)?.source
    return Number.isInteger(source) ? { ...tab, sourceTabId: source } : tab
  }

  return {
    async load() {
      const stored = await storage.get(UNGROUPED_TABS_KEY).catch(() => null)
      for (const [tabId, record] of stored?.[UNGROUPED_TABS_KEY] || []) records.set(tabId, record)
    },

    /** The name the tab's session is filed under, or '' for a tab not recorded here. */
    scope: (tabId) => records.get(tabId)?.scope || '',

    /** File a tab under `scope`. The tab that opened it stays known. */
    add(tabId, scope) {
      records.set(tabId, { ...records.get(tabId), scope })
      return save()
    },

    /** A page in `sourceTabId` opened `tabId`. Returns whether that makes it a tab recorded here. */
    opened(sourceTabId, tabId) {
      const opener = records.get(sourceTabId)
      if (!opener) return false
      records.set(tabId, { scope: opener.scope, source: sourceTabId })
      void save()
      return true
    },

    /** Chrome gave the tab a new id (a discard). onReplaced can follow onRemoved. */
    replaced(removedTabId, addedTabId) {
      const record = records.get(removedTabId) || dropped.get(removedTabId)
      if (!record) return
      records.delete(removedTabId)
      dropped.delete(removedTabId)
      records.set(addedTabId, record)
      for (const other of records.values()) if (other.source === removedTabId) other.source = addedTabId
      return save()
    },

    forget(tabId) {
      if (drop(tabId)) return save()
    },

    /** The tab is the user's from now on, and stays so under a new id. */
    async handOver(tabId) {
      if (records.delete(tabId)) await save()
    },

    /** `session name`: returns how many tabs now carry the new name. */
    rename(from, to) {
      const mine = [...records.values()].filter((record) => record.scope === from)
      for (const record of mine) record.scope = to
      if (mine.length) void save()
      return mine.length
    },

    /**
     * Note the page and the place in its window of every recorded tab, and the
     * places of all tabs with that page. `query` gives Chrome's tabs. An
     * incognito tab is never restored, and its address is not written down.
     */
    async note(query) {
      if (!records.size) return
      let changed = false
      const tabs = await query().catch(() => [])
      for (const { id, url, index, incognito } of tabs) {
        const record = records.get(id)
        if (!record || incognito) continue
        const places = placesOf(tabs, url)
        if (record.url === url && record.index === index && record.places === places) continue
        Object.assign(record, { url, index, places })
        changed = true
      }
      if (changed) await save()
    },

    /**
     * Once Chrome may have restored tabs: the record of a tab that is gone
     * moves to the one Chrome restored for it, or goes. `cameBack(tab)` says
     * whether Chrome restored a tab. The user can have the same page open, and
     * so can another session. So a tab is taken only when no other one has, or
     * had, its page and its place too, when every tab with that page stands
     * where it stood, and when it is not in front of its window. With no tab at
     * all, Chrome has yet to open a window.
     */
    async restore(query, cameBack) {
      const before = [...records]
      const tabs = before.length ? await query().catch(() => []) : []
      const gone = tabs.length ? before.filter(([id]) => !tabs.some((tab) => tab.id === id)) : []
      for (const [id] of gone) {
        const { scope, url, index, places, was = [] } = drop(id) || {}
        const alike = (other) => other.url === url && other.index === index
        const [tab, ...others] = tabs.filter(alike)
        const alone = !others.length && placesOf(tabs, url) === places && before.filter(([, other]) => alike(other)).length === 1
        if (!tab || !alone || records.has(tab.id) || tab.active || !cameBack(tab)) continue
        records.set(tab.id, { scope, url, index, places, was: [...was, id] })
      }
      if (gone.length) await save()
    },

    /** Whether Chrome restored this tab for a session that has it under an earlier id. */
    isRestored,

    /** The tab Chrome restored for the one that had this id, in whichever run of the browser. */
    restoredFor: (tabId) => [...records].find(([, { was }]) => was?.includes(tabId))?.[0],

    /** What chrome.tabs.query or tabs.get answered, with `sourceTabId` on each recorded pop-up. */
    withSources: (answer) => (Array.isArray(answer) ? answer.map(withSource) : withSource(answer)),
  }
}
