import assert from 'node:assert/strict'
import { readFileSync, readdirSync } from 'node:fs'
import test from 'node:test'
import { UNFORWARDED_EVENTS, shouldForwardEvent, sseForwarding } from './cdp-event-filter.js'

test('the high-frequency events nobody reads are not forwarded', () => {
  for (const method of UNFORWARDED_EVENTS) {
    assert.equal(shouldForwardEvent(method), false, method)
  }
  assert.equal(shouldForwardEvent('Network.dataReceived'), false)
  assert.equal(shouldForwardEvent('Network.dataReceived', { requestId: 'r1', dataLength: 12 }), false)
  assert.equal(shouldForwardEvent('Network.dataReceived', { requestId: 'r1', data: 'ZGF0YTo=' }), false)
})

test('events the daemon depends on are forwarded', () => {
  // Target lifecycle routes sessions; Page/Runtime drive navigation waits and
  // execution contexts; the Network events below feed request tracking, HAR
  // and the adaptive settle (#228).
  for (const method of [
    'Target.attachedToTarget',
    'Target.detachedFromTarget',
    'Page.loadEventFired',
    'Page.frameNavigated',
    'Runtime.executionContextCreated',
    'Runtime.consoleAPICalled',
    'Runtime.exceptionThrown',
    'Network.requestWillBeSent',
    'Network.responseReceived',
    'Network.loadingFinished',
    'Network.loadingFailed',
  ]) {
    assert.equal(shouldForwardEvent(method), true, method)
  }
})

// The list is only safe while nothing reads what it drops, and the daemon would
// get no error if something started to. So check the Rust sources directly: no
// dropped method may appear there as a string literal.
test('no dropped event is referenced by the CLI', () => {
  const root = new URL('../../cli/src/', import.meta.url)
  const text = readdirSync(root, { recursive: true })
    .filter((path) => String(path).endsWith('.rs'))
    .map((path) => readFileSync(new URL(String(path), root), 'utf8'))
    .join('\n')
  assert.ok(text.length > 0, 'the CLI sources should be readable from the repo')
  for (const method of UNFORWARDED_EVENTS) {
    assert.ok(!text.includes(`"${method}"`), `${method} is read by the CLI; it must be forwarded`)
  }
})

test('SSE forwarding is scoped and ends on stop, completion or disconnect', () => {
  const source = { tabId: 2, sessionId: 'frame' }
  const forwarded = (src = source) => shouldForwardEvent('Network.dataReceived', { requestId: 'r', data: 'YQ==' }, src)
  sseForwarding.set('owner', 'first', true)
  assert.throws(() => sseForwarding.arm('other', 'first', source, 'r'))
  sseForwarding.arm('owner', 'first', source, 'r')
  assert.equal(forwarded(), true)
  assert.equal(forwarded({ tabId: 2 }), false)
  sseForwarding.set('owner', 'first', false)
  assert.equal(forwarded(), false)
  assert.throws(() => sseForwarding.arm('owner', 'first', source, 'r'))
  sseForwarding.set('owner', 'second', true)
  assert.equal(forwarded(), false)
  sseForwarding.arm('owner', 'second', source, 'r')
  assert.equal(shouldForwardEvent('Network.loadingFinished', { requestId: 'r' }, source), true)
  assert.equal(forwarded(), false)
  sseForwarding.arm('owner', 'second', source, 'r')
  sseForwarding.clear()
  assert.equal(forwarded(), false)
})
