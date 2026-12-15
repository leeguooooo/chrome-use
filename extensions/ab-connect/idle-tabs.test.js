import test from 'node:test'
import assert from 'node:assert/strict'
import { idleTabs } from './idle-tabs.js'

const tab = { id: 7, windowId: 2, active: false, pinned: false, highlighted: false,
  audible: false, discarded: false, incognito: false, status: 'complete', groupId: -1, lastAccessed: 100 }
const request = { tabId: 7, session: 'mine', target: 't', last: 110 }
function fixture() {
  const leases = idleTabs()
  const removed = []
  const api = {
    targets: async () => [{ tabId: 7, id: 't', type: 'page' }],
    get: async () => tab, owned: () => true,
    remove: async id => removed.push(id), all: async () => [],
  }
  return { leases, api, removed }
}
test('a fresh worker, a disabled session and an initially active page grant no cleanup', async () => {
  const { leases, api, removed } = fixture()
  for (const args of [[tab, 'mine', 0], [tab, '', 1], [{...tab,active:true},'mine',1]]) {
    assert.equal(leases.begin(...args), undefined)
  }
  assert.deepEqual(await leases.close(request,api), {})
  assert.deepEqual(removed, [])
})
test('preserve user tabs and uncertain state even with exact creation records', async () => {
  const { leases, api, removed } = fixture()
  leases.begin(tab,'mine',100)('t')
  for (const diff of [{active:true},{audible:true},{pinned:true},{highlighted:true},
    {incognito:true},{discarded:true},{pendingUrl:'next'},{lastAccessed:111},{lastAccessed:undefined},
    {windowId:4},{groupId:3},{status:'loading'},{id:6}]) {
    await leases.close(request,{...api,get:async()=>({...tab,...diff})})
  }
  for (const diff of [{target:'other'},{session:'another'},{tabId:1},{last:null}]) {
    await leases.close({...request,...diff},api)
  }
  await leases.close(request,{...api,owned:()=>false})
  await leases.close(request,{...api,targets:async()=>[]})
  await leases.close(request,{...api,get:async()=>{leases.forget(7);return tab}})
  assert.deepEqual(removed, [])
})
test('one exact background tab closes once with readback',async()=>{
  const { leases, api, removed } = fixture()
  leases.begin(tab,'mine',100)('t')
  assert.deepEqual(await leases.close(request,api),{closed:true})
  assert.deepEqual(await leases.close(request,api),{})
  assert.deepEqual(removed,[7])
})
test('an activation before attachment cannot be undone by a late acknowledgement',()=>{
  const { leases } = fixture()
  const finish = leases.begin(tab,'mine',100)
  leases.forget(7)
  finish('t')
  assert.deepEqual(leases.candidates(),[])
})
