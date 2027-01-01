import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import vm from 'node:vm'
import { executeCall } from './api-passthrough.js'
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
  const ungrouped = createUngroupedTabs(localStorage())
  await ungrouped.add(7, '✦ shop')
  assert.equal(ungrouped.scope(7), '✦ shop')
  assert.equal(ungrouped.scope(8), '', 'a tab nobody recorded has no name')
  await ungrouped.forget(7)
  assert.equal(ungrouped.scope(7), '')
})

test('the records outlive the worker, and a browser start clears them', async () => {
  const storage = localStorage()
  await createUngroupedTabs(storage).add(7, '✦ shop')
  const next = createUngroupedTabs(storage)
  await next.load()
  assert.equal(next.scope(7), '✦ shop')
  await next.clear()
  assert.equal(next.scope(7), '')
  assert.deepEqual(storage.data[UNGROUPED_TABS_KEY], [])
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
    groupTabInto: async (id, name) => { calls.push(['group', id, name]) },
    attachCreatedTab: async (id) => {
      calls.push(['announced under', (await context.tabScopeHints(id)).abGroup])
      return { targetId: 'T1' }
    },
    attachTab() {}, isPermanentAttachError: () => true,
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
  assert.deepEqual(calls, [['announced under', '✦ shop']])
  assert.equal(reply.tabGroup, false, 'the reply confirms that the hint was followed')
  assert.equal(context.creatingTabGroups.size, 0)
  assert.equal((await context.tabScopeHints(1)).abGroup, '✦ shop', 'announced again, with no group to read it from')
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
    assert.deepEqual(seen, calls, what)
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

test("a duplicate leaves the group Chrome put it in with its source, and is filed under the session's name", async () => {
  const ungroupedTabs = createUngroupedTabs(localStorage())
  const calls = []
  const names = ['tabForTarget', 'eligible', 'duplicateTabForTransaction', 'markOwned', 'unmarkOwned', 'groupTabInto', 'attachTab']
  const context = {
    ...Object.fromEntries(names.map((name) => [name, () => {}])), ungroupedTabs,
    chrome: { tabs: { ungroup: async (id) => { calls.push(['ungroup', id, ungroupedTabs.scope(id)]) } } },
    runDuplicateTab: async (params, deps) => deps.keepUngrouped(22, params.agentGroup),
  }
  vm.createContext(context)
  vm.runInContext('async function duplicate(params) { const method = "ABExt.duplicateTab";\n' +
    section("  if (method === 'ABExt.duplicateTab') {", '\n  }\n') + '\n  }\n}', context)
  await context.duplicate({ agentGroup: '✦ shop' })
  assert.deepEqual(calls, [['ungroup', 22, '✦ shop']])
})

test("the worker's records follow Chrome's own tab events and end with the browser run", async () => {
  const ungroupedTabs = createUngroupedTabs(localStorage())
  await ungroupedTabs.add(7, '✦ shop')
  await ungroupedTabs.add(9, '✦ shop')
  const listeners = {}
  const on = (name) => ({ addListener: (fn) => { listeners[name] = fn } })
  vm.runInNewContext(section('// The records of tabs without a group follow', '// The same event is the one trustworthy'), {
    ungroupedTabs, loadOwnedTabs: async () => {},
    chrome: { tabs: { onRemoved: on('removed'), onReplaced: on('replaced') }, runtime: { onStartup: on('startup') } },
  })
  const settled = () => new Promise((resolve) => setImmediate(resolve))
  listeners.replaced(8, 7)
  listeners.removed(9)
  await settled()
  assert.deepEqual([7, 8, 9].map(ungroupedTabs.scope), ['', '✦ shop', ''])
  listeners.startup()
  await settled()
  assert.equal(ungroupedTabs.scope(8), '')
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
