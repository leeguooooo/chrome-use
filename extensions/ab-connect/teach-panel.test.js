import assert from 'node:assert/strict'
import test from 'node:test'
import { TeachController, teachKey } from './teach-controller.js'
import { mountTeach, parseProgram } from './teach-panel.js'

function node(tag = 'div') {
  const n = { tagName: tag, children: [], attributes: {}, listeners: {}, classList: { set: new Set(), toggle(c, on) { on ? this.set.add(c) : this.set.delete(c) } },
    hidden: true, dataset: {}, textContent: '', value: '',
    setAttribute(k, v) { this.attributes[k] = v }, addEventListener(type, fn) { this.listeners[type] = fn },
    replaceChildren(...c) { this.children = c }, append(...c) { this.children.push(...c) } }
  if (tag === 'button') {
    const caption = node('span')
    n.querySelector = selector => selector === 'span' ? caption : null
  }
  return n
}

test('the reviewed script must stay a JSON op-list', () => {
  assert.equal(parseProgram('[{"do":"click"}]').length, 1)
  assert.throws(() => parseProgram('{"do":1}'), /JSON array/)
  assert.throws(() => parseProgram('[1]'), /JSON array/)
  assert.throws(() => parseProgram('nope'), /not JSON/)
})

// A new worker restores the paused flow even if the tab has left the web.
// The same visible button must stop and compile it, never start a new flow.
test('cold paused flow stays paused through navigation and can be reviewed', async () => {
  const button = node('button'), view = node('section')
  const doc = { getElementById: id => ({ teachRecord: button, teachReview: view })[id], createElement: node }
  const recording = { startUrl: 'https://a.test/', events: [{ t: 'click' }] }
  const stored = { [teachKey(4)]: { ...recording, paused: true } }
  const controller = new TeachController({ chrome: { storage: { session: {
    get: async () => structuredClone(stored), remove: async key => { delete stored[key] },
  } } } })
  const ready = controller.restore()
  const sent = []
  const runtime = { sendMessage: async m => {
    await ready
    if (m.type === 'ab-teach-status') return { success: true, recording: controller.isRecording(4), paused: controller.isPaused(4) }
    sent.push(m)
    if (m.type === 'ab-teach-stop') return { success: true, ...await controller.stop(m.tabId) }
    if (m.operation === 'teachCompile') return { success: true, result: { steps: ['Click'], params: [], program: [{ do: 'click' }] } }
  } }
  const tabs = { get: async () => ({ url: 'chrome://settings' }) }
  const teach = mountTeach({ doc, runtime, tabs, panelTab: 4, t: k => k })
  await teach.refresh()
  assert.equal(teach.state(), 'paused')
  assert.equal(button.hidden, false)
  assert.equal(button.disabled, false)
  assert.equal(button.attributes['aria-pressed'], 'false')
  assert.equal(button.classList.set.has('active'), false)
  assert.equal(button.querySelector('span').textContent, 'panel_teach_paused')
  await teach.toggle()
  assert.deepEqual(sent.map(m => m.operation || m.type), ['ab-teach-stop', 'teachCompile'])
  assert.deepEqual(sent[1].params.recording, recording)
  assert.equal(view.hidden, false)
  assert.equal(teach.state(), 'idle')
  assert.equal(button.querySelector('span').textContent, 'panel_ui_teach')
})

test('record, stop, review and save go through the background and the host', async () => {
  const button = node('button'), view = node('section')
  const doc = { getElementById: (id) => ({ teachRecord: button, teachReview: view })[id], createElement: (tag) => node(tag) }
  const sent = []
  const runtime = { sendMessage: async (m) => {
    sent.push(m)
    if (m.type === 'ab-teach-status') return { success: true, recording: false }
    if (m.type === 'ab-teach-start') return { success: true, started: true }
    if (m.type === 'ab-teach-stop') return { success: true, recording: { startUrl: 'https://a.test/', events: [{ t: 'click' }] } }
    if (m.operation === 'teachCompile') return { success: true, result: { name: 'flow', steps: ['Open https://a.test/', 'Click button'], params: [], program: [{ do: 'navigate' }] } }
    if (m.operation === 'teachSave') return { success: true, result: { path: '/h/.chrome-use/teach/flow.json', run: 'chrome-use script /h/.chrome-use/teach/flow.json' } }
  } }
  const tabs = { get: async () => ({ url: 'https://a.test/' }) }
  const teach = mountTeach({ doc, runtime, tabs, panelTab: 4, t: (k, ...a) => [k, ...a].join(' ') })
  await teach.refresh()
  assert.equal(button.hidden, false)
  await teach.toggle()
  assert.equal(teach.state(), 'recording')
  assert.equal(button.attributes['aria-pressed'], 'true')
  await teach.toggle()
  assert.equal(teach.state(), 'idle')
  assert.equal(view.hidden, false)
  assert.equal(sent.find((m) => m.operation === 'teachCompile').params.recording.events.length, 1)
  const actions = view.children.find((c) => c.className === 'teach-actions')
  await actions.children[0].listeners.click()
  assert.equal(sent.at(-1).operation, 'teachSave')
  assert.deepEqual(sent.at(-1).params.program, [{ do: 'navigate' }])
})
