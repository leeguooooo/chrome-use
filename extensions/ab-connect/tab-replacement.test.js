import test from 'node:test'
import assert from 'node:assert/strict'
import { inspectReplacement, followReplacement, forgetReplacement, recordReplacement, reviveDiscardedTab } from './tab-replacement.js'

test('followReplacement walks old -> new and stops on unknown ids', () => {
  const m = new Map([[1, 2], [2, 3]])
  assert.equal(followReplacement(m, 1), 3)
  assert.equal(followReplacement(m, 3), 3)
  assert.equal(followReplacement(m, 9), 9)
})

test('followReplacement survives a cycle', () => {
  const m = new Map([[1, 2], [2, 1]])
  assert.ok([1, 2].includes(followReplacement(m, 1)))
})

test('reviveDiscardedTab reloads in place and waits for the load', async () => {
  const calls = []
  let polls = 0
  const api = {
    reload: async (id) => calls.push(['reload', id]),
    get: async (id) => (++polls < 3 ? { id, discarded: true, status: 'loading' } : { id, discarded: false, status: 'complete' }),
  }
  assert.equal(await reviveDiscardedTab(api, 7, { stepMs: 1 }), true)
  assert.deepEqual(calls, [['reload', 7]])
})

test('reviveDiscardedTab gives up on a closed tab', async () => {
  const api = { reload: async () => {}, get: async () => { throw new Error('No tab with id') } }
  assert.equal(await reviveDiscardedTab(api, 7, { stepMs: 1 }), false)
})

test('recordReplacement flattens chains and stays bounded', () => {
  const m = new Map()
  recordReplacement(m, 1, 2)
  recordReplacement(m, 2, 3)
  assert.equal(m.get(1), 3)
  assert.equal(followReplacement(m, 1), 3)
  for (let i = 100; i < 200; i++) recordReplacement(m, i, i + 1000, 8)
  assert.equal(m.size, 8)
  assert.equal(m.has(1), false)
  assert.equal(followReplacement(m, 199), 1199)
})

test('forgetReplacement drops a followed chain only', () => {
  const m = new Map([[1, 2], [2, 3], [7, 8]])
  forgetReplacement(m, 1)
  assert.deepEqual([...m], [[7, 8]])
})

test('passive inspection follows a discard without consuming the chain', async () => {
  const chain = new Map([[7, 8], [8, 9]])
  const tab = { id: 9, discarded: true }
  const targets = [{ type: 'page', tabId: 9, id: 'new' }]
  const read = (get, list = targets) => inspectReplacement(chain, 7, get, async () => list)
  assert.deepEqual(await read(async () => tab), { tabId: 9, tab, replacementTarget: 'new' })
  assert.equal(followReplacement(chain, 7), 9)
  assert.equal(await read(async () => tab, []), null)
  assert.equal(await read(async () => tab, [...targets, ...targets]), null)
  assert.equal(await read(async () => ({ id: 4 })), null)
  assert.equal(await read(async () => { chain.set(9, 10); return tab }), null)
  chain.set(10, 9)
  assert.equal(await read(async () => tab), null)
})
