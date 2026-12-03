import assert from 'node:assert/strict';
import test from 'node:test';
import { planOf, planAnswer, planNodes } from './plan-card.js';

const claude = { tool_name: 'mcp__chrome_use__chrome_use_plan', input: { steps: ['Open the cart', ' ', 'Compare'], sites: ['a.example', 'b.example'] } };
const codex = { serverName: 'chrome_use', mode: 'form', message: 'Allow the chrome_use MCP server to run tool "chrome_use_plan"?', _meta: { codex_approval_kind: 'mcp_tool_call', tool_params: { steps: ['Open'], sites: ['a.example'] } }, requestedSchema: { type: 'object', properties: {} } };

test('plans are read from Claude and Codex approval requests only', () => {
  assert.deepEqual(planOf('can_use_tool', claude), { agent: 'claude', steps: ['Open the cart', 'Compare'], sites: ['a.example', 'b.example'] });
  assert.deepEqual(planOf('mcpServer/elicitation/request', codex), { agent: 'codex', steps: ['Open'], sites: ['a.example'] });
  assert.equal(planOf('can_use_tool', { ...claude, tool_name: 'mcp__chrome_use__chrome_use_open' }), null);
  assert.equal(planOf('mcpServer/elicitation/request', { ...codex, message: 'run tool "chrome_use_open"?' }), null);
  assert.equal(planOf('mcpServer/elicitation/request', { ...codex, requestedSchema: { type: 'object', properties: { x: {} } } }), null);
  assert.equal(planOf('can_use_tool', { ...claude, input: { steps: [], sites: [] } }), null);
});

test('approve and reject build the bound reply; a Claude reason goes with it', () => {
  const plan = planOf('can_use_tool', claude);
  assert.deepEqual(planAnswer(plan, claude, true), [{ behavior: 'allow', updatedInput: claude.input }, 'allow']);
  assert.deepEqual(planAnswer(plan, claude, false, ' too many sites '), [{ behavior: 'deny', message: 'User declined: too many sites' }, { deny: 'too many sites' }]);
  assert.deepEqual(planAnswer(plan, claude, false), [{ behavior: 'deny', message: 'User declined' }, 'deny']);
  const other = planOf('mcpServer/elicitation/request', codex);
  assert.deepEqual(planAnswer(other, codex, true), [{ action: 'accept', content: {} }, 'accept']);
  assert.deepEqual(planAnswer(other, codex, false, 'no'), [{ action: 'decline', content: null }, 'decline']);
});

test('lists are capped like the tool schema', () => {
  const many = { ...claude, input: { steps: Array.from({ length: 30 }, (_, i) => `s${i}`.padEnd(400, 'x')), sites: ['a.example'] } };
  const plan = planOf('can_use_tool', many);
  assert.equal(plan.steps.length, 12); assert.equal(plan.steps[0].length, 150);
});

test('the card lists the sites and numbers the steps', () => {
  const doc = { createElement: tag => ({ tag, children: [], append(...n) { this.children.push(...n); } }) };
  const nodes = planNodes(doc, planOf('can_use_tool', claude), (key, value) => value ? `${key}:${value}` : key);
  assert.equal(nodes[1].textContent, 'panel_plan_sites:a.example, b.example');
  assert.deepEqual(nodes[2].children.map(item => item.textContent), ['Open the cart', 'Compare']);
});
