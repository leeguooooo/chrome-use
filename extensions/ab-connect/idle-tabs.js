// A worker restart loses permission to auto-close. Never reconstruct it from
// a group, URL, title, borrowed tab, replacement, or persisted id alone.
export function idleTabs(events) {
  const leases = new Map()
  const forget = id => leases.delete(id)
  if (events) {
    events.onActivated.addListener(({ tabId }) => forget(tabId));
    events.onRemoved.addListener(id => forget(id));
    events.onDetached?.addListener(id => forget(id));
    events.onReplaced?.addListener((added, removed) => forget(removed));
    events.onUpdated.addListener((id, change) => {
      if (change.pinned || change.audible || change.discarded || change.highlighted) forget(id);
    });
  }
  function begin(tab, session, idleMs) {
    if (!session || !Number.isSafeInteger(idleMs) || idleMs <= 0 ||
        tab.active !== false || tab.incognito || tab.pinned || !Number.isInteger(tab.id)) return
    const lease = { tabId: tab.id, windowId: tab.windowId, session, idleMs }
    leases.set(tab.id, lease)
    return target => {
      if (target && leases.get(tab.id) === lease) lease.target = target
    }
  }
  function candidates() {
    return [...leases.values()].filter(l => l.target).map(l => ({ ...l }))
  }
  async function close(request, api) {
    const id = request?.tabId
    const lease = leases.get(id)
    if (!lease?.target || request.session !== lease.session || request.target !== lease.target) return {}
    const targets = await api.targets()
    if (!targets.some(t => t.tabId === id && t.id === lease.target && t.type === 'page')) return {}
    const tab = await api.get(id)
    if (leases.get(id) !== lease || !api.owned(id) || tab?.id !== id ||
        tab.windowId !== lease.windowId || tab.active !== false || tab.pinned !== false ||
        tab.audible !== false || tab.incognito !== false || tab.discarded || tab.pendingUrl ||
        tab.status !== 'complete' || tab.groupId !== -1 || tab.highlighted !== false ||
        !Number.isFinite(tab.lastAccessed) || !Number.isFinite(request.last) ||
        tab.lastAccessed > request.last) return {}
    forget(id)
    await api.remove(id)
    // No retry on an ambiguous outcome.
    const remaining = await api.all()
    return { closed: !remaining.some(t => t.id === id) }
  }
  return { begin, forget, candidates, close }
}
