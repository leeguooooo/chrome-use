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
// worker restart and an extension update. Tab ids mean nothing after a browser
// restart, which clears them.
// Kept free of `chrome.*` globals so it is unit-testable.

export const UNGROUPED_TABS_KEY = 'ab_ungrouped_tabs'
/** How many dropped records are kept for a tab that comes back under a new id. */
const DROPPED_LIMIT = 16

/** `storage` is chrome.storage.local. Call `load()` before reading or changing a record. */
export function createUngroupedTabs(storage) {
  const records = new Map() // tabId -> { scope, source }
  const dropped = new Map()
  const save = () => storage.set({ [UNGROUPED_TABS_KEY]: [...records] }).catch(() => {})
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
      const record = records.get(tabId)
      if (!record) return
      records.delete(tabId)
      dropped.set(tabId, record)
      if (dropped.size > DROPPED_LIMIT) dropped.delete(dropped.keys().next().value)
      return save()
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

    clear() {
      records.clear()
      return save()
    },

    /** What chrome.tabs.query or tabs.get answered, with `sourceTabId` on each recorded pop-up. */
    withSources: (answer) => (Array.isArray(answer) ? answer.map(withSource) : withSource(answer)),
  }
}
