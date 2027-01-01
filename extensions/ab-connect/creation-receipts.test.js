import test from 'node:test'
import assert from 'node:assert/strict'
import { creationReceipts } from './creation-receipts.js'
const key='a'.repeat(32)
const tab = { id: 4, url:'about:blank', active:false }
test('first-tab receipt is single-use and scoped to the creating session',async()=>{
  const r=creationReceipts()
  r.remember(key,'mine',4,'t')
  const read=session=>r.read(key,session,async()=>tab,(id,target)=>id===4&&target==='t')
  assert.deepEqual(await read('other'),{})
  assert.deepEqual(await read('mine'),{targetId:'t'})
  assert.deepEqual(await read('mine'),{})
  r.remember(key,'mine',4,'t',true)
  assert.deepEqual(await read('mine'),{targetId:'t',tabGroup:false})
})
test('first-tab receipt never adopts a switched, replaced, expired or navigated tab',async()=>{
  let at=0
  const r=creationReceipts(()=>at)
  for (const diff of [{active:true},{id:7},{pendingUrl:'https://example.org'},{url:'https://example.org'}]) {
    r.remember(key,'mine',4,'t')
    assert.deepEqual(await r.read(key,'mine',async()=>({...tab,...diff}),()=>true),{})
  }
  r.remember(key,'mine',4,'t')
  assert.deepEqual(await r.read(key,'mine',async()=>tab,()=>false),{})
  r.remember(key,'mine',4,'t')
  at=31000
  assert.deepEqual(await r.read(key,'mine',async()=>tab,()=>true),{})
})
