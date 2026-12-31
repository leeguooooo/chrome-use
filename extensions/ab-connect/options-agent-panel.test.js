import { installI18n } from './test-i18n.js'
import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'

// Run the options module against the real markup. Hold local callbacks so we
// can deliver changes from another options page before a read/write returns.
async function openPage(t) {
  const html = readFileSync(new URL('./options.html', import.meta.url), 'utf8')
  const element = () => ({
    style: {}, classes: new Set(), listeners: {},
    get classList() { return { add: c => this.classes.add(c), remove: c => this.classes.delete(c) } },
    addEventListener(type, fn) { this.listeners[type] = fn },
    append() {}, replaceChildren() {},
  })
  const ids = Object.fromEntries([...html.matchAll(/ id="([^"]+)"/g)].map(m => [m[1], element()]))
  const inspectTag = html.match(/<section[^>]*>\s*<h2 data-i18n="options_inspect_heading"/)[0].split('>')[0] + '>'
  const inspect = element()
  const dependent = [...html.matchAll(/<[^>]+ data-panel-only\b[^>]*>/g)].map(([tag]) => {
    const node = tag === inspectTag ? inspect : element()
    node.hidden = tag.includes(' hidden')
    return node
  })
  const document = {
    documentElement: {}, getElementById: id => ids[id], createElement: element,
    querySelectorAll: selector => selector === '[data-panel-only]' ? dependent : [],
  }
  const listeners = [], writes = [], messages = []
  let read, finish
  const target = { chrome: {
    storage: {
      sync: { get(defaults, cb) { cb({ ...defaults, ab_work_in: 'window', ab_turn_sound: false }) } },
      local: {
        get(key, cb) { if (key === 'ab_agent_panel') read = cb; else cb({ inspectSettings: { enabled: true, editor: 'cursor' } }) },
        set(patch, cb) { writes.push(patch); finish = cb },
      },
      onChanged: { addListener(fn) { listeners.push(fn) } },
    },
    runtime: {
      getManifest: () => ({ version: '1' }),
      sendMessage(request, cb) {
        if (request.type === 'ab-status') return cb({ connected: false })
        messages.push(request)
        cb({ success: true, result: { bindings: [] } })
      },
    },
  } }
  installI18n('en', target)
  const previous = { chrome: globalThis.chrome, document: globalThis.document, setTimeout: globalThis.setTimeout }
  t.after(() => Object.assign(globalThis, previous))
  Object.assign(globalThis, { chrome: target.chrome, document, setTimeout: () => 0 })
  await import(`./options.js?${encodeURIComponent(t.name)}`)
  assert.equal(inspect.hidden, true)
  assert.deepEqual(messages, [], 'no agent requests while loading')
  const box = ids.optAgentPanel
  return {
    box, writes, ids, messages, read, inspect,
    toggle() { box.checked = !box.checked; box.listeners.change() },
    finish() { finish() },
    change(value, area = 'local') {
      for (const fn of listeners) fn({ ab_agent_panel: { newValue: value } }, area)
    },
    expect(enabled) {
      assert.equal(box.checked, enabled)
      assert.equal(box.disabled, false)
      assert.equal(inspect.hidden, !enabled)
      assert.ok(dependent.length >= 4)
      for (const node of dependent) assert.equal(node.hidden, !enabled)
      assert.equal(ids.optWorkIn.value, 'window')
      assert.equal(ids.optTurnNotify.checked, true)
      assert.equal(ids.optTurnSound.checked, false)
    },
  }
}

test('default on, disable and restore only the local panel preference', async t => {
  const page = await openPage(t)
  page.read({})
  page.expect(true)
  page.toggle()
  assert.equal(page.box.disabled, true)
  assert.equal(page.ids.saved.classes.has('show'), false)
  page.finish()
  page.expect(false)
  page.toggle()
  page.change(true)
  page.finish()
  page.expect(true)
  assert.deepEqual(page.writes, [{ ab_agent_panel: false }, { ab_agent_panel: true }])
  assert.deepEqual(page.messages.map(m => m.operation), ['inspectBindings', 'inspectBindings'])
})

test('Inspect & Ask refreshes only when enabled and keeps saved choices', async t => {
  const page = await openPage(t)
  page.read({ ab_agent_panel: false })
  assert.equal(page.inspect.hidden, true)
  assert.deepEqual(page.messages, [])
  page.change(true)
  page.expect(true)
  assert.equal(page.messages.length, 1)
  page.change(false)
  page.expect(false)
  assert.equal(page.messages.length, 1)
  page.change(true)
  page.expect(true)
  assert.deepEqual(page.messages.map(m => m.operation), ['inspectBindings', 'inspectBindings'])
  assert.equal(page.ids.optInspect.checked, true)
  assert.equal(page.ids.optInspectEditor.value, 'cursor')
  assert.deepEqual(page.writes, [])
})

test('stored false, failed save rolls back without Saved, only local false disables', async t => {
  const page = await openPage(t)
  page.read({ ab_agent_panel: false })
  page.expect(false)
  page.toggle()
  chrome.runtime.lastError = { message: 'write failed' }
  page.finish()
  delete chrome.runtime.lastError
  page.expect(false)
  assert.equal(page.ids.agentPanelError.hidden, false)
  assert.equal(page.ids.saved.classes.has('show'), false)
  page.change(true, 'sync')
  page.expect(false)
  page.change('false')
  page.expect(true)
  assert.equal(page.ids.agentPanelError.hidden, true)
  page.change(false)
  page.expect(false)
  page.change(undefined)
  page.expect(true)
  assert.deepEqual(page.writes, [{ ab_agent_panel: true }])
})

test('failed read leaves an unavailable switch until a local change', async t => {
  const page = await openPage(t)
  chrome.runtime.lastError = { message: 'read failed' }
  page.read({})
  delete chrome.runtime.lastError
  assert.equal(page.box.disabled, true)
  assert.equal(page.box.indeterminate, true)
  assert.equal(page.inspect.hidden, true)
  assert.deepEqual(page.messages, [])
  assert.equal(page.ids.agentPanelError.hidden, false)
  page.change(true)
  page.expect(true)
})

test('a late initial read cannot overwrite a local change', async t => {
  const page = await openPage(t)
  page.change(false)
  page.read({})
  page.expect(false)
})
