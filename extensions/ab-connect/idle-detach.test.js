import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'

import { idleDetachMsFrom, rememberReplayable, selectIdleTabs } from './idle-detach.js'

const background = readFileSync(new URL('./background.js', import.meta.url), 'utf8')

// Exercise both listeners. A popup that is still loading gets a second
// opportunity to attach when Chrome reports status=complete.
function popupWorker(owned, entry, duringQuery = () => {}) {
  const calls = []
  const tabs = new Map(entry ? [[1, entry]] : [])
  let created, updated, detached, pending, retry
  const context = {
    tabs, ownedTabs: new Set(owned ? [1] : []), agentPopups: new Set(),
    port: {}, SKIP_URL: /^chrome:/, tabGrants: new Map(),
    releasedTabs: new Set(), nativeDuplicateTabs: new Set(),
    attachmentHealth: { isRecovering: () => false },
    detachTab: id => tabs.delete(id),
    reattachable: () => true,
    setTimeout: fn => { retry = fn },
    whenReady: fn => { pending = fn() },
    isNativeDuplicateLifecycleEvent: async () => false,
    loadAgentPopups: async () => {},
    isVerifiedAgentPopup: () => false, agentTabPredicate: () => () => false,
    eligible: () => true,
    attachTab: async id => { calls.push(id) },
    chrome: {
      debugger: { onDetach: { addListener: fn => { detached = fn } } },
      tabs: {
        get: async id => ({ id }),
        onCreated: { addListener: fn => { created = fn } },
        onUpdated: { addListener: fn => { updated = fn } },
        query: async () => { duringQuery(tabs); return [] },
      },
    },
  }
  const start = background.indexOf('chrome.debugger.onDetach.addListener(')
  const end = background.indexOf('chrome.tabs.onReplaced.addListener(', start)
  assert.ok(start >= 0 && end > start)
  vm.runInNewContext(background.slice(start, end), context)
  const child = { id: 2, openerTabId: 1, url: 'https://example.org/' }
  return {
    calls, context,
    detach(reason) { detached({ tabId: 1 }, reason); return pending },
    async pauseRecovery() {
      const operation = this.detach('target_closed')
      await new Promise(resolve => setImmediate(resolve))
      assert.equal(typeof retry, 'function')
      return async () => { retry(); await operation }
    },
    create() { created(child); return pending },
    complete() { updated(child.id, { status: 'complete' }, child); return pending },
  }
}

test('only a previously attached, owned opener can trigger popup attachment during navigation recovery', async () => {
  for (const event of ['create', 'complete']) {
    for (const owned of [false, true]) {
      const w = popupWorker(owned, { attached: true })
      const resume = await w.pauseRecovery()
      await w[event]()
      assert.deepEqual(w.calls, owned ? [2] : [])
      await resume()
      assert.deepEqual(w.calls, owned ? [2, 1] : [1])
      // The mock attach records the call without creating a new opener entry.
      // A completed retry must no longer authorize any child.
      w.calls.length = 0
      await w[event]()
      assert.deepEqual(w.calls, [])
    }
  }
})

test('cancel, DevTools, release or a changed host stops an in-flight navigation retry', async () => {
  for (const stop of [
    w => w.detach('canceled_by_user'),
    w => w.detach('replaced_with_devtools'),
    w => w.context.releasedTabs.add(1),
    w => w.context.ownedTabs.delete(1),
    w => { w.context.port = {} },
  ]) {
    const w = popupWorker(true, { attached: true })
    const resume = await w.pauseRecovery()
    await stop(w)
    await w.create()
    await w.complete()
    await resume()
    assert.deepEqual(w.calls, [])
  }
})

test('a detached opener cannot start debugging a new tab on creation or load', async () => {
  for (const owned of [false, true]) {
    for (const userDetached of [false, true]) {
      const w = popupWorker(owned, { attached: false, userDetached })
      await w.create()
      await w.complete()
      assert.deepEqual(w.calls, [])
    }
  }
})

test('popup discovery rechecks the opener after asynchronous tab lookup', async () => {
  const w = popupWorker(true, { attached: true }, tabs => { tabs.get(1).attached = false })
  await w.create()
  assert.deepEqual(w.calls, [])
})

test('both popup paths still attach for live openers and ignore unrelated tabs', async () => {
  for (const owned of [false, true]) {
    for (const event of ['create', 'complete']) {
      const w = popupWorker(owned, { attached: true })
      await w[event]()
      assert.deepEqual(w.calls, [2])
      const unrelated = popupWorker(owned, undefined)
      await unrelated[event]()
      assert.deepEqual(unrelated.calls, [])
    }
  }
})

function idleWorker(getTab) {
  const released = []
  const context = {
    tabs: new Map([[1, { attached: true, inflight: 0, lastActivity: 0 }]]),
    Date: { now: () => 100000 }, idleDetachMs: 30000, selectIdleTabs,
    chrome: { tabs: { get: getTab } },
    softDetachTab: id => released.push(id),
  }
  vm.createContext(context)
  const start = background.indexOf('async function sweepIdleTabs(')
  const end = background.indexOf('function detachTab(', start)
  assert.ok(start >= 0 && end > start)
  vm.runInContext(background.slice(start, end), context)
  return { context, released }
}

test('real idle sweep preserves active tabs and unknown status, but releases quiet background tabs (#548)', async () => {
  for (const status of [{ active: true }, null, { active: false }]) {
    const w = idleWorker(async () => status)
    await w.context.sweepIdleTabs()
    assert.deepEqual(w.released, status?.active === false ? [1] : [])
  }
  const failed = idleWorker(async () => { throw new Error('tab status unavailable') })
  await failed.context.sweepIdleTabs()
  assert.deepEqual(failed.released, [])
})

test('idle sweep rechecks activity and in-flight commands after reading Chrome tab status', async () => {
  for (const update of [entry => { entry.inflight = 1 }, entry => { entry.lastActivity = 100000 }]) {
    const w = idleWorker(async () => { update(w.context.tabs.get(1)); return { active: false } })
    await w.context.sweepIdleTabs()
    assert.deepEqual(w.released, [])
  }
})

test('idle setting parses seconds, 0 disables, garbage falls back to the default (#201)', () => {
  assert.equal(idleDetachMsFrom(45), 45000)
  assert.equal(idleDetachMsFrom('10'), 10000)
  assert.equal(idleDetachMsFrom(0), 0)
  assert.equal(idleDetachMsFrom(-3), 0)
  assert.equal(idleDetachMsFrom(undefined), 0)
})

test('only quiet, attached, non-busy tabs are released', () => {
  const now = 100000
  const entries = [
    [1, { attached: true, inflight: 0, lastActivity: now - 31000 }], // idle → release
    [2, { attached: true, inflight: 0, lastActivity: now - 5000 }], // recent
    [3, { attached: true, inflight: 1, lastActivity: now - 60000 }], // command running
    [4, { attached: false, inflight: 0, lastActivity: now - 60000 }], // already released
    [5, { attached: true, inflight: 0, lastActivity: now - 60000, reattaching: Promise.resolve() }],
  ]
  assert.deepEqual(selectIdleTabs(entries, now, 30000), [1])
  assert.deepEqual(selectIdleTabs(entries, now, 0), [], '0 = never detach')
})

test('replay map keeps enables and emulation state, drops disabled domains and one-shots', () => {
  const replay = new Map()
  rememberReplayable(replay, 'Page.enable')
  rememberReplayable(replay, 'Network.enable')
  rememberReplayable(replay, 'Emulation.setFocusEmulationEnabled', { enabled: true })
  rememberReplayable(replay, 'Emulation.setFocusEmulationEnabled', { enabled: false })
  rememberReplayable(replay, 'Page.navigate', { url: 'https://example.com' })
  rememberReplayable(replay, 'Runtime.evaluate', { expression: '1' })
  rememberReplayable(replay, 'Page.addScriptToEvaluateOnNewDocument', { source: 'a' })
  rememberReplayable(replay, 'Page.addScriptToEvaluateOnNewDocument', { source: 'b' })
  rememberReplayable(replay, 'Network.disable')
  const replayed = [...replay.values()].map((c) => [c.method, c.params])
  assert.deepEqual(replayed, [
    ['Page.enable', undefined],
    ['Emulation.setFocusEmulationEnabled', { enabled: false }],
    ['Page.addScriptToEvaluateOnNewDocument', { source: 'a' }],
    ['Page.addScriptToEvaluateOnNewDocument', { source: 'b' }],
  ])
})

test('a removed binding is not replayed after re-attach', () => {
  const replay = new Map()
  rememberReplayable(replay, 'Runtime.addBinding', { name: 'keep', executionContextName: 'w1' })
  rememberReplayable(replay, 'Runtime.addBinding', { name: 'teach', executionContextName: 'w2' })
  rememberReplayable(replay, 'Runtime.addBinding', { name: 'teach', executionContextName: 'w2' })
  rememberReplayable(replay, 'Runtime.removeBinding', { name: 'teach' })
  assert.deepEqual([...replay.values()].map((c) => c.params.name), ['keep'])
})


test('a cleared device override stays cleared after reattachment without disturbing UA and touch state', () => {
  const replay = new Map()
  rememberReplayable(replay, 'Emulation.setDeviceMetricsOverride', { width: 390, height: 844, mobile: true })
  rememberReplayable(replay, 'Emulation.setUserAgentOverride', { userAgent: '' })
  rememberReplayable(replay, 'Emulation.setTouchEmulationEnabled', { enabled: false })
  rememberReplayable(replay, 'Emulation.clearDeviceMetricsOverride', {})
  assert.deepEqual([...replay.values()].map(c => c.method), ['Emulation.setUserAgentOverride', 'Emulation.setTouchEmulationEnabled'])
  rememberReplayable(replay, 'Emulation.setDeviceMetricsOverride', { width: 800, height: 600, mobile: false })
  assert.deepEqual(replay.get('Emulation.setDeviceMetricsOverride').params, { width: 800, height: 600, mobile: false })
})
