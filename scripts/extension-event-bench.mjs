import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'

import { shouldForwardEvent } from '../extensions/ab-connect/cdp-event-filter.js'
import { aliasSessionsOfTab } from '../extensions/ab-connect/tab-replacement.js'

const refArg = process.argv.find((arg) => arg.startsWith('--ref='))
const ref = refArg?.slice('--ref='.length) || 'HEAD'
const handlerStart = 'chrome.debugger.onEvent.addListener('
const handlerEnd = '// Tabs `ABExt.releaseTab`'
const eventsPerSample = 250_000
const warmupEvents = 50_000
const sampleCount = 5

function readRefBackground(revision) {
  return execFileSync('git', ['show', `${revision}:extensions/ab-connect/background.js`], {
    encoding: 'utf8',
  })
}

function createHandler(background) {
  const start = background.indexOf(handlerStart)
  const end = background.indexOf(handlerEnd, start)
  if (start < 0 || end <= start) throw new Error('Could not find debugger event handler')
  let handler
  const tabs = new Map([[1, { sessionId: 'cb-tab-1' }]])
  vm.runInNewContext(background.slice(start, end), {
    chrome: { debugger: { onEvent: { addListener(fn) { handler = fn } } } },
    whenReady: async (fn) => fn(),
    tabs,
    childSessionToTab: new Map(),
    shouldForwardEvent,
    sessionToTab: new Map([['cb-tab-1', 1]]),
    aliasSessionsOfTab,
    postToHost() {},
    trackedDebuggerCommand: async () => ({}),
  })
  return handler
}

function median(values) {
  return [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)]
}

function measure(background, method) {
  const handler = createHandler(background)
  const source = { tabId: 1 }
  const params = method === 'Network.dataReceived' ? { dataLength: 128 } : { frame: { id: 'top' } }
  for (let i = 0; i < warmupEvents; i++) handler(source, method, params)

  const samples = []
  for (let sample = 0; sample < sampleCount; sample++) {
    const cpuStart = process.cpuUsage()
    const wallStart = process.hrtime.bigint()
    for (let i = 0; i < eventsPerSample; i++) handler(source, method, params)
    const wallMs = Number(process.hrtime.bigint() - wallStart) / 1e6
    const cpu = process.cpuUsage(cpuStart)
    samples.push({
      wallMs: Number(wallMs.toFixed(2)),
      cpuMs: Number(((cpu.user + cpu.system) / 1000).toFixed(2)),
    })
  }
  return {
    eventsPerSample,
    warmupEvents,
    samples,
    medianCpuUsPerEvent: Number((median(samples.map((s) => s.cpuMs)) * 1000 / eventsPerSample).toFixed(3)),
  }
}

const beforeBackground = readRefBackground(ref)
const afterBackground = readFileSync(new URL('../extensions/ab-connect/background.js', import.meta.url), 'utf8')
const beforeRevision = execFileSync('git', ['rev-parse', '--short', ref], { encoding: 'utf8' }).trim()
const cases = ['Network.dataReceived', 'Page.frameNavigated']
const results = Object.fromEntries(cases.map((method) => [
  method,
  {
    before: measure(beforeBackground, method),
    workingTree: measure(afterBackground, method),
  },
]))

console.log(JSON.stringify({
  benchmark: 'synthetic chrome.debugger.onEvent handler; not a browser resource benchmark',
  node: process.version,
  beforeRevision,
  workingTreeRevision: execFileSync('git', ['rev-parse', '--short', 'HEAD'], { encoding: 'utf8' }).trim(),
  cases: results,
}, null, 2))
