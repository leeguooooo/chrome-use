import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'

import {
  CLOSE_RESTORED_COPY,
  CLOSE_RESTORED_POLICY,
  closeRestoredCopyFrom,
  closeRestoredCopyFromChange,
  createRestoredTabsSetting,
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

test('the copy takes a policy value Chrome delivered, and an empty answer only once settled', () => {
  assert.equal(CLOSE_RESTORED_POLICY, 'closeRestoredAgentTabs')
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: true }, false), true)
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: false }, false), false)
  // Right after the extension loads Chrome answers {} before the policy arrives.
  assert.equal(closeRestoredCopyFrom({}, false), undefined)
  assert.equal(closeRestoredCopyFrom({}, true), false)
  assert.equal(closeRestoredCopyFrom({ closeRestoredAgentTabs: 'yes' }, false), undefined)
  assert.equal(closeRestoredCopyFrom(null, true), false)
})

test('the copy follows a change of the managed key, and nothing else', () => {
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { newValue: true } }, 'managed'), true)
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { oldValue: true } }, 'managed'), false)
  assert.equal(closeRestoredCopyFromChange({ closeRestoredAgentTabs: { newValue: true } }, 'local'), undefined)
  assert.equal(closeRestoredCopyFromChange({ disabledAgents: { newValue: ['opencode'] } }, 'managed'), undefined)
})

function storage(managed, local = {}) {
  const area = data => ({ data, get: async k => (k in data ? { [k]: data[k] } : {}), set: async v => { Object.assign(data, v) } })
  return { local: area(local), managed: typeof managed === 'function' ? { get: managed } : area(managed) }
}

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
  const start = background.indexOf('function ungroupRestoredGroupsAfterStartup() {')
  assert.ok(start >= 0)
  const body = background.slice(start, background.indexOf('\n}\n', start))
  assert.match(body, /restoredTabsSetting\.enabled\(\)/)
  assert.match(body, /closeTabs,/)
  // After the last look the policy has arrived, so an answer without it clears the copy.
  assert.match(body, /restoredTabsSetting\.refresh\(true\)/)
  const state = background.slice(background.indexOf("if (method === 'ABExt.state') {"))
  assert.match(state.slice(0, 3000), /closeRestoredAgentTabs: await restoredTabsSetting\.enabled\(\)/)
})
