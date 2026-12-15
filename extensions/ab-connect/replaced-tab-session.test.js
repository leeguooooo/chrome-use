// A session whose tab Chrome replaced (a discard gives the tab a new id and a new
// target) keeps its `cb-tab-<old>` session id: the extension aliases that session
// to the replacement on the session's next command. Two things went wrong after
// that first follow. Chrome's events from the replacement went out only under
// the replacement's own session, so a daemon waiting for Page.loadEventFired under
// the session it holds never saw it (`open` waited out its 25 s load limit). And
// when Chrome replaced the tab again, detaching the first replacement dropped the
// alias while the chain from the session's own tab had already been forgotten, so
// the session lost its tab. These run the real onReplaced and debugger event
// listeners, detachTab and recoverSessionTab from background.js: tab 7 (session
// cb-tab-7) is replaced by tab 42, then tab 42 by tab 43.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import vm from 'node:vm'
import * as liveness from './tab-liveness.js'
import * as replacement from './tab-replacement.js'
import { shouldForwardEvent } from './cdp-event-filter.js'

const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8')
const part = (from, to) => {
  const start = source.indexOf(from)
  assert.ok(start >= 0, `background.js has ${JSON.stringify(from.slice(0, 60))}`)
  return source.slice(start, source.indexOf(to, start))
}
const predicates = source.match(/^const SKIP_URL = .*$/m)[0] + '\n' +
  part('function eligible(tab) {', '// Re-attach ONLY the tabs this extension owns')

// The tabs Chrome reports: an id with no entry here is closed or replaced.
const PAGE = 'https://fixture.invalid/page'

function relay() {
  const calls = []
  const posted = []
  const pending = []
  const listeners = {}
  const live = new Map()
  const context = {
    ...liveness, ...replacement, shouldForwardEvent,
    calls, posted, console,
    tabs: new Map(), sessionToTab: new Map(), childSessionToTab: new Map(),
    sessionTargets: new Map(), replacedTabs: new Map(), reloadStates: new Map(),
    ownedTabs: new Set(), recentlyRemovedOwned: new Set(), removedTabs: new Set(),
    whenReady: fn => {
      const done = Promise.resolve().then(fn)
      pending.push(done)
      return done
    },
    loadOwnedTabs: async () => {},
    markOwned: async id => { context.ownedTabs.add(id) },
    unmarkOwned: async id => { context.ownedTabs.delete(id) },
    loadReplacedTabs: async () => {}, saveReplacedTabs() {},
    migrateAgentPopup: async () => {}, taskTabAudio: { forget: async () => {} }, logTaskAudioError() {},
    tabGrants: { replaced: async () => null }, showGrantIndicator() {}, publishTabGrants() {}, tellServiceGrant: async () => {},
    transferReloadState() {}, cursorOverlay: { forget() {}, attached() {} }, markerWatchdog: { forget() {} },
    attachmentHealth: { clear() {} },
    postToHost: message => posted.push(message),
    tabGoneEvent: tabId => ({ method: 'tabGone', tabId }),
    trackedDebuggerCommand: async () => {},
    withRelayTimeout: promise => promise,
    isRelayTimeoutError: () => false, isDebuggerAccessDenied: () => false, isPermanentAttachError: () => false,
    reviveDiscardedTab: async (_api, id) => {
      calls.push(['reload', id])
      live.set(id, { ...live.get(id), discarded: false, status: 'complete' })
      return true
    },
    // What attachTab leaves behind: the tab's own `cb-tab-<id>` session.
    attachTab: async id => {
      calls.push(['attach', id])
      context.tabs.set(id, { sessionId: `cb-tab-${id}`, targetId: `T${id}`, attached: true, replay: new Map() })
      context.sessionToTab.set(`cb-tab-${id}`, id)
      context.sessionTargets.set(`cb-tab-${id}`, `T${id}`)
    },
    setTimeout: fn => fn(),
    chrome: {
      tabs: {
        get: async id => {
          if (live.has(id)) return { id, url: PAGE, ...live.get(id) }
          throw new Error(`No tab with id: ${id}.`)
        },
        onReplaced: { addListener: fn => { listeners.replaced = fn } },
      },
      debugger: {
        getTargets: async () => [...live.keys()].map(id => ({ id: `T${id}`, tabId: id, type: 'page' })),
        onEvent: { addListener: fn => { listeners.event = fn } },
      },
    },
  }
  vm.createContext(context)
  vm.runInContext(predicates, context)
  vm.runInContext(part('function relayKnowsTab(', '// Owned tabs whose onRemoved'), context)
  vm.runInContext(part('function detachTab(', 'function eligible(tab)'), context)
  vm.runInContext(part('function forgetTab(', '// When a command found no tab'), context)
  vm.runInContext(part('async function recoverSessionTab(', '// Send a CDP command to a tab'), context)
  vm.runInContext(part('chrome.tabs.onReplaced.addListener(\n  (addedTabId, removedTabId) =>', '\nchrome.tabs.onRemoved.addListener('), context)
  vm.runInContext(part('chrome.debugger.onEvent.addListener(', '// Tabs `ABExt.releaseTab` let go of'), context)

  const settle = async () => {
    while (pending.length) await pending.shift()
  }
  return {
    context, calls, posted, live,
    // Chrome discards `removed`: the replacement is unloaded, the old tab is gone.
    replace: async (removed, added) => {
      live.delete(removed)
      live.set(added, { discarded: true, status: 'unloaded' })
      listeners.replaced(added, removed)
      await settle()
    },
    event: async (source, method, params = {}) => {
      listeners.event(source, method, params)
      await settle()
    },
  }
}

// Tab 7 attached under its own session and owned by it, as after `tab new`.
async function sessionOnTab7() {
  const r = relay()
  r.live.set(7, { discarded: false, status: 'complete' })
  await r.context.attachTab(7)
  await r.context.markOwned(7)
  r.calls.length = 0
  return r
}

test('a session that followed one replacement follows the next one too', async () => {
  const r = await sessionOnTab7()
  await r.replace(7, 42)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), 42, 'the first replacement is followed')
  assert.equal(r.context.sessionToTab.get('cb-tab-7'), 42)

  await r.replace(42, 43)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), 43, 'the second replacement is followed')
  assert.equal(r.context.sessionToTab.get('cb-tab-7'), 43)
  assert.deepEqual(r.calls, [['reload', 42], ['attach', 42], ['reload', 43], ['attach', 43]],
    'each unloaded replacement is reloaded in the background, then attached')
})

test('a session follows a third replacement as well', async () => {
  const r = await sessionOnTab7()
  for (const [removed, added] of [[7, 42], [42, 43], [43, 44]]) {
    await r.replace(removed, added)
    assert.equal(await r.context.recoverSessionTab('cb-tab-7'), added)
  }
})

test('a replacement replaced again before any command is still followed in one step', async () => {
  const r = await sessionOnTab7()
  await r.replace(7, 42)
  await r.replace(42, 43)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), 43)
  assert.deepEqual(r.calls, [['reload', 43], ['attach', 43]])
})

test('a session whose followed replacement was closed for good still finds no tab', async () => {
  const r = await sessionOnTab7()
  await r.replace(7, 42)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), 42)
  r.live.delete(42)
  r.context.detachTab(42, true)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), null)
})

test("another session's tab is not followed through a replacement it never had", async () => {
  const r = await sessionOnTab7()
  r.live.set(9, { discarded: false, status: 'complete' })
  await r.context.attachTab(9)
  await r.replace(7, 42)
  assert.equal(await r.context.recoverSessionTab('cb-tab-7'), 42)
  await r.replace(42, 43)
  assert.equal(r.context.replacedTabs.has(9), false)
  assert.equal(await r.context.recoverSessionTab('cb-tab-9'), 9)
})

test("a followed replacement's events also reach the session that followed it, routed by the tab's own session", async () => {
  const r = await sessionOnTab7()
  await r.replace(7, 42)
  await r.context.recoverSessionTab('cb-tab-7')
  r.posted.length = 0
  await r.event({ tabId: 42 }, 'Page.loadEventFired', { timestamp: 1 })
  // The tab's own event as before, then a copy the host sends to this tab's group only.
  assert.deepEqual(JSON.parse(JSON.stringify(r.posted)), [
    { method: 'forwardCDPEvent', params: { sessionId: 'cb-tab-42', method: 'Page.loadEventFired', params: { timestamp: 1 } } },
    { method: 'forwardCDPAliasEvent', params: { sessionId: 'cb-tab-7', tabSessionId: 'cb-tab-42', method: 'Page.loadEventFired', params: { timestamp: 1 } } },
  ])
})

test("a child frame's event goes to its own session only", async () => {
  const r = await sessionOnTab7()
  await r.replace(7, 42)
  await r.context.recoverSessionTab('cb-tab-7')
  r.posted.length = 0
  await r.event({ tabId: 42, sessionId: 'frame-1' }, 'Page.frameNavigated', {})
  assert.deepEqual(r.posted.map(m => [m.method, m.params.sessionId]), [['forwardCDPEvent', 'frame-1']])
})

test('a tab nobody followed sends its events under its own session only', async () => {
  const r = await sessionOnTab7()
  await r.event({ tabId: 7 }, 'Page.loadEventFired', {})
  assert.deepEqual(r.posted.map(m => [m.method, m.params.sessionId]), [['forwardCDPEvent', 'cb-tab-7']])
})
