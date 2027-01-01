import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import vm from 'node:vm'
import { creationReceipts } from './creation-receipts.js'
import { executeCall } from './api-passthrough.js'
import { attachTabById } from './attach-by-id.js'
import { UserTouchedTabs } from './user-touched.js'
import { createUngroupedTabs, UNGROUPED_TABS_KEY } from './ungrouped-tabs.js'

const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8')
function section(start, end) {
  const from = source.indexOf(start)
  const to = source.indexOf(end, from)
  assert.ok(from >= 0 && to > from, `no section from ${start}`)
  return source.slice(from, to)
}

// chrome.storage.local as the worker uses it, kept across worker restarts.
function localStorage() {
  const data = {}
  return {
    data,
    get: async (key) => structuredClone({ [key]: data[key] }),
    set: async (values) => { Object.assign(data, structuredClone(values)) },
  }
}

test('an ungrouped tab keeps the name its session is filed under until it is let go', async () => {
  const storage = localStorage()
  const ungrouped = createUngroupedTabs(storage)
  await ungrouped.add(7, '✦ shop')
  assert.equal(ungrouped.scope(7), '✦ shop')
  assert.equal(ungrouped.scope(8), '', 'a tab nobody recorded has no name')
  await ungrouped.forget(7)
  assert.equal(ungrouped.scope(7), '')
  assert.deepEqual(storage.data[UNGROUPED_TABS_KEY], [])
})

test('the records outlive the worker', async () => {
  const storage = localStorage()
  await createUngroupedTabs(storage).add(7, '✦ shop')
  const next = createUngroupedTabs(storage)
  await next.load()
  assert.equal(next.scope(7), '✦ shop')
})

// Tab 7 of a session without a group, behind the user's own tab with the same
// page, as the last browser run left it in storage.
const PAGE = 'https://mail.test/inbox'
async function lastRun(storage = localStorage()) {
  const ungrouped = createUngroupedTabs(storage)
  await ungrouped.add(7, '✦ shop')
  await ungrouped.note(async () => [{ id: 1, index: 0, url: PAGE }, { id: 7, index: 1, url: PAGE }])
  const next = createUngroupedTabs(storage)
  await next.load()
  return next
}
// The same two tabs under the ids Chrome restores them with.
const [USERS, OURS] = [{ id: 101, index: 0, url: PAGE, active: false }, { id: 107, index: 1, url: PAGE, active: false }]

test('a tab Chrome restored is known by its address and its place in the window', async () => {
  const storage = localStorage()
  let ungrouped = await lastRun(storage)
  await ungrouped.restore(async () => [USERS, OURS], () => true)
  assert.deepEqual([7, 101, 107].map(ungrouped.scope), ['', '', '✦ shop'])
  assert.deepEqual([101, 107].map(ungrouped.isRestored), [false, true])
  assert.deepEqual([7, 1].map(ungrouped.restoredFor), [107, undefined])
  // Chrome restarts once more before the session asks.
  ungrouped = createUngroupedTabs(storage)
  await ungrouped.load()
  await ungrouped.restore(async () => [{ ...USERS, id: 201 }, { ...OURS, id: 207 }], () => true)
  assert.deepEqual([7, 107, 1].map(ungrouped.restoredFor), [207, 207, undefined], 'by every id it had')
})

test('a tab that may be another one stays as it is, and the record goes', async () => {
  const always = () => true
  for (const [why, tabs, cameBack] of [
    ['another page', [USERS, { ...OURS, url: 'https://mail.test/sent' }], always],
    ['another place', [USERS, { ...OURS, index: 2 }], always],
    ['the same place in two windows', [USERS, OURS, { ...OURS, id: 108 }], always],
    ['in front of its window', [USERS, { ...OURS, active: true }], always],
    ['not restored by Chrome', [USERS, OURS], () => false],
    ['gone', [USERS], always],
  ]) {
    const storage = localStorage()
    const ungrouped = await lastRun(storage)
    await ungrouped.restore(async () => tabs, cameBack)
    assert.equal(ungrouped.restoredFor(7), undefined, why)
    assert.deepEqual([101, 107, 108].map(ungrouped.scope), ['', '', ''], why)
    assert.deepEqual(storage.data[UNGROUPED_TABS_KEY], [], why)
  }
})

test('a page and a place that another tab shared name no tab after the restart', async () => {
  // Two windows had the page at the same place. Chrome restores both, or one of them.
  const [first, second] = [{ id: 7, index: 1, url: PAGE }, { id: 8, index: 1, url: PAGE }]
  for (const [what, owner, ...noted] of [
    ["the user's own tab", '', [first, second]],
    ["another session's tab", '✦ other', [first, second]],
    ["another session's tab, opened when this one was closed", '✦ other', [first], [second]],
  ]) {
    const storage = localStorage()
    const before = createUngroupedTabs(storage)
    await before.add(7, '✦ shop')
    if (owner) await before.add(8, owner)
    for (const tabs of noted) await before.note(async () => tabs)
    for (const restored of [[OURS], [OURS, { ...OURS, id: 108 }]]) {
      const ungrouped = createUngroupedTabs(storage)
      await ungrouped.load()
      const stored = storage.data[UNGROUPED_TABS_KEY]
      await ungrouped.restore(async () => restored, () => true)
      assert.deepEqual([7, 8].map(ungrouped.restoredFor), [undefined, undefined], what)
      assert.deepEqual([107, 108].map(ungrouped.scope), ['', ''], what)
      storage.data[UNGROUPED_TABS_KEY] = stored
    }
  }
})

test("a place that changed does not make the user's tab the session's", async () => {
  const at = (index, id, url = PAGE) => ({ id, index, url })
  for (const [why, noted, restored] of [
    ['Chrome restored them behind the tab of a new window', [at(0, 2), at(1, 7)], [at(0, 3, ''), at(1, 102), at(2, 107)]],
    ['Chrome left out a tab that had not loaded anything', [at(0, 1, ''), at(1, 7), at(2, 2)], [at(0, 107), at(1, 102)]],
  ]) {
    const storage = localStorage()
    const before = createUngroupedTabs(storage)
    await before.add(7, '✦ shop')
    await before.note(async () => noted)
    const ungrouped = createUngroupedTabs(storage)
    await ungrouped.load()
    await ungrouped.restore(async () => restored, () => true)
    assert.equal(ungrouped.restoredFor(7), undefined, why)
    assert.deepEqual([102, 107].map(ungrouped.scope), ['', ''], why)
  }
})

test('other tabs with the page count as they last were, in any order, and an incognito one not at all', async () => {
  const ours = { id: 7, index: 1, url: PAGE }
  for (const [what, first, last, ...restored] of [
    ['it has gone to another page', { id: 1, index: 1, url: PAGE }, { id: 1, index: 1, url: 'https://mail.test/sent' }],
    ['it was closed', { id: 1, index: 1, url: PAGE }, null],
    ['it is incognito', { id: 1, index: 1, url: PAGE, incognito: true }, { id: 1, index: 1, url: PAGE, incognito: true }],
    ['its window comes back first', { id: 1, index: 3, url: PAGE }, { id: 1, index: 3, url: PAGE }, { ...USERS, index: 3 }],
    ['another window has another page there', null, null, { ...USERS, index: 1, url: 'https://mail.test/sent' }],
  ]) {
    const storage = localStorage()
    const before = createUngroupedTabs(storage)
    await before.add(7, '✦ shop')
    for (const other of [first, last]) await before.note(async () => [ours, other].filter(Boolean))
    const ungrouped = createUngroupedTabs(storage)
    await ungrouped.load()
    await ungrouped.restore(async () => [...restored, OURS], () => true)
    assert.equal(ungrouped.restoredFor(7), 107, what)
  }
})

test("a tab that changed places with one of the user's is known at its new place", async () => {
  const storage = localStorage()
  const before = createUngroupedTabs(storage)
  await before.add(7, '✦ shop')
  await before.note(async () => [{ id: 7, index: 0, url: PAGE }, { id: 1, index: 1, url: PAGE }])
  await before.note(async () => [{ id: 1, index: 0, url: PAGE }, { id: 7, index: 1, url: PAGE }])
  const ungrouped = createUngroupedTabs(storage)
  await ungrouped.load()
  await ungrouped.restore(async () => [USERS, OURS], () => true)
  assert.equal(ungrouped.restoredFor(7), 107)
})

test('a tab that has a record already keeps it', async () => {
  const ungrouped = await lastRun()
  await ungrouped.add(107, '✦ other')
  await ungrouped.restore(async () => [USERS, OURS], () => true)
  assert.equal(ungrouped.restoredFor(7), undefined)
  assert.equal(ungrouped.scope(107), '✦ other')
  assert.equal(ungrouped.isRestored(107), false)
})

test('a tab let go while Chrome is asked for its tabs leaves no record', async () => {
  const ungrouped = await lastRun()
  await ungrouped.restore(async () => { await ungrouped.forget(7); return [USERS, OURS] }, () => true)
  assert.equal(ungrouped.restoredFor(7), undefined)
})

test('while Chrome has no window open, the records wait for the next one', async () => {
  const ungrouped = await lastRun()
  for (const nothing of [async () => [], async () => { throw new Error('no window') }]) {
    await ungrouped.restore(nothing, () => true)
    assert.equal(ungrouped.restoredFor(7), undefined)
  }
  await ungrouped.restore(async () => [USERS, OURS], () => true)
  assert.equal(ungrouped.restoredFor(7), 107)
})

test('a tab that is still open keeps its record, and one discarded meanwhile gets it back', async () => {
  const storage = localStorage()
  const ungrouped = await lastRun(storage)
  await ungrouped.add(8, '✦ shop')
  await ungrouped.add(9, '✦ shop')
  const open = [{ id: 8, index: 0, url: PAGE, active: true }, { id: 9, index: 1, url: 'https://mail.test/sent' }]
  await ungrouped.restore(async () => open, () => true)
  assert.deepEqual([7, 8, 9].map(ungrouped.scope), ['', '✦ shop', '✦ shop'])
  const written = storage.data[UNGROUPED_TABS_KEY]
  await ungrouped.restore(async () => open, () => true)
  assert.equal(storage.data[UNGROUPED_TABS_KEY], written, 'nothing changed, nothing written')
  // Chrome lists the new id before the worker hears of the change.
  await ungrouped.restore(async () => [open[0], { ...open[1], id: 19 }], () => false)
  await ungrouped.replaced(9, 19)
  assert.equal(ungrouped.scope(19), '✦ shop')
})

test('a tab without a noted page is not looked for, and one of this run keeps its record', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  const tabs = async () => {
    await ungrouped.add(8, '✦ new')
    await ungrouped.add(11, '✦ newer')
    return [{ id: 9, index: undefined, url: undefined }, { id: 8, index: 0, url: PAGE }]
  }
  await ungrouped.restore(tabs, () => true)
  assert.deepEqual([7, 8, 9, 11].map(ungrouped.scope), ['', '✦ new', '', '✦ newer'], 'Chrome can have listed its tabs before one opened')
  assert.equal(ungrouped.isRestored(8), false)
})

test('the noted page and place are the last ones, and an incognito page is not written down', async () => {
  const storage = localStorage()
  const writes = []
  const ungrouped = createUngroupedTabs({ ...storage, set: async (v) => { writes.push(v); await storage.set(v) } })
  let asked = 0
  const rows = (...tabs) => async () => { asked += 1; return tabs }
  await ungrouped.note(rows({ id: 1, index: 0, url: PAGE }))
  assert.equal(asked, 0, 'without a recorded tab Chrome is not asked')
  await ungrouped.add(7, '✦ shop')
  await ungrouped.add(8, '✦ shop')
  await ungrouped.note(rows({ id: 7, index: 1, url: PAGE }, { id: 8, index: 0, url: 'https://secret.test/', incognito: true }))
  await ungrouped.note(rows({ id: 7, index: 1, url: 'https://mail.test/sent' }))
  await ungrouped.note(rows({ id: 7, index: 2, url: 'https://mail.test/sent' }))
  await ungrouped.note(rows({ id: 7, index: 2, url: PAGE }))
  assert.equal(writes.length, 6)
  await ungrouped.note(rows({ id: 7, index: 2, url: PAGE }, { id: 1, index: 0, url: 'https://mail.test/sent' }))
  await ungrouped.note(async () => { throw new Error('no tabs') })
  assert.equal(writes.length, 6, 'nothing changed, nothing written')
  assert.deepEqual(storage.data[UNGROUPED_TABS_KEY].map(([id, { url, index }]) => [id, url, index]),
    [[7, PAGE, 2], [8, undefined, undefined]])
})

test('storage that cannot be read or written leaves the records of this worker', async () => {
  const fail = async () => { throw new Error('no storage') }
  const ungrouped = createUngroupedTabs({ get: fail, set: fail })
  await ungrouped.load()
  await ungrouped.add(7, '✦ shop')
  assert.equal(ungrouped.scope(7), '✦ shop')
})

test('a pop-up of an ungrouped tab belongs to the same session, and so does a pop-up of that', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  assert.equal(ungrouped.opened(7, 20), true)
  assert.equal(ungrouped.opened(20, 21), true)
  assert.equal(ungrouped.scope(20), '✦ shop')
  assert.equal(ungrouped.scope(21), '✦ shop')
  assert.equal(ungrouped.opened(3, 30), false, "a user's tab, or one of a grouped session")
  assert.equal(ungrouped.scope(30), '')
})

test('tab rows name the tab that opened a pop-up beside the opener Chrome reports', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  ungrouped.opened(7, 20)
  const popup = { id: 20, groupId: 4, openerTabId: 1 }
  const rows = [{ id: 1, groupId: 4 }, { id: 7, groupId: -1 }, popup, { id: 30, openerTabId: 1 }]
  assert.deepEqual(ungrouped.withSources(rows), [rows[0], rows[1], { ...popup, sourceTabId: 7 }, rows[3]])
  assert.deepEqual(ungrouped.withSources(popup), { ...popup, sourceTabId: 7 }, 'one tab, as tabs.get answers')
  for (const nothing of [null, undefined, 'en']) assert.equal(ungrouped.withSources(nothing), nothing)
})

test('a record follows its tab to the id Chrome gives a discarded one, also once it was dropped', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  ungrouped.opened(7, 20)
  await ungrouped.replaced(7, 8)
  assert.equal(ungrouped.scope(7), '')
  assert.equal(ungrouped.scope(8), '✦ shop')
  assert.equal(ungrouped.withSources({ id: 20 }).sourceTabId, 8, 'its pop-up still names it')
  await ungrouped.forget(8)
  await ungrouped.replaced(8, 9)
  assert.equal(ungrouped.scope(9), '✦ shop')
  await ungrouped.replaced(3, 4)
  assert.equal(ungrouped.scope(4), '', 'a tab nobody recorded leaves no record')
})

test('only the last dropped records are kept', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  for (let id = 1; id <= 17; id++) {
    await ungrouped.add(id, '✦ shop')
    await ungrouped.forget(id)
  }
  await ungrouped.replaced(1, 101)
  await ungrouped.replaced(2, 102)
  assert.deepEqual([101, 102].map(ungrouped.scope), ['', '✦ shop'])
})

test('a renamed session takes its ungrouped tabs along, and no other session does', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  await ungrouped.add(8, '✦ shop')
  await ungrouped.add(9, '✦ other')
  assert.equal(ungrouped.rename('✦ shop', '✦ refunds'), 2)
  assert.deepEqual([7, 8, 9].map(ungrouped.scope), ['✦ refunds', '✦ refunds', '✦ other'])
  assert.equal(ungrouped.rename('✦ nobody', '✦ x'), 0)
})

// The worker's own createTarget, with Chrome's tabs as `tabs` has them.
function createTarget(ungroupedTabs, { tabs = new Map(), calls = [] } = {}) {
  const context = {
    agentSession: 's1', calls, creatingTabGroups: new Map(), ungroupedTabs, tabs: new Map(),
    chrome: {
      storage: { sync: {} },
      tabs: {
        create: async ({ url }) => { tabs.set(1, { id: 1, url, groupId: -1, windowId: 3 }); return tabs.get(1) },
        get: async (id) => tabs.get(id),
      },
    },
    shouldMuteTaskTabs: async () => false, onExtensionPage: () => false, logTaskAudioError: (e) => { throw e },
    conversationWindows: { observe: async () => {} }, markOwned: async () => {},
    firstTabReceipts: creationReceipts(), blankTargetRecovery: { remember: () => null },
    groupTabInto: async (id, name) => { calls.push(['group', id, name]) },
    attachCreatedTab: async (id) => {
      calls.push(['announced under', (await context.tabScopeHints(id)).abGroup])
      return { targetId: 'T1' }
    },
    attachTab() {}, isPermanentAttachError: () => true,
    noteUngroupedTabs: () => { calls.push(['noted', ungroupedTabs.scope(1)]) },
  }
  vm.createContext(context)
  vm.runInContext(section('async function tabScopeHints(', '// Resolve a stable identifier'), context)
  vm.runInContext('async function create(params) { const method = "Target.createTarget";\n' +
    section("  if (method === 'Target.createTarget') {", "  if (method === 'Target.closeTarget') {") + '\n}', context)
  return context
}

test('a session that asked for no group gets its tab without one, filed under its name for good', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  const calls = []
  const context = createTarget(ungrouped, { calls })
  const reply = await context.create({ url: 'https://example.com', agentGroup: '✦ shop', tabGroup: false })
  assert.deepEqual(calls, [['noted', '✦ shop'], ['announced under', '✦ shop']], 'a blank tab reports no address later')
  assert.equal(reply.tabGroup, false, 'the reply confirms that the hint was followed')
  assert.equal(context.creatingTabGroups.size, 0)
  assert.equal((await context.tabScopeHints(1)).abGroup, '✦ shop', 'announced again, with no group to read it from')
})

test('the receipt of a first tab says what its answer said about the group', async () => {
  const creationId = 'a'.repeat(32)
  for (const [hint, said] of [[{ tabGroup: false }, { tabGroup: false }], [{}, {}]]) {
    const context = createTarget(createUngroupedTabs(localStorage()))
    const reply = await context.create({ url: 'about:blank', agentGroup: '✦ shop', creationId, ...hint })
    const receipt = await context.firstTabReceipts.read(creationId, 's1', async (id) => ({ id, url: 'about:blank' }), () => true)
    assert.deepEqual(structuredClone(reply), { targetId: 'T1', ...said })
    assert.deepEqual(receipt, { targetId: 'T1', ...said })
  }
})

test('every other session keeps its group', async () => {
  for (const hint of [{}, { tabGroup: true }, { tabGroup: null }]) {
    const ungrouped = createUngroupedTabs(localStorage())
    const calls = []
    const reply = await createTarget(ungrouped, { calls })
      .create({ url: 'https://example.com', agentGroup: '✦ shop', ...hint })
    assert.equal('tabGroup' in reply, false)
    assert.deepEqual(calls, [['group', 1, '✦ shop'], ['announced under', '✦ shop']])
    assert.equal(ungrouped.scope(1), '', 'a grouped tab is not recorded')
  }
})

// The worker's listener for a page that opened a tab. `popup` and `opener` are
// what chrome.tabs.get answers for tabs 20 and 7.
async function openedByPage(ungroupedTabs, { popup, opener }) {
  const calls = []
  let listener
  const navigationPopups = new Set()
  const context = {
    chrome: {
      webNavigation: { onCreatedNavigationTarget: { addListener: (fn) => { listener = fn } } },
      tabs: {
        get: async (id) => (id === 20 ? popup : opener),
        group: async ({ groupId, tabIds }) => { calls.push(['group', tabIds, groupId]) },
        ungroup: async (id) => { calls.push(['ungroup', id]) },
      },
    },
    ungroupedTabs, ownedTabs: new Set([7]), agentPopups: new Set(), navigationPopups,
    loadOwnedTabs: async () => {}, loadAgentPopups: async () => {},
    frontTabGuard: { agentOpened: () => null }, bringBack() {},
    taskTabAudio: { wasKept: async () => false },
    markAgentPopup: async (id) => { calls.push(['mark', id]) },
    whenReady: async (fn) => { context.done = fn(); return context.done },
  }
  vm.createContext(context)
  vm.runInContext(section('chrome.webNavigation?.onCreatedNavigationTarget?.addListener(', '\n  }));') + '\n  }));', context)
  listener({ sourceTabId: 7, tabId: 20 })
  await context.done
  return calls
}

test('a pop-up of an ungrouped tab leaves the group of the tab in front', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  const opener = { id: 7, windowId: 3, groupId: -1 }
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 3, groupId: 4 }, opener }),
    [['mark', 20], ['ungroup', 20]])
  assert.equal(ungrouped.scope(20), '✦ shop')
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 3, groupId: -1 }, opener }), [['mark', 20]])
  // The user put the source into a group of theirs, where Chrome adds the pop-up.
  const moved = { ...opener, groupId: 4 }
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 3, groupId: 4 }, opener: moved }), [['mark', 20]])
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 5, groupId: 6 }, opener: moved }),
    [['mark', 20], ['ungroup', 20]])
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 3, groupId: 4 }, opener: null }),
    [['mark', 20], ['ungroup', 20]], 'the page that opened it is closed already')
  assert.deepEqual(await openedByPage(ungrouped, { popup: { id: 20, windowId: 3, groupId: -1 }, opener: null }), [['mark', 20]])
})

test('a tab a session without a group took over is filed under its name, outside its old group', async () => {
  for (const [what, title, calls] of [['no group', null, []], ['the old group', '✦ shop', [['ungroup', 7]]], ["the user's", 'Mine', []]]) {
    const ungroupedTabs = createUngroupedTabs(localStorage())
    const seen = []
    const context = {
      ungroupedTabs, ownedTabs: new Set([7]), agentPopups: new Set([8]), loadOwnedTabs: async () => {}, loadAgentPopups: async () => {},
      // Like the worker's own, it finds a tab that has no target yet for undefined.
      tabForTarget: (id) => ({ T7: 7, T8: 8, T9: 9, undefined: 7 })[id] ?? null,
      noteUngroupedTabs: () => { seen.push(['noted', ungroupedTabs.scope(7)]) },
      chrome: {
        tabs: { get: async () => ({ groupId: title ? 4 : -1 }), ungroup: async (id) => { seen.push(['ungroup', id]) } },
        tabGroups: { get: async (id) => { assert.ok(id >= 0, 'Chrome rejects this'); return { title } } },
      },
    }
    vm.createContext(context)
    vm.runInContext('async function keep(params) { const method = "ABExt.keepUngrouped";\n' +
      section("  if (method === 'ABExt.keepUngrouped') {", '\n  }\n') + '\n  }\n}', context)
    const keep = async (params) => structuredClone(await context.keep(params))
    assert.deepEqual(await keep({ targetId: 'T7', agentGroup: '✦ shop' }), { kept: true }, what)
    assert.deepEqual(seen, [['noted', '✦ shop'], ...calls], what)
    assert.deepEqual(await keep({ targetId: 'T8', agentGroup: '✦ shop' }), { kept: true }, 'a pop-up of the ended session')
    for (const params of [{ targetId: 'T9', agentGroup: '✦ shop' }, { targetId: 'T0', agentGroup: '✦ shop' }, { targetId: 'T7' }, { agentGroup: '✦ shop' }])
      assert.deepEqual(await keep(params), { kept: false }, JSON.stringify(params))
    assert.deepEqual([7, 8, 9].map(ungroupedTabs.scope), ['✦ shop', '✦ shop', ''])
  }
})

test('a tab filed again keeps the tab that opened it', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  ungrouped.opened(7, 20)
  await ungrouped.add(20, '✦ refunds')
  assert.equal(ungrouped.scope(20), '✦ refunds')
  assert.equal(ungrouped.withSources({ id: 20 }).sourceTabId, 7)
})

test('a pop-up of a grouped tab joins its group, and one of a tab the user took out of it stays put', async () => {
  const ungrouped = createUngroupedTabs(localStorage())
  const popup = { id: 20, windowId: 3, groupId: 4 }
  assert.deepEqual(await openedByPage(ungrouped, { popup, opener: { id: 7, windowId: 3, groupId: 9 } }),
    [['mark', 20], ['group', 20, 9]])
  assert.deepEqual(await openedByPage(ungrouped, { popup, opener: { id: 7, windowId: 3, groupId: -1 } }), [['mark', 20]])
  assert.equal(ungrouped.scope(20), '')
})

test('a restarted worker still names the tab that opened a pop-up when the CLI reads the tabs', async () => {
  const storage = localStorage()
  const before = createUngroupedTabs(storage)
  await before.add(7, '✦ shop')
  before.opened(7, 20)
  const context = {
    ownedTabs: new Set(), ungroupedTabs: createUngroupedTabs(storage), executeCall, agentTabRemoval: {},
    onExtensionPage: () => false,
    chrome: { storage: { local: storage }, tabs: { query: async () => [{ id: 20, groupId: 4, openerTabId: 1 }] } },
  }
  vm.createContext(context)
  vm.runInContext(section('let ownedLoaded = false;', '// Eagerly initiate loading'), context)
  vm.runInContext('async function call(params) { const method = "ABExt.call";\n' +
    section("  if (method === 'ABExt.call') {", '\n  }\n') + '\n  }\n}', context)
  const { result } = await context.call({ namespace: 'tabs', method: 'query', args: [{}] })
  assert.deepEqual(structuredClone(result), [{ id: 20, groupId: 4, openerTabId: 1, sourceTabId: 7 }])
})

test('a tab the cleanup leaves to the user is filed under no session, also once Chrome discards it', async () => {
  for (const ids of [7, [7]]) {
    const storage = localStorage()
    const ungroupedTabs = createUngroupedTabs(storage)
    for (const id of [7, 8]) await ungroupedTabs.add(id, '✦ shop')
    const context = {
      ownedTabs: new Set([7, 8]), ungroupedTabs, executeCall, agentTabRemoval: {}, loadOwnedTabs: async () => {},
      onExtensionPage: () => false, chrome: { tabs: { ungroup: async () => {}, get: async (id) => ({ id }) } },
    }
    vm.createContext(context)
    vm.runInContext('async function call(params) { const method = "ABExt.call";\n' +
      section("  if (method === 'ABExt.call') {", '\n  }\n') + '\n  }\n}', context)
    await context.call({ namespace: 'tabs', method: 'get', args: [7] })
    assert.equal(ungroupedTabs.scope(7), '✦ shop')
    await context.call({ namespace: 'tabs', method: 'ungroup', args: [ids] })
    await ungroupedTabs.replaced(7, 107)
    const next = createUngroupedTabs(storage)
    await next.load()
    assert.deepEqual([7, 107, 8].map(next.scope), ['', '', '✦ shop'])
  }
})

test('a tab keeps its session when taking it out of its group is refused or fails', async () => {
  for (const [args, ungroup, error] of [
    [[[7, 99]], async () => {}, /not owned/],
    [[7], async () => { throw new Error('Tabs cannot be edited right now') }, /cannot be edited/],
  ]) {
    const ungroupedTabs = createUngroupedTabs(localStorage())
    await ungroupedTabs.add(7, '✦ shop')
    const context = {
      ownedTabs: new Set([7]), ungroupedTabs, executeCall, agentTabRemoval: {}, loadOwnedTabs: async () => {},
      onExtensionPage: () => false, chrome: { tabs: { ungroup } },
    }
    vm.createContext(context)
    vm.runInContext('async function call(params) { const method = "ABExt.call";\n' +
      section("  if (method === 'ABExt.call') {", '\n  }\n') + '\n  }\n}', context)
    await assert.rejects(context.call({ namespace: 'tabs', method: 'ungroup', args }), error)
    assert.equal(ungroupedTabs.scope(7), '✦ shop')
  }
})

test("a restored tab that a session adopts is the user's, like any other adopted tab", async () => {
  for (const [method, params, wait] of [
    ['ABExt.adoptByUrl', { spec: PAGE }, 0], ['ABExt.attachTabById', { chromeTabId: 107 }, 0],
    // Chrome is still asked which tabs it restored when the session asks for one.
    ['ABExt.adoptByUrl', { spec: PAGE }, 5], ['ABExt.attachTabById', { chromeTabId: 107 }, 5],
  ]) {
    const ungroupedTabs = await lastRun()
    await ungroupedTabs.add(109, '✦ shop')
    const announced = []
    const tabs = [USERS, OURS, { id: 109, index: 2, url: 'https://mail.test/sent' }]
    const ungroupedRestored = ungroupedTabs.restore(() => new Promise((resolve) => setTimeout(resolve, wait, tabs)), () => true)
    if (!wait) await ungroupedRestored
    const context = vm.createContext({
      ungroupedTabs, attachTabById, tabs: new Map(), agentSession: 's2', ownedTabs: new Set(), agentPopups: new Set(), ungroupedRestored,
      loadOwnedTabs: async () => {}, loadAgentPopups: async () => {}, guardTab() {}, eligible: () => true, reattachable: () => true,
      attachTab: async (id) => { announced.push([id, ungroupedTabs.scope(id)]); return { targetId: `T${id}` } },
      confirmAttachedPopup: async (result) => result, agentTabPredicate: () => () => false, markAgentPopup() {},
      chrome: { tabs: { query: async () => [OURS], get: async (id) => tabs.find((tab) => tab.id === id) } },
    })
    vm.runInContext(section('// A tab Chrome restored for a session without a tab group is', '\n}\n') + '\n}\n', context)
    vm.runInContext(`async function adopt(params) { const method = "${method}";\n` +
      section(`  if (method === '${method}') {`, '\n  }\n') + '\n  }\n}', context)
    assert.equal((await context.adopt(params)).targetId, 'T107', method)
    await ungroupedRestored
    assert.deepEqual(announced, [[107, '']], "it is not announced under the other session's name")
    assert.equal(ungroupedTabs.restoredFor(7), undefined, method)
    if (method === 'ABExt.attachTabById') {
      await context.adopt({ chromeTabId: 109 })
      assert.equal(ungroupedTabs.scope(109), '✦ shop', "a session's own tab keeps its record")
    }
  }
})

test("a duplicate leaves the group Chrome put it in with its source, and is filed under the session's name", async () => {
  const ungroupedTabs = createUngroupedTabs(localStorage())
  const calls = []
  const names = ['tabForTarget', 'eligible', 'duplicateTabForTransaction', 'markOwned', 'unmarkOwned', 'groupTabInto', 'attachTab']
  const context = {
    ...Object.fromEntries(names.map((name) => [name, () => {}])), ungroupedTabs,
    chrome: { tabs: { ungroup: async (id) => { calls.push(['ungroup', id, ungroupedTabs.scope(id)]) } } },
    noteUngroupedTabs: () => { calls.push(['noted', ungroupedTabs.scope(22)]) },
    runDuplicateTab: async (params, deps) => deps.keepUngrouped(22, params.agentGroup),
  }
  vm.createContext(context)
  vm.runInContext('async function duplicate(params) { const method = "ABExt.duplicateTab";\n' +
    section("  if (method === 'ABExt.duplicateTab') {", '\n  }\n') + '\n  }\n}', context)
  await context.duplicate({ agentGroup: '✦ shop' })
  assert.deepEqual(calls, [['noted', '✦ shop'], ['ungroup', 22, '✦ shop']])
})

// One browser run as the worker's own listeners see it: `tabs` are Chrome's
// tabs, `windows` the normal windows that are open when it asks.
async function browserRun(storage, { tabs = [], windows = [{}] } = {}) {
  const ungroupedTabs = createUngroupedTabs(storage)
  await ungroupedTabs.load()
  const listeners = {}
  const on = (name) => ({ addListener: (fn) => { (listeners[name] ||= []).push(fn) } })
  let timers = []
  let now = 0
  const run = { tabs, windows, ungroupedTabs }
  const context = vm.createContext({
    ungroupedTabs, loadOwnedTabs: async () => {}, setTimeout: (fn, ms) => { timers.push({ fn, at: now + ms }) },
    withRelayTimeout: (answer) => answer,
    chrome: {
      debugger: {
        getTargets: async () => [{ type: 'page', id: 'outside any tab' }, { type: 'iframe', tabId: 107, id: 'F107' },
          ...(await run.tabs).map(({ id }) => ({ type: 'page', tabId: id, id: `T${id}` }))],
      },
      tabs: {
        ...Object.fromEntries(['Created', 'Moved', 'Attached', 'Updated', 'Removed', 'Replaced'].map((n) => [`on${n}`, on(n)])),
        query: async () => run.tabs,
      },
      windows: {
        getAll: async ({ windowTypes }) => (windowTypes.join() === 'normal' ? run.windows : [{}]),
        onCreated: on('WindowCreated'),
      },
      webNavigation: { onCommitted: on('Committed') },
      runtime: { onStartup: on('Startup') },
    },
  })
  vm.runInContext(section('// The records of tabs without a group follow', '// The same event is the one trustworthy'), context)
  const restoredTab = vm.runInContext('(async params => { const method = "ABExt.restoredTab";\n' +
    section("  if (method === 'ABExt.restoredTab') {", '\n  }\n') + '\n  }\n})', context)
  const settled = () => new Promise((resolve) => setImmediate(resolve))
  run.event = async (name, ...args) => {
    for (const listener of listeners[name]) listener(...args)
    await settled()
  }
  run.later = async (ms = 2000) => {
    now += ms
    const due = timers.filter(({ at }) => at <= now)
    timers = timers.filter(({ at }) => at > now)
    for (const { fn } of due) fn()
    await settled()
  }
  run.firstPages = () => vm.runInContext('firstPages.size', context)
  // What the CLI hears about the tab that had this id before.
  run.restored = async (tabId) => structuredClone(await restoredTab({ tabId }))
  return run
}

test("the worker's records follow Chrome's own tab events", async () => {
  const run = await browserRun(localStorage())
  await run.ungroupedTabs.add(7, '✦ shop')
  await run.ungroupedTabs.add(9, '✦ shop')
  await run.event('Replaced', 8, 7)
  await run.event('Removed', 9, { isWindowClosing: false })
  assert.deepEqual([7, 8, 9].map(run.ungroupedTabs.scope), ['', '✦ shop', ''])
})

test('a page or a place that changes is noted whichever event tells of it', async () => {
  for (const [event, ...args] of [
    ['Created', {}], ['Moved', 1, {}], ['Attached', 1, {}], ['Updated', 7, { url: PAGE }], ['Removed', 1, { isWindowClosing: false }],
  ]) {
    const storage = localStorage()
    const run = await browserRun(storage)
    await run.ungroupedTabs.add(7, '✦ shop')
    run.tabs = [{ id: 7, index: 3, url: PAGE }]
    await run.event('Updated', 7, { title: 'Inbox' })
    assert.equal(storage.data[UNGROUPED_TABS_KEY][0][1].index, undefined, 'a title changes neither')
    await run.event(event, ...args)
    assert.deepEqual([storage.data[UNGROUPED_TABS_KEY][0][1].url, storage.data[UNGROUPED_TABS_KEY][0][1].index], [PAGE, 3], event)
  }
})

test("closing Chrome's last window keeps the record for the next start, closing another one does not", async () => {
  for (const [windows, kept] of [[[], '✦ shop'], [[{}], '']]) {
    const run = await browserRun(localStorage(), { windows })
    await run.ungroupedTabs.add(7, '✦ shop')
    await run.event('Removed', 7, { isWindowClosing: true })
    assert.equal(run.ungroupedTabs.scope(7), '✦ shop', 'Chrome may be about to close the others as well')
    await run.later()
    assert.equal(run.ungroupedTabs.scope(7), kept)
  }
})

test('after a browser start the CLI is told which tab Chrome restored for a session', async () => {
  // What Chrome 159 reports of a restored tab that has not loaded, is loading, or has loaded.
  for (const [state, firstPage] of [
    [{ status: 'unloaded' }], [{ status: 'loading', pendingUrl: PAGE }], [{ status: 'loading' }, 'reload'], [{ status: 'complete' }, 'reload'],
  ]) {
    const storage = localStorage()
    await lastRun(storage)
    const run = await browserRun(storage, { tabs: [USERS, { ...OURS, ...state }] })
    if (firstPage) await run.event('Committed', { tabId: 107, frameId: 0, transitionType: firstPage })
    await run.event('Committed', { tabId: 107, frameId: 4, transitionType: 'auto_subframe' })
    await run.event('Startup')
    assert.deepEqual(await run.restored(7), { targetId: 'T107', chromeTabId: 107 }, JSON.stringify([state, firstPage]))
    for (const other of [1, 101, 107, undefined]) assert.deepEqual(await run.restored(other), {})
    run.tabs = [USERS]
    assert.deepEqual(await run.restored(7), {}, 'closed since, which the worker has not heard yet')
    await run.event('Removed', 107, { isWindowClosing: false })
    assert.deepEqual(await run.restored(7), {})
    assert.equal(run.firstPages(), 0)
  }
})

test("a tab that comes once Chrome has restored its own is the user's", async () => {
  // With its last tabs, or with a start page, as after a crash. The user then brings back the rest, or copies a tab.
  const start = { id: 100, index: 0, url: 'chrome://newtab/', status: 'complete', active: true }
  for (const first of [{ ...USERS, status: 'unloaded' }, start]) {
    const storage = localStorage()
    await lastRun(storage)
    const run = await browserRun(storage, { tabs: [first] })
    await run.event('Startup')
    run.tabs = [{ ...USERS, status: 'unloaded' }, { ...OURS, status: 'unloaded' }]
    for (const event of ['Created', 'WindowCreated']) await run.event(event, { id: 107 })
    await run.later(60000)
    assert.deepEqual(await run.restored(7), {}, first.url)
  }
})

test('a question that arrives while Chrome is still asked for its tabs waits for the answer', async () => {
  const storage = localStorage()
  await lastRun(storage)
  const run = await browserRun(storage)
  let answer
  run.tabs = new Promise((resolve) => { answer = resolve })
  await run.event('Startup')
  const restored = run.restored(7)
  await new Promise((resolve) => setImmediate(resolve))
  answer([USERS, { ...OURS, status: 'unloaded' }])
  assert.equal((await restored).chromeTabId, 107)
})

test('tabs Chrome restores into the first window after its last one closed are followed as well', async () => {
  const storage = localStorage()
  const run = await browserRun(storage, { tabs: [{ id: 1, index: 0, url: PAGE }, { id: 7, index: 1, url: PAGE }] })
  await run.ungroupedTabs.add(7, '✦ shop')
  await run.event('Updated', 7, { url: PAGE })
  Object.assign(run, { tabs: [], windows: [] })
  await run.event('Removed', 7, { isWindowClosing: true })
  await run.later()
  Object.assign(run, { tabs: [USERS, { ...OURS, status: 'unloaded' }], windows: [{}] })
  await run.event('WindowCreated', {})
  assert.equal((await run.restored(7)).chromeTabId, 107)
  const again = await browserRun(storage, { tabs: run.tabs })
  assert.equal((await again.restored(7)).chromeTabId, 107, 'a restarted worker still knows')
})

test('a restored tab Chrome discards before its session comes is still reached', async () => {
  const storage = localStorage()
  await lastRun(storage)
  const run = await browserRun(storage, { tabs: [USERS, { ...OURS, status: 'unloaded' }] })
  await run.event('Startup')
  run.tabs = [USERS, { ...OURS, id: 207 }]
  await run.event('Replaced', 207, 107)
  assert.deepEqual(await run.restored(7), { targetId: 'T207', chromeTabId: 207 })
})

test('a start page in the same place is the user\'s', async () => {
  for (const [state, firstPage] of [
    [{ status: 'loading', url: '', pendingUrl: PAGE }], [{ status: 'loading', pendingUrl: PAGE }, 'start_page'],
    [{ status: 'complete' }, 'start_page'], [{ status: 'complete' }],
  ]) {
    const storage = localStorage()
    await lastRun(storage)
    const run = await browserRun(storage, { tabs: [USERS, { ...OURS, ...state }] })
    if (firstPage) await run.event('Committed', { tabId: 107, frameId: 0, transitionType: firstPage })
    // The user reloads it before the worker looks.
    if (firstPage) await run.event('Committed', { tabId: 107, frameId: 0, transitionType: 'reload' })
    await run.event('Startup')
    assert.deepEqual(await run.restored(7), {}, JSON.stringify([state, firstPage]))
  }
})

test("a restored tab the user turns to before its session asks is the user's from then on", async () => {
  for (const [what, active, mine] of [['restored', true, false], ['restored', false, true], ['a pop-up of this run', true, true]]) {
    const storage = localStorage()
    const ungroupedTabs = await lastRun(storage)
    if (what === 'restored') await ungroupedTabs.restore(async () => [USERS, OURS], () => true)
    else ungroupedTabs.opened(7, 107)
    let activated
    let dwelled
    const context = vm.createContext({
      ungroupedTabs, ownedTabs: new Set(), agentPopups: new Set(what === 'restored' ? [] : [107]), UserTouchedTabs, DWELL_MS: 1500,
      saveUserTouched() {}, userTouchedLoaded: null, loadOwnedTabs: async () => {}, loadAgentPopups: async () => {},
      ungroupedRestored: null, setTimeout: (fn) => { dwelled = fn() },
      chrome: { tabs: { onActivated: { addListener: (fn) => { activated = fn } }, get: async () => ({ id: 107, active }) } },
    })
    vm.runInContext(section('const userTouched = new UserTouchedTabs(', "const USER_TOUCHED_KEY = "), context)
    vm.runInContext(section('chrome.tabs.onActivated.addListener(({ tabId }) => {', 'chrome.tabs.onRemoved.addListener('), context)
    activated({ tabId: 107 })
    await new Promise((resolve) => setImmediate(resolve))
    await dwelled
    const label = JSON.stringify([what, active])
    assert.equal(ungroupedTabs.scope(107), mine ? '✦ shop' : '', label)
    const next = createUngroupedTabs(storage)
    await next.load()
    assert.equal(next.scope(107), mine ? '✦ shop' : '', label)
    await ungroupedTabs.replaced(107, 207)
    assert.equal(ungroupedTabs.scope(207), mine ? '✦ shop' : '', `${label}: also once Chrome discards it`)
  }
})

test('a visit to a restored tab counts while Chrome is still asked for its tabs', async () => {
  const ungroupedTabs = await lastRun()
  let answer
  let activated
  let dwelled
  const context = vm.createContext({
    ungroupedTabs, ownedTabs: new Set(), agentPopups: new Set(), UserTouchedTabs, DWELL_MS: 1500,
    saveUserTouched() {}, userTouchedLoaded: null, loadOwnedTabs: async () => {}, loadAgentPopups: async () => {},
    ungroupedRestored: ungroupedTabs.restore(() => new Promise((resolve) => { answer = resolve }), () => true),
    setTimeout: (fn) => { dwelled = fn() },
    chrome: { tabs: { onActivated: { addListener: (fn) => { activated = fn } }, get: async () => ({ id: 107, active: true }) } },
  })
  vm.runInContext(section('const userTouched = new UserTouchedTabs(', "const USER_TOUCHED_KEY = "), context)
  vm.runInContext(section('chrome.tabs.onActivated.addListener(({ tabId }) => {', 'chrome.tabs.onRemoved.addListener('), context)
  activated({ tabId: 107 })
  await new Promise((resolve) => setImmediate(resolve))
  answer([USERS, OURS])
  await new Promise((resolve) => setImmediate(resolve))
  await dwelled
  assert.equal(ungroupedTabs.restoredFor(7), undefined, 'the tab is theirs')
})

test('session name counts the ungrouped tabs that took the new name', async () => {
  const ungroupedTabs = createUngroupedTabs(localStorage())
  await ungroupedTabs.add(7, '✦ shop')
  const updated = []
  const rename = vm.runInNewContext('(async params => { const method = "ABExt.renameGroup";\n' +
    section("  if (method === 'ABExt.renameGroup') {", '  // On-demand adoption and release').split('\n  }\n')[0] + '\n  }\n})', {
    ungroupedTabs, loadOwnedTabs: async () => {}, groupIdByName: new Map(), colorForName: () => 'blue',
    chrome: { tabGroups: {
      query: async ({ title }) => (title === '✦ grouped' ? [{ id: 4 }] : []),
      update: async (id, { title }) => { updated.push([id, title]) },
    } },
  })
  assert.equal((await rename({ from: '✦ shop', to: '✦ refunds' })).renamed, 1)
  assert.equal(ungroupedTabs.scope(7), '✦ refunds')
  assert.equal((await rename({ from: '✦ grouped', to: '✦ x' })).renamed, 1)
  assert.deepEqual(updated, [[4, '✦ x']])
  assert.equal((await rename({ from: '✦ nobody', to: '✦ y' })).renamed, 0)
})
