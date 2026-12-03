import assert from 'node:assert/strict';
import test from 'node:test';
import { keyOf, keyHint, keyTarget, markKey, installApprovalKeys, ownsKeys } from './approval-keys.js';

class Node {
  constructor(tagName = 'DIV') { this.tagName = tagName; this.children = []; this.dataset = {}; this.hidden = false; this.disabled = false; this.attrs = {}; this.clicks = 0; }
  append(...nodes) { for (const node of nodes) { node.parentElement = this; this.children.push(node); } }
  setAttribute(name, value) { this.attrs[name] = value; }
  getAttribute(name) { return this.attrs[name] ?? null; }
  querySelectorAll(tag) { return this.children.flatMap(node => [...(node.tagName === tag.toUpperCase() ? [node] : []), ...node.querySelectorAll(tag)]); }
  click() { this.clicks++; }
}
const card = (...keys) => { const c = new Node('SECTION'); for (const key of keys) { const b = new Node('BUTTON'); if (key) markKey(b, key, false); c.append(b); } return c; };
const root = (...cards) => { const r = new Node('SECTION'); r.append(...cards); return r; };

test('keys map to choices; composing, repeats and other modifiers are ignored', () => {
  assert.equal(keyOf({ key: 'Enter' }), 'enter');
  assert.equal(keyOf({ key: 'Enter', metaKey: true }), 'modEnter');
  assert.equal(keyOf({ key: 'Enter', ctrlKey: true }), 'modEnter');
  assert.equal(keyOf({ key: 'Escape' }), 'escape');
  for (const event of [{ key: 'Enter', isComposing: true }, { key: 'Enter', repeat: true }, { key: 'Enter', shiftKey: true }, { key: 'Enter', altKey: true }, { key: 'Enter', defaultPrevented: true }, { key: 'a' }]) assert.equal(keyOf(event), null);
  assert.equal(keyHint('modEnter', true), '⌘↵');
  assert.equal(keyHint('modEnter', false), 'Ctrl+↵');
});

test('the first card still waiting answers, and only with its own keys', () => {
  const done = card('enter', 'escape'); for (const b of done.children) b.disabled = true;
  const active = card('enter', 'modEnter', 'escape'), later = card('enter');
  const roots = [root(), root(done, active, later)];
  assert.equal(keyTarget(roots, 'enter', null), active.children[0]);
  assert.equal(keyTarget(roots, 'modEnter', null), active.children[1]);
  assert.equal(keyTarget(roots, 'escape', null), active.children[2]);
  // A question card has no shortcut: Enter does not skip to the next card.
  const question = card(null);
  assert.equal(keyTarget([root(question, later)], 'enter', null), null);
});

test('typing, controls and menus keep their keys', () => {
  const roots = [root(card('enter', 'escape'))];
  const field = new Node('TEXTAREA'), inMenu = new Node('BUTTON'), menu = new Node('DIV');
  menu.setAttribute('role', 'menu'); menu.append(inMenu);
  assert.equal(ownsKeys(field), true);
  assert.equal(keyTarget(roots, 'enter', field), null);
  assert.equal(keyTarget(roots, 'escape', inMenu), null);
  // A focused control elsewhere keeps Enter and Esc; one inside the card hands Esc over.
  assert.equal(keyTarget(roots, 'enter', new Node('BUTTON')), null);
  assert.equal(keyTarget(roots, 'escape', new Node('BUTTON')), null);
  const active = roots[0].children[0]; active.contains = node => active.children.includes(node);
  assert.equal(keyTarget(roots, 'escape', active.children[0]), active.children[1]);
  assert.equal(keyTarget(roots, 'enter', active.children[1]), null);
  assert.ok(keyTarget(roots, 'enter', new Node('BODY')));
  // Nothing answers while the card's view is hidden.
  const hiddenView = root(card('enter')); hiddenView.closest = () => ({});
  assert.equal(keyTarget([hiddenView], 'enter', new Node('BODY')), null);
});

test('the installed handler clicks the button and consumes the key', () => {
  const listeners = {}; const doc = { addEventListener(type, fn) { listeners[type] = fn; }, removeEventListener(type) { delete listeners[type]; } };
  const c = card('enter', 'escape'); const remove = installApprovalKeys(doc, () => [root(c)]);
  let prevented = false;
  listeners.keydown({ key: 'Escape', target: new Node('BODY'), preventDefault() { prevented = true; } });
  assert.equal(c.children[1].clicks, 1); assert.equal(prevented, true);
  remove(); assert.equal(listeners.keydown, undefined);
});
