// CDP events the relay does not forward to the host.
//
// Each is high-frequency on a busy page and has no consumer on the CLI side —
// checked by method name against cli/src when this list was introduced (#342).
// Forwarding them serialises every one across the native-messaging pipe for
// nothing. Add a method here only after confirming nothing reads it: an event
// dropped here is invisible to the daemon, with no error to say so.
export const UNFORWARDED_EVENTS = new Set([
  'Network.resourceChangedPriority',
  'Network.requestWillBeSentExtraInfo',
  'Network.responseReceivedExtraInfo',
  'DOM.childNodeCountUpdated',
  'DOM.attributeModified',
  'DOM.characterDataModified',
  'DOM.distributedNodesUpdated',
  'Log.entryAdded',
])

// Chrome cannot unarm a live stream without disturbing the page. Only
// relay bytes for requests explicitly armed by a still-active capture.
const captures = new Map()
const streams = new Map()
function key(source, id) {
  return JSON.stringify([source.tabId, source.sessionId || '', id])
}
export const sseForwarding = {
  set(owner, id, active) {
    if (!id || typeof id !== 'string') throw new Error('Missing capture id')
    if (active) {
      if (captures.has(id) || captures.size >= 256) throw new Error('Cannot register SSE capture')
      captures.set(id, owner)
    } else if (captures.get(id) === owner) {
      captures.delete(id)
      for (const [k, capture] of streams) if (capture.id === id) streams.delete(k)
    }
  },
  arm(owner, id, source, requestId) {
    if (!captures.has(id) || captures.get(id) !== owner) throw new Error('Inactive SSE capture')
    if (streams.size >= 4096) throw new Error('Too many live SSE requests')
    const k = key(source, requestId)
    const entry = { id, tabId: source.tabId }
    streams.set(k, entry)
    return () => { if (streams.get(k) === entry) streams.delete(k) }
  },
  detach(tabId) {
    for (const [k, entry] of streams) if (entry.tabId === tabId) streams.delete(k)
  },
  clear() { captures.clear(); streams.clear() },
}

export function shouldForwardEvent(method, params, source) {
  if (method === 'Network.dataReceived') {
    return Boolean(source && typeof params?.data === 'string' && params.data.length &&
      streams.has(key(source, params.requestId)))
  }
  if (source && streams.size && (method === 'Network.loadingFinished' || method === 'Network.loadingFailed')) {
    streams.delete(key(source, params?.requestId))
  }
  return !UNFORWARDED_EVENTS.has(method)
}
