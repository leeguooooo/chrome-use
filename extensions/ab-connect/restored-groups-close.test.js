import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'

import * as restoredGroups from './restored-groups.js'
import {
  CLOSE_RESTORED_COPY,
  CLOSE_RESTORED_POLICY,
  closeRestoredCopyFrom,
  closeRestoredCopyFromChange,
  createRestoredTabsSetting,
  createStartupPasses,
  ungroupRestoredAgentGroups,
} from './restored-groups.js'
import { managedPolicy } from './site-permissions.js'
import { managedRows } from './options-permissions.js'

// Tabs in normal windows; `groupId` -1 is ungrouped. Calls are recorded in order.
function env({ tabs, groups, inUse = () => false, closeTabs = true, ungroupFails = false, removeFails = false, windowQueryFails = false }) {
  const calls = []
  let open = tabs.map(t => ({ ...t }))
  return {
    calls,
    open: () => open.map(t => t.id),
    closeTabs,
    inUse,
    groups: { query: async () => groups.filter(g => open.some(t => t.groupId === g.id)) },
    tabs: {
      query: async q => {
        if (q.windowType === 'normal') {
          if (windowQueryFails) throw Error('no windows')
          return open.map(t => ({ ...t }))
        }
        return open.filter(t => t.groupId === q.groupId).map(t => ({ ...t }))
      },
      ungroup: async ids => {
        calls.push(['ungroup', ids])
        if (ungroupFails) throw Error('no')
        for (const t of open) if (ids.includes(t.id)) t.groupId = -1
      },
      remove: async ids => {
        calls.push(['remove', ids])
        if (removeFails) throw Error('No tab with id')
        open = open.filter(t => !ids.includes(t.id))
      },
    },
  }
}

test('with closeTabs, a restored agent group leaves its group, then its tabs close', async () => {
  const e = env({
    groups: [{ id: 1, title: '✦ piggo' }, { id: 2, title: 'github.com' }],
    tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }, { id: 11, groupId: 1 }, { id: 20, groupId: 2 }],
  })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo'])
  assert.deepEqual(e.calls, [['ungroup', [10, 11]], ['remove', [10, 11]]])
  assert.deepEqual(e.open(), [5, 20])
})

test('without closeTabs nothing is closed, as before', async () => {
  const e = env({ closeTabs: false, groups: [{ id: 1, title: '✦ piggo' }], tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }] })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo'])
  assert.deepEqual(e.calls, [['ungroup', [10]]])
})

test("the last normal window's last tabs are kept, ungrouped", async () => {
  const e = env({ groups: [{ id: 1, title: '✦ piggo' }], tabs: [{ id: 10, groupId: 1 }, { id: 11, groupId: 1 }] })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo'])
  assert.deepEqual(e.calls, [['ungroup', [10, 11]]])
  assert.deepEqual(e.open(), [10, 11])
})

test('two groups that are all the browser holds: the first closes, the second is kept ungrouped', async () => {
  const e = env({
    groups: [{ id: 1, title: '✦ piggo' }, { id: 2, title: 'cu-web-0e261c' }],
    tabs: [{ id: 10, groupId: 1 }, { id: 30, groupId: 2 }],
  })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo', 'cu-web-0e261c'])
  assert.deepEqual(e.calls, [['ungroup', [10]], ['remove', [10]], ['ungroup', [30]]])
  assert.deepEqual(e.open(), [30])
})

test('with closeTabs, a group a session drives is neither ungrouped nor closed', async () => {
  const e = env({ groups: [{ id: 1, title: '✦ piggo' }], tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }, { id: 11, groupId: 1 }], inUse: id => id === 11 })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), [])
  assert.deepEqual(e.calls, [])
})

test('a failed ungroup closes nothing, so no tab closes while still grouped', async () => {
  const e = env({ ungroupFails: true, groups: [{ id: 1, title: '✦ piggo' }], tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }] })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), [])
  assert.deepEqual(e.calls, [['ungroup', [10]]])
})

test('a failed close leaves the tabs ungrouped and the next group is still handled', async () => {
  const e = env({
    removeFails: true,
    groups: [{ id: 1, title: '✦ piggo' }, { id: 2, title: '✦ web' }],
    tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }, { id: 20, groupId: 2 }],
  })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo', '✦ web'])
  assert.deepEqual(e.calls, [['ungroup', [10]], ['remove', [10]], ['ungroup', [20]], ['remove', [20]]])
})

test('when the open windows cannot be read, the tabs are kept, ungrouped', async () => {
  const e = env({ windowQueryFails: true, groups: [{ id: 1, title: '✦ piggo' }], tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }] })
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo'])
  assert.deepEqual(e.calls, [['ungroup', [10]]])
})

test('a tab a session takes while the open windows are read is not closed', async () => {
  // ABExt.adoptByUrl can register an ungrouped tab before the pass removes it.
  let adopted = false
  const e = env({
    groups: [{ id: 1, title: '✦ piggo' }],
    tabs: [{ id: 5, groupId: -1 }, { id: 10, groupId: 1 }],
    inUse: id => adopted && id === 10,
  })
  const query = e.tabs.query
  e.tabs.query = async q => {
    const rows = await query(q)
    if (q.windowType === 'normal') adopted = true
    return rows
  }
  assert.deepEqual(await ungroupRestoredAgentGroups(e), ['✦ piggo'])
  assert.deepEqual(e.calls, [['ungroup', [10]]])
  assert.deepEqual(e.open(), [5, 10])
})

// Timers that fire only when the test says so.
function timers() {
  const pending = []
  return { pending, setTimer: (fn, ms) => { pending.push({ fn, ms }) }, fire: ms => pending.filter(p => p.ms === ms).forEach(p => p.fn()) }
}

test('one chain of startup passes per worker start, however often it is asked for', () => {
  // onInstalled after a Chrome update and onStartup both ask in the same launch.
  const t = timers()
  const schedule = createStartupPasses({ delays: [2000, 10000, 30000], setTimer: t.setTimer, pass: async () => {} })
  assert.equal(schedule(), true)
  assert.equal(schedule(), false)
  assert.deepEqual(t.pending.map(p => p.ms), [2000, 10000, 30000])
})

test('a startup pass starts only after the previous one finished', async () => {
  const t = timers()
  const log = []
  let finishFirst
  const schedule = createStartupPasses({
    delays: [2000, 10000],
    setTimer: t.setTimer,
    pass: ms => {
      log.push(`start ${ms}`)
      if (ms === 2000) return new Promise(resolve => { finishFirst = () => { log.push('end 2000'); resolve() } })
      log.push(`end ${ms}`)
      return Promise.resolve()
    },
  })
  schedule()
  t.fire(2000)
  t.fire(10000)
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(log, ['start 2000'])
  finishFirst()
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(log, ['start 2000', 'end 2000', 'start 10000', 'end 10000'])
})

test('a pass that fails does not stop the later passes', async () => {
  const t = timers()
  const log = []
  const schedule = createStartupPasses({
    delays: [2000, 10000],
    setTimer: t.setTimer,
    pass: async ms => { log.push(ms); if (ms === 2000) throw Error('no tab groups') },
  })
  schedule()
  t.fire(2000)
  t.fire(10000)
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(log, [2000, 10000])
})

test('the copy takes a policy value Chrome delivered, and an empty answer only once settled', () => {
  assert.equal(CLOSE_RESTORED_POLICY, 'closeRestoredAgentTabs')
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: true }, false), true)
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: false }, false), false)
  // Right after the extension loads Chrome answers {} before the policy arrives.
  assert.equal(closeRestoredCopyFrom({}, false), undefined)
  // Settled without the key: no policy (null), which leaves the setting to the options page.
  assert.equal(closeRestoredCopyFrom({}, true), null)
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: 'yes' }, false), undefined)
  assert.equal(closeRestoredCopyFrom(null, true), null)
})

test('the copy follows a change of the managed key, and nothing else', () => {
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { newValue: true } }, 'managed'), true)
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { newValue: false } }, 'managed'), false)
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { oldValue: true } }, 'managed'), null)
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { newValue: true } }, 'local'), undefined)
  assert.equal(closeRestoredCopyFromChange({ disabledAgents: { newValue: ['opencode'] } }, 'managed'), undefined)
})

function storage(managed, local = {}, sync = {}) {
  const area = data => ({
    data,
    get: async keys => Object.fromEntries([keys].flat().filter(k => k in data).map(k => [k, data[k]])),
    set: async v => { Object.assign(data, v) },
    remove: async keys => { for (const k of [keys].flat()) delete data[k] },
  })
  return {
    local: area(local),
    managed: typeof managed === 'function' ? { get: managed } : area(managed),
    sync: typeof sync === 'function' ? { get: sync } : area(sync),
  }
}

// The options page's switch, where chrome-use keeps its other settings.
const CHOICE = 'ab_close_restored_agent_tabs_choice'

test('without a policy, the switch in the options page decides', async () => {
  for (const choice of [true, false]) {
    const s = storage({}, {}, { [CHOICE]: choice })
    const setting = createRestoredTabsSetting(s)
    await setting.refresh(true)
    assert.equal(await setting.enabled(), choice)
  }
  // Before the first settled read the copy is unset, and the switch decides as well.
  assert.equal(await createRestoredTabsSetting(storage({}, {}, { [CHOICE]: true })).enabled(), true)
  assert.equal(await createRestoredTabsSetting(storage({}, {}, {})).enabled(), false)
})

test('a policy that is set decides, whatever the switch says', async () => {
  for (const [policy, choice] of [[false, true], [true, false]]) {
    const s = storage({ closeRestoredAgentTabs: policy }, {}, { [CHOICE]: choice })
    const setting = createRestoredTabsSetting(s)
    await setting.refresh()
    assert.equal(await setting.enabled(), policy)
  }
})

test('removing the policy hands the setting back to the switch', async () => {
  const s = storage({ closeRestoredAgentTabs: false }, {}, { [CHOICE]: true })
  const setting = createRestoredTabsSetting(s)
  await setting.refresh()
  assert.equal(await setting.enabled(), false)
  await setting.changed({ closeRestoredAgentTabs: { oldValue: false } }, 'managed')
  assert.equal(await setting.enabled(), true)
})

// Versions before the options switch kept the copy under this key, and wrote
// false there for no policy as well as for a policy set to false.
const EARLIER_COPY = 'ab_close_restored_agent_tabs'

test("after an update, an earlier version's false leaves the setting to the switch, and its true is a policy's", async () => {
  // The first pass after an update can run before the worker has read the policy.
  const unread = () => new Promise(() => {})
  for (const [earlier, choice, expected] of [[false, true, true], [false, undefined, false], [true, false, true]]) {
    const sync = choice === undefined ? {} : { [CHOICE]: choice }
    const s = storage(unread, { [EARLIER_COPY]: earlier }, sync)
    assert.equal(await createRestoredTabsSetting(s).enabled(), expected, `earlier ${earlier}, switch ${choice}`)
  }
})

test("with an earlier version's false and the switch on, a startup pass waits for the policy", async () => {
  const reads = []
  const managed = answer => async key => { reads.push(key); if (answer instanceof Error) throw answer; return answer }
  const setting = (answer, local = { [EARLIER_COPY]: false }, sync = { [CHOICE]: true }) =>
    createRestoredTabsSetting(storage(managed(answer), local, sync))
  // A policy set to false that the earlier version copied: read before any pass acts, it closes nothing.
  assert.equal(await setting({ closeRestoredAgentTabs: false }).forPass(false), false)
  // No answer yet: the early passes leave the groups alone, so their tabs stay findable.
  assert.equal(await setting({}).forPass(false), undefined)
  // The last pass takes an empty answer for no policy, and the switch decides.
  assert.equal(await setting({}).forPass(true), true)
  // A read that fails: the early passes wait, the last one only ungroups.
  assert.equal(await setting(new Error('no managed storage')).forPass(false), undefined)
  assert.equal(await setting(new Error('no managed storage')).forPass(true), false)
  // Nothing to wait for: the switch is off, the copy is this version's, or the earlier copy says true.
  reads.length = 0
  assert.equal(await setting({}, { [EARLIER_COPY]: false }, {}).forPass(false), false)
  assert.equal(await setting({}, { [CLOSE_RESTORED_COPY]: null, [EARLIER_COPY]: false }).forPass(false), true)
  assert.equal(await setting({}, { [EARLIER_COPY]: true }, { [CHOICE]: false }).forPass(false), true)
  assert.deepEqual(reads, [], 'no policy read when nothing is in doubt')
})

test('with no copy at all and the switch on, a startup pass waits for the policy as well', async () => {
  // Before the first settled read there is no copy, as after an update from a version that kept
  // none, while a synced switch can already be on and a policy set to false not yet read.
  const reads = []
  const managed = answer => async key => { reads.push(key); if (answer instanceof Error) throw answer; return answer }
  const setting = (answer, local = {}, sync = { [CHOICE]: true }) =>
    createRestoredTabsSetting(storage(managed(answer), local, sync))
  assert.equal(await setting({ closeRestoredAgentTabs: false }).forPass(false), false)
  assert.equal(await setting({}).forPass(false), undefined)
  assert.equal(await setting({}).forPass(true), true)
  assert.equal(await setting(new Error('no managed storage')).forPass(false), undefined)
  assert.equal(await setting(new Error('no managed storage')).forPass(true), false)
  // Nothing to wait for: the switch is off, or this version's copy says there is no policy.
  reads.length = 0
  assert.equal(await setting({}, {}, {}).forPass(false), false)
  assert.equal(await setting({}, { [CLOSE_RESTORED_COPY]: null }).forPass(false), true)
  assert.deepEqual(reads, [], 'no policy read when nothing is in doubt')
})

test('a pass reads the switch once: a read that fails leaves the decision in doubt', async () => {
  // The switch's first read fails and the next succeeds; the policy is set to false.
  let syncReads = 0
  const flaky = async key => {
    syncReads += 1
    if (syncReads === 1) throw Error('sync storage busy')
    return { [CHOICE]: true }
  }
  const s = storage({ closeRestoredAgentTabs: false }, { [EARLIER_COPY]: false }, flaky)
  assert.equal(await createRestoredTabsSetting(s).forPass(false), false, 'the policy, read before any tab closes')
  // With no policy answer yet, a failed read of the switch waits; the last pass only ungroups.
  const failing = async () => { throw Error('no sync storage') }
  for (const local of [{ [EARLIER_COPY]: false }, { [CLOSE_RESTORED_COPY]: null }]) {
    assert.equal(await createRestoredTabsSetting(storage({}, { ...local }, failing)).forPass(false), undefined)
    assert.equal(await createRestoredTabsSetting(storage(async () => { throw Error('no managed storage') }, { ...local }, failing)).forPass(true), false)
  }
  // A policy the copy holds decides without the switch.
  assert.equal(await createRestoredTabsSetting(storage({}, { [CLOSE_RESTORED_COPY]: true }, failing)).forPass(false), true)
})

test('a policy saved while the switch is read decides, not the copy read before it', async () => {
  // The copy says no policy at the first read; the managed policy, set to false, is saved
  // while the switch (on) is read, so the next read of the copy finds it.
  const local = copies => {
    const data = {}
    let reads = 0
    return {
      data,
      get: async () => copies[Math.min(reads++, copies.length - 1)],
      set: async v => { Object.assign(data, v) },
      remove: async () => {},
    }
  }
  const setting = copies => createRestoredTabsSetting({
    local: local(copies), managed: { get: async () => ({}) }, sync: { get: async () => ({ [CHOICE]: true }) },
  })
  const policySaved = [{ [CLOSE_RESTORED_COPY]: null }, { [CLOSE_RESTORED_COPY]: false }]
  assert.equal(await setting(policySaved).forPass(false), false)
  assert.equal(await setting(policySaved).enabled(), false)
  // A copy that changed but holds no policy leaves an early pass in doubt.
  const changed = [{ [EARLIER_COPY]: false }, { [CLOSE_RESTORED_COPY]: null }, { [CLOSE_RESTORED_COPY]: null }]
  assert.equal(await setting(changed).forPass(false), true, 'decided on the copy that held still')
})

test("the first copy this version writes replaces an earlier version's", async () => {
  for (const [managed, settled, copy, enabled] of [[{}, true, null, true], [{ closeRestoredAgentTabs: false }, false, false, false]]) {
    const s = storage(managed, { [EARLIER_COPY]: false }, { [CHOICE]: true })
    const setting = createRestoredTabsSetting(s)
    await setting.refresh(settled)
    assert.deepEqual(s.local.data, { [CLOSE_RESTORED_COPY]: copy })
    assert.equal(await setting.enabled(), enabled)
  }
})

test("the options page's switch shows a policy that is set, locked, and otherwise the person's choice", () => {
  const { closeRestoredSwitchView } = restoredGroups
  assert.deepEqual(closeRestoredSwitchView({ closeRestoredAgentTabs: false }, true), { checked: false, locked: true })
  assert.deepEqual(closeRestoredSwitchView({ closeRestoredAgentTabs: true }, false), { checked: true, locked: true })
  assert.deepEqual(closeRestoredSwitchView({}, true), { checked: true, locked: false })
  assert.deepEqual(closeRestoredSwitchView({ closeRestoredAgentTabs: 'yes' }, undefined), { checked: false, locked: false })
  assert.deepEqual(closeRestoredSwitchView(undefined, true), { checked: true, locked: false })
})

test('a switch that cannot be read counts as off', async () => {
  const s = storage({}, {}, async () => { throw Error('no sync storage') })
  const setting = createRestoredTabsSetting(s)
  await setting.refresh(true)
  assert.equal(await setting.enabled(), false)
  const pinned = storage({ closeRestoredAgentTabs: true }, {}, async () => { throw Error('no sync storage') })
  const pinnedSetting = createRestoredTabsSetting(pinned)
  await pinnedSetting.refresh()
  assert.equal(await pinnedSetting.enabled(), true, 'a policy needs no read of the switch')
})

test('the options page offers the switch, stores it beside the other settings and shows a policy instead', () => {
  assert.equal(restoredGroups.CLOSE_RESTORED_CHOICE, CHOICE)
  const html = readFileSync(new URL('./options.html', import.meta.url), 'utf8')
  assert.match(html, /<input type="checkbox" id="optCloseRestored"/)
  assert.match(html, /id="closeRestoredLocked" hidden data-i18n="options_close_restored_locked"/)
  const options = readFileSync(new URL('./options.js', import.meta.url), 'utf8')
  assert.match(options, /import \{[^}]*\bCLOSE_RESTORED_CHOICE\b[^}]*\} from '\.\/restored-groups\.js'/)
  // The other settings of the page live in chrome.storage.sync, and so does this one.
  assert.match(options, /function save\(patch\) \{\n  if \(hasChrome\) chrome\.storage\.sync\.set\(patch\)/)
  assert.match(options, /save\(\{ \[CLOSE_RESTORED_CHOICE\]: optCloseRestored\.checked \}\)/)
  // A policy shows its own value and locks the switch, also when it changes
  // while the page is open (options-close-restored.test.js).
  assert.match(options, /chrome\.storage\.managed\??\.get\(CLOSE_RESTORED_POLICY/)
  for (const locale of ['en', 'zh_CN']) {
    const messages = JSON.parse(readFileSync(new URL(`./_locales/${locale}/messages.json`, import.meta.url), 'utf8'))
    for (const key of ['options_close_restored_name', 'options_close_restored_hint', 'options_close_restored_locked']) {
      assert.ok(messages[key]?.message, `${locale} has ${key}`)
    }
  }
})

test('the worker keeps the last policy value it saw in storage.local', async () => {
  const s = storage({ closeRestoredAgentTabs: true })
  const setting = createRestoredTabsSetting(s)
  assert.equal(await setting.enabled(), false)
  await setting.refresh()
  assert.deepEqual(s.local.data, { [CLOSE_RESTORED_COPY]: true })
  assert.equal(await setting.enabled(), true)
  await setting.changed({ closeRestoredAgentTabs: { oldValue: true } }, 'managed')
  assert.equal(await setting.enabled(), false)
})

test('an empty answer right after loading keeps the copy; a settled one clears it', async () => {
  const s = storage({}, { [CLOSE_RESTORED_COPY]: true })
  const setting = createRestoredTabsSetting(s)
  await setting.refresh()
  assert.equal(await setting.enabled(), true)
  await setting.refresh(true)
  assert.equal(await setting.enabled(), false)
})

test('a managed read that fails or never answers changes nothing', async () => {
  const failing = storage(async () => { throw Error('no managed storage') }, { [CLOSE_RESTORED_COPY]: true })
  await createRestoredTabsSetting(failing).refresh(true)
  assert.equal(failing.local.data[CLOSE_RESTORED_COPY], true)
  const silent = storage(() => new Promise(() => {}), { [CLOSE_RESTORED_COPY]: true })
  const setting = createRestoredTabsSetting(silent)
  void setting.refresh(true)
  assert.equal(await setting.enabled(), true)
})

test('the managed policy declares closeRestoredAgentTabs and keeps it only as a boolean', () => {
  const schema = JSON.parse(readFileSync(new URL('./managed-schema.json', import.meta.url)))
  assert.equal(schema.properties.closeRestoredAgentTabs.type, 'boolean')
  assert.deepEqual(managedPolicy({ closeRestoredAgentTabs: true }), { closeRestoredAgentTabs: true })
  assert.deepEqual(managedPolicy({ closeRestoredAgentTabs: false }), { closeRestoredAgentTabs: false })
  assert.deepEqual(managedPolicy({ closeRestoredAgentTabs: 'true' }), {})
})

test('the options page lists the policy among the values the organization set', () => {
  assert.deepEqual(managedRows({ closeRestoredAgentTabs: true }), [['options_perm_managed_close_restored', ['true']]])
  assert.deepEqual(managedRows({ closeRestoredAgentTabs: false }), [['options_perm_managed_close_restored', ['false']]])
  assert.deepEqual(managedRows({ disabledAgents: ['opencode'] }), [['options_perm_managed_agents', ['opencode']]])
  assert.deepEqual(managedRows({}), [])
})

test('the worker closes restored groups only when the copy says so, and reports the copy', () => {
  const background = readFileSync(new URL('./background.js', import.meta.url), 'utf8')
  assert.match(background, /import \{[^}]*\bcreateRestoredTabsSetting\b[^}]*\} from '\.\/restored-groups\.js'/)
  assert.match(background, /const restoredTabsSetting = createRestoredTabsSetting\(chrome\.storage\)/)
  // Read at worker start, and followed through every change of the managed key.
  assert.match(background, /void restoredTabsSetting\.refresh\(\)/)
  assert.match(background, /restoredTabsSetting\.changed\(changes, area\)/)
  assert.match(background, /import \{[^}]*\bcreateStartupPasses\b[^}]*\} from '\.\/restored-groups\.js'/)
  // One chain of passes for onInstalled and onStartup together, one pass at a time.
  const start = background.indexOf('const restoredGroupPasses = createStartupPasses({')
  assert.ok(start >= 0)
  const body = background.slice(start, background.indexOf('\n});\n', start))
  assert.match(body, /delays: \[2000, 10000, 30000\]/)
  // Each pass asks what to do, the last one as such; undefined leaves the groups alone.
  assert.match(body, /restoredTabsSetting\.forPass\(ms === 30000\)/)
  assert.match(body, /closeTabs === undefined \? undefined : ungroupRestoredAgentGroups\(/)
  assert.match(body, /closeTabs,/)
  // After the last look the policy has arrived, so an answer without it clears the copy.
  assert.match(body, /restoredTabsSetting\.refresh\(true\)/)
  const caller = background.slice(background.indexOf('function ungroupRestoredGroupsAfterStartup() {'))
  assert.match(caller.slice(0, 200), /^function ungroupRestoredGroupsAfterStartup\(\) \{\n  restoredGroupPasses\(\);\n\}/)
  const state = background.slice(background.indexOf("if (method === 'ABExt.state') {"))
  assert.match(state.slice(0, 3000), /closeRestoredAgentTabs: await restoredTabsSetting\.enabled\(\)/)
})

test('a newly pinned or regrouped tab is left open', async () => {
  for (const change of [{ pinned: true }, { groupId: 7 }]) {
    const e = env({ groups: [{ id: 1, title: '✦ fixture' }], tabs: [{ id: 1, groupId: 1 }, { id: 2, groupId: -1 }] })
    const query = e.tabs.query
    e.tabs.query = async q => {
      const tabs = await query(q)
      if (q.windowType === 'normal') Object.assign(tabs[0], change)
      return tabs
    }
    await ungroupRestoredAgentGroups(e)
    assert.deepEqual(e.calls, [['ungroup', [1]]])
  }
})
