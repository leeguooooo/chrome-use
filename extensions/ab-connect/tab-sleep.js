// Keep one loaded copy in each window. Never infer equivalence across
// query strings, fragments, profiles or differently ordered parameters.
const HOUR = 3600000
export function candidates(tabs, now, protectedTab) {
  const groups = new Map()
  for (const tab of tabs) {
    if (!Number.isInteger(tab.id) || !/^https?:\/\//.test(tab.url) ||
        tab.incognito !== false || tab.discarded !== false || tab.status !== 'complete' ||
        tab.pendingUrl || protectedTab(tab.id) || !Number.isFinite(tab.lastAccessed)) continue
    const key = tab.windowId + ':' + tab.url
    if (!groups.has(key)) groups.set(key, [])
    groups.get(key).push(tab)
  }
  const result = []
  for (const group of groups.values()) {
    group.sort((a,b) => Number(b.active)-Number(a.active) || b.lastAccessed-a.lastAccessed)
    for (const tab of group.slice(1)) {
      if (tab.active === false && tab.highlighted === false && tab.pinned === false &&
          tab.audible === false && tab.autoDiscardable === true && tab.groupId === -1 &&
          !tab.mutedInfo?.muted && tab.lastAccessed > 0 && now-tab.lastAccessed >= HOUR)
        result.push(tab)
    }
  }
  return result.sort((a,b) => a.lastAccessed-b.lastAccessed)
}

// Runs in an isolated world. Only a boolean leaves the tab. Skip editors,
// subframes, forms, media and unknown states rather than guessing what is saved.
export function safeToSleep() {
  return document.visibilityState === 'hidden' && document.readyState === 'complete' &&
    !document.hasFocus() && document.designMode === 'off' &&
    !document.querySelector('iframe,frame,object,embed,form,input,textarea,select,[contenteditable],[role=textbox],audio,video,canvas') &&
    !document.pictureInPictureElement && !document.fullscreenElement
}

export async function sleepDuplicates(api, apply) {
  const list = await api.list()
  const initial = candidates(list, Date.now(), api.protectedTab)
  const result = { candidates: initial.length, eligible: [], slept: [], skipped: 0 }
  for (const tab of initial.slice(0, 12)) {
    try {
      if (!await api.safe(tab.id)) { result.skipped++; continue }
      const current = candidates(await api.list(), Date.now(), api.protectedTab)
      if (!current.some(t => t.id === tab.id && t.windowId === tab.windowId &&
          t.url === tab.url && t.lastAccessed === tab.lastAccessed)) { result.skipped++; continue }
      result.eligible.push(tab.id)
      if (apply) {
        const after = await api.discard(tab.id)
        if (after?.discarded === true && after.url === tab.url) result.slept.push(after.id)
        else result.skipped++
      }
    } catch { result.skipped++ }
  }
  return result
}
