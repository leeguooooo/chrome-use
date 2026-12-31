import './test-i18n.js'
import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'
import { t, applyI18n } from './i18n.js'
import { versionNotices } from './version-notice.js'
import { renderVersionNotices } from './version-banner.js'
import { missingHostHint } from './native-host-hint.js'
import { SITE_ACCESS, hasSiteAccess } from './site-access.js'
import { HostSetupTracker, HOST_POLL_MS, hostSetupPlan, renderHostSetup, readArchitecture, currentPlatform } from './onboarding.js'

// popup.js is a module; vm runs it as a script with its i18n import supplied.
const source = readFileSync(new URL('./popup.js', import.meta.url), 'utf8')
  .replace('await i18nReady;', '') // test-i18n already installed the synchronous fixture
  .replace(/^import .*\n/gm, '')

function popup(initial, extensionAvailable = true, deferred = false, permissions = undefined) {
  const callbacks = [], timers = [], intervals = []
  const nodes = new Map()
  let changed
  const context = {
    document: {
      getElementById(id) {
        if (!nodes.has(id)) nodes.set(id, { textContent: '', style: {}, children: [], listeners: {},
          classList: { add() {}, remove() {} }, replaceChildren(...c) { this.children = c }, append(...c) { this.children.push(...c) },
          addEventListener(type, fn) { this.listeners[type] = fn } })
        return nodes.get(id)
      },
      querySelectorAll() { return [] },
      createElement: tag => ({ tag, children: [], dataset: {}, textContent: '', append(...c) { this.children.push(...c) }, addEventListener() {}, setAttribute() {} }),
    },
    chrome: { runtime: {
      sendMessage(_request, callback) { if (deferred) callbacks.push(callback); else callback(initial) },
      onMessage: { addListener(fn) { changed = fn } },
    }, permissions },
    setTimeout(callback, delay) { timers.push({ callback, delay }) },
    setInterval(callback, delay) { intervals.push({ callback, delay }); return intervals.length },
    clearInterval() {},
    t, applyI18n, versionNotices, renderVersionNotices, missingHostHint, SITE_ACCESS, hasSiteAccess,
    HostSetupTracker, HOST_POLL_MS, hostSetupPlan, renderHostSetup, currentPlatform, readArchitecture: async () => 'arm',
  }
  if (!extensionAvailable) delete context.chrome
  vm.runInNewContext(source, context)
  return { nodes, intervals, change(state) { changed({ type: 'ab-host-state', ...state }) },
    reply(index, state) { callbacks[index](state) }, pollAgain() { timers.find(t => t.delay === 700).callback() } }
}

test('popup waits for confirmation and receives a late confirmed connection', () => {
  const p = popup({ connected: false, connectionState: 'connecting' })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connecting…')
  p.change({ connected: true, connectionState: 'connected', tabCount: 2 })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connected')
  assert.equal(p.nodes.get('tabPill').textContent, '2 tabs')
})

test('native host failure updates an open popup with the actual error', () => {
  const p = popup({ connected: false, connectionState: 'connecting' })
  p.change({ connected: false, connectionState: 'disconnected',
    connectionError: 'Specified native messaging host not found.' })
  // No CLI on the computer: the setup guide takes over (onboarding.js).
  assert.equal(p.nodes.get('statusLabel').textContent, 'chrome-use is not installed on this computer yet')
  assert.equal(p.nodes.get('setup').hidden, false)
  assert.equal(p.nodes.get('hint').style.display, 'none')
  assert.equal(p.intervals.length, 1)
  p.change({ connected: true, connectionState: 'connected', tabCount: 0 })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connected')
  assert.equal(p.nodes.get('setup').hidden, true)
  assert.equal(p.nodes.get('setupDone').hidden, false)
})


test('bridge-only popup keeps connection setup without offering Inspect or chat', () => {
  const agentPanelEntry = { enabled: false, ready: false }
  const p = popup({ connected: false, connectionError: 'Specified native messaging host not found.', agentPanelEntry })
  assert.equal(p.nodes.get('setup').hidden, false)
  p.change({ connected: true, agentPanelEntry })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connected')
  assert.equal(p.nodes.get('inspect').hidden, true)
  assert.equal(p.nodes.get('setupDone').hidden, true)
  p.change({ connected: true, agentPanelEntry: { enabled: true, ready: false } })
  assert.equal(p.nodes.get('inspect').hidden, false, 'unsupported sidePanel API still gets the normal fallback')
})

test('standalone preview does not invent a connection or tab count', () => {
  const p = popup(null, false)
  assert.equal(p.nodes.get('statusLabel').textContent, 'Not paired')
  assert.equal(p.nodes.get('statusSub').textContent, 'Open this popup from the chrome-use extension')
  assert.equal(p.nodes.get('hint').style.display, 'none')
  assert.equal(p.nodes.get('hintCommand').textContent, '')
})


test('a disconnected installed host is diagnosed without suggesting reinstallation', () => {
  const p = popup({ connected: true, connectionState: 'connected' })
  p.change({ connected: false, connectionState: 'disconnected', connectionError: 'Native host has exited.' })
  assert.equal(p.nodes.get('hintCommand').textContent, 'chrome-use status')
  p.change({ connected: false, connectionState: 'disconnected', connectionError: 'Specified native messaging host not found.' })
  assert.equal(p.nodes.get('hintCommand').textContent, 'chrome-use extension install')
})


test('a late startup response cannot overwrite a newer pushed connection state', () => {
  const p = popup(null, true, true)
  p.change({ connected: true, connectionState: 'connected' })
  p.reply(0, { connected: false, connectionState: 'connecting' })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connected')
})

test('an older query response cannot overwrite the latest query response', () => {
  const p = popup(null, true, true)
  p.pollAgain()
  p.reply(1, { connected: true, connectionState: 'connected' })
  p.reply(0, { connected: false, connectionState: 'disconnected' })
  assert.equal(p.nodes.get('statusLabel').textContent, 'Connected')
})

test('popup text follows the Chrome UI language', async () => {
  const { installI18n } = await import('./test-i18n.js')
  installI18n('zh_CN')
  try {
    const p = popup({ connected: true, connectionState: 'connected', tabCount: 2 })
    assert.equal(p.nodes.get('statusLabel').textContent, '已连接')
    assert.equal(p.nodes.get('tabPill').textContent, '2 个标签页')
  } finally { installI18n('en') }
})

test('popup shows an outdated CLI and a waiting extension update', () => {
  const p = popup({ connected: true, connectionState: 'connected', tabCount: 0,
    cli: { version: '1.5.235', latest: '1.5.240', onDisk: '1.5.235', autoUpgrade: false, selfUpgrade: 'ready', lastAutoUpgrade: null },
    update: { pending: true, version: '0.5.80', reason: 'recent_activity', canApplyNow: false } })
  const box = p.nodes.get('versionNotices')
  assert.equal(box.hidden, false)
  const texts = box.children.map(b => b.children[0].textContent)
  assert.match(texts[0], /1\.5\.240 is available \(you have 1\.5\.235\)/)
  assert.match(texts[1], /0\.5\.80 is downloaded/)
  p.change({ connected: true, connectionState: 'connected', tabCount: 0 })
  assert.equal(box.hidden, true)
})

test('popup offers site access when it is off and asks Chrome on the button', async () => {
  let granted = false, requested = null
  const permissions = {
    contains: async () => granted,
    request: async (p) => { requested = p; granted = true; return true },
  }
  const { nodes } = popup({ connected: true }, true, false, permissions)
  await new Promise((r) => setImmediate(r))
  assert.equal(nodes.get('siteAccess').hidden, false)
  await nodes.get('siteAccessGrant').listeners.click()
  await new Promise((r) => setImmediate(r))
  assert.deepEqual(requested, SITE_ACCESS)
  assert.equal(nodes.get('siteAccess').hidden, true)
})
