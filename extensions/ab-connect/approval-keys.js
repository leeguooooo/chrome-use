// Keyboard answers for the pending approval card in the side panel: Enter
// allows once, Cmd/Ctrl+Enter takes the broadest allow the card offers, Esc
// declines. Buttons opt in with `markKey`, so a card that offers no safe
// shortcut (a question, a request carrying page text) simply has none.
//
// Extension pages only. Nothing here is ever put into a web page.

export const KEYS = ['enter', 'modEnter', 'escape'];

export function isMac(nav = globalThis.navigator) {
  const platform = nav?.userAgentData?.platform || nav?.platform || '';
  return /mac/i.test(platform);
}

/** The hint shown on a button for `key`. */
export function keyHint(key, mac = isMac()) {
  if (key === 'enter') return '↵';
  if (key === 'modEnter') return mac ? '⌘↵' : 'Ctrl+↵';
  if (key === 'escape') return 'Esc';
  return '';
}

/** Mark `button` as the answer to `key` and show the hint on it. */
export function markKey(button, key, mac = isMac()) {
  if (!KEYS.includes(key)) return button;
  button.dataset.key = key;
  button.dataset.keyHint = keyHint(key, mac);
  button.setAttribute?.('aria-keyshortcuts', key === 'enter' ? 'Enter' : key === 'escape' ? 'Escape' : mac ? 'Meta+Enter' : 'Control+Enter');
  return button;
}

/** Which card key an event is, or null. */
export function keyOf(event) {
  if (!event || event.isComposing || event.repeat || event.defaultPrevented || event.altKey || event.shiftKey) return null;
  if (event.key === 'Escape') return event.ctrlKey || event.metaKey ? null : 'escape';
  if (event.key !== 'Enter') return null;
  return event.ctrlKey || event.metaKey ? 'modEnter' : 'enter';
}

const TYPING = new Set(['INPUT', 'TEXTAREA', 'SELECT']);
const ACTIVE = new Set(['BUTTON', 'A', 'SUMMARY', 'OPTION']);

/** Whether focus is somewhere the key belongs to (a field, a control, a menu). */
export function ownsKeys(target) {
  for (let node = target; node && node.tagName; node = node.parentElement) {
    if (TYPING.has(node.tagName) || node.isContentEditable) return true;
    const role = node.getAttribute?.('role');
    if (role === 'menu' || role === 'listbox' || role === 'dialog' || role === 'textbox') return true;
  }
  return false;
}

/**
 * The button `key` answers, on the first card (in `roots` order) that still
 * takes an answer. `target` is the focused element.
 */
export function keyTarget(roots, key, target) {
  if (!key || ownsKeys(target)) return null;
  for (const root of roots) {
    // A card the user cannot see (its view or a parent is hidden) never answers.
    if (!root || root.hidden || root.closest?.('[hidden]')) continue;
    for (const card of root.children || []) {
      if (card.hidden) continue;
      // Focus on another control keeps its keys (Enter presses it, Esc closes its menu);
      // only a control inside this card hands them over.
      if (target?.tagName && ACTIVE.has(target.tagName) && !(key === 'escape' && card.contains?.(target))) return null;
      // The first card still waiting is the active one, shortcuts or not.
      const buttons = [...(card.querySelectorAll?.('button') || [])].filter(button => !button.disabled && !button.hidden);
      if (!buttons.length) continue;
      return buttons.find(button => button.dataset?.key === key) || null;
    }
  }
  return null;
}

/** Answer the active card from the keyboard. Returns the remover. */
export function installApprovalKeys(doc, roots) {
  const onKey = event => {
    const button = keyTarget(typeof roots === 'function' ? roots() : roots, keyOf(event), event.target);
    if (!button) return;
    event.preventDefault?.();
    button.click();
  };
  doc.addEventListener?.('keydown', onKey);
  return () => doc.removeEventListener?.('keydown', onKey);
}
