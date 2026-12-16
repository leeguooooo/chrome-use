import { readFileSync, readdirSync } from 'node:fs';
import assert from 'node:assert/strict';
import { languages } from '../extensions/ab-connect/i18n.js';

const root = new URL('../extensions/ab-connect/_locales/', import.meta.url);
const read = code => JSON.parse(readFileSync(new URL(code + '/messages.json', root), 'utf8'));
const en = read('en');
const slots = entry => Object.entries(entry.placeholders || {}).map(([k, v]) => k.toLowerCase() + '=' + v.content).sort();
const names = entry => [...entry.message.matchAll(/\$([a-z0-9_@]+)\$/gi)].map(m => m[1].toLowerCase()).sort();
const codes = Object.keys(languages).sort();
assert.deepEqual(readdirSync(root, { withFileTypes: true }).filter(d => d.isDirectory()).map(d => d.name).sort(), codes);
for (const code of codes) {
  const messages = read(code);
  assert.deepEqual(Object.keys(messages).sort(), Object.keys(en).sort(), code);
  assert.ok(messages.ext_description.message.length <= 132, code);
  for (const [key, entry] of Object.entries(messages)) {
    const label = code + '/' + key;
    assert.ok(typeof entry.message === 'string' && entry.message.trim(), label);
    assert.doesNotMatch(entry.message, /ZX\d+Q|\uFFFD/i, label);
    assert.deepEqual(slots(entry), slots(en[key]), label);
    assert.deepEqual(names(entry), names(en[key]), label);
  }
}
console.log(codes.length + ' locales checked, ' + Object.keys(en).length + ' messages each');
