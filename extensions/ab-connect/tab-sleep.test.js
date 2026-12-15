import { test } from 'node:test'
import assert from 'node:assert/strict'
import { candidates, sleepDuplicates } from './tab-sleep.js'
const now = Date.now()
const tab = {id:1,url:'https://example.test/a#x',windowId:8,groupId:-1,incognito:false,
  active:false,highlighted:false,pinned:false,audible:false,discarded:false,
  autoDiscardable:true,status:'complete',lastAccessed:now-4000000}
const foreground = {...tab,id:2,active:true,lastAccessed:now}
test('only exact, old, safe copies with another loaded tab qualify',()=>{
  for (const delta of [{url:'https://example.test/a#y'},{windowId:7},{pinned:true},
    {highlighted:true},{active:true},{autoDiscardable:false},{groupId:4},{audible:true},
    {discarded:true},{incognito:true},{pendingUrl:'next'},{lastAccessed:now-1000}]) {
    assert.deepEqual(candidates([{...tab,...delta},foreground],now,()=>false),[])
  }
  assert.deepEqual(candidates([tab,foreground],now,()=>true),[])
  assert.deepEqual(candidates([tab,foreground],now,()=>false),[tab])
})
test('skip on failed inspection, edits, changed focus or missing twin; preview never discards',async()=>{
  const attempts=[]
  const api={list:async()=>[tab,foreground],protectedTab:()=>false,safe:async()=>true,
    discard:async id=>{attempts.push(id);return {...tab,id:3,discarded:true}}}
  for (const safe of [async()=>false,async()=>{throw Error('permission')}]) await sleepDuplicates({...api,safe},true)
  for (const after of [[tab],[{...tab,active:true},foreground]]) {
    let first=true
    await sleepDuplicates({...api,list:async()=>{if(first){first=false;return [tab,foreground]}return after}},true)
  }
  await sleepDuplicates(api,false)
  assert.deepEqual(attempts,[])
  assert.deepEqual((await sleepDuplicates(api,true)).slept,[3])
  assert.deepEqual(attempts,[1])
})
