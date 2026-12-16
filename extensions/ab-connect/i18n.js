// User-visible text lives in _locales/<lang>/messages.json. chrome.i18n picks
// the file for Chrome's UI language and falls back to English ("en"). When it
// has no text for a key (a stale message cache after an unpacked reload, a
// key Chrome has not picked up), the bundled English file answers instead, so
// a raw key never reaches the UI.
let fallback = null;

/** Expand a messages.json entry the way chrome.i18n.getMessage does: $NAME$
 *  placeholders to their content, then $1..$9 and $$. */
export function expandMessage(entry, substitutions = []) {
  const values = [].concat(substitutions ?? []).map(String);
  const placeholders = Object.fromEntries(Object.entries(entry.placeholders || {}).map(([name, value]) => [name.toLowerCase(), value.content]));
  const expanded = String(entry.message).replace(/\$([A-Za-z0-9_@]+)\$/g, (whole, name) => placeholders[name.toLowerCase()] ?? whole);
  return expanded.replace(/\$(\$|[1-9])/g, (whole, which) => which === '$' ? '$' : values[Number(which) - 1] ?? '');
}

/** Use `messages` (the parsed English messages.json) as the fallback. */
export function setFallbackMessages(messages) { fallback = messages && typeof messages === 'object' ? messages : null; }

function loadFallback() {
  try {
    const url = globalThis.chrome?.runtime?.getURL?.('_locales/en/messages.json');
    if (!url || typeof globalThis.fetch !== 'function') return Promise.resolve();
    return globalThis.fetch(url).then(response => response.json()).then(setFallbackMessages).catch(() => {});
  } catch { return Promise.resolve(); }
}
/** Resolves once the English fallback is loaded (or could not be). Pages
 *  await it before their first render. */
export const languages = {
  en: 'English', zh_CN: '简体中文', zh_TW: '繁體中文', ja: '日本語', ko: '한국어',
  es: 'Español', pt_BR: 'Português (Brasil)', de: 'Deutsch', fr: 'Français',
  ru: 'Русский', it: 'Italiano', id: 'Bahasa Indonesia',
};
export function resolveLocale(tag) {
  const code = String(tag).replaceAll('_', '-').toLowerCase();
  const base = code.split('-')[0];
  if (base === 'zh') return /-(tw|hk|mo|hant)\b/.test(code) ? 'zh_TW' : 'zh_CN';
  if (base === 'pt') return 'pt_BR';
  return Object.hasOwn(languages, base) ? base : 'en';
}
export let preference = 'auto';
let locale, catalog, revision = 0;
async function loadLanguage() {
  const ticket = ++revision;
  const api = globalThis.chrome;
  if (!api?.storage?.local?.get || !api.runtime?.getURL) return;
  try {
    const { ab_panel_language: value } = await api.storage.local.get('ab_panel_language');
    const choice = Object.hasOwn(languages, value) ? value : 'auto';
    const code = choice === 'auto' ? resolveLocale(api.i18n.getUILanguage()) : choice;
    const messages = code === 'en' ? fallback :
      await (await fetch(api.runtime.getURL('_locales/' + code + '/messages.json'))).json();
    if (revision === ticket) { preference = choice; locale = code; catalog = messages; }
  } catch { /* Chrome's native lookup remains available. */ }
}
export const i18nReady = loadFallback().then(loadLanguage);
if (typeof document === 'undefined') globalThis.chrome?.storage?.onChanged?.addListener?.((changes, area) => {
  if (area === 'local' && changes.ab_panel_language) void loadLanguage();
});

function lookup(key, substitutions) {
  if (catalog) {
    const entry = catalog[key] || fallback?.[key];
    return entry ? expandMessage(entry, substitutions) : '';
  }
  const i18n = globalThis.chrome?.i18n;
  const text = i18n?.getMessage && i18n.getMessage(key, substitutions.map(String));
  if (text) return text;
  const entry = fallback?.[key];
  return entry ? expandMessage(entry, substitutions) : '';
}

export function t(key, ...substitutions) {
  return lookup(key, substitutions) || key;
}

// A label table whose values are looked up when read, so modules can declare
// it at import time before chrome.i18n (or a test stub) is available.
export function messageMap(keys) {
  const map = {};
  for (const [name, key] of Object.entries(keys)) Object.defineProperty(map, name, { get: () => t(key), enumerable: true });
  return map;
}

const attributes = [['data-i18n-prompt', 'data-prompt'], ['data-i18n', null], ['data-i18n-title', 'title'], ['data-i18n-placeholder', 'placeholder'], ['data-i18n-aria-label', 'aria-label']];

// Fill static page text from data-i18n* attributes: data-i18n sets the text
// content, the others set the named attribute. Without a message (a page
// opened outside the extension) the English written in the HTML stays.
export function applyI18n(root = globalThis.document) {
  const language = locale?.replace('_', '-') || globalThis.chrome?.i18n?.getUILanguage?.();
  if (language && root?.documentElement) root.documentElement.lang = language;
  for (const [data, attribute] of attributes) {
    for (const element of root?.querySelectorAll?.(`[${data}]`) || []) {
      const text = lookup(element.getAttribute(data), []);
      if (!text) continue;
      if (attribute) element.setAttribute(attribute, text);
      else element.textContent = text;
    }
  }
}
