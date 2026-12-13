// A command reached the session of a tab that Chrome replaced (a discard gives
// the tab a new id and a new target), and the extension could not re-attach the
// replacement. The answer said the session's tab was gone, in the same words
// as for a tab closed by hand, while the replacement was still open, so the
// CLI could report the tab closed and drop its ownership. These run the real
// recovery and forward path from background.js with tab 7 (target T7) replaced
// by tab 42 (target T42).
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import vm from 'node:vm'
import { isAttachmentCleanup } from './tab-command.js'
import { isMissingTabError } from './tab-presence.js'
import { followReplacement, forgetReplacement } from './tab-replacement.js'
import { canUseBrowserNavigationFallback, navigateTabWithBrowserFallback } from './tab-navigation.js'

const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8')
const part = (from, to) => source.slice(source.indexOf(from), source.indexOf(to, source.indexOf(from)))
const predicates = source.match(/^const SKIP_URL = .*$/m)[0] + '\n' +
  part('function eligible(tab) {', '// Re-attach ONLY the tabs this extension owns')

// What the CLI reads as "the session's tab is still open" (cli/src/native/browser.rs,
// `still_open_unattachable_reason`); `close` keeps such a tab unverified.
const STILL_OPEN = /is still open, but the debugger could not re-attach to it \(([^)]*)\)/

// `replacement`: what Chrome reports for tab 42, or null when it is closed too.
// `recorded`: whether the extension saw Chrome replace tab 7 with tab 42.
// `recordedLate`: the record arrives only while recovery searches for tab 7's
// target, after it looked for a replacement (onReplaced runs asynchronously).
// `recordedAfter`: the record arrives only after recovery has given up, while the
// relay reports the old tab gone to the host.
// `sameTarget`: tab 42 kept tab 7's target (a prerender swap), so the target
// search finds it.
// `attachable`: attaching tab 42 succeeds; otherwise it fails, as for a tab
// Chrome refuses to the debugger.
function relay({ replacement = null, recorded = true, recordedLate = false, recordedAfter = false, sameTarget = false, attachable = false } = {}) {
  const calls = []
  const context = {
    isAttachmentCleanup, isMissingTabError, followReplacement, forgetReplacement,
    canUseBrowserNavigationFallback, navigateTabWithBrowserFallback,
    calls, console,
    tabs: new Map(), sessionToTab: new Map(), childSessionToTab: new Map(),
    sessionTargets: new Map([['cb-tab-7', 'T7']]),
    replacedTabs: new Map(recorded && !recordedLate && !recordedAfter ? [[7, 42]] : []), reloadStates: new Map(),
    resolveSessionTab: sid => (sid === 'cb-tab-7' ? 7 : null), tabIdFromSession: sid => (sid === 'cb-tab-7' ? 7 : null),
    tabForTarget: () => null, anyConnectedTab: () => null, guardTab() {},
    attachmentHealth: { recover: async () => false, navigationStarted() {} },
    tabCommandDependencies: () => ({}), resetReloadLoop() {}, activeReloadLoop: () => null,
    reattachTab: async () => {}, rememberReplayable() {}, maybeDriveCursor() {}, markerWatchdog: { forget() {}, observe() {} },
    conversationWindows: { observe: async () => {} },
    withRelayTimeout: promise => promise,
    loadReplacedTabs: async () => {}, saveReplacedTabs() {}, transferReloadState() {},
    isRelayTimeoutError: () => false, isDebuggerAccessDenied: () => false,
    isPermanentAttachError: () => false,
    reviveDiscardedTab: async (_api, id) => { calls.push(['reload', id]); return false },
    reportTabIfGone: async id => {
      calls.push(['gone', id])
      if (recordedAfter) context.replacedTabs.set(7, 42)
    },
    attachTab: async id => {
      calls.push(['attach', id])
      if (attachable && id === 42) {
        context.tabs.set(42, { attached: true, inflight: 0, lastActivity: 0 })
        return
      }
      throw new Error(`Cannot attach to the tab with id: ${id}`)
    },
    sendCdpToTab: async (id, method) => { calls.push(['debugger', id, method]); return { ok: true } },
    setTimeout: fn => fn(),
    chrome: {
      tabs: {
        get: async id => {
          if (id === 42 && replacement) return { id: 42, ...replacement }
          throw new Error(`No tab with id: ${id}.`)
        },
      },
      // The old target went with the old tab; the replacement has its own.
      debugger: {
        getTargets: async () => {
          if (recordedLate) context.replacedTabs.set(7, 42)
          return replacement ? [{ id: sameTarget ? 'T7' : 'T42', tabId: 42 }] : []
        },
      },
    },
  }
  vm.createContext(context)
  vm.runInContext(predicates, context)
  vm.runInContext(part('async function recoverSessionTab(', '// Send a CDP command to a tab'), context)
  vm.runInContext('async function forward(method, params, sessionId, agentSession) {\n' +
    part('  // Everything else → chrome.debugger', '\nasync function dispatchToTab'), context)
  vm.runInContext(part('async function dispatchToTab(', '// ---- attach / detach'), context)
  const did = kind => calls.filter(c => Array.isArray(c) && c[0] === kind)
  // `close` sends this command to follow a replaced tab.
  const command = () => context.forward('Page.getFrameTree', {}, 'cb-tab-7', 'session')
  return { context, did, command }
}

test('a replacement the debugger cannot attach is named as still open, not gone', async () => {
  const r = relay({ replacement: { url: 'https://fixture.invalid/page', discarded: true } })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /^stale sessionId cb-tab-7 for Page\.getFrameTree: /)
    assert.match(e.message, /its tab 7 was replaced by tab 42, which is still open/)
    assert.equal(e.message.match(STILL_OPEN)?.[1], 'Chrome refused the re-attach or did not finish it')
    assert.doesNotMatch(e.message, /its tab is gone/)
    return true
  })
  assert.deepEqual(r.did('attach'), [['attach', 42]])
  assert.deepEqual(r.did('debugger'), [], 'nothing is sent to any tab')
  assert.equal(r.context.replacedTabs.get(7), 42, 'the record stays for the next command')
})

test('a replacement on a page extensions may not debug is named with the kind of page only', async () => {
  const r = relay({ replacement: { url: 'chrome://settings/privacy', discarded: false } })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /its tab 7 was replaced by tab 42, which is still open/)
    assert.equal(e.message.match(STILL_OPEN)?.[1], 'it shows a chrome: page, which extensions may not debug')
    assert.doesNotMatch(e.message, /settings|privacy|its tab is gone/)
    return true
  })
  assert.deepEqual(r.did('attach'), [])
  assert.deepEqual(r.did('debugger'), [])
})

test('a blank replacement the debugger could not attach gets Chrome as the reason, not a forbidden page', async () => {
  // about:blank is the one about: page the debugger attaches to (`reattachable`), so
  // recovery tries it, and a failure there is Chrome's.
  for (const url of ['about:blank', 'about:blank#reset']) {
    const r = relay({ replacement: { url, discarded: false } })
    await assert.rejects(r.command(), e => {
      assert.match(e.message, /its tab 7 was replaced by tab 42, which is still open/)
      assert.equal(e.message.match(STILL_OPEN)?.[1], 'Chrome refused the re-attach or did not finish it', url)
      return true
    })
    assert.deepEqual(r.did('attach'), [['attach', 42]], url)
  }
})

test('a replacement recorded while recovery runs is tried, and the command reaches it', async () => {
  const r = relay({ replacement: { url: 'https://fixture.invalid/page', discarded: false }, recordedLate: true, attachable: true })
  await r.command()
  assert.deepEqual(r.did('attach'), [['attach', 42]])
  assert.deepEqual(r.did('debugger'), [['debugger', 42, 'Page.getFrameTree']])
  assert.equal(r.context.sessionToTab.get('cb-tab-7'), 42)
})

test('a replacement recorded while recovery runs is named as unattachable only after it was tried', async () => {
  const r = relay({ replacement: { url: 'https://fixture.invalid/page', discarded: false }, recordedLate: true })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /its tab 7 was replaced by tab 42, which is still open/)
    assert.equal(e.message.match(STILL_OPEN)?.[1], 'Chrome refused the re-attach or did not finish it')
    return true
  })
  assert.deepEqual(r.did('attach'), [['attach', 42]], 'recovery tried tab 42 before the error named it')
  assert.deepEqual(r.did('debugger'), [])
})

test('a replacement recorded after recovery gave up is named as open and untried, not as unattachable', async () => {
  const r = relay({ replacement: { url: 'https://fixture.invalid/page', discarded: false }, recordedAfter: true })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /^stale sessionId cb-tab-7 for Page\.getFrameTree: /)
    assert.match(e.message, /its tab 7 was replaced by tab 42, which is still open/)
    assert.equal(STILL_OPEN.test(e.message), false, 'no attach failure is claimed for an untried tab')
    assert.match(e.message, /Retry the command/)
    return true
  })
  assert.deepEqual(r.did('attach'), [])
  assert.deepEqual(r.did('debugger'), [])
})

test('a replacement the target search tried counts as tried when its record arrives afterwards', async () => {
  const r = relay({ replacement: { url: 'https://fixture.invalid/page', discarded: false }, recordedAfter: true, sameTarget: true })
  await assert.rejects(r.command(), e => {
    assert.equal(e.message.match(STILL_OPEN)?.[1], 'Chrome refused the re-attach or did not finish it')
    assert.doesNotMatch(e.message, /Retry the command/)
    return true
  })
  assert.ok(r.did('attach').some(([, id]) => id === 42), 'the target search attached tab 42')
})

test('a replaced tab whose replacement was closed too still reports that its tab is gone', async () => {
  const r = relay({ replacement: null })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /^stale sessionId cb-tab-7 for Page\.getFrameTree: its tab is gone /)
    assert.doesNotMatch(e.message, /still open|tab 42/)
    return true
  })
  assert.deepEqual(r.did('gone'), [['gone', 7]])
})

test('a tab closed by hand, with no replacement recorded, still reports that its tab is gone', async () => {
  const r = relay({ replacement: null, recorded: false })
  await assert.rejects(r.command(), e => {
    assert.match(e.message, /^stale sessionId cb-tab-7 for Page\.getFrameTree: its tab is gone /)
    assert.doesNotMatch(e.message, /still open/)
    return true
  })
  assert.deepEqual(r.did('attach'), [])
  assert.deepEqual(r.did('gone'), [['gone', 7]])
})
