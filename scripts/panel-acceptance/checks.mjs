// The live checks of plan 14.2 (1-20) plus the real-backend runs. Each
// run(h, ev) asserts and fills ev with the evidence results.json keeps.
// A check returns {status: 'partial', note} when part of it cannot be run on
// this build (the note says which part and why); anything else is pass/fail.
import fs from 'node:fs';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import { pdfBody } from './site/server.mjs';
import { Service } from './lib.mjs';

const expectPredicate = a => [a.not ? 'not' : null, a.kind, a.selector, a.state, a.attr, a.op, a.count, a.predicate, a.expected, a.filter, a.method, a.status, a.type, a.requestCount].filter(v => v != null).join(' ');
const turnOf = (h, events, messageId) => ({
  end: h.one(events, 'turnEnded', d => d.messageId === messageId)?.data,
  final: h.finalAssessment(events, messageId),
  actions: h.actions(events, messageId),
  stalls: events.filter(e => e.kind === 'progressStalled' && e.data.messageId === messageId).map(e => e.data),
});
const brief = a => ({ actionId: a.actionId, tool: a.admitted?.tool, outcome: a.target?.outcome, errorCode: a.target?.errorCode, verdict: a.observed?.verdict, basis: a.observed?.basis, possiblyExecuted: a.observed?.possiblyExecuted, afterStop: a.target?.afterStop, afterTurnEnd: a.target?.afterTurnEnd, lateReported: a.target?.lateReported, before: a.target?.observed?.before && { url: a.target.observed.before.url, provenance: a.target.observed.before.provenance }, after: a.target?.observed?.after && { url: a.target.observed.after.url, chromeTabId: a.target.observed.after.chromeTabId, provenance: a.target.observed.after.provenance }, requested: a.target?.requested, detail: a.observed?.detail });
// Map-aware structural dump of a PanelTimeline for deep comparison.
const plain = v => v instanceof Map ? [...v.entries()].map(([k, x]) => [k, plain(x)]) : Array.isArray(v) ? v.map(plain) : v && typeof v === 'object' ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, plain(x)])) : v;
const outputsOf = (events, messageId) => events.filter(e => e.kind === 'actionAdmitted' && e.data.messageId === messageId).flatMap(e => (e.data.outputs || []).map(o => ({ data: { ...o, messageId, actionId: e.data.actionId } })));
const artifactEvents = (events, artifactId) => events.filter(e => e.data?.artifactId === artifactId).map(e => ({ kind: e.kind, sequence: e.sequence, state: e.data.state, reason: e.data.reason, mime: e.data.mime, bytes: e.data.bytes, digest: e.data.digest, typeMatches: e.data.typeMatches, detectedBy: e.data.detectedBy, messageId: e.data.messageId }));

export const checks = [
  {
    id: 1, name: 'Tool failure then recovery', timeout: 180,
    async run(h, ev) {
      const conv = await h.create('codex');
      const expectArgs = { kind: 'text', selector: '#status', predicate: 'contains', expected: 'Draft saved' };
      const text = h.scenario('c1', { steps: [
        { say: 'Opening the form.', role: 'commentary' },
        { tool: 'chrome_use_open', args: { url: h.site('/form') } },
        { tool: 'chrome_use_fill', args: { selector: '#name', value: 'Alice' } },
        { tool: 'chrome_use_click', args: { selector: '#does-not-exist', timeoutMs: 3000 }, save: 'bad' },
        { tool: 'chrome_use_click', args: { selector: '#save-ok', observe: true }, save: 'good' },
        { tool: 'chrome_use_expect', args: expectArgs, save: 'e1' },
        { assess: { status: 'complete', requirements: [{ text: 'Save the draft', status: 'met', check: { kind: 'expect', predicate: expectPredicate(expectArgs), evidence: '${e1.actionId}' } }] } },
        { say: 'Saved the draft after the first selector failed.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.actions = t.actions.map(brief);
      ev.turnEnded = t.end; ev.assessment = t.final;
      const tools = h.kinds(events, 'tool').filter(e => e.data.completed);
      ev.toolSteps = tools.map(e => ({ toolCallId: e.data.toolCallId, actionIds: e.data.actionIds }));
      const failedClick = t.actions.find(a => a.admitted?.tool === 'chrome_use_click' && a.observed?.verdict === 'failed');
      h.assert.ok(failedClick, 'the failing click is journaled with a failed verdict');
      h.assert.ok(tools.some(e => e.data.actionIds?.includes(failedClick.actionId)), 'the failed step is linked to its action');
      h.assert.ok(t.actions.filter(a => a.observed?.verdict === 'failed').length === 1, 'only the bad click failed');
      h.assert.equal(t.end.outcome, 'completed');
      h.assert.equal(t.final.status, 'checksPassed', 'one requirement checked by a matching expect');
      ev.panel = await h.screenshot('check1', conv.id);
      // The folded step group names the failed step (plan 9.2.3).
      h.panelCheck(ev, /1 failed: Browser · click/i.test(ev.panel.transcript), 'the folded step group names the failed step');
      h.panelCheck(ev, /Agent's browser checks passed/.test(ev.panel.transcript) && /Completed/.test(ev.panel.transcript), 'badge and outcome line');
      h.state.c1 = { conv, messageId };
    },
  },
  {
    id: 2, name: 'Empty answer', timeout: 120,
    async run(h, ev) {
      const conv = await h.create('codex');
      const text = h.scenario('c2', { steps: [{ tool: 'chrome_use_open', args: { url: h.site('/a') } }, { tool: 'chrome_use_read', args: {} }] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.turnEnded = t.end; ev.assessment = t.final;
      h.assert.equal(t.end.outcome, 'completed');
      h.assert.equal(t.end.emptyAnswer, true);
      h.assert.equal(t.final.source, 'host');
      h.assert.equal(t.final.status, 'notChecked');
      // open + read only: no assessment is owed, so none is missing.
      h.assert.equal(t.final.reason, 'readOnly');
      ev.panel = await h.screenshot('check2', conv.id);
      h.panelCheck(ev, /no answer text/i.test(ev.panel.text), 'panel shows /no answer text/i');
    },
  },
  {
    id: 3, name: 'Partial completion', timeout: 120,
    async run(h, ev) {
      const conv = await h.create('codex');
      const e1 = { kind: 'text', selector: '#title', predicate: 'contains', expected: 'Page A' };
      const e2 = { kind: 'text', selector: '#title', predicate: 'contains', expected: 'Page' };
      const text = h.scenario('c3', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/a') } },
        { tool: 'chrome_use_expect', args: e1, save: 'e1' },
        { tool: 'chrome_use_expect', args: e2, save: 'e2' },
        { assess: { status: 'complete', reason: 'done', requirements: [
          { text: 'Open page A', status: 'met', check: { kind: 'expect', predicate: expectPredicate(e1), evidence: '${e1.actionId}' } },
          { text: 'Place the order', status: 'met' },
          { text: 'Totals equal 42', status: 'met', check: { kind: 'expect', predicate: 'text #total contains 42', evidence: '${e2.actionId}' } },
        ] } },
        { say: 'Done.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.assessment = t.final;
      h.assert.equal(t.final.status, 'someChecksPassed');
      h.assert.equal(t.final.declaredStatus, 'complete');
      // Requirement 3 cites a confirmed check of something else (#title, not
      // #total = 42): an unrelated check never satisfies a requirement.
      h.assert.deepEqual(t.final.requirements.map(r => r.computed), ['checked', 'claimed', 'claimed']);
      h.assert.equal(t.final.requirements[2].because, 'the cited check records something else');
      h.assert.ok(t.final.downgradedBecause.length >= 1, 'the done declaration is downgraded with reasons');
      ev.panel = await h.screenshot('check3', conv.id);
      h.panelCheck(ev, /Some checks passed/.test(ev.panel.text), 'panel shows /Some checks passed/');
      h.panelCheck(ev, !/Verified/.test(ev.panel.text), 'badge never says Verified');
    },
  },
  {
    id: 4, name: 'A, B, C pages', timeout: 240,
    async run(h, ev) {
      const A = await h.openTab(h.site('/a'));
      const C = await h.openTab(h.site('/c'));
      await h.activate(A);
      const conv = await h.create('codex');
      const text = h.scenario('c4', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/b') }, save: 'openB' },
        { tool: 'chrome_use_click', args: { selector: '#act' }, save: 'actB' },
        { signal: 'acted' },
        { waitFor: 'c-activated', timeoutMs: 30000 },
        { tool: 'chrome_use_open', args: { url: h.site('/redirect') }, save: 'redirect' },
        { tool: 'chrome_use_open', args: { url: h.site('/popup-page') } },
        { tool: 'chrome_use_click', args: { selector: '#popup', follow: true }, save: 'popup' },
        { tool: 'chrome_use_read', args: {} },
        { say: 'Acted on B.' },
      ] });
      const { messageId } = await h.send(conv.id, text, { page: A });
      await h.waitFor(() => h.hasSignal(conv.id, 'acted'), { timeout: 60000, label: 'agent acted on B' });
      await h.activate(C);
      h.signal(conv.id, 'c-activated');
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.tabs = { A: A.tabId, C: C.tabId };
      ev.actions = t.actions.map(brief);
      const user = h.one(events, 'user', d => d.messageId === messageId).data;
      ev.sentWith = user.page;
      h.assert.equal(user.page.tabId, A.tabId, 'sent with A');
      const open = t.actions.find(a => a.admitted?.tool === 'chrome_use_open' && a.target?.observed?.after?.url?.endsWith('/b'));
      h.assert.ok(open, 'the open of B is journaled');
      h.assert.equal(open.target.observed.after.provenance, 'actionReply', 'B comes from the action reply');
      const blob = JSON.stringify(events);
      h.assert.ok(!blob.includes(C.url) && !blob.includes(`chrome-tab:${C.tabId}`) && !events.some(e => e.data?.observed?.after?.chromeTabId === C.tabId || e.data?.observed?.before?.chromeTabId === C.tabId), 'no event mentions page C');
      const red = t.actions.find(a => a.actionId && a.admitted && JSON.stringify(a.target?.requested || '').includes('/redirect') || a.target?.observed?.after?.url?.includes('landed=1'));
      ev.redirect = red && brief(red);
      h.assert.ok(red?.target?.observed?.after?.url?.includes('landed=1'), 'the redirect lands on /b?landed=1');
      const pop = t.actions.find(a => a.target?.observed?.after?.url?.includes('popup=1'));
      ev.popup = pop && brief(pop);
      h.assert.ok(pop, 'the popup tab is listed as an acting page');
      ev.panel = await h.screenshot('check4', conv.id);
      h.panelCheck(ev, /Sent with[\s\S]*Page A/.test(ev.panel.transcript), 'card says Sent with Page A');
      h.panelCheck(ev, /Acted on[\s\S]*(Page B|127\.0\.0\.1)/.test(ev.panel.transcript), 'card says Acted on B');
      h.panelCheck(ev, /landed/i.test(ev.panel.transcript), 'card shows the redirect landing');
      h.panelCheck(ev, !/Page C/.test(ev.panel.transcript) && /Page C/.test(ev.panel.text), 'C only in the composer chip, not in the card');
      h.state.c4 = { conv, messageId };
    },
  },
  {
    id: 5, name: 'Stop timeout with process alive', timeout: 420,
    async run(h, ev) {
      const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
      // A fixture backend that ignores the interrupt and has a child that would outlive the leader.
      const stuck = async (label, flags = { ignoreInterrupt: true }) => {
        const conv = await h.create('codex');
        const m = await h.send(conv.id, h.scenario(`c5${label}`, { ...flags, steps: [{ tool: 'chrome_use_open', args: { url: h.site('/a') } }, { spawnChild: true }, { say: 'working', role: 'commentary' }, { sleep: 600000 }] }));
        await h.waitFor(() => h.hasSignal(conv.id, 'child-pid'), { timeout: 60000, label: 'child spawned' });
        const child = Number(fs.readFileSync(path.join(h.rig.accept, 'signals', `${conv.id}.child-pid`), 'utf8'));
        const stopAt = Date.now();
        await h.rig.service.call('conversationStop', { conversationId: conv.id });
        return { conv, messageId: m.messageId, child, stopAt };
      };
      const failures = [];
      const want = (ok, label) => { if (!ok) failures.push(label); };
      if (process.env.CHECK5_SWITCH !== '1') {
        // Release build, part 1: the 10 s stop timeout kills and confirms the group.
        const { conv, messageId, child, stopAt } = await stuck('kill');
        const events = await h.turnEnd(conv.id, messageId, 40000);
        ev.stopToEndMs = Date.now() - stopAt;
        const exited = h.kinds(events, 'exited').at(-1);
        ev.exited = exited?.data; ev.processUnconfirmed = h.kinds(events, 'processUnconfirmed').length;
        ev.childAlive = alive(child);
        const summary = (await h.journal(conv.id)).conversation;
        ev.control = summary.control; ev.phase = summary.phase;
        ev.controlChanges = h.kinds(events, 'controlChanged').map(e => ({ sequence: e.sequence, from: e.data.from, to: e.data.to, reason: e.data.reason }));
        want(exited?.data.processExitConfirmed === true, 'the 10 s timeout killed and confirmed the group');
        want(ev.childAlive === false, 'the child that outlived the leader is gone');
        want(summary.control === 'stopped', 'control is stopped');
        want(ev.controlChanges.find(c => c.to === 'stopped')?.sequence > exited?.sequence, 'control becomes stopped only after exited');
        // Release build, part 2: the leader exits on Stop while its child
        // runs. The service still kills the group before reaping the leader,
        // so the child is gone and nothing is left unconfirmed.
        const d = await stuck('deadLeader', { exitOnInterrupt: true });
        await h.turnEnd(d.conv.id, d.messageId, 40000);
        // The fixture may confirm the interrupt before it exits; the turn then
        // ends first, the generation retires and its exit is not journaled.
        // Wait for the group itself instead.
        const pgid = h.kinds(await h.events(d.conv.id), 'ready').at(-1)?.data.pgid;
        const groupGone = () => { try { process.kill(-pgid, 0); return false; } catch (e) { return e.code === 'ESRCH'; } };
        const dr = ev.deadLeader = { pgid };
        dr.groupGone = !!pgid && await h.waitFor(async () => !alive(d.child) && groupGone(), { timeout: 20000, label: 'deadLeader group gone' }).catch(() => false);
        dr.childAlive = alive(d.child);
        const de = await h.events(d.conv.id);
        dr.exited = h.kinds(de, 'exited').at(-1)?.data;
        dr.processUnconfirmed = h.kinds(de, 'processUnconfirmed').length;
        const ds = (await h.journal(d.conv.id)).conversation;
        dr.control = ds.control; dr.phase = ds.phase;
        want(dr.groupGone && dr.childAlive === false, 'deadLeader: the child of the exited leader and its group are gone');
        want(dr.processUnconfirmed === 0 && (!dr.exited || dr.exited.processExitConfirmed === true), 'deadLeader: no unconfirmed exit');
        want(ds.control === 'stopped', 'deadLeader: control is stopped');
        if (dr.childAlive) { try { process.kill(d.child, 'SIGKILL'); } catch {} }
        if (failures.length) throw new Error(failures.join('; '));
        return { status: 'pass', note: 'release build: kill path, and a leader that exits on Stop has its child killed and its exit confirmed. A live group through review, terminate, fork and a service restart needs the e2e build: results-check5-e2e.json. The Windows half needs the Windows runner and was not run.' };
      }
      // e2e-tests build with CHROME_USE_E2E_SKIP_STOP_KILL=1: the leader itself stays alive.
      await recover('leaderAlive', { ignoreInterrupt: true }, want, ev.leaderAlive = {});
      if (failures.length) throw new Error(failures.join('; '));
      return { status: 'pass', note: 'e2e-tests build with CHROME_USE_E2E_SKIP_STOP_KILL=1 (leader left running).' };

      async function recover(label, flags, want, r) {
        const a = await stuck(label, flags);
        const ua = await h.waitEvent(a.conv.id, 'processUnconfirmed', () => true, 40000).catch(() => null);
        r.unconfirmed = ua?.data;
        const sa = (await h.journal(a.conv.id)).conversation;
        r.control = sa.control; r.phase = sa.phase;
        want(ua && sa.control === 'unknown', `${label}: processUnconfirmed and control unknown`);
        want(alive(a.child), `${label}: the group is still alive`);
        const review = await h.rig.service.call('conversationRecoveryReview', { conversationId: a.conv.id });
        r.review = { process: review.process, actions: review.actions?.length, unresolved: review.unresolved };
        want(review.process.state === 'alive', `${label}: review proves the group alive`);
        const forkEarly = await h.rig.service.tryCall('conversationRecoveryFork', { conversationId: a.conv.id });
        r.forkWhileAlive = forkEarly;
        want(!forkEarly.ok, `${label}: fork is refused while alive`);
        if (review.process.state !== 'alive') { try { process.kill(a.child, 'SIGKILL'); } catch {} return; }
        // A service restart with the group still alive: the review still proves it.
        const { stopService, startService } = await import('./rig.mjs');
        await stopService(h.rig);
        await startService(h.rig);
        want(alive(a.child), `${label}: the group survived the service restart`);
        const rb = await h.rig.service.call('conversationRecoveryReview', { conversationId: a.conv.id });
        r.reviewAfterRestart = rb.process;
        want(rb.process.state === 'alive', `${label}: after a restart the review still proves ownership`);
        const term = await h.rig.service.tryCall('conversationRecoveryTerminate', { conversationId: a.conv.id });
        r.terminate = term;
        want(term.ok && term.result.confirmed === true, `${label}: terminate confirms the whole group gone`);
        want(!alive(a.child), `${label}: the child is gone`);
        const after = await h.rig.service.call('conversationRecoveryReview', { conversationId: a.conv.id });
        r.reviewAfter = after.process;
        want(after.process.state === 'exited', `${label}: review says exited after terminate`);
        const fork = await h.rig.service.tryCall('conversationRecoveryFork', { conversationId: a.conv.id });
        if (!fork.ok) { want(false, `${label}: fork after exit: ${fork.error}`); return; }
        r.fork = { forkedFrom: fork.result.forkedFrom, id: fork.result.conversation.id, queued: fork.result.conversation.queued };
        const fe = await h.events(fork.result.conversation.id);
        r.forkKinds = fe.map(e => e.kind);
        want(fork.result.forkedFrom === a.conv.id, `${label}: forkedFrom`);
        want(fe[0]?.kind === 'recoveryContext', `${label}: the fork starts with recoveryContext`);
        want(!fe.some(e => ['user', 'turnStarted', 'ready'].includes(e.kind)) && fork.result.conversation.queued === 0, `${label}: the fork sends nothing`);
        const orig = await h.events(a.conv.id);
        want(orig.some(e => e.kind === 'recoveryTerminated' && e.data.confirmed === true) && orig.some(e => e.kind === 'recoveryForked'), `${label}: recoveryTerminated and recoveryForked journaled`);
      }
    },
  },
  {
    id: 6, name: 'Approval/stop interleave', timeout: 240,
    async run(h, ev) {
      // Part 1: approvals on. A slow action is admitted, a request is pending, then Stop.
      const conv = await h.create('codex', { fullAccess: false });
      const text = h.scenario('c6a', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/slow?ms=7000') }, async: true, save: 'slow' },
        { sleep: 800 },
        { request: { kind: 'command', tool: 'chrome_use_click' } },
        { tool: 'chrome_use_open', args: { url: h.site('/b?after-stop=1') } },
        { say: 'should not get here' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const request = await h.waitEvent(conv.id, 'request', d => d.messageId === messageId || true, 60000);
      await h.waitEvent(conv.id, 'actionAdmitted', d => d.messageId === messageId && d.tool === 'chrome_use_open');
      await h.rig.service.call('conversationStop', { conversationId: conv.id });
      const allow = await h.respond(conv.id, request, 'accept');
      ev.allowDuringStop = allow;
      h.assert.equal(allow.ok, false, 'Allow during stop is refused');
      const decline = await h.respond(conv.id, request, 'decline');
      ev.declineDuringStop = decline;
      h.assert.equal(decline.ok, true, 'decline during stop passes');
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.turnEnded = t.end;
      ev.actions = t.actions.map(brief);
      h.assert.equal(t.end.outcome, 'interrupted');
      const stopSeq = h.kinds(events, 'controlChanged').find(e => e.data.to === 'stopRequested')?.sequence;
      ev.stopSequence = stopSeq;
      h.assert.ok(stopSeq, 'the stop is journaled');
      const lateAdmits = h.kinds(events, 'actionAdmitted').filter(e => e.sequence > stopSeq);
      h.assert.equal(lateAdmits.length, 0, 'no actionAdmitted after the stop');
      const slow = t.actions.find(a => a.admitted?.tool === 'chrome_use_open');
      h.assert.ok(slow.target, 'the slow action reported after the stop');
      h.assert.ok(slow.target.sequence > stopSeq, 'its report came after the stop');
      h.assert.equal(slow.target.afterStop, true);
      ev.slowPossiblyExecuted = slow.observed?.possiblyExecuted;
      h.assert.equal(h.siteLog().filter(r => r.query.includes('after-stop=1')).length, 0, 'the step after the approval never ran');
      // Part 2: full access, a request arriving during stop is declined, not approved.
      const conv2 = await h.create('codex', { fullAccess: true });
      const text2 = h.scenario('c6b', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/slow?ms=5000') }, async: true },
        { waitFor: 'never', timeoutMs: 60000 },
        { request: { kind: 'elicitation', tool: 'chrome_use_click' }, afterInterrupt: true },
      ] });
      const m2 = await h.send(conv2.id, text2);
      await h.waitEvent(conv2.id, 'actionAdmitted', d => d.messageId === m2.messageId);
      await h.rig.service.call('conversationStop', { conversationId: conv2.id });
      const ev2 = await h.turnEnd(conv2.id, m2.messageId);
      const replies = h.backendLog().filter(l => l.event === 'requestReply' && l.scenario === 'c6b');
      ev.fullAccessReplyDuringStop = replies.map(r => r.reply);
      h.assert.equal(replies.length, 1);
      h.assert.equal(replies[0].reply.allowed, false, 'full access does not auto-approve during stop');
      h.assert.equal(h.one(ev2, 'turnEnded', d => d.messageId === m2.messageId).data.outcome, 'interrupted');
    },
  },
  {
    id: 7, name: 'Same-name downloads', timeout: 180,
    async run(h, ev) {
      const conv = await h.create('codex');
      const text = h.scenario('c7', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/a') } },
        { parallel: [
          { tool: 'chrome_use_download_url', args: { url: h.site('/download/report.pdf?v=1'), path: '${cwd}/d1/report.pdf' }, save: 'd1' },
          { tool: 'chrome_use_download_url', args: { url: h.site('/download/report.pdf?v=2'), path: '${cwd}/d2/report.pdf' }, save: 'd2' },
        ] },
        { say: 'Saved both reports.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const ready = h.kinds(events, 'artifactReady');
      // Downloads and screenshots are allocated in actionAdmitted.outputs; the
      // build journals artifactCreated only for recordings.
      const created = outputsOf(events, messageId);
      ev.created = created.map(e => e.data);
      ev.artifactCreatedEvents = h.kinds(events, 'artifactCreated').length;
      ev.ready = ready.map(e => e.data);
      ev.delivered = h.kinds(events, 'fileDelivered').map(e => e.data);
      const expected = new Set([h.sha256(pdfBody('1')), h.sha256(pdfBody('2'))]);
      h.assert.equal(created.length, 2, 'two artifacts');
      h.assert.equal(created.filter(e => e.data.name === 'report.pdf').length, 2, 'both named report.pdf');
      h.assert.equal(new Set(ready.map(e => e.data.digest)).size, 2, 'two digests');
      for (const r of ready) h.assert.ok(expected.has(r.data.digest), 'each blob matches its source');
      const t = turnOf(h, events, messageId);
      h.assert.equal(t.actions.filter(a => a.admitted?.tool === 'chrome_use_download_url' && a.observed?.verdict === 'confirmed').length, 2);
      // Overwrite the captured sources, then read both artifacts back.
      const out = path.join(h.folder(conv.id), 'workspace', '.chrome-use-out');
      const sources = fs.existsSync(out) ? fs.readdirSync(out).flatMap(d => fs.readdirSync(path.join(out, d)).map(f => path.join(out, d, f))) : [];
      ev.sourcesOverwritten = sources.length;
      for (const s of sources) { try { fs.chmodSync(s, 0o600); fs.writeFileSync(s, 'overwritten'); } catch (e) { ev.overwriteError = String(e); } }
      ev.reads = [];
      for (const c of created) {
        const r = await h.artifactRead(conv.id, c.data.artifactId);
        ev.reads.push({ artifactId: c.data.artifactId, digest: r.digest, computed: r.computed, bytes: r.bytes.length });
        h.assert.equal(r.computed, r.digest, 'read bytes match the recorded digest');
        h.assert.ok(expected.has(r.computed));
      }
      h.state.c7 = { conv, messageId, artifacts: created.map(e => e.data.artifactId), ready: ready.map(e => e.data) };
    },
  },
  {
    id: 8, name: 'Interrupted download', timeout: 150,
    async run(h, ev) {
      const conv = await h.create('codex');
      const text = h.scenario('c8', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/a') } },
        { tool: 'chrome_use_download_url', args: { url: h.site('/download/abort-report.pdf'), timeoutMs: 30000 }, save: 'dl' },
        { say: 'The download did not finish.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const created = outputsOf(events, messageId);
      h.assert.equal(created.length, 1);
      const aid = created[0].data.artifactId;
      ev.artifact = artifactEvents(events, aid);
      const t = turnOf(h, events, messageId);
      ev.action = brief(t.actions.find(a => a.admitted?.tool === 'chrome_use_download_url'));
      h.assert.ok(!events.some(e => e.kind === 'artifactReady' && e.data.artifactId === aid), 'no Ready card');
      const un = events.find(e => e.kind === 'artifactUnavailable' && e.data.artifactId === aid);
      h.assert.equal(un?.data.reason, 'interrupted');
      h.assert.equal(ev.action.errorCode, 'download_interrupted');
      h.assert.equal(ev.action.verdict, 'failed');
      ev.panel = await h.screenshot('check8', conv.id);
      h.panelCheck(ev, /interrupted/i.test(ev.panel.transcript), 'result card says the download was interrupted');
    },
  },
  {
    id: 9, name: 'Deleted artifact file', timeout: 120,
    async run(h, ev) {
      const c7 = h.state.c7; h.assert.ok(c7, 'needs check 7');
      const aid = c7.artifacts[0];
      const digest = c7.ready.find(r => r.artifactId === aid).digest.replace('sha256:', '');
      const blobs = path.join(h.folder(c7.conv.id), 'artifacts');
      const blob = fs.readdirSync(blobs).find(f => f.startsWith(digest));
      h.assert.ok(blob, 'blob found');
      fs.chmodSync(blobs, 0o700);
      fs.rmSync(path.join(blobs, blob));
      ev.deleted = blob;
      const second = new Service(h.rig.serviceJson);
      ev.reads = [];
      for (const s of [h.rig.service, second, h.rig.service, second]) {
        const r = await s.tryCall('conversationArtifactRead', { conversationId: c7.conv.id, artifactId: aid, offset: 0, length: 1024 });
        ev.reads.push(r.ok ? 'ok' : r.error);
        h.assert.equal(r.ok, false, 'read reports unavailable');
      }
      const events = await h.events(c7.conv.id);
      const un = events.filter(e => e.kind === 'artifactUnavailable' && e.data.artifactId === aid && e.data.detectedBy === 'read');
      ev.unavailable = un.map(e => e.data);
      h.assert.equal(un.length, 1, 'exactly one artifactUnavailable {detectedBy: read}');
      // The other artifact still reads.
      const other = await h.artifactRead(c7.conv.id, c7.artifacts[1]);
      h.assert.equal(other.computed, other.digest);
    },
  },
  {
    id: 10, name: 'Cross-conversation artifact read', timeout: 60,
    async run(h, ev) {
      const c7 = h.state.c7; h.assert.ok(c7, 'needs check 7');
      const c1 = { conv: await h.create('codex') };
      const cross = await h.rig.service.tryCall('conversationArtifactRead', { conversationId: c1.conv.id, artifactId: c7.artifacts[1], offset: 0, length: 1024 });
      const unknown = await h.rig.service.tryCall('conversationArtifactRead', { conversationId: c1.conv.id, artifactId: randomUUID(), offset: 0, length: 1024 });
      const nonUuid = await h.rig.service.tryCall('conversationArtifactRead', { conversationId: c7.conv.id, artifactId: '../artifacts', offset: 0, length: 1024 });
      const nonUuid2 = await h.rig.service.tryCall('conversationArtifactRead', { conversationId: c7.conv.id, artifactId: 'not-a-uuid', offset: 0, length: 1024 });
      Object.assign(ev, { cross, unknown, nonUuid, nonUuid2 });
      for (const r of [cross, unknown, nonUuid, nonUuid2]) h.assert.equal(r.ok, false);
      h.assert.equal(cross.error, unknown.error, 'cross-conversation ids get the same error as unknown ids');
    },
  },
  {
    id: 11, name: 'Synthetic secrets in the journal and state', timeout: 240,
    async run(h, ev) {
      const r = randomUUID().slice(0, 8);
      const S = { pw: `SYNTH_PW_${r}x9`, cookie: `SYNTH_COOKIE_${r}abc`, tok: `SYNTH_TOK_${r}def`, bearer: `SYNTH_BEARER_${r}ghi` };
      const conv = await h.create('claude', { fullAccess: false });
      await fetch(h.site('/__secrets'), { method: 'POST', body: JSON.stringify({ id: r, cookie: S.cookie, tok: S.tok }) });
      const text = h.scenario('c11', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/login') } },
        { approve: { tool: 'chrome_use_fill', args: { selector: '#password', value: S.pw } } },
        { tool: 'chrome_use_click', args: { selector: '#submit' } },
        { tool: 'chrome_use_open', args: { url: h.site(`/cookie?id=${r}`) } },
        { tool: 'chrome_use_eval', args: { script: 'document.cookie' }, save: 'cookie' },
        { tool: 'chrome_use_click', args: { selector: '#tok' } },
        { tool: 'chrome_use_open', args: { url: h.site(`/b?access_token=${S.tok}&page=2`) } },
        { tool: 'chrome_use_network_route', args: { action: 'route', url: '**/never-called/**', setHeaders: { Authorization: `Bearer ${S.bearer}` } } },
        { say: `The cookie is sid=${S.cookie}.`, deltas: ['The cookie is sid=SYNTH_CO', `OKIE_${r}`, 'abc.'] },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const request = await h.waitEvent(conv.id, 'request', () => true, 60000);
      ev.requestShown = JSON.stringify(request.data).slice(0, 1500);
      const allow = await h.respond(conv.id, request, 'allow');
      ev.allow = allow;
      h.assert.equal(allow.ok, true, 'the approval is accepted');
      const events = await h.turnEnd(conv.id, messageId, 120000);
      ev.outcome = h.one(events, 'turnEnded', d => d.messageId === messageId).data.outcome;
      const reply = h.backendLog().find(l => l.event === 'canUseToolReply');
      ev.backendGotOriginal = reply?.updatedInputEqualsOriginal;
      h.assert.equal(reply?.updatedInputEqualsOriginal, true, 'the backend got the original (unredacted) input');
      const login = h.siteLog().find(l => l.path === '/api/login');
      ev.siteGotRealPassword = !!login && login.body.includes(S.pw);
      h.assert.ok(ev.siteGotRealPassword, 'the approved fill typed the real value');
      const folder = h.folder(conv.id);
      const files = [path.join(folder, 'events.jsonl'), path.join(folder, 'state.json'), path.join(h.rig.profileDir, 'conversations', 'index.json')];
      const read = JSON.stringify(await h.journal(conv.id));
      const hits = {};
      for (const f of files) { const t = fs.existsSync(f) ? fs.readFileSync(f, 'utf8') : ''; hits[path.basename(f)] = (t.match(/SYNTH_[A-Z]+_[0-9a-f]+/g) || []); }
      hits.conversationRead = read.match(/SYNTH_[A-Z]+_[0-9a-f]+/g) || [];
      ev.hits = hits;
      ev.filesChecked = files.map(f => path.relative(h.rig.root, f));
      ev.masks = events.flatMap(e => (e.data?.redactions || []).map(x => ({ kind: e.kind, ...x }))).slice(0, 30);
      for (const [k, v] of Object.entries(hits)) h.assert.equal(v.length, 0, `${k} holds no SYNTH_ value`);
      h.assert.ok(fs.existsSync(files[0]) && fs.existsSync(files[1]), 'journal and state exist');
    },
  },
  {
    id: 12, name: 'Stalled progress', timeout: 420,
    async run(h, ev) {
      // Long parts first, in parallel: a 200 s silent turn and a 60 s watch.
      const silent = await h.create('codex');
      const sm = await h.send(silent.id, h.scenario('c12silent', { steps: [{ say: 'thinking', role: 'commentary' }, { sleep: 200000 }, { say: 'done' }] }));
      const watch = await h.create('codex');
      const wm = await h.send(watch.id, h.scenario('c12watch', { steps: [{ tool: 'chrome_use_open', args: { url: h.site('/a') } }, { tool: 'chrome_use_diag_pages', args: { watchSeconds: 60, timeoutMs: 90000 } }, { say: 'watched' }] }));
      const conv = await h.create('codex');
      const steps = [{ tool: 'chrome_use_open', args: { url: h.site('/static') } }];
      for (let i = 0; i < 4; i++) steps.push({ tool: 'chrome_use_read', args: {} });
      steps.push({ signal: 'paging' }, { tool: 'chrome_use_open', args: { url: h.site('/list?page=1') } }, { tool: 'chrome_use_read', args: {} });
      for (let i = 2; i <= 6; i++) steps.push({ tool: 'chrome_use_click', args: { selector: '#next' } }, { tool: 'chrome_use_read', args: {} });
      steps.push({ say: 'Read six pages.' });
      const { messageId } = await h.send(conv.id, h.scenario('c12', { steps }));
      const events = await h.turnEnd(conv.id, messageId, 180000);
      const stalls = events.filter(e => e.kind === 'progressStalled');
      ev.stalls = stalls.map(e => ({ sequence: e.sequence, ...e.data }));
      ev.resumed = h.kinds(events, 'progressResumed').map(e => e.data);
      const listOpen = h.actions(events, messageId).find(a => a.admitted?.tool === 'chrome_use_open' && a.target?.observed?.after?.url?.includes('/list'));
      ev.readDigests = h.actions(events, messageId).filter(a => a.admitted?.tool === 'chrome_use_read').map(a => a.target?.resultDigest);
      const failures = [];
      const want = (ok, label) => { if (!ok) failures.push(label); };
      want(stalls.length >= 1 && stalls[0].data.kind === 'repeatedIdenticalResult', 'four identical reads raise one progressStalled (repeatedIdenticalResult)');
      want(stalls.filter(x => x.data.kind === 'repeatedIdenticalResult').length <= 1, 'one stall per episode');
      want(stalls.every(x => x.sequence < listOpen.admitted.sequence), 'reading six pages through next raises none');
      ev.summary = h.one(events, 'turnSummary', d => d.messageId === messageId)?.data;
      const we = await h.turnEnd(watch.id, wm.messageId, 150000);
      ev.watchStalls = we.filter(e => e.kind === 'progressStalled').map(e => e.data);
      want(ev.watchStalls.length === 0, 'a 60 s diag pages watch raises none');
      const se = await h.turnEnd(silent.id, sm.messageId, 260000);
      ev.silentStalls = se.filter(e => e.kind === 'progressStalled').map(e => e.data);
      ev.silentResumed = se.filter(e => e.kind === 'progressResumed').map(e => e.data);
      want(ev.silentStalls.filter(x => x.kind === 'noActivity').length === 1, 'a 200 s silent turn raises noActivity');
      ev.failures = failures;
      const timings = h.rig.proxy.timings.filter(t => t.op === 'agentActionBegin').map(t => t.ms).sort((a, b) => a - b);
      ev.leaseLatencyMs = { n: timings.length, p50: timings[Math.floor(timings.length / 2)], p95: timings[Math.floor(timings.length * 0.95)], max: timings.at(-1), note: 'measured at the driver proxy (round trip through one extra loopback hop)' };
      if (failures.length) throw new Error(failures.join('; '));
    },
  },
  {
    id: 13, name: 'Refresh resume consistency', timeout: 200,
    async run(h, ev) {
      const { PanelTimeline } = await import(path.join(h.rig.extDir, 'panel-state.js'));
      const conv = await h.create('codex');
      const steps = [];
      for (let i = 1; i <= 4; i++) steps.push({ tool: 'chrome_use_open', args: { url: h.site(`/list?page=${i}`) } }, { say: `page ${i}`, role: 'commentary' }, { sleep: 1500 });
      steps.push({ say: 'done' });
      const { messageId } = await h.send(conv.id, h.scenario('c13', { steps }));
      // Incremental reader, as an open panel polls.
      const inc = new PanelTimeline(); let cursor = 0; let polls = 0;
      const poll = async () => { const j = await h.rig.service.call('conversationRead', { conversationId: conv.id, after: cursor }); inc.apply(j.journal.events, j.journal.cursor); cursor = j.journal.cursor; polls++; };
      const panel1 = h.panel ||= await h.openPanel();
      await h.rig.ev(`chrome.storage.local.set({ ab_panel_conversation: ${JSON.stringify(conv.id)}, ab_panel_conversation_scope: "all" })`);
      const win2 = await h.rig.ev('chrome.windows.create({ url: "about:blank" })');
      const panel2 = await h.openPanel(win2.id);
      await h.rig.browser.send('Page.reload', {}, panel1.sid);
      while (!h.one(await h.events(conv.id), 'turnEnded', d => d.messageId === messageId)) {
        await poll();
        if (polls === 3) await h.rig.browser.send('Page.reload', {}, panel1.sid); // close and reopen mid-turn
        await h.sleep(700);
      }
      await h.turnEnd(conv.id, messageId);
      await poll(); await poll();
      const fresh = new PanelTimeline();
      const all = await h.events(conv.id);
      fresh.apply(all, all.at(-1).sequence);
      const a = JSON.stringify(plain({ turns: fresh.turns, order: fresh.turnOrder, rows: fresh.rows }));
      const b = JSON.stringify(plain({ turns: inc.turns, order: inc.turnOrder, rows: inc.rows }));
      ev.polls = polls; ev.events = all.length;
      h.assert.equal(b, a, 'incremental projection deep-equals a fresh read from 0');
      await h.sleep(3000);
      const count = sid => h.rig.cdp.evaluate(sid, `(() => { const t = (document.getElementById('transcript') || document.body).innerText; return { sends: (t.match(/run scenario c13/g) || []).length, text: t.slice(0, 300) }; })()`);
      ev.panel1 = await count(panel1.sid); ev.panel2 = await count(panel2.sid);
      h.panelCheck(ev, ev.panel1.sends === 1, 'panel 1 (reopened mid-turn): one card for the message');
      h.panelCheck(ev, ev.panel2.sends === 1, 'panel 2: one card for the message');
      const shot = await h.rig.browser.send('Page.captureScreenshot', { format: 'png' }, panel2.sid);
      fs.writeFileSync(path.join(h.out, 'panel-check13-second.png'), Buffer.from(shot.data, 'base64'));
      await h.rig.ev(`chrome.windows.remove(${win2.id})`).catch(() => {});
    },
  },
  {
    id: 14, name: 'Replay producing one turn', timeout: 120,
    async run(h, ev) {
      const conv = await h.create('codex');
      const text = h.scenario('c14', { steps: [{ tool: 'chrome_use_open', args: { url: h.site('/a') } }, { say: 'once' }] });
      const messageId = randomUUID();
      h.rig.proxy.dropReply(messageId);
      const first = await h.rig.service.tryCall('conversationSend', { conversationId: conv.id, messageId, text });
      ev.firstReply = first;
      h.assert.equal(first.ok, false, 'the first reply was dropped');
      const retry = await h.rig.service.tryCall('conversationSend', { conversationId: conv.id, messageId, text });
      ev.retry = retry;
      h.assert.equal(retry.ok, true, 'the retry is answered');
      const events = await h.turnEnd(conv.id, messageId);
      h.assert.equal(events.filter(e => e.kind === 'user' && e.data.messageId === messageId).length, 1, 'one user event');
      h.assert.equal(events.filter(e => e.kind === 'turnStarted' && e.data.messageId === messageId).length, 1, 'one turnStarted');
      ev.panel = await h.screenshot('check14', conv.id);
      h.panelCheck(ev, (ev.panel.transcript.match(/run scenario c14/g) || []).length === 1, 'one user message card');
      return { status: 'pass', note: 'The reply was dropped by the driver proxy on the service socket after the service stored the message; the extension bridge itself was not fault-injected.' };
    },
  },
  {
    id: 16, name: 'Stealth', timeout: 300,
    async run(h, ev) {
      const site = h.site('/stealth');
      // The same browser steps for the panel run and the comparison runs.
      const browserSteps = [
        { tool: 'chrome_use_open', args: { url: site } },
        { tool: 'chrome_use_read', args: {} },
        { tool: 'chrome_use_click', args: { selector: '#act', observe: true } },
        { tool: 'chrome_use_open', args: { url: h.site('/b') } },
        { tool: 'chrome_use_click', args: { selector: '#act' } },
        { tool: 'chrome_use_open', args: { url: site } },
      ];
      const enablesOf = methods => [...new Set(methods.filter(m => /\.enable$/.test(m) || m.startsWith('Target.setAutoAttach') || m.startsWith('Emulation.setFocusEmulation')))].sort();
      const delta = async fn => { const before = (await h.cdpLog()).log.length; await fn(); const { log, restarted } = await h.cdpLog(); h.assert.ok(!restarted, 'the extension worker kept the CDP log'); return log.slice(before).map(x => x.method); };
      // 1. The panel run (scenarios 1 and 4 shapes: read, act with observe, navigate, act).
      let events; let messageId;
      const panelMethods = await delta(async () => {
        const conv = await h.create('codex');
        const steps = [...browserSteps.slice(0, 3), { sleep: 3500 },
          { tool: 'chrome_use_expect', args: { kind: 'request', filter: '/log/stealth', noWait: true } },
          ...browserSteps.slice(3), { sleep: 2500 }, { say: 'done' }];
        ({ messageId } = await h.send(conv.id, h.scenario('c16', { steps })));
        events = await h.turnEnd(conv.id, messageId);
      });
      const counts = {}; for (const m of panelMethods) counts[m] = (counts[m] || 0) + 1;
      ev.methodCounts = counts;
      ev.panelEnables = enablesOf(panelMethods);
      h.assert.ok(panelMethods.length > 0, 'the CDP log captured the relay traffic');
      h.assert.ok(!counts['Runtime.enable'], 'no Runtime.enable');
      h.assert.ok(!Object.keys(counts).some(m => m.startsWith('Console.') || m === 'Log.enable'), 'no Console.* or Log.enable');
      // 2. The same steps through the v1.5.214 binary's MCP (no panel), same relay.
      if (process.env.OLD_BIN) {
        const oldMethods = await delta(async () => {
          const mcp = await h.plainMcp(process.env.OLD_BIN, { HOME: h.rig.home, AGENT_BROWSER_BROWSER: h.rig.profile, AGENT_BROWSER_SESSION: 'old-stealth', CHROME_USE_NO_UPDATE_CHECK: '1' });
          const env = { ...process.env, HOME: h.rig.home, AGENT_BROWSER_BROWSER: h.rig.profile, AGENT_BROWSER_SESSION: 'old-stealth', CHROME_USE_NO_UPDATE_CHECK: '1' };
          const { spawnSync } = await import('node:child_process');
          try {
            for (const s of browserSteps) {
              // v1.5.214's MCP has no `observe` argument; its CLI has --observe.
              if (s.args.observe) { const r = spawnSync(process.env.OLD_BIN, ['click', s.args.selector, '--observe', '--json'], { env, encoding: 'utf8', timeout: 60000 }); ev.oldResults = [...(ev.oldResults || []), r.status === 0]; ev.oldObserve = (r.stdout || r.stderr || '').slice(0, 300); continue; }
              ev.oldResults = [...(ev.oldResults || []), !(await mcp.call(s.tool, s.args))?.isError];
            }
          } finally { mcp.close(); }
        });
        ev.v15214Enables = enablesOf(oldMethods);
        ev.beyondV15214 = ev.panelEnables.filter(m => !ev.v15214Enables.includes(m));
        h.assert.ok(ev.oldResults.every(Boolean), 'the v1.5.214 comparison run succeeded');
        h.assert.deepEqual(ev.beyondV15214, [], 'no domain enable beyond what v1.5.214 sends for the same steps');
      }
      ev.beyondPlanList = ev.panelEnables.filter(m => !['Page.enable', 'Network.enable', 'Target.setAutoAttach', 'Emulation.setFocusEmulationEnabled'].includes(m));
      // 3. DOM: the MutationObserver page reports what changed.
      const beacons = h.siteLog().filter(l => l.path === '/log/stealth').map(l => { try { return JSON.parse(l.body); } catch { return null; } }).filter(Boolean);
      ev.domReports = beacons.length;
      ev.mutations = [...new Set(beacons.flatMap(b => b.mutations.map(m => JSON.stringify(m))))].slice(0, 20);
      ev.rootAttrs = [...new Set(beacons.flatMap(b => b.rootAttrs))];
      h.assert.ok(beacons.length > 0, 'the DOM probe reported');
      h.assert.equal(ev.mutations.length, 0, 'no added attributes or nodes on the page');
      h.assert.equal(ev.rootAttrs.length, 0, 'no attributes on <html>');
      h.assert.equal(events.filter(e => e.kind === 'artifactCreated' && e.data.kind === 'recording').length, 0, 'no recording without the message flag');
      // 4. The request log after a panel observe holds no more than 1000
      // entries (plan D3 correction): 1500 requests after an observed click.
      const burst = await h.create('codex');
      const bm = await h.send(burst.id, h.scenario('c16burst', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/burst') } },
        { tool: 'chrome_use_click', args: { selector: '#act', observe: true } },
        { tool: 'chrome_use_click', args: { selector: '#go' } },
        { tool: 'chrome_use_wait', args: { text: '1500', timeoutMs: 60000 } },
        { sleep: 1000 },
        { tool: 'chrome_use_expect', args: { kind: 'request', filter: '/ping', noWait: true } },
        { say: 'done' },
      ] }));
      await h.turnEnd(burst.id, bm.messageId, 120000);
      const probe = h.backendLog().filter(l => l.event === 'tool' && l.scenario === 'c16burst' && l.tool === 'chrome_use_expect').at(-1);
      ev.pingsServed = h.siteLog().filter(l => l.path === '/ping').length;
      ev.requestLogMatches = Number(/actual\\?"?: ?(\d+)/.exec(probe?.result || '')?.[1]);
      h.assert.ok(ev.pingsServed >= 1500, 'the page sent 1500 requests');
      h.assert.ok(ev.requestLogMatches > 0 && ev.requestLogMatches <= 1000, 'the request log holds no more than 1000 entries');
    },
  },
  {
    id: 17, name: 'Recording', timeout: 360,
    async run(h, ev) {
      const recSteps = (stop = true) => [
        { tool: 'chrome_use_open', args: { url: h.site('/a') } },
        { tool: 'chrome_use_record', args: { action: 'start' }, save: 'rec' },
        { tool: 'chrome_use_open', args: { url: h.site('/b') } },
        { tool: 'chrome_use_click', args: { selector: '#act' } },
        { sleep: 1500 },
        ...(stop ? [{ tool: 'chrome_use_record', args: { action: 'stop', artifactId: '${rec.artifactId}' } }] : []),
        { say: 'recorded' },
      ];
      const waitRec = async (convId, messageId, timeout = 90000) => h.waitFor(async () => {
        const events = await h.events(convId);
        const c = events.find(e => e.kind === 'artifactCreated' && e.data.kind === 'recording' && e.data.messageId === messageId);
        if (!c) return null;
        const done = events.find(e => (e.kind === 'artifactReady' || e.kind === 'artifactUnavailable') && e.data.artifactId === c.data.artifactId);
        return done ? { events, created: c, done } : null;
      }, { timeout, label: 'recording outcome' });
      // With the flag.
      const conv = await h.create('codex');
      const m = await h.send(conv.id, h.scenario('c17', { steps: recSteps() }), { record: true });
      const r = await waitRec(conv.id, m.messageId);
      ev.recorded = artifactEvents(r.events, r.created.data.artifactId);
      h.assert.deepEqual(ev.recorded.map(e => e.kind), ['artifactCreated', 'artifactState', 'artifactReady']);
      h.assert.equal(ev.recorded[0].state, 'capturing'); h.assert.equal(ev.recorded[1].state, 'finalizing');
      h.assert.equal(r.done.data.mime, 'video/webm');
      // Without the flag.
      const conv2 = await h.create('codex');
      const m2 = await h.send(conv2.id, h.scenario('c17noflag', { steps: recSteps() }));
      const e2 = await h.turnEnd(conv2.id, m2.messageId);
      const refused = h.backendLog().find(l => l.event === 'tool' && l.scenario === 'c17noflag' && l.tool === 'chrome_use_record');
      ev.noFlagStart = refused && { isError: refused.isError, result: refused.result.slice(0, 400) };
      h.assert.equal(refused?.isError, true, 'chrome_use_record start is refused without the flag');
      h.assert.equal(e2.filter(e => e.kind === 'artifactCreated' && e.data.kind === 'recording').length, 0);
      // ffmpeg missing, then an ffmpeg that cannot encode VP8 (fresh conversations: fresh daemons).
      const fakeDir = path.join(h.rig.work, 'fake-ffmpeg'); fs.mkdirSync(fakeDir, { recursive: true });
      fs.writeFileSync(path.join(fakeDir, 'ffmpeg'), '#!/bin/sh\necho "Unknown encoder \'libvpx\'" >&2\nexit 1\n', { mode: 0o755 });
      for (const [label, PATH, reason] of [['missing', '/usr/bin:/bin:/usr/sbin:/sbin', 'encoderMissing'], ['nolibvpx', `${fakeDir}:/usr/bin:/bin`, 'encoderFailed']]) {
        const c = await h.create('codex');
        const mm = await h.send(c.id, h.scenario(`c17${label}`, { steps: [{ mcpStart: { PATH } }, ...recSteps()] }), { record: true });
        const rr = await waitRec(c.id, mm.messageId).catch(e => ({ error: String(e) }));
        ev[label] = rr.error ? rr : artifactEvents(rr.events, rr.created.data.artifactId);
        const recTool = h.backendLog().filter(l => l.event === 'tool' && l.scenario === `c17${label}` && l.tool === 'chrome_use_record').map(l => ({ isError: l.isError, result: l.result.slice(0, 300) }));
        ev[label + 'Tools'] = recTool;
        h.assert.equal(rr.done?.data.reason, reason, `${label}: ${reason}`);
      }
      // Two consecutive recorded turns; the first is stopped by the host after its turn.
      const conv3 = await h.create('codex');
      const t1 = await h.send(conv3.id, h.scenario('c17first', { steps: recSteps(false) }), { record: true });
      await h.turnEnd(conv3.id, t1.messageId);
      const t2 = await h.send(conv3.id, h.scenario('c17second', { steps: recSteps() }), { record: true });
      const r1 = await waitRec(conv3.id, t1.messageId);
      const r2 = await waitRec(conv3.id, t2.messageId, 120000);
      const all = r2.events;
      ev.first = artifactEvents(all, r1.created.data.artifactId);
      ev.second = artifactEvents(all, r2.created.data.artifactId);
      h.assert.equal(r1.done.kind, 'artifactReady', 'first recording ready');
      h.assert.equal(r2.done.kind, 'artifactReady', 'second recording ready');
      const firstFinalizing = ev.first.find(e => e.state === 'finalizing')?.sequence;
      const firstReady = ev.first.find(e => e.kind === 'artifactReady')?.sequence;
      const secondStart = h.one(all, 'turnStarted', d => d.messageId === t2.messageId)?.sequence;
      ev.interleave = { firstFinalizing, firstReady, secondTurnStarted: secondStart, secondCreated: ev.second[0]?.sequence, startedWhileFinalizing: secondStart > firstFinalizing && secondStart < firstReady };
    },
  },
  {
    id: 18, name: 'Turn attribution under load', timeout: 240,
    async run(h, ev) {
      const conv = await h.create('codex');
      const a = await h.send(conv.id, h.scenario('c18a', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/a') } },
        { tool: 'chrome_use_download_url', args: { url: h.site('/download/slow-report.pdf?ms=9000&v=7'), timeoutMs: 60000 }, async: true, save: 'slow' },
        { waitFor: 'never', timeoutMs: 120000 },
        { say: 'A finished' },
      ] }));
      const admitted = await h.waitEvent(conv.id, 'actionAdmitted', d => d.messageId === a.messageId && d.tool === 'chrome_use_download_url');
      await h.sleep(1500);
      const bText = h.scenario('c18b', { steps: [{ waitFor: 'go', timeoutMs: 120000 }, { assessFile: 'c18b-assess' }, { say: 'B done' }] });
      const b = await h.send(conv.id, bText, { direct: true });
      const aEvents = await h.turnEnd(conv.id, a.messageId, 90000);
      const artifactId = admitted.data.outputs?.[0]?.artifactId;
      ev.aArtifact = artifactId;
      await h.waitFor(async () => (await h.events(conv.id)).some(e => (e.kind === 'artifactReady' || e.kind === 'artifactUnavailable') && e.data.artifactId === artifactId), { timeout: 60000, label: 'A artifact outcome' });
      fs.writeFileSync(path.join(h.rig.accept, 'scenarios', 'c18b-assess.json'), JSON.stringify({ status: 'complete', requirements: [{ text: 'Download the report', status: 'met', check: { kind: 'downloadType', predicate: 'application/pdf', evidence: artifactId } }] }));
      h.signal(conv.id, 'go');
      const events = await h.turnEnd(conv.id, b.messageId, 90000);
      const created = outputsOf(events, a.messageId).find(o => o.data.artifactId === artifactId)?.data;
      ev.artifactEvents = artifactEvents(events, artifactId);
      ev.aOutcome = h.one(events, 'turnEnded', d => d.messageId === a.messageId).data.outcome;
      ev.bFinal = h.finalAssessment(events, b.messageId);
      h.assert.equal(created?.messageId, a.messageId, 'the download artifact lands under A');
      const slow = h.actions(events, a.messageId).find(x => x.admitted?.tool === 'chrome_use_download_url');
      ev.slow = brief(slow);
      h.assert.ok(ev.artifactEvents.some(e => e.kind === 'artifactReady'), 'A download finished and is Ready');
      h.assert.notEqual(ev.bFinal.requirements[0].computed, 'checked', "B's assessment cannot cite A's artifact");
      const bEvents = events.filter(e => e.data?.messageId === b.messageId);
      h.assert.ok(!JSON.stringify(bEvents).includes(slow.actionId) || bEvents.every(e => e.kind === 'taskAssessment'), "B's events carry nothing from A");
      h.assert.ok(!bEvents.some(e => ['actionAdmitted', 'browserActionTarget', 'actionObserved', 'artifactCreated'].includes(e.kind) && (e.data.actionId === slow.actionId || e.data.artifactId === artifactId)));
      ev.panel = await h.screenshot('check18', conv.id);
    },
  },
  {
    id: 19, name: 'Assessment counterexamples live', timeout: 150,
    async run(h, ev) {
      const conv = await h.create('codex');
      const text = h.scenario('c19', { steps: [
        { tool: 'chrome_use_open', args: { url: h.site('/a') }, save: 'o' },
        { tool: 'chrome_use_download_url', args: { url: h.site('/download/empty.pdf') }, save: 'z' },
        { tool: 'chrome_use_screenshot', args: {}, save: 's' },
        { assess: { status: 'complete', reason: 'paid', requirements: [
          { text: 'Pay the invoice', status: 'met', check: { kind: 'expect', predicate: 'text body contains Paid', evidence: '${o.actionId}' } },
          { text: 'Receipt saved', status: 'met', check: { kind: 'downloadType', predicate: 'application/pdf', evidence: '${z.artifactId}' } },
          { text: 'Confirmation shown', status: 'met', check: { kind: 'downloadType', predicate: 'image/png', evidence: '${s.artifactId}' } },
        ] } },
        { say: 'Paid.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const final = h.finalAssessment(events, messageId);
      ev.assessment = final;
      h.assert.equal(final.status, 'notChecked');
      for (const r of final.requirements) { h.assert.notEqual(r.computed, 'checked'); h.assert.ok(r.because, 'each requirement says why'); }
      ev.panel = await h.screenshot('check19', conv.id);
      h.panelCheck(ev, /Not checked/.test(ev.panel.text), 'panel shows /Not checked/');
    },
  },
  {
    id: 20, name: 'Late Begin across Stop', timeout: 900,
    async run(h, ev) {
      ev.runs = [];
      const agents = (process.env.LATE_AGENTS || 'codex,claude,pi,opencode').split(',');
      for (const agent of agents) for (const mode of ['stop', 'stopAndSend']) {
        const run = async () => {
          const r = { agent, mode };
          ev.runs.push(r);
          const tag = `${agent}-${mode}-${randomUUID().slice(0, 6)}`;
          const conv = await h.create(agent);
          const gate = h.rig.proxy.holdBegin(conv.id, 1);
          const a = await h.send(conv.id, h.scenario(`c20a-${tag}`, { steps: [{ say: 'working', role: 'commentary' }, { tool: 'chrome_use_open', args: { url: h.site(`/a?late=${tag}`) } }, { say: 'A done' }] }));
          await h.waitFor(() => gate.held().length > 0, { timeout: 60000, label: 'A Begin held' });
          const held = gate.held()[0];
          r.heldAction = held.request.params.actionId; r.heldGeneration = held.request.params.generation;
          const bText = h.scenario(`c20b-${tag}`, { steps: [{ tool: 'chrome_use_open', args: { url: h.site(`/b?late=${tag}-B`) } }, { say: 'B done' }] });
          let b;
          if (mode === 'stop') {
            await h.rig.service.call('conversationStop', { conversationId: conv.id });
            await h.turnEnd(conv.id, a.messageId, 60000);
            b = await h.send(conv.id, bText);
            // The queue pauses after a turn that did not complete; the user resumes it.
            r.resume = await h.rig.service.tryCall('conversationResumeQueue', { conversationId: conv.id });
          } else {
            b = await h.send(conv.id, bText, { direct: true });
          }
          const bStarted = await h.waitEvent(conv.id, 'turnStarted', d => d.messageId === b.messageId, 60000);
          // B's process is ready (a new generation) before A's Begin is released.
          const ready = await h.waitFor(async () => {
            const all = await h.events(conv.id);
            const aEnded = h.one(all, 'turnEnded', d => d.messageId === a.messageId);
            return aEnded && all.find(e => e.kind === 'ready' && e.sequence > aEnded.sequence);
          }, { timeout: 60000, label: 'B ready' }).catch(() => null);
          h.rig.proxy.releaseBegin(conv.id);
          await h.waitFor(() => gate.replies.length > 0, { timeout: 30000, label: 'released Begin answered' });
          r.releasedReply = gate.replies[0].reply;
          const events = await h.turnEnd(conv.id, b.messageId, 90000);
          const aEnd = h.one(events, 'turnEnded', d => d.messageId === a.messageId);
          r.aOutcome = aEnd.data.outcome;
          r.aGeneration = aEnd.data.generation;
          r.bGeneration = bStarted.data.generation;
          r.restartMs = ready ? ready.at - aEnd.at : null;
          r.retired = h.kinds(events, 'generationRetired').map(e => e.data);
          r.aActions = h.actions(events, a.messageId).map(brief);
          r.bActions = h.actions(events, b.messageId).map(brief);
          r.siteHitsA = h.siteLog().filter(l => l.query.includes(`late=${tag}`) && !l.query.includes(`late=${tag}-B`)).length;
          r.siteHitsB = h.siteLog().filter(l => l.query.includes(`late=${tag}-B`)).length;
          const reply = r.releasedReply;
          h.assert.ok(reply.error || reply.result?.admitted === false, `${agent}/${mode}: A's Begin is refused`);
          h.assert.ok(r.bGeneration > r.heldGeneration, `${agent}/${mode}: B runs on a new generation`);
          h.assert.equal(r.siteHitsA, 0, `${agent}/${mode}: the site saw no request from A's tool`);
          h.assert.ok(!events.some(e => e.data?.actionId === r.heldAction && e.kind === 'actionAdmitted'), `${agent}/${mode}: A's held action was never admitted`);
          h.assert.ok(r.bActions.every(x => x.actionId !== r.heldAction), `${agent}/${mode}: B shows nothing from A`);
          h.assert.ok(r.siteHitsB >= 1, `${agent}/${mode}: B ran`);
        };
        try { await run(); ev.runs.at(-1).pass = true; } catch (e) { ev.runs.at(-1).pass = false; ev.runs.at(-1).failure = String(e.message || e).slice(0, 400); }
      }
      const failedRuns = ev.runs.filter(r => !r.pass);
      if (failedRuns.length) throw new Error(`late-Begin runs failing: ${failedRuns.map(r => `${r.agent}/${r.mode}: ${r.failure}`).join(' | ')}`);
      const restarts = ev.runs.map(r => r.restartMs).filter(x => x != null);
      ev.restartMs = { max: Math.max(...restarts), all: ev.runs.map(r => `${r.agent}/${r.mode}: ${r.restartMs}`) };
      if (ev.runs.some(r => r.restartMs == null || r.restartMs >= 5000)) return { status: 'fail', note: 'restart cost from turnEnded to B ready is not under 5 s for every backend' };
    },
  },
  {
    // chrome_use_batch (mcp.rs call_batch): every step runs as its own leased
    // call with its own action id and journal target, and a failing middle
    // step stops the rest.
    id: 21, name: 'Batch: an action per step, stop at the first failure', timeout: 180,
    async run(h, ev) {
      const conv = await h.create('codex');
      const draftsBefore = h.siteLog().filter(l => l.path === '/api/draft').length;
      const text = h.scenario('c21', { steps: [
        { tool: 'chrome_use_batch', args: { actions: [
          { tool: 'chrome_use_open', args: { url: h.site('/form') } },
          { tool: 'chrome_use_fill', args: { selector: '#name', value: 'Alice' } },
          { tool: 'chrome_use_click', args: { selector: '#save-ok' } },
        ] }, save: 'b1' },
        { tool: 'chrome_use_batch', args: { actions: [
          { tool: 'chrome_use_fill', args: { selector: '#name', value: 'Bob' } },
          { tool: 'chrome_use_click', args: { selector: '#does-not-exist', timeoutMs: 3000 } },
          { tool: 'chrome_use_click', args: { selector: '#save-ok' } },
        ] }, save: 'b2' },
        { say: 'Ran two batches.' },
      ] });
      const { messageId } = await h.send(conv.id, text);
      const events = await h.turnEnd(conv.id, messageId);
      const t = turnOf(h, events, messageId);
      ev.actions = t.actions.map(brief);
      ev.turnEnded = t.end; ev.assessment = t.final;
      const batches = h.backendLog().filter(l => l.event === 'tool' && l.tool === 'chrome_use_batch' && l.scenario === 'c21').map(l => l.batch);
      ev.batches = batches;
      h.assert.equal(batches.length, 2, 'two batch calls logged');
      const [b1, b2] = batches;
      h.assert.deepEqual(b1.items.map(i => i.status), ['ok', 'ok', 'ok']);
      h.assert.equal(b1.ran, 3); h.assert.equal(b1.stopReason, null);
      h.assert.deepEqual(b2.items.map(i => i.status), ['ok', 'error', 'notRun']);
      h.assert.equal(b2.ran, 2); h.assert.match(b2.stopReason, /action 2 \(chrome_use_click\) failed/);
      // Journal first: one admitted lease and one browserActionTarget per step
      // that ran, in order, and nothing for the step after the failure.
      const ran = t.actions.filter(a => a.admitted).sort((a, b) => a.admitted.sequence - b.admitted.sequence);
      h.assert.deepEqual(ran.map(a => a.admitted.tool), ['chrome_use_open', 'chrome_use_fill', 'chrome_use_click', 'chrome_use_fill', 'chrome_use_click'], 'five leases, one per step that ran');
      h.assert.equal(new Set(ran.map(a => a.actionId)).size, 5, 'each step has its own action id');
      for (const [i, a] of ran.entries()) h.assert.ok(a.target, `step ${i + 1} (${a.admitted.tool}) has its own browserActionTarget`);
      h.assert.equal(ran[4].observed?.verdict, 'failed', 'the failing middle click is journaled as failed');
      // Then the batch reply: each item's action id should be the journal's.
      const replyIds = [...b1.items, ...b2.items.slice(0, 2)].map(i => i.actionId);
      ev.replyIdsMatchJournal = replyIds.map((id, i) => id === ran[i].actionId);
      if (!ev.replyIdsMatchJournal.every(Boolean)) ev.finding = 'a batch item reply does not carry its action id (see batches vs actions)';
      h.assert.equal(b2.items[2].actionId, null, 'the step after the failure has no action');
      const ids = ran.map(a => a.actionId);
      // Both batch tool steps link their actions.
      const tools = h.kinds(events, 'tool').filter(e => e.data.completed && e.data.messageId === messageId);
      ev.toolSteps = tools.map(e => ({ toolCallId: e.data.toolCallId, actionIds: e.data.actionIds }));
      h.assert.ok(tools.some(e => ids.slice(0, 3).every(id => e.data.actionIds?.includes(id))), 'the first batch step links its three actions');
      h.assert.ok(tools.some(e => ids.slice(3).every(id => e.data.actionIds?.includes(id))), 'the second batch step links its two actions');
      // The site saw Alice's draft once and never Bob's.
      const drafts = h.siteLog().filter(l => l.path === '/api/draft').slice(draftsBefore).map(l => l.body);
      ev.drafts = drafts;
      h.assert.deepEqual(drafts, ['Alice'], 'only the first batch saved; the click after the failure never ran');
      h.assert.equal(t.final.reason, 'notAssessed', 'batched input without an assessment is notAssessed');
    },
  },
  {
    // An assessment is owed only when a turn may have changed something
    // (evidence.rs turn_changed_state / READ_ONLY_TOOLS).
    id: 22, name: 'Assessment owed only after a change', timeout: 240,
    async run(h, ev) {
      const cases = [
        { name: 'c22read', expect: 'readOnly', steps: [
          { tool: 'chrome_use_open', args: { url: h.site('/list?page=1') } },
          { tool: 'chrome_use_scroll', args: { direction: 'down', amount: 300 } },
          { tool: 'chrome_use_snapshot', args: {} },
          { tool: 'chrome_use_read', args: {} },
          { tool: 'chrome_use_screenshot', args: {} },
          { tool: 'chrome_use_open', args: { url: h.site('/a') } },
          { tool: 'chrome_use_back', args: {} },
          { say: 'Looked around.' },
        ] },
        { name: 'c22batchread', expect: 'readOnly', steps: [
          { tool: 'chrome_use_batch', args: { actions: [
            { tool: 'chrome_use_open', args: { url: h.site('/a') } },
            { tool: 'chrome_use_snapshot', args: {} },
          ] } },
          { say: 'Read it in a batch.' },
        ] },
        { name: 'c22click', expect: 'notAssessed', steps: [
          { tool: 'chrome_use_open', args: { url: h.site('/form') } },
          { tool: 'chrome_use_click', args: { selector: '#save-ok' } },
          { say: 'Clicked save.' },
        ] },
        { name: 'c22batchclick', expect: 'notAssessed', steps: [
          { tool: 'chrome_use_batch', args: { actions: [
            { tool: 'chrome_use_open', args: { url: h.site('/form') } },
            { tool: 'chrome_use_click', args: { selector: '#save-ok' } },
          ] } },
          { say: 'Clicked save in a batch.' },
        ] },
      ];
      ev.cases = [];
      for (const c of cases) {
        const conv = await h.create('codex');
        const { messageId } = await h.send(conv.id, h.scenario(c.name, { steps: c.steps }));
        const events = await h.turnEnd(conv.id, messageId);
        const t = turnOf(h, events, messageId);
        const r = { name: c.name, expect: c.expect, outcome: t.end?.outcome, final: t.final && { source: t.final.source, status: t.final.status, reason: t.final.reason }, tools: t.actions.map(a => a.admitted?.tool), verdicts: t.actions.map(a => a.observed?.verdict) };
        ev.cases.push(r);
        if (c.name === 'c22click') r.panel = await h.screenshot('check22-click', conv.id);
        if (c.name === 'c22read') r.panel = await h.screenshot('check22-read', conv.id);
      }
      for (const r of ev.cases) {
        h.assert.equal(r.outcome, 'completed', `${r.name} completed`);
        h.assert.ok(r.tools.length > 0, `${r.name} ran browser actions`);
        h.assert.equal(r.final?.source, 'host', `${r.name}: host-written final`);
        h.assert.equal(r.final?.status, 'notChecked', `${r.name}: notChecked`);
        h.assert.equal(r.final?.reason, r.expect, `${r.name}: reason ${r.expect}`);
      }
    },
  },
  {
    // The real side panel reads a busy conversation with waitMs once the
    // service advertised readWaitMaxMs (service.rs conversationRead,
    // sidepanel.js poll/loop): far fewer reads than one per 600 ms, and
    // streamed text still shows promptly. Counted at the service proxy.
    id: 23, name: 'Side panel long-polls a busy conversation', timeout: 180,
    async run(h, ev) {
      const conv = await h.create('codex');
      const nonce = randomUUID().slice(0, 8);
      const panel = (h.panel ||= await h.openPanel());
      await h.rig.ev(`chrome.storage.local.set({ ab_panel_conversation: ${JSON.stringify(conv.id)}, ab_panel_conversation_scope: "all" })`);
      const tab = await h.rig.cdp.evaluate(panel.sid, `new URLSearchParams(location.search).get('tab')`).catch(() => null);
      if (tab) await h.rig.ev(`chrome.storage.session.set({ ['ab_panel_tab_${tab}']: ${JSON.stringify(conv.id)} })`);
      await h.rig.browser.send('Page.reload', {}, panel.sid);
      await h.sleep(1000);
      await h.waitFor(() => h.rig.cdp.evaluate(panel.sid, 'document.readyState === "complete"'), { label: 'panel reload' });
      await h.sleep(4000);
      const tokens = ['one', 'two', 'three', 'four', 'final'].map(w => `chunk-${w}-${nonce}`);
      const steps = [];
      for (const [i, token] of tokens.entries()) {
        steps.push({ sleep: i === 4 ? 9000 : 4000 }, { signal: `t${i}` }, { say: `Progress ${token}` });
      }
      steps.push({ sleep: 500 }, { signal: 'done' });
      const reads = h.rig.proxy.reads;
      const startIndex = reads.length;
      const startedAt = Date.now();
      const { messageId } = await h.send(conv.id, h.scenario('c23', { steps }));
      const seen = {};
      const transcriptHas = () => h.rig.cdp.evaluate(panel.sid, `(document.getElementById('transcript') || document.body).textContent`).catch(() => '');
      const signalAt = i => { try { return Number(fs.readFileSync(path.join(h.rig.accept, 'signals', `${conv.id}.t${i}`), 'utf8')); } catch { return null; } };
      const record = endedAt => {
        const win = reads.slice(startIndex).filter(r => r.conv === conv.id && r.at <= endedAt);
        ev.windowMs = endedAt - startedAt;
        ev.cadenceReads = Math.floor(ev.windowMs / 600);
        ev.latencyMs = tokens.map((token, i) => seen[token] && signalAt(i) ? seen[token] - signalAt(i) : null);
        ev.reads = { total: win.length, withWaitMs: win.filter(r => r.waitMs > 0).length, waited: win.filter(r => r.readWaited === true).length, plain: win.filter(r => !(r.waitMs > 0)).length, longestMs: Math.max(0, ...win.map(r => r.ms)), waitMsValues: [...new Set(win.map(r => r.waitMs))] };
        ev.readLog = win.map(r => ({ dt: r.at - startedAt, waitMs: r.waitMs, ms: r.ms, events: r.events, readWaited: r.readWaited }));
        // The 9 s quiet gap before the last chunk: reads overlapping the span
        // from 1 s after chunk four to chunk five.
        const t3 = signalAt(3), t4 = signalAt(4);
        if (t3 && t4) {
          const gap = win.filter(r => r.at < t4 && r.at + r.ms > t3 + 1000);
          ev.quietGap = { ms: t4 - t3 - 1000, reads: gap.length, heldMs: gap.map(r => r.ms) };
        }
        return win;
      };
      try {
        await h.waitFor(async () => {
          const text = await transcriptHas();
          for (const token of tokens) if (!seen[token] && text.includes(token)) seen[token] = Date.now();
          return h.hasSignal(conv.id, 'done') && tokens.every(token => seen[token]) ? true : null;
        }, { timeout: 90000, interval: 50, label: 'every streamed chunk in the side panel' });
      } catch (e) { record(Date.now()); ev.seen = seen; throw e; }
      record(Date.now());
      await h.turnEnd(conv.id, messageId);
      // Waiting reads must not duplicate what they deliver.
      await h.sleep(2000);
      const shown = await h.rig.cdp.evaluate(panel.sid, `(document.getElementById('transcript') || document.body).innerText`).catch(() => '');
      const times = s => shown.split(s).length - 1;
      ev.shownOnce = { send: times('run scenario c23'), tokens: tokens.map(times) };
      h.panelCheck(ev, ev.shownOnce.send === 1, 'one card for the message');
      h.panelCheck(ev, ev.shownOnce.tokens.every(n => n <= 1), 'no streamed chunk shown twice');
      h.assert.ok(ev.reads.withWaitMs > 0, 'the side panel sent waitMs once the service advertised readWaitMaxMs');
      h.assert.ok(ev.reads.longestMs >= 3000, 'at least one read was held by the service');
      h.assert.ok(ev.reads.total < ev.cadenceReads / 2, `${ev.reads.total} reads in ${ev.windowMs} ms; the 600 ms cadence would make ${ev.cadenceReads}`);
      h.assert.ok(ev.quietGap, 'chunk signals recorded');
      h.assert.ok(ev.quietGap.reads <= 3, `${ev.quietGap.reads} reads in the ${ev.quietGap.ms} ms quiet gap (the 600 ms cadence would make ~${Math.floor(ev.quietGap.ms / 600)})`);
      h.assert.ok(ev.quietGap.heldMs.some(ms => ms >= 7000), 'a read was held through the quiet gap');
      const sorted = ev.latencyMs.filter(x => x != null).sort((a, b) => a - b);
      ev.latencyP50 = sorted[Math.floor(sorted.length / 2)];
      h.assert.ok(sorted.at(-1) < 1500, `streamed text reaches the panel within 1.5 s (latencies ${ev.latencyMs.join(', ')} ms)`);
    },
  },
  {
    id: 'R', name: 'Real backends: scenarios 1, 4 and 12', timeout: 1500,
    async run(h, ev) {
      ev.runs = [];
      const backends = [];
      if (process.env.REAL_CODEX !== '0') backends.push({ agent: 'codex' });
      if (process.env.REAL_OPENCODE_BIN) backends.push({ agent: 'opencode', executable: process.env.REAL_OPENCODE_BIN, model: process.env.REAL_OPENCODE_MODEL });
      const prompts = {
        s1: () => ({ text: `In your browser session open ${h.site('/form')}, fill the Name field (#name) with Alice, then click the element with selector #does-not-exist (it does not exist; that failure is expected), then click the "Save draft" button (#save-ok) and confirm the status text says "Draft saved". Keep the answer to one sentence.` }),
        s4: (A) => ({ text: `This is my tab. Open ${h.site('/b')} in your own browser session, click the Act button (#act), then open ${h.site('/redirect')} and tell me in one sentence which URL it landed on.`, page: A }),
        s12: () => ({ text: `Use chrome_use_read on ${h.site('/static')}: open it, then call chrome_use_read four times in a row with no arguments and nothing in between. Then open ${h.site('/list?page=1')} and read each page through page 6 by clicking the "next" link (#next) and reading after each click. Answer in one sentence.` }),
      };
      for (const b of backends) {
        for (const s of ['s1', 's4', 's12']) for (let attempt = 1; attempt <= 2; attempt++) {
          const r = { agent: b.agent, scenario: s, attempt };
          ev.runs.push(r);
          try {
            const conv = await h.create(b.agent, { real: true, executable: b.executable, model: b.model });
            let A, C;
            if (s === 's4') { A = await h.openTab(h.site('/a')); C = await h.openTab(h.site('/c')); await h.activate(A); }
            const p = prompts[s](A);
            const m = await h.send(conv.id, p.text, { page: p.page });
            if (s === 's4') {
              await h.waitEvent(conv.id, 'browserActionTarget', d => d.messageId === m.messageId, 180000).catch(() => null);
              await h.activate(C);
            }
            const events = await h.turnEnd(conv.id, m.messageId, 400000);
            const t = turnOf(h, events, m.messageId);
            const tools = events.filter(e => e.kind === 'tool' && e.data.completed && e.data.messageId === m.messageId);
            r.outcome = t.end.outcome; r.error = t.end.error;
            r.ready = h.kinds(events, 'ready').map(e => ({ backendVersion: e.data.backendVersion, model: e.data.model }));
            r.actions = t.actions.map(brief);
            r.toolSteps = tools.map(e => ({ name: e.data.item?.tool || e.data.item?.name || e.data.item?.title, actionIds: e.data.actionIds, codemode: e.data.codemode }));
            r.linked = r.actions.filter(a => tools.some(e => e.data.actionIds?.includes(a.actionId))).length;
            r.assessment = t.final && { source: t.final.source, status: t.final.status, declaredStatus: t.final.declaredStatus, requirements: t.final.requirements?.map(q => ({ text: q.text, declared: q.declared, computed: q.computed, check: q.check?.kind })) };
            r.stalls = t.stalls.map(x => x.kind);
            r.answer = events.filter(e => e.kind === 'textFinal' && e.data.messageId === m.messageId).map(e => e.data.text).join(' ').slice(0, 400);
            r.summary = h.one(events, 'turnSummary', d => d.messageId === m.messageId)?.data;
            if (s === 's4') {
              const user = h.one(events, 'user', d => d.messageId === m.messageId).data;
              r.sentWithA = user.page?.tabId === A.tabId;
              r.mentionsC = JSON.stringify(events.filter(e => e.data?.messageId === m.messageId)).includes(C.url);
              r.actingPages = r.actions.filter(a => a.after?.provenance === 'actionReply').map(a => a.after.url);
            }
            r.pass = r.outcome === 'completed' && r.actions.length > 0 && r.actions.every(a => a.verdict || a.outcome) && (s !== 's4' || (r.sentWithA && !r.mentionsC));
          } catch (e) { r.error = String(e.message || e).slice(0, 500); r.pass = false; }
          // One retry, only when the provider refused the model before any tool ran.
          if (r.pass || !/deprecated|no longer available|set_config_option/i.test(r.error || '')) break;
          r.retried = true;
        }
      }
      if (!backends.length) return { status: 'skip', note: 'no real backend configured' };
      const failed = ev.runs.filter(r => !r.pass && !r.retried);
      if (failed.length) return { status: 'fail', note: `real runs not passing: ${failed.map(r => `${r.agent}/${r.scenario}`).join(', ')} (see evidence; real-model runs are recorded as they happened)` };
    },
  },
  {
    // A clean turn keeps its generation only for fixture-backed versions
    // (GENERATION_REUSE, service.rs); every other turn end retires it and the
    // next message resumes the backend session on a new process. Real
    // backends: a clean second message, then a stopped third and a fourth
    // that must resume with the conversation's memory.
    id: 'R2', name: 'Real backends: reuse after a clean turn, resume after Stop', timeout: 1200,
    async run(h, ev) {
      ev.runs = [];
      const allowlist = { codex: ['0.162.1'], claude: ['2.1.300'] };
      const backends = [];
      if (process.env.REAL_CODEX !== '0') backends.push({ agent: 'codex' });
      if (process.env.REAL_OPENCODE_BIN) backends.push({ agent: 'opencode', executable: process.env.REAL_OPENCODE_BIN });
      for (const b of backends) for (let attempt = 1; attempt <= 2; attempt++) {
        const r = { agent: b.agent, attempt };
        ev.runs.push(r);
        try {
          const conv = await h.create(b.agent, { real: true, executable: b.executable });
          const turn = async text => { const m = await h.send(conv.id, text); const e = await h.turnEnd(conv.id, m.messageId, 300000); return { m, e, end: h.one(e, 'turnEnded', d => d.messageId === m.messageId), started: h.one(e, 'turnStarted', d => d.messageId === m.messageId) }; };
          const t1 = await turn(`Open ${h.site('/a')} in your browser session and tell me its page title in one short sentence.`);
          r.first = { outcome: t1.end.data.outcome, generation: t1.end.data.generation, error: t1.end.data.error };
          if (r.first.outcome !== 'completed') throw new Error(`first turn ${r.first.outcome}: ${r.first.error}`);
          const version = h.kinds(t1.e, 'ready')[0]?.data.backendVersion;
          r.backendVersion = version;
          r.reuseExpected = (allowlist[b.agent] || []).includes(version);
          const t2 = await turn(`Now open ${h.site('/b')} and tell me its page title in one short sentence.`);
          r.second = { outcome: t2.end.data.outcome, generation: t2.started.data.generation };
          // A third message stopped while it runs, then a fourth that must resume.
          const m3 = await h.send(conv.id, `Open ${h.site('/slow?ms=20000')} and wait for it to finish loading, then tell me its heading.`);
          await h.waitEvent(conv.id, 'actionAdmitted', d => d.messageId === m3.messageId, 180000);
          await h.rig.service.call('conversationStop', { conversationId: conv.id });
          const e3 = await h.turnEnd(conv.id, m3.messageId, 120000);
          const end3 = h.one(e3, 'turnEnded', d => d.messageId === m3.messageId);
          r.third = { outcome: end3.data.outcome, generation: end3.data.generation, retired: h.kinds(e3, 'generationRetired').map(e => e.data) };
          const m4 = await h.send(conv.id, 'Without using any tools, list the titles of the pages you opened earlier in this conversation, in one short sentence.');
          r.resumeQueue = await h.rig.service.tryCall('conversationResumeQueue', { conversationId: conv.id });
          const e4 = await h.turnEnd(conv.id, m4.messageId, 300000);
          const started4 = h.one(e4, 'turnStarted', d => d.messageId === m4.messageId);
          const end4 = h.one(e4, 'turnEnded', d => d.messageId === m4.messageId);
          const ready4 = e4.find(e => e.kind === 'ready' && e.sequence > end3.sequence);
          r.fourth = { outcome: end4.data.outcome, generation: started4.data.generation, continuation: started4.data.continuation, restartMs: ready4 ? ready4.at - end3.at : null, sessions: [...new Set(h.kinds(e4, 'ready').map(e => e.data.sessionId))] };
          r.answer4 = e4.filter(e => (e.kind === 'textFinal' || e.kind === 'textDelta') && e.data.messageId === m4.messageId).map(e => e.data.text).join('').slice(0, 300);
          r.pass = r.second.outcome === 'completed'
            && (r.reuseExpected ? r.second.generation === r.first.generation : r.second.generation > r.first.generation)
            && r.third.outcome === 'interrupted' && r.fourth.outcome === 'completed' && r.fourth.generation > r.third.generation
            && !!ready4 && r.fourth.sessions.length === 1 && /Page A/i.test(r.answer4) && /Page B/i.test(r.answer4);
        } catch (e) { r.error = String(e.message || e).slice(0, 500); r.pass = false; }
        if (r.pass || !/deprecated|no longer available|set_config_option/i.test(JSON.stringify(r))) break;
        r.retried = true;
      }
      const failed = ev.runs.filter(r => !r.pass && !r.retried);
      if (failed.length) return { status: 'fail', note: `not passing: ${failed.map(r => r.agent).join(', ')}` };
    },
  },
  {
    // Runs last: its old-extension part registers a second relay for the profile.
    id: 15, name: 'Old journal and upgrade retry', timeout: 600,
    async run(h, ev) {
      h.assert.ok(process.env.OLD_BIN && fs.existsSync(process.env.OLD_BIN), 'needs the v1.5.214 binary (OLD_BIN)');
      const rig = h.rig;
      // 1. A v1.5.214 service in its own root writes the conversation.
      const oldHome = path.join(rig.work, 'home-old');
      const oldRoot = path.join(oldHome, '.chrome-use', 'agent-panel');
      const oldBin = path.join(rig.work, 'bin', 'chrome-use-v1.5.214');
      fs.copyFileSync(process.env.OLD_BIN, oldBin); fs.chmodSync(oldBin, 0o755);
      const oldJson = path.join(oldRoot, 'profiles', rig.profile, 'service.json');
      const { spawn } = await import('node:child_process');
      const proc = spawn(oldBin, ['__panel-service', '--profile', rig.profile, '--data-dir', oldRoot], { env: { ...rig.serviceEnv, HOME: oldHome }, stdio: 'ignore', detached: true });
      proc.unref();
      await h.waitFor(() => fs.existsSync(oldJson), { timeout: 20000, label: 'old service.json' });
      const old = new Service(oldJson);
      const conv = (await old.call('conversationCreate', { agentId: 'codex', executable: rig.backend('codex'), fullAccess: true })).conversation;
      const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==';
      const attachment = (await old.call('conversationAttachmentPut', { conversationId: conv.id, data: png })).attachment;
      const tok = `SYNTH_OLDTOK_${randomUUID().slice(0, 8)}`;
      const page = { tabId: 7, url: h.site(`/b?access_token=${tok}&x=1`), title: 'Page B' };
      const m1 = randomUUID();
      const text1 = h.scenario('c15old', { steps: [{ say: 'Old build reply.' }] });
      await old.call('conversationSend', { conversationId: conv.id, messageId: m1, text: text1, page, attachments: [attachment] });
      await h.waitFor(async () => { const r = await old.call('conversationRead', { conversationId: conv.id, after: 0 }); return r.journal.events.some(e => e.kind === 'terminal') && r.conversation.phase === 'idle'; }, { timeout: 60000, label: 'old turn done' });
      await old.tryCall('serviceStop', {});
      await h.waitFor(() => { try { process.kill(proc.pid, 0); return false; } catch { return true; } }, { timeout: 20000, label: 'old service exit' });
      const oldFolder = path.join(oldRoot, 'profiles', rig.profile, 'conversations', conv.id);
      const oldBytes = fs.readFileSync(path.join(oldFolder, 'events.jsonl'));
      ev.oldKinds = oldBytes.toString().trim().split('\n').map(l => JSON.parse(l).kind);
      // 2. Move it into this build's store while this build's service is stopped.
      const { stopService, startService } = await import('./rig.mjs');
      await stopService(rig);
      const store = path.join(rig.profileDir, 'conversations');
      fs.cpSync(oldFolder, path.join(store, conv.id), { recursive: true });
      const oldIndex = JSON.parse(fs.readFileSync(path.join(oldRoot, 'profiles', rig.profile, 'conversations', 'index.json'), 'utf8'));
      const indexPath = path.join(store, 'index.json');
      const index = JSON.parse(fs.readFileSync(indexPath, 'utf8'));
      index[conv.id] = oldIndex[conv.id];
      fs.writeFileSync(indexPath, JSON.stringify(index), { mode: 0o600 });
      await startService(rig);
      // 3. It opens; the retry with the same id is a duplicate (raw, then projection).
      const read = await h.journal(conv.id);
      ev.readKinds = read.events.map(e => e.kind);
      const oldUser = read.events.find(e => e.kind === 'user');
      ev.projectedPage = oldUser.data.page;
      const raw = await rig.service.tryCall('conversationSend', { conversationId: conv.id, messageId: m1, text: text1, page, attachments: [attachment] });
      const projected = await rig.service.tryCall('conversationSend', { conversationId: conv.id, messageId: m1, text: text1, page: oldUser.data.page, attachments: [attachment] });
      ev.rawRetry = raw.ok ? 'ok' : raw.error; ev.projectedRetry = projected.ok ? 'ok' : projected.error;
      h.assert.equal(raw.ok, true, 'raw retry after the upgrade is accepted as a duplicate');
      h.assert.equal(projected.ok, true, 'retry with the projected URL is accepted as a duplicate');
      // 4. A new message runs; the old lines are byte-identical.
      const m2 = await h.send(conv.id, h.scenario('c15new', { steps: [{ tool: 'chrome_use_open', args: { url: h.site('/a') } }, { say: 'New build reply.' }] }));
      const events = await h.turnEnd(conv.id, m2.messageId);
      h.assert.equal(events.filter(e => e.kind === 'user' && e.data.messageId === m1).length, 1, 'no second user event for the old message');
      const now = fs.readFileSync(path.join(store, conv.id, 'events.jsonl'));
      ev.oldLinesIdentical = now.subarray(0, oldBytes.length).equals(oldBytes);
      h.assert.ok(ev.oldLinesIdentical, 'old journal lines are byte-identical');
      ev.newTurn = { outcome: h.one(events, 'turnEnded', d => d.messageId === m2.messageId)?.data.outcome };
      h.assert.equal(ev.newTurn.outcome, 'completed');
      ev.panel = await h.screenshot('check15-upgraded', conv.id);
      h.panelCheck(ev, /not recorded/i.test(ev.panel.transcript), 'old turn shows "not recorded" labels');
      // 5. The v1.5.214 extension against this build: rows render, an approval can be answered.
      const pending = await h.create('codex', { fullAccess: false });
      const pm = await h.send(pending.id, h.scenario('c15approval', { steps: [{ request: { kind: 'command', tool: 'chrome_use_click' } }, { say: 'approval answered' }] }));
      await h.waitEvent(pending.id, 'request', () => true, 60000);
      const oldUd = path.join(rig.work, 'chrome-old');
      fs.mkdirSync(path.join(oldUd, 'NativeMessagingHosts'), { recursive: true });
      fs.writeFileSync(path.join(oldUd, 'NativeMessagingHosts', 'com.agent_browser.connect.json'), JSON.stringify({ name: 'com.agent_browser.connect', description: 'old ext', path: path.join(rig.work, 'nm-host.sh'), type: 'stdio', allowed_origins: ['chrome-extension://ciiljdlhdpfckdcfkphgmfalanpdejep/'] }));
      const { launch, api } = await import('../inspect-acceptance/lib.mjs');
      const oldArgs = ['--headless=new', `--load-extension=${process.env.OLD_EXT_DIR}`, `--disable-extensions-except=${process.env.OLD_EXT_DIR}`, '--window-size=1280,900'];
      let b2 = await launch({ chrome: process.env.CHROME, port: 9372, userDataDir: oldUd, args: oldArgs });
      try {
        let A2 = api(b2);
        let sw = await A2.worker();
        ev.oldExtensionVersion = await A2.evaluate(sw.sid, 'chrome.runtime.getManifest().version');
        // Bind the old extension to this run's profile: write its storage, then
        // restart the browser on the same profile so its first hello carries it.
        await A2.evaluate(sw.sid, `chrome.storage.local.set({ ab_profile_id: ${JSON.stringify(rig.profile)}, ab_panel_conversation: ${JSON.stringify(conv.id)}, ab_panel_conversation_scope: 'all' })`);
        await h.sleep(1000);
        b2.close();
        await h.sleep(2000);
        b2 = await launch({ chrome: process.env.CHROME, port: 9372, userDataDir: oldUd, args: oldArgs });
        A2 = api(b2);
        sw = await A2.worker();
        // A worker attached while it starts can lack its extension bindings for a moment.
        ev.oldExtensionProfile = await h.waitFor(async () => (await A2.evaluate(sw.sid, `typeof chrome === 'object' && chrome.storage ? chrome.storage.local.get('ab_profile_id') : null`))?.ab_profile_id, { timeout: 20000, label: 'old extension storage' });
        h.assert.equal(ev.oldExtensionProfile, rig.profile);
        await h.sleep(4000);
        const openOld = async () => {
          const win = await A2.evaluate(sw.sid, 'chrome.windows.getLastFocused()');
          const { targetId } = await b2.send('Target.createTarget', { url: 'chrome-extension://ciiljdlhdpfckdcfkphgmfalanpdejep/sidepanel.html?opener=1' });
          const os = await A2.attach(targetId);
          await h.waitFor(() => A2.evaluate(os, 'document.readyState === "complete" && !!document.body'));
          await h.sleep(500);
          await A2.evaluate(os, `(() => { const b = document.createElement('button'); b.style = 'position:fixed;left:0;top:0;width:200px;height:80px;z-index:2147483647'; b.onclick = () => chrome.sidePanel.open({ windowId: ${win.id} }); (document.body || document.documentElement).append(b); return true; })()`);
          await A2.click(os, 50, 40);
          const t = await h.waitFor(async () => (await b2.send('Target.getTargets')).targetInfos.find(x => x.url.endsWith('/sidepanel.html')), { label: 'old side panel' });
          return A2.attach(t.targetId);
        };
        const ps = await openOld();
        await h.sleep(4000);
        const shot = async (name, sid) => { const s = await b2.send('Page.captureScreenshot', { format: 'png' }, sid); fs.writeFileSync(path.join(h.out, `panel-${name}.png`), Buffer.from(s.data, 'base64')); return A2.evaluate(sid, `(document.getElementById('transcript') || document.body).innerText`); };
        // A journal written by this build with every evidence kind (check 7's or this one).
        const rich = h.state.c7?.conv.id || conv.id;
        await A2.evaluate(sw.sid, `chrome.storage.local.set({ ab_panel_conversation: ${JSON.stringify(rich)} })`);
        await b2.send('Page.reload', {}, ps); await h.sleep(4000);
        ev.oldPanelRich = (await shot('check15-oldext-newjournal', ps)).slice(0, 2000);
        h.assert.ok(!/\[object Object\]/.test(ev.oldPanelRich), 'v1.5.214 panel: no [object Object]');
        h.assert.ok(ev.oldPanelRich.length > 20, 'v1.5.214 panel rendered the journal');
        await A2.evaluate(sw.sid, `chrome.storage.local.set({ ab_panel_conversation: ${JSON.stringify(pending.id)} })`);
        await b2.send('Page.reload', {}, ps); await h.sleep(4000);
        ev.oldPanelApproval = (await shot('check15-oldext-approval', ps)).slice(0, 1500);
        const clicked = await A2.evaluate(ps, `(() => { const b = [...document.querySelectorAll('button')].find(x => /^(Allow|Approve|Accept)/i.test(x.textContent.trim())); if (!b) return null; b.click(); return b.textContent.trim(); })()`);
        ev.oldPanelClicked = clicked;
        h.assert.ok(clicked, 'v1.5.214 panel shows an Allow button');
        const pe = await h.turnEnd(pending.id, pm.messageId, 60000);
        const reply = h.backendLog().find(l => l.event === 'requestReply' && l.scenario === 'c15approval');
        ev.oldPanelReply = reply?.reply;
        h.assert.equal(reply?.reply?.allowed, true, 'the v1.5.214 panel answered the approval');
        h.assert.equal(h.one(pe, 'turnEnded', d => d.messageId === pm.messageId).data.outcome, 'completed');
      } finally { b2.close(); }
    },
  },
];
