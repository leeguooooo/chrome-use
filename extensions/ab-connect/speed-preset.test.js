import assert from 'node:assert/strict';
import test from 'node:test';
import { speedOf, hasSpeed, speedEffort, speedModel } from './speed-preset.js';

test('Fast is the default and asks for low effort from Codex and Claude Code', () => {
  assert.equal(speedOf(undefined), 'fast');
  assert.equal(speedOf('thorough'), 'thorough');
  assert.equal(speedEffort('codex', 'fast'), 'low');
  assert.equal(speedEffort('claude', undefined), 'low');
  assert.equal(speedEffort('codex', 'thorough'), '');
  assert.equal(speedEffort('opencode', 'fast'), '');
  assert.equal(hasSpeed('pi'), false);
});

test('Fast picks Sonnet for Claude Code only from the CLI menu', () => {
  const menu = [{ id: 'default' }, { id: 'opus' }, { id: 'sonnet[1m]' }, { id: 'sonnet' }];
  assert.equal(speedModel('claude', 'fast', menu), 'sonnet');
  assert.equal(speedModel('claude', 'fast', [{ id: 'sonnet[1m]' }, { id: 'claude-sonnet-5-5' }]), 'claude-sonnet-5-5');
  assert.equal(speedModel('claude', 'fast', []), '');
  assert.equal(speedModel('claude', 'thorough', menu), '');
  assert.equal(speedModel('codex', 'fast', menu), '');
});
