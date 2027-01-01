// Short-lived first-tab acknowledgements. A lost reply must never lead to a
// second create or to claiming a tab based on URL, title or window count.
export function creationReceipts(now = Date.now) {
  const pending = new Map()
  const valid = (key, session) => typeof key === 'string' && /^[a-f0-9]{32}$/.test(key) && !!session
  return {
    // `ungrouped`: the tab was left out of a tab group, as the lost reply said.
    remember(key, session, tabId, targetId, ungrouped) {
      if (!valid(key, session) || !Number.isInteger(tabId) || !targetId) return
      if (pending.size >= 64) pending.delete(pending.keys().next().value)
      pending.set(key, { session, tabId, targetId, ungrouped, until: now() + 30000 })
    },
    async read(key, session, getTab, stillOwned) {
      if (!valid(key, session)) return {}
      const record = pending.get(key)
      if (!record || record.session !== session) return {}
      pending.delete(key)
      if (now() >= record.until) return {}
      const tab = await getTab(record.tabId).catch(() => null)
      if (now() >= record.until || tab?.id !== record.tabId || tab.url !== 'about:blank' ||
          (tab.pendingUrl && tab.pendingUrl !== 'about:blank') || tab.active ||
          !stillOwned(record.tabId, record.targetId)) return {}
      return record.ungrouped ? { targetId: record.targetId, tabGroup: false } : { targetId: record.targetId }
    },
  }
}
