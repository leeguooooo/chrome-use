// chrome_use_plan (cli/src/mcp.rs): before a long multi-site task the agent
// shows its plan. The call needs the user's approval like any tool in a
// conversation that asks first, so the panel renders that approval request
// as a plan card: the sites, the steps, Approve / Reject with a reason.
//
// Extension pages only. Nothing here is ever put into a web page.

export const PLAN_TOOL = 'chrome_use_plan';
const MAX_ITEMS = 20, MAX_CHARS = 300;

function list(value) {
  return Array.isArray(value)
    ? value.filter(item => typeof item === 'string' && item.trim()).slice(0, MAX_ITEMS).map(item => item.trim().slice(0, MAX_CHARS))
    : [];
}

/**
 * The plan an approval request carries, or null. Claude Code asks with
 * `can_use_tool`; Codex with an MCP tool-call elicitation that names the tool
 * only in its message.
 */
export function planOf(method, params) {
  let input = null, agent = null;
  if (method === 'can_use_tool' && params?.tool_name === `mcp__chrome_use__${PLAN_TOOL}`) { input = params.input; agent = 'claude'; }
  else if (method === 'mcpServer/elicitation/request' && params?.serverName === 'chrome_use' && params?._meta?.codex_approval_kind === 'mcp_tool_call'
    && String(params.message || '').includes(`"${PLAN_TOOL}"`) && params.requestedSchema?.type === 'object'
    && Object.keys(params.requestedSchema?.properties || {}).length === 0) { input = params._meta.tool_params; agent = 'codex'; }
  if (!input || typeof input !== 'object') return null;
  const steps = list(input.steps), sites = list(input.sites);
  return steps.length ? { agent, steps, sites } : null;
}

/**
 * What to send for an answer. `respond(result, decision)` is the panel's
 * bound reply: `decision` for this CLI, `result` for an older one.
 * Codex's decline carries no text, so its reason stays in the panel.
 */
export function planAnswer(plan, params, approve, reason = '') {
  const why = String(reason || '').trim().slice(0, 400);
  if (plan.agent === 'codex') return approve ? [{ action: 'accept', content: {} }, 'accept'] : [{ action: 'decline', content: null }, 'decline'];
  if (approve) return [{ behavior: 'allow', updatedInput: params.input || {} }, 'allow'];
  return why ? [{ behavior: 'deny', message: `User declined: ${why}` }, { deny: why }] : [{ behavior: 'deny', message: 'User declined' }, 'deny'];
}

/** The card body: sites, then the numbered steps. */
export function planNodes(doc, plan, t) {
  const nodes = [];
  const detail = doc.createElement('p'); detail.textContent = t('panel_plan_detail'); nodes.push(detail);
  if (plan.sites.length) { const sites = doc.createElement('p'); sites.className = 'plan-sites'; sites.textContent = t('panel_plan_sites', plan.sites.join(', ')); nodes.push(sites); }
  const steps = doc.createElement('ol'); steps.className = 'plan-steps';
  for (const step of plan.steps) { const item = doc.createElement('li'); item.textContent = step; steps.append(item); }
  nodes.push(steps);
  return nodes;
}
