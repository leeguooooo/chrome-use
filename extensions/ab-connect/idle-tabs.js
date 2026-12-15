// A worker restart loses permission to auto-sleep. Never reconstruct it from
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
  async function sleep(request, api) {
    const id = request?.tabId
    const lease = leases.get(id)
    if (!lease?.target || request.session !== lease.session || request.target !== lease.target) return {}
    const targets = await api.targets()
    if (!targets.some(t => t.tabId === id && t.id === lease.target && t.type === 'page')) return {}
    const eligible = tab => !(leases.get(id) !== lease || !api.owned(id) || tab?.id !== id ||
        tab.windowId !== lease.windowId || tab.active !== false || tab.pinned !== false ||
        tab.autoDiscardable !== true || tab.audible !== false || tab.incognito !== false || tab.discarded || tab.pendingUrl ||
        tab.status !== 'complete' || tab.groupId !== -1 || tab.highlighted !== false ||
        !Number.isFinite(tab.lastAccessed) || !Number.isFinite(request.last) ||
        tab.lastAccessed > request.last)
    const before = await api.get(id)
    if (!eligible(before)) return {}
    // A live debugger can make a background page report foreground focus.
    // Release only this ended session's attachment and recheck after every wait.
    await api.release(id)
    if (!eligible(await api.get(id)) || !await api.safe(id)) return {}
    const final = await api.get(id)
    if (!eligible(final) || final.url !== before.url) return {}
    forget(id)
    const after = await api.discard(id)
    return { slept: after?.discarded === true, tabId: after?.id }
  }
  return { begin, forget, candidates, sleep }
}
