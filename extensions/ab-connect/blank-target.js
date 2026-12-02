// A short-lived, one-use recovery for a background tab created by this relay.
// Creation is never inferred from storage or a target recovered after a worker restart.
import { readTargetRegistry } from './tab-presence.js';
import { isRelayTimeoutError } from './relay-timeout.js';

const blank = url => url === '' || url === 'about:blank';
const refused = reason => new Error('blank_target_recovery_refused: ' + reason);

export function createBlankTargetRecovery() {
  const created = new Map();
  return {
    remember(id, agentSession) {
      const record = { agentSession, expires: Date.now() + 30_000, stalled: false };
      created.set(id, record);
      setTimeout(() => { if (created.get(id) === record) created.delete(id); }, 30_000);
      return record;
    },
    forget(tabId) { created.delete(tabId); },
    navigated(tabId, url) { if (!blank(url)) created.delete(tabId); },

    async pageEnable(id, agentSession, send) {
      const record = created.get(id);
      if (!record || record.agentSession !== agentSession) return send();
      try {
        const reply = await send();
        if (created.get(id) === record) created.delete(id);
        return reply;
      } catch (error) {
        record.stalled = isRelayTimeoutError(error);
        if (!record.stalled && created.get(id) === record) created.delete(id);
        throw error;
      }
    },

    async initialize(params, sessionId, agentSession, deps) {
      const { targetId, chromeTabId: id, deadlineMs } = params ?? {};
      const record = created.get(id);
      if (!record || record.agentSession !== agentSession || record.targetId !== targetId || !Number.isSafeInteger(id) ||
          sessionId !== 'cb-tab-' + id || typeof targetId !== 'string' || !targetId)
        throw refused('the caller did not create this background tab and target');
      if (!record.stalled) throw refused('the initial Page.enable has not timed out');
      if (!Number.isSafeInteger(deadlineMs) || deadlineMs > Date.now() + 2000)
        throw refused('a bounded initialization deadline is required');

      const check = () => {
        if (Date.now() >= Math.min(deadlineMs, record.expires)) throw refused('the initialization deadline expired');
        if (created.get(id) !== record || !deps.bound(id, targetId, sessionId, agentSession))
          throw refused('the attachment or tab authority changed');
      };
      check();
      const registry = await readTargetRegistry(deps.getTargets);
      const target = registry.ok && registry.byId.get(targetId);
      if (!target || target.tabId !== id || target.type !== 'page' || target.attached !== true || !blank(target.url))
        throw refused('Chrome did not confirm the attached blank page target');

      const tab = await deps.getTab(id);
      if (tab?.id !== id || tab.active !== false || tab.discarded !== false || tab.frozen !== false ||
          !blank(tab.url) || (tab.pendingUrl !== undefined && !blank(tab.pendingUrl)))
        throw refused('the tab is no longer an inactive, loaded blank tab');

      // No await between the final local checks and dispatch. Chrome does not
      // offer a conditional tabs.update; events delivered during either read
      // invalidate this exact creation record, even if the tab looks blank again.
      check();
      created.delete(id);
      return deps.initializeTab(id);
    },
  };
}
