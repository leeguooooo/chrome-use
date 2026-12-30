// Options page for chrome-use.
// Most settings live in chrome.storage.sync; the service worker reads them to decide
// whether to fire connection notifications and whether to draw the agent cursor.
// Opens standalone (file://) too, with a friendly demo state, so the design is
// viewable without the extension context.

import { t, i18nReady, applyI18n } from './i18n.js'
import { SITE_ACCESS } from './site-access.js'
import { MUTE_TASK_TABS } from './agent-tab-audio.js'
import { CLOSE_RESTORED_CHOICE, CLOSE_RESTORED_POLICY, closeRestoredSwitchView } from './restored-groups.js'

await i18nReady;
applyI18n(document)

const DEFAULTS = { ab_stealth: true, ab_notify: false, ab_turn_notify: true, ab_turn_sound: true, ab_cursor: false, ab_idle_detach_secs: 0, ab_work_in: 'tab', [MUTE_TASK_TABS]: true, [CLOSE_RESTORED_CHOICE]: false }
const hasChrome = typeof chrome !== 'undefined' && chrome.storage && chrome.storage.sync

// ---- elements ----
const el = (id) => document.getElementById(id)
const dot = el('dot'), statusLabel = el('statusLabel'), statusSub = el('statusSub'), tabPill = el('tabPill')
const optWorkIn = el('optWorkIn'), optNotify = el('optNotify'), optTurnNotify = el('optTurnNotify'), optTurnSound = el('optTurnSound'), optCursor = el('optCursor'), optIdleSecs = el('optIdleSecs')
const optMuteTaskTabs = el('optMuteTaskTabs')
const optCloseRestored = el('optCloseRestored'), closeRestoredLocked = el('closeRestoredLocked')
// The person's saved choice and the last managed answer the page saw.
let closeRestoredChoice = false
let closeRestoredManaged
const optStealth = el('optStealth'), cursorCard = el('cursorCard'), cursorLocked = el('cursorLocked')
const saved = el('saved')

// ---- settings ----
function loadSettings(cb) {
  if (!hasChrome) { cb({ ...DEFAULTS, ab_notify: true }); return }
  chrome.storage.sync.get(DEFAULTS, (s) => cb(s))
}
function save(patch) {
  if (hasChrome) chrome.storage.sync.set(patch)
  if ('ab_cursor' in patch || 'ab_stealth' in patch) queryStatus()
  flashSaved()
}
let savedTimer
function flashSaved() {
  saved.classList.add('show')
  clearTimeout(savedTimer)
  savedTimer = setTimeout(() => saved.classList.remove('show'), 1400)
}


// The panel preference belongs to this profile, not Chrome Sync.
function followAgentPanel() {
  const key = 'ab_agent_panel'
  const box = el('optAgentPanel'), error = el('agentPanelError')
  const dependent = document.querySelectorAll('[data-panel-only]')
  let confirmed, writing = false, revision = 0
  function render(failed = false) {
    box.disabled = writing || confirmed === undefined
    box.indeterminate = confirmed === undefined
    box.checked = confirmed === true
    error.hidden = !failed
    dependent.forEach(node => { node.hidden = !confirmed })
    if (inspectVisible !== !!confirmed) {
      inspectVisible = !!confirmed
      if (inspectVisible) {
        loadInspect()
        renderBindings()
      } else {
        el('inspectBindings').replaceChildren()
        el('inspectBindingsHint').textContent = t('options_inspect_bindings_loading')
      }
    }
  }
  if (!hasChrome) {
    confirmed = true
    render()
    box.disabled = true
    return
  }
  chrome.storage.onChanged?.addListener((changes, area) => {
    if (area !== 'local' || !changes[key]) return
    revision++
    confirmed = changes[key].newValue !== false
    render()
  })
  chrome.storage.local.get(key, stored => {
    const failed = !!chrome.runtime.lastError || !stored
    if (revision) return // A newer value arrived while loading.
    if (!failed) confirmed = stored[key] !== false
    render(failed)
  })
  box.addEventListener('change', () => {
    const requested = box.checked, start = revision
    writing = box.disabled = true
    saved.classList.remove('show')
    chrome.storage.local.set({ [key]: requested }, () => {
      writing = false
      const failed = !!chrome.runtime.lastError
      if (!failed && revision === start) confirmed = requested
      render(failed)
      if (!failed && confirmed === requested) flashSaved()
    })
  })
}

// ---- connection status ----
function renderStatus(state) {
  // Keep an unconfirmed warning if the worker cannot answer the next query.
  if (Array.isArray(state?.cursorCleanupPending)) {
    el('cursorCleanupWarning').hidden = state.cursorCleanupPending.length === 0
  }
  const connected = !!(state && state.connected)
  dot.classList.remove('on', 'off')
  if (connected) {
    dot.classList.add('on')
    statusLabel.textContent = t('options_status_connected')
    statusSub.textContent = t('options_status_connected_detail')
    const n = state.tabCount | 0
    if (n > 0) { tabPill.textContent = n === 1 ? t('options_tabs_attached_one') : t('options_tabs_attached', n); tabPill.style.display = '' }
    else tabPill.style.display = 'none'
  } else {
    dot.classList.add('off')
    statusLabel.textContent = t('options_status_not_paired')
    statusSub.textContent = t('options_status_not_paired_detail')
    tabPill.style.display = 'none'
  }
}
let statusTimer
function scheduleStatus() {
  clearTimeout(statusTimer)
  statusTimer = setTimeout(queryStatus, 2000)
}
function queryStatus() {
  if (!(hasChrome && chrome.runtime && chrome.runtime.sendMessage)) { renderStatus({ connected: true, tabCount: 13 }); return }
  try {
    chrome.runtime.sendMessage({ type: 'ab-status' }, (resp) => {
      renderStatus(chrome.runtime.lastError ? { connected: false } : resp)
      // Poll while this settings page is open, including before storage has
      // propagated and after worker failures. An empty early reply is not final.
      scheduleStatus()
    })
  } catch { renderStatus({ connected: false }); scheduleStatus() }
}

// ---- wire up ----
el('ver').textContent = hasChrome ? 'v' + chrome.runtime.getManifest().version : 'v—'

loadSettings((s) => {
  optNotify.checked = !!s.ab_notify
  optTurnNotify.checked = s.ab_turn_notify !== false
  optTurnSound.checked = s.ab_turn_sound !== false
  optMuteTaskTabs.checked = s[MUTE_TASK_TABS] !== false
  closeRestoredChoice = s[CLOSE_RESTORED_CHOICE] === true
  renderCloseRestored()
  followCloseRestored()
  optWorkIn.value = s.ab_work_in === 'window' ? 'window' : 'tab'
  optCursor.checked = !!s.ab_cursor
  optStealth.checked = s.ab_stealth !== false
  renderStealth()
  optIdleSecs.value = Number.isFinite(Number(s.ab_idle_detach_secs)) ? Number(s.ab_idle_detach_secs) : 0
})

optNotify.addEventListener('change', () => save({ ab_notify: optNotify.checked }))
optTurnNotify.addEventListener('change', () => save({ ab_turn_notify: optTurnNotify.checked }))
optTurnSound.addEventListener('change', () => save({ ab_turn_sound: optTurnSound.checked }))
optMuteTaskTabs.addEventListener('change', () => save({ [MUTE_TASK_TABS]: optMuteTaskTabs.checked }))
optCloseRestored.addEventListener('change', () => {
  closeRestoredChoice = optCloseRestored.checked
  save({ [CLOSE_RESTORED_CHOICE]: optCloseRestored.checked })
})

// A managed policy that sets closeRestoredAgentTabs decides instead of the
// switch: show its value, and keep the person's choice for when it is removed.
// A policy added, changed or removed while the page is open shows at once, and
// so does a choice saved elsewhere (another options page, Chrome sync).
function renderCloseRestored() {
  const view = closeRestoredSwitchView(closeRestoredManaged, closeRestoredChoice)
  optCloseRestored.checked = view.checked
  optCloseRestored.disabled = view.locked
  closeRestoredLocked.hidden = !view.locked
}
function followCloseRestored() {
  if (!hasChrome) return
  try {
    chrome.storage.managed?.get(CLOSE_RESTORED_POLICY, (managed) => {
      if (chrome.runtime.lastError) return
      closeRestoredManaged = managed
      renderCloseRestored()
    })
    chrome.storage.onChanged.addListener((changes, area) => {
      if (area === 'managed' && CLOSE_RESTORED_POLICY in changes) {
        closeRestoredManaged = { [CLOSE_RESTORED_POLICY]: changes[CLOSE_RESTORED_POLICY].newValue }
      } else if (area === 'sync' && CLOSE_RESTORED_CHOICE in changes) {
        closeRestoredChoice = changes[CLOSE_RESTORED_CHOICE].newValue === true
      } else {
        return
      }
      renderCloseRestored()
    })
  } catch {}
}
optWorkIn.addEventListener('change', () => save({ ab_work_in: optWorkIn.value === 'window' ? 'window' : 'tab' }))
optCursor.addEventListener('change', () => save({ ab_cursor: optCursor.checked }))
optStealth.addEventListener('change', () => { save({ ab_stealth: optStealth.checked }); renderStealth() })

// Under stealth mode the cursor setting is kept but has no effect, so its row
// is greyed out and says why.
function renderStealth() {
  const locked = optStealth.checked
  optCursor.disabled = locked
  cursorCard.classList[locked ? 'add' : 'remove']('locked')
  cursorLocked.style.display = locked ? '' : 'none'
}
optIdleSecs.addEventListener('change', () => {
  const n = Math.max(0, Math.min(3600, Number(optIdleSecs.value) || 0))
  optIdleSecs.value = n
  save({ ab_idle_detach_secs: n })
})

el('copyCmd').addEventListener('click', () => {
  const cmd = el('silentCmd').textContent
  navigator.clipboard?.writeText(cmd).then(() => {
    const b = el('copyCmd'); const label = b.textContent; b.textContent = t('options_copied')
    setTimeout(() => (b.textContent = label), 1300)
  }).catch(() => {})
})

// Open external links (docs / repo / site) in a real tab. Every [data-href]
// anchor is wired the same way.
document.querySelectorAll('[data-href]').forEach((a) => {
  a.addEventListener('click', (e) => {
    e.preventDefault()
    const url = a.dataset.href
    if (hasChrome && chrome.tabs) chrome.tabs.create({ url })
    else window.open(url, '_blank')
  })
})

queryStatus()
setTimeout(queryStatus, 700)

// ---- Inspect & Ask ----
function renderInspectShortcut(shortcut) {
  el('inspectEnableHint').textContent = t('options_inspect_enable_hint', shortcut)
}
renderInspectShortcut('Alt+Shift+C')
const INSPECT_KEY = 'inspectSettings'
const optInspect = el('optInspect'), optInspectEditor = el('optInspectEditor')
function loadInspect() {
  if (!hasChrome) return
  chrome.storage.local.get(INSPECT_KEY, (stored) => {
    const settings = stored?.[INSPECT_KEY] || {}
    optInspect.checked = settings.enabled === true
    optInspectEditor.value = settings.editor || 'vscode'
  })
  chrome.commands?.getAll?.((commands) => {
    const command = (commands || []).find((c) => c.name === 'inspect-element')
    if (command) renderInspectShortcut(command.shortcut || t('options_inspect_shortcut_not_set'))
  })
}
function saveInspect(patch) {
  if (!hasChrome) return
  chrome.storage.local.get(INSPECT_KEY, (stored) => {
    chrome.storage.local.set({ [INSPECT_KEY]: { ...(stored?.[INSPECT_KEY] || {}), ...patch } })
    flashSaved()
  })
}
optInspect?.addEventListener('change', () => saveInspect({ enabled: optInspect.checked }))
optInspectEditor?.addEventListener('change', () => saveInspect({ editor: optInspectEditor.value }))
// Site access (site-access.js): closes a password manager's menu on agent
// tabs, and grants element picking for every http(s) site at once.
const PICK_ALL = SITE_ACCESS
const optPickAll = el('optPickAll')
function loadPickAll() {
  if (!optPickAll || !chrome.permissions?.contains) return
  chrome.permissions.contains(PICK_ALL).then(granted => { optPickAll.checked = granted }).catch(() => {})
}
optPickAll?.addEventListener('change', async () => {
  const want = optPickAll.checked
  try {
    const done = want ? await chrome.permissions.request(PICK_ALL) : await chrome.permissions.remove(PICK_ALL)
    if (done) flashSaved()
  } catch {}
  loadPickAll()
})
chrome.permissions?.onAdded?.addListener(loadPickAll)
chrome.permissions?.onRemoved?.addListener(loadPickAll)
loadPickAll()
el('inspectShortcuts')?.addEventListener('click', (event) => {
  event.preventDefault()
  if (hasChrome) chrome.tabs.create({ url: 'chrome://extensions/shortcuts' })
})
function inspectRequest(operation, params = {}) {
  return new Promise((resolve, reject) => {
    chrome.runtime.sendMessage({ type: 'ab-agent-request', operation, params }, (response) => {
      if (chrome.runtime.lastError) return reject(new Error(chrome.runtime.lastError.message))
      if (!response?.success) return reject(new Error(response?.error || t('options_request_failed')))
      resolve(response.result)
    })
  })
}
function scopeText(origin, pathScope) {
  return origin + (pathScope && pathScope !== '/' ? pathScope : '')
}
function inspectButton(label, onClick) {
  const button = document.createElement('button'); button.className = 'btn'; button.textContent = label
  button.addEventListener('click', async () => { button.disabled = true; try { await onClick() } catch (error) { el('inspectBindingsHint').textContent = error.message } renderBindings() })
  return button
}
// Move a binding to another path of its site (a repository, a section, the
// whole site) in one write; a binding already there is replaced only as shown.
function editScope(text, binding, bindings) {
  const from = binding.pathScope || '/'
  const input = document.createElement('input'); input.value = from; input.setAttribute('aria-label', t('options_inspect_rescope'))
  const hint = document.createElement('div'); hint.className = 'hint'; hint.textContent = t('options_inspect_rescope_hint', binding.origin)
  const save = inspectButton(t('options_inspect_rescope_save'), () => {
    const pathScope = input.value.trim().replace(/(.)\/+$/, '$1') || '/'
    if (pathScope === from) return
    const replaces = bindings.find(b => b.origin === binding.origin && (b.pathScope || '/') === pathScope)?.fingerprint ?? null
    return inspectRequest('inspectProjectBind', { origin: binding.origin, pathScope, root: binding.root, replaces, movesFrom: from })
  })
  const cancel = document.createElement('button'); cancel.className = 'btn'; cancel.textContent = t('options_inspect_rescope_cancel')
  cancel.addEventListener('click', () => renderBindings())
  const editor = document.createElement('div'); editor.className = 'scope-editor'
  editor.append(input, save, cancel, hint)
  text.replaceChildren(text.firstChild, editor)
  input.focus()
}
let inspectVisible = false, bindingsRevision = 0
async function renderBindings() {
  if (!inspectVisible) return
  const revision = ++bindingsRevision
  const hint = el('inspectBindingsHint'), list = el('inspectBindings')
  if (!hasChrome) { hint.textContent = t('options_inspect_bindings_preview'); return }
  try {
    const { bindings, pendingClaims = [] } = await inspectRequest('inspectBindings')
    if (!inspectVisible || revision !== bindingsRevision) return
    list.replaceChildren()
    hint.textContent = bindings.length || pendingClaims.length ? t('options_inspect_bindings_hint') : t('options_inspect_bindings_empty')
    for (const claim of pendingClaims) {
      const row = document.createElement('div'); row.className = 'row'
      const text = document.createElement('div'); text.className = 'grow'
      const name = document.createElement('div'); name.className = 'name'; name.textContent = t('options_inspect_claim_pending', claim.sessionLabel || claim.sessionId, scopeText(claim.origin, claim.pathScope))
      const detail = document.createElement('div'); detail.className = 'hint'
      detail.textContent = claim.affects?.length ? t('options_inspect_claim_replaces', claim.root, claim.affects.map(a => `${a.sessionLabel || a.sessionId} (${scopeText(a.origin, a.pathScope)})`).join(', ')) : claim.root
      text.append(name, detail); row.append(text)
      row.append(inspectButton(t('options_inspect_claim_replace'), () => inspectRequest('inspectClaimDecide', { claimId: claim.claimId, expectedAffects: claim.expectedAffects || [], accept: true })))
      row.append(inspectButton(t('options_inspect_claim_keep'), () => inspectRequest('inspectClaimDecide', { claimId: claim.claimId, expectedAffects: claim.expectedAffects || [], accept: false })))
      list.append(row)
    }
    for (const binding of bindings) {
      const row = document.createElement('div'); row.className = 'row'
      const text = document.createElement('div'); text.className = 'grow'
      const name = document.createElement('div'); name.className = 'name'; name.textContent = scopeText(binding.origin, binding.pathScope)
      const detail = document.createElement('div'); detail.className = 'hint'
      const consents = Object.entries(binding.consents || {}).filter(([, v]) => v).map(([k]) => k === 'plugin' ? t('options_inspect_consent_dev') : t('options_inspect_consent_test'))
      detail.textContent = [binding.root, binding.sessionId ? binding.sessionLabel : t('options_inspect_binding_project_only'), binding.source === 'linked' ? t('options_inspect_binding_linked') : '', consents.length ? t('options_inspect_binding_consented', consents.join(', ')) : ''].filter(Boolean).join(' · ')
      text.append(name, detail); row.append(text)
      for (const kind of ['plugin', 'testEnv']) {
        if (!binding.consents?.[kind]) continue
        row.append(inspectButton(kind === 'plugin' ? t('options_inspect_revoke_dev') : t('options_inspect_revoke_test'), () => inspectRequest('inspectConsent', { origin: binding.origin, ...(binding.pathScope ? { pathScope: binding.pathScope } : {}), kind, granted: false })))
      }
      const rescope = document.createElement('button'); rescope.className = 'btn'; rescope.textContent = t('options_inspect_rescope')
      rescope.addEventListener('click', () => editScope(text, binding, bindings))
      row.append(rescope)
      row.append(inspectButton(t('options_inspect_unbind'), () => inspectRequest('inspectUnbind', { origin: binding.origin, ...(binding.pathScope ? { pathScope: binding.pathScope } : {}) })))
      list.append(row)
    }
  } catch (error) {
    if (!inspectVisible || revision !== bindingsRevision) return
    hint.textContent = t('options_inspect_bindings_unavailable', error.message)
  }
}
followAgentPanel()
