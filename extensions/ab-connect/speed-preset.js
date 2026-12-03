// The Fast / Thorough choice for a new side-panel conversation. Most of the
// wait before the first words is the model thinking, so Fast asks for low
// reasoning effort (and, for Claude Code, a Sonnet model unless the user chose
// one). It only fills defaults: an effort or model the user picked wins, and
// existing conversations keep the options they were created with.

export const SPEED_KEY = 'ab_panel_speed';
export const SPEEDS = ['fast', 'thorough'];
const FAST_EFFORT = { codex: 'low', claude: 'low' };

export function speedOf(value) { return value === 'thorough' ? 'thorough' : 'fast'; }

/** Whether the agent has a speed choice at all. */
export function hasSpeed(agentId) { return agentId in FAST_EFFORT; }

/** The effort a new conversation starts with: '' is the CLI default. */
export function speedEffort(agentId, speed) {
  return speedOf(speed) === 'fast' ? FAST_EFFORT[agentId] || '' : '';
}

/**
 * The model Fast picks for Claude Code from the CLI's own menu (`sonnet`
 * when it lists the alias, else its first plain Sonnet entry), or '' to keep
 * the CLI default. Never a model the CLI did not offer.
 */
export function speedModel(agentId, speed, models = []) {
  if (speedOf(speed) !== 'fast' || agentId !== 'claude') return '';
  const ids = models.map(model => String(model?.id || '')).filter(Boolean);
  return ids.find(id => id === 'sonnet') || ids.find(id => /sonnet/i.test(id) && !/\[/.test(id)) || '';
}
