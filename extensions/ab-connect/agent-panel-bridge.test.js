import { readFileSync } from 'node:fs';
import test from 'node:test';
import assert from 'node:assert/strict';
import { AgentPanelBridge, isAgentPanelSender } from './agent-panel-bridge.js';

test('default browser timers retain the global receiver rather than the bridge instance', async () => {
  const originalSet = globalThis.setTimeout, originalClear = globalThis.clearTimeout;
  const messages = [];
  try {
    globalThis.setTimeout = function () { assert.equal(this,globalThis); return 42; };
    globalThis.clearTimeout = function (timer) { assert.equal(this,globalThis); assert.equal(timer,42); };
    const bridge = new AgentPanelBridge({send:message=>messages.push(message)});
    const pending = bridge.request('discover');
    bridge.receive({method:'agentPanelReply',requestId:messages[0].requestId,result:{schemaVersion:1,agents:[]}});
    assert.deepEqual((await pending).agents,[]);
  } finally { globalThis.setTimeout = originalSet; globalThis.clearTimeout = originalClear; }
});

test('queue mutation replies must prove the requested original and replacement identities', async () => {
  for (const operation of ['conversationQueueEdit','conversationQueueRemove']) {
    const {bridge,messages}=setup();
    const pending=bridge.request(operation,{conversationId:'chat',messageId:'original',replacementId:'replacement'});
    bridge.receive({method:'agentPanelReply',requestId:messages[0].requestId,result:{schemaVersion:1,conversation:{id:'chat',phase:'running'},queueChange:{messageId:'wrong',replacementId:'replacement',kind:operation==='conversationQueueEdit'?'edited':'removed'}}});
    await assert.rejects(pending,/Malformed/);
  }
});

test('message status validates identity and never interprets an absent ID as rejection', async () => {
  for (const [message, valid] of [
    [{ id: 'message', known: true, status: 'previouslyAccepted' }, true],
    [{ id: 'message', known: false, status: 'unconfirmed' }, true],
    [{ id: 'wrong', known: true, status: 'active' }, false],
    [{ id: 'message', known: false, status: 'rejected' }, false],
    [{ id: 'message', known: true, status: 'unconfirmed' }, false],
  ]) {
    const { bridge, messages } = setup();
    const reply = bridge.request('conversationMessageStatus', { conversationId: 'chat', messageId: 'message' });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, conversation: { id: 'chat', phase: 'idle' }, message } });
    if (valid) assert.deepEqual((await reply).message, message);
    else await assert.rejects(reply, /Malformed/);
  }
});

function setup(options = {}) {
  const messages = [], timers = new Map();
  let next = 0;
  const bridge = new AgentPanelBridge({
    send: message => messages.push(message),
    schedule: fn => { timers.set(++next, fn); return next; },
    cancel: id => timers.delete(id), ...options,
  });
  return { bridge, messages, timers };
}

test('out-of-order native replies retain their request identity', async () => {
  const { bridge, messages, timers } = setup();
  const a = bridge.request('discover'), b = bridge.request('discover');
  bridge.receive({ method: 'agentPanelReply', requestId: messages[1].requestId, result: { schemaVersion: 1, agents: [] } });
  bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, error: 'Host discovery failed' });
  assert.deepEqual(await b, { schemaVersion: 1, agents: [] });
  await assert.rejects(a, /Host discovery failed/);
  assert.equal(timers.size, 0);
});

test('disconnect rejects work; stale replies cannot settle a new connection', async () => {
  const { bridge, messages } = setup();
  const old = bridge.request('discover');
  bridge.disconnect('Connection ended');
  await assert.rejects(old, /Connection ended/);
  const current = bridge.request('discover');
  assert.notEqual(messages[0].requestId, messages[1].requestId);
  bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: 'stale' });
  assert.equal(bridge.pending.size, 1);
  bridge.receive({ method: 'agentPanelReply', requestId: messages[1].requestId, result: { schemaVersion: 1, agents: [] } });
  assert.deepEqual(await current, { schemaVersion: 1, agents: [] });
});

test('timeout names uncertainty and never resends', async () => {
  const { bridge, messages, timers } = setup();
  const result = bridge.request('discover');
  [...timers.values()][0]();
  await assert.rejects(result, /not replayed/);
  assert.equal(messages.length, 1);
  assert.equal(bridge.pending.size, 0);
  assert.equal(bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: 'late' }), true);
});

test('malformed native reply fails instead of claiming success', async () => {
  const { bridge, messages } = setup();
  const result = bridge.request('discover');
  bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId });
  await assert.rejects(result, /Malformed/);
});

test('unsupported schema and null results do not report success', async () => {
  for (const result of [null, { schemaVersion: 2, agents: [] }, { schemaVersion: 1, agents: null }]) {
    const { bridge, messages } = setup();
    const pending = bridge.request('discover');
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result });
    await assert.rejects(pending, /Malformed/);
  }
});

test('worker recreation cannot reuse the previous worker request ids', async () => {
  const a = setup(), b = setup();
  const pendingA = a.bridge.request('discover'), pendingB = b.bridge.request('discover');
  assert.notEqual(a.messages[0].requestId, b.messages[0].requestId);
  a.bridge.disconnect(); b.bridge.disconnect();
  await assert.rejects(pendingA, /disconnected/);
  await assert.rejects(pendingB, /disconnected/);
});

test('failed send and disconnected port do not leave a pending request', async () => {
  const { bridge, timers } = setup({ send() { throw new Error('No host'); } });
  await assert.rejects(bridge.request('discover'), /No host/);
  assert.equal(bridge.pending.size, 0);
  assert.equal(timers.size, 0);
});

test('unknown operations and overload fail before reaching the host', async () => {
  const { bridge, messages } = setup({ maxPending: 1 });
  await assert.rejects(bridge.request('arbitrary-shell'), /Unsupported/);
  const pending = bridge.request('discover');
  await assert.rejects(bridge.request('discover'), /Too many/);
  assert.equal(messages.length, 1);
  bridge.disconnect();
  await assert.rejects(pending, /disconnected/);
});

test('non-panel CDP and health messages pass through unchanged', () => {
  const { bridge } = setup();
  assert.equal(bridge.receive({ method: 'pong' }), false);
  assert.equal(bridge.receive({ method: 'forwardCDPCommand', params: {} }), false);
});

test('only packaged extension pages may invoke native agent services', () => {
  const runtime = { id: 'own', getURL: path => `chrome-extension://own/${path}` };
  assert.equal(isAgentPanelSender({ id: 'own', url: runtime.getURL('sidepanel.html') }, runtime), true);
  assert.equal(isAgentPanelSender({ id: 'own', url: runtime.getURL('options.html') }, runtime), true);
  // options_ui.open_in_tab: the options page runs as the top frame of a tab.
  assert.equal(isAgentPanelSender({ id: 'own', url: runtime.getURL('options.html'), tab: { id: 7 }, frameId: 0 }, runtime), true);
  // "Open in a tab": the panel as the top frame of a normal tab, with its
  // conversation in the query.
  assert.equal(isAgentPanelSender({ id: 'own', url: runtime.getURL('sidepanel.html') + '?mode=tab&conversation=c1', tab: { id: 9 }, frameId: 0 }, runtime), true);
  assert.equal(isAgentPanelSender({ id: 'own', url: runtime.getURL('sidepanel.html') + '?mode=tab', tab: { id: 9 }, frameId: 0 }, runtime), true);
  for (const sender of [
    { id: 'other', url: runtime.getURL('sidepanel.html') },
    { id: 'other', url: runtime.getURL('sidepanel.html') + '?mode=tab', tab: { id: 9 }, frameId: 0 },
    { id: 'own', url: 'https://example.com/' },
    { id: 'own', url: 'https://example.com/sidepanel.html', tab: { id: 1 }, frameId: 0 },
    // A frame inside a tab, or a tab sender that names no frame.
    { id: 'own', url: runtime.getURL('sidepanel.html'), tab: { id: 1 } },
    { id: 'own', url: runtime.getURL('sidepanel.html') + '?mode=tab', tab: { id: 1 }, frameId: 2 },
    { id: 'own', url: runtime.getURL('options.html'), tab: { id: 7 }, frameId: 3 },
    { id: 'own', url: runtime.getURL('popup.html'), tab: { id: 7 }, frameId: 0 },
    { id: 'own', url: runtime.getURL('inspect-frame.html'), tab: { id: 7 }, frameId: 4 },
    { id: 'own', url: 'not a url' },
  ]) assert.equal(isAgentPanelSender(sender, runtime), false);
});

test('the pages that reach agent services are not web-accessible, so no site can frame them', () => {
  const manifest = JSON.parse(readFileSync(new URL('./manifest.json', import.meta.url), 'utf8'));
  const exposed = (manifest.web_accessible_resources || []).flatMap(entry => entry.resources);
  for (const page of ['sidepanel.html', 'sidepanel.js', 'options.html']) assert.equal(exposed.includes(page), false, page);
  assert.equal(exposed.some(resource => resource.includes('*')), false);
});

test('tab grant replies prove the outcome they report', async () => {
  for (const [tabGrant, valid] of [
    [{ granted: true, tabId: 7, adopted: true }, true],
    [{ granted: true, tabId: 7, adopted: false, error: 'refused' }, true],
    [{ granted: false }, true],
    [{ granted: true, tabId: 7 }, false],
    [{ granted: true, adopted: true }, false],
    [{ granted: false, adopted: true }, false],
    [{}, false],
  ]) {
    const { bridge, messages } = setup();
    const pending = bridge.request('conversationTabGrant', { conversationId: 'chat', grant: null });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, conversation: { id: 'chat', phase: 'idle' }, tabGrant } });
    if (valid) assert.deepEqual((await pending).tabGrant, tabGrant);
    else await assert.rejects(pending, /Malformed/);
  }
});

test('configuration replies must match the requested operation and real outcome', async () => {
  const { bridge, messages } = setup();
  const read = bridge.request('configRead', { agentId: 'codex' });
  bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId,
    result: { schemaVersion: 1, configuration: { agentId: 'codex', fields: [], fingerprint: 'fixture' } } });
  assert.equal((await read).configuration.agentId, 'codex');
  const apply = bridge.request('configApply', { agentId: 'codex', planId: 'fixture' });
  bridge.receive({ method: 'agentPanelReply', requestId: messages[1].requestId,
    result: { schemaVersion: 1, configuration: { agentId: 'codex', planId: 'fixture', files: [], phase: 'planned' } } });
  await assert.rejects(apply, /Malformed/);
  const restore = bridge.request('configRestore', { agentId: 'codex', planId: 'fixture' });
  bridge.receive({ method: 'agentPanelReply', requestId: messages[2].requestId,
    result: { schemaVersion: 1, configuration: { agentId: 'codex', planId: 'fixture', files: [], phase: 'restoreConflicts', conflicts: [['model']] } } });
  assert.deepEqual((await restore).configuration.conflicts, [['model']]);
});

test('configuration mutation timeout and disconnect retain uncertainty and never replay', async () => {
  const { bridge, messages, timers } = setup();
  const apply = bridge.request('configApply', { agentId: 'codex', planId: 'fixture' });
  [...timers.values()][0]();
  await assert.rejects(apply, /outcome could not be confirmed/);
  const restore = bridge.request('configRestore', { agentId: 'codex', planId: 'fixture' });
  bridge.disconnect('Host ended');
  await assert.rejects(restore, /outcome is unconfirmed/);
  assert.equal(messages.length, 2);
});

test('a reply for a different agent or plan cannot confirm a configuration effect', async () => {
  for (const configuration of [
    { agentId: 'claude', planId: 'requested', files: [], phase: 'applied' },
    { agentId: 'codex', planId: 'different', files: [], phase: 'applied' },
  ]) {
    const { bridge, messages } = setup();
    const result = bridge.request('configApply', { agentId: 'codex', planId: 'requested' });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, configuration } });
    await assert.rejects(result, /Malformed/);
  }
});

test('conversation timeout and disconnect never cause message resubmission', async () => {
  const { bridge, messages, timers } = setup();
  const result = bridge.request('conversationSend', { conversationId: 'chat', messageId: 'stable', text: 'fixture' });
  [...timers.values()][0]();
  await assert.rejects(result, /no message was replayed/);
  assert.equal(messages.length, 1);
  const stopping = bridge.request('conversationStop', { conversationId: 'chat' });
  bridge.disconnect();
  await assert.rejects(stopping, /without resending/);
});

test('conversation replies must match both chat and message identities', async () => {
  for (const result of [
    { schemaVersion: 1, conversation: { id: 'other', phase: 'running' }, message: { id: 'message', accepted: true, replayed: false } },
    { schemaVersion: 1, conversation: { id: 'chat', phase: 'running' }, message: { id: 'other', accepted: true, replayed: false } },
  ]) {
    const { bridge, messages } = setup();
    const pending = bridge.request('conversationSend', { conversationId: 'chat', messageId: 'message', text: 'fixture' });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result });
    await assert.rejects(pending, /Malformed/);
  }
});

test('delete replies must name the requested conversation and report what was removed', async () => {
  const good = {id:'chat',cliHistory:{removed:['/x'],failed:[]},browserSession:{session:'panel-chat',closed:true}};
  for (const [deleted, valid] of [[good,true],[{...good,id:'other'},false],[{id:'chat'},false],[{...good,browserSession:{}},false]]) {
    const {bridge,messages}=setup();
    const pending=bridge.request('conversationDelete',{conversationId:'chat'});
    bridge.receive({method:'agentPanelReply',requestId:messages[0].requestId,result:{schemaVersion:1,deleted}});
    if (valid) assert.equal((await pending).deleted.id,'chat'); else await assert.rejects(pending,/Malformed/);
  }
});

test('slow operations wait longer than the native host does before giving up', () => {
  const delays = {};
  const bridge = new AgentPanelBridge({ send() {}, schedule: (callback, delay) => { delays[Object.keys(delays).length] = delay; return 1; }, cancel() {} });
  bridge.request('agentInspect', { agentId: 'opencode' }).catch(() => {});
  bridge.request('conversationDelete', { conversationId: 'c' }).catch(() => {});
  bridge.request('conversationList').catch(() => {});
  assert.deepEqual(Object.values(delays), [35000, 50000, 15000]);
});

test('a waiting read gets the bridge timeout plus its wait, and a timeout names the operation', async () => {
  const timers = [];
  const bridge = new AgentPanelBridge({ send() {}, schedule: (callback, delay) => { timers.push({ callback, delay }); return timers.length; }, cancel() {} });
  const reads = [
    bridge.request('conversationRead', { conversationId: 'c', after: 1, waitMs: 8000 }),
    bridge.request('conversationRead', { conversationId: 'c', after: 1 }),
    bridge.request('conversationRead', { conversationId: 'c', after: 1, waitMs: 600000 }),
    bridge.request('conversationRead', { conversationId: 'c', after: 1, waitMs: 'soon' }),
  ];
  assert.deepEqual(timers.map(t => t.delay), [23000, 15000, 23000, 15000]);
  for (const timer of timers) timer.callback();
  for (const read of reads) await assert.rejects(read, /did not answer the agent panel request \(conversationRead\)/);
});

test('turn evidence operations are allowed with their own budgets; agent-only operations are not', async () => {
  const delays = [];
  const bridge = new AgentPanelBridge({ send() {}, schedule: (fn, delay) => { delays.push(delay); return delays.length; }, cancel() {}, maxPending: 64 });
  for (const operation of ['conversationArtifactRead', 'conversationRecoveryReview', 'conversationRecoveryTerminate', 'conversationRecoveryFork']) void bridge.request(operation, { conversationId: 'chat' }).catch(() => {});
  assert.deepEqual(delays, [12000, 17000, 17000, 12000]);
  for (const operation of ['agentActionBegin', 'agentActionReport', 'agentDeliveryReport', 'agentTaskAssess', 'agentRecordingAuthorize']) await assert.rejects(bridge.request(operation, {}), /Unsupported/);
  bridge.disconnect('test end');
});

test('artifact chunks must name the requested artifact, offset and a sha256 digest', async () => {
  const digest = `sha256:${'a'.repeat(64)}`;
  for (const [result, valid] of [
    [{ artifactId: 'art', offset: 0, data: 'AA==', total: 1, digest }, true],
    [{ artifactId: 'other', offset: 0, data: 'AA==', total: 1, digest }, false],
    [{ artifactId: 'art', offset: 4, data: 'AA==', total: 1, digest }, false],
    [{ artifactId: 'art', offset: 0, data: 7, total: 1, digest }, false],
    [{ artifactId: 'art', offset: 0, data: 'AA==', total: 1, digest: 'md5:00' }, false],
    [{ artifactId: 'art', offset: 0, data: 'AA==', digest }, false],
  ]) {
    const { bridge, messages } = setup();
    const reply = bridge.request('conversationArtifactRead', { conversationId: 'chat', artifactId: 'art', offset: 0, length: 393216 });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, ...result } });
    if (valid) assert.equal((await reply).artifactId, 'art'); else await assert.rejects(reply, /Malformed/);
  }
});

test('recovery replies are validated: review process state, terminate confirmation, fork identity', async () => {
  const cases = [
    ['conversationRecoveryReview', { process: { state: 'alive' } }, true],
    ['conversationRecoveryReview', { process: { state: 'gone' } }, false],
    ['conversationRecoveryReview', { conversation: { id: 'chat', phase: 'recoveryRequired' } }, false],
    ['conversationRecoveryTerminate', { confirmed: false }, true],
    ['conversationRecoveryTerminate', { confirmed: 'yes' }, false],
    ['conversationRecoveryFork', { conversation: { id: 'fork', phase: 'idle' }, forkedFrom: 'chat' }, true],
    ['conversationRecoveryFork', { conversation: { id: 'chat', phase: 'idle' }, forkedFrom: 'chat' }, false],
    ['conversationRecoveryFork', { conversation: { id: 'fork', phase: 'idle' }, forkedFrom: 'other' }, false],
  ];
  for (const [operation, result, valid] of cases) {
    const { bridge, messages } = setup();
    const reply = bridge.request(operation, { conversationId: 'chat' });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, ...result } });
    if (valid) await reply; else await assert.rejects(reply, /Malformed/);
  }
});

test('a timed-out read is not described as an unconfirmed conversation change', async () => {
  for (const [operation, expected] of [['conversationArtifactRead', /not replayed/], ['conversationRecoveryReview', /not replayed/], ['conversationRecoveryTerminate', /unconfirmed/]]) {
    const { bridge, timers } = setup();
    const reply = bridge.request(operation, { conversationId: 'chat' });
    [...timers.values()][0]();
    await assert.rejects(reply, expected);
  }
});

test('HEIC conversion waits past the host converter budget and must return a JPEG', async () => {
  const delays = [];
  const timed = new AgentPanelBridge({ send() {}, schedule: (callback, delay) => { delays.push(delay); return 1; }, cancel() {} });
  timed.request('imageConvert', { data: 'AAAA' }).catch(() => {});
  assert.deepEqual(delays, [30000]);
  for (const [result, ok] of [[{ schemaVersion: 1, mediaType: 'image/jpeg', data: '/9j/' }, true], [{ schemaVersion: 1, mediaType: 'image/png', data: 'iVBO' }, false], [{ schemaVersion: 1, mediaType: 'image/jpeg', data: '' }, false]]) {
    const { bridge, messages } = setup();
    const pending = bridge.request('imageConvert', { data: 'AAAA' });
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result });
    if (ok) assert.equal((await pending).data, '/9j/'); else await assert.rejects(pending, /Malformed/);
  }
});

test('an Inspect & Ask reply list must be a list', async () => {
  const { bridge, messages } = setup();
  const good = bridge.request('inspectReplies', { deliveryId: '11111111-2222-4333-8444-555555555555' });
  bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, replies: [] } });
  assert.deepEqual((await good).replies, []);
  const bad = bridge.request('inspectReplies');
  bridge.receive({ method: 'agentPanelReply', requestId: messages[1].requestId, result: { schemaVersion: 1, replies: {} } });
  await assert.rejects(bad, /Malformed/);
});

test('session listing and resume replies must match the request', async () => {
  const row = { sessionId: 's1', agentId: 'codex', title: null, cwd: '/p', lastActive: 1, running: false, resumable: true, conversationId: null };
  const conversation = { id: 'c', agentId: 'codex', phase: 'idle', resumed: { sessionId: 's1', cwd: '/p' } };
  for (const [operation, params, result, valid] of [
    ['conversationSessionList', { agentId: 'codex' }, { agentId: 'codex', supported: true, sessions: [row] }, true],
    ['conversationSessionList', { agentId: 'codex' }, { agentId: 'codex', supported: false, sessions: [] }, true],
    ['conversationSessionList', { agentId: 'codex' }, { agentId: 'claude', supported: true, sessions: [] }, false],
    ['conversationSessionList', { agentId: 'codex' }, { agentId: 'codex', supported: true, sessions: [{ ...row, running: 'yes' }] }, false],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { conversation }, true],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { conversation, existing: true }, true],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { conversation: { ...conversation, resumed: { sessionId: 'other' } } }, false],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { conversation: { ...conversation, resumed: undefined } }, false],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { confirmRequired: 'running', session: row }, true],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { confirmRequired: 'running', session: row, conversation }, false],
    ['conversationResume', { agentId: 'codex', sessionId: 's1' }, { confirmRequired: 'other', session: row }, false],
  ]) {
    const { bridge, messages } = setup();
    const reply = bridge.request(operation, params);
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, ...result } });
    if (valid) await reply; else await assert.rejects(reply, /Malformed/, `${operation} ${JSON.stringify(result)}`);
  }
});

test('session listing is a read; an unanswered resume is unconfirmed', async () => {
  const timers = [];
  const bridge = new AgentPanelBridge({ send() {}, schedule: (callback, delay) => { timers.push({ callback, delay }); return timers.length; }, cancel() {} });
  const listing = bridge.request('conversationSessionList', { agentId: 'codex' });
  const resume = bridge.request('conversationResume', { agentId: 'codex', sessionId: 's1' });
  assert.deepEqual(timers.map(t => t.delay), [35000, 50000]);
  for (const timer of timers) timer.callback();
  await assert.rejects(listing, /did not answer/);
  await assert.rejects(resume, /unconfirmed/);
});

test('project folder replies must match what was asked', async () => {
  for (const [operation, params, result, valid] of [
    ['conversationProjectList', {}, { projects: [{ path: '/w', sources: ['panel'] }] }, true],
    ['conversationProjectList', {}, { projects: [{ path: 3, sources: [] }] }, false],
    ['conversationProjectList', { origin: 'https://github.com', pagePath: '/o/r' }, { projects: [], page: { multiProject: true, project: { kind: 'repository', key: 'o/r', pathScope: '/o/r' }, suggestion: { root: '/w/r', reason: 'repository', pathScope: '/o/r' }, bindings: [{ pathScope: '/', root: '/w/x', fingerprint: 'f' }] } }, true],
    ['conversationProjectList', { origin: 'https://console.cloud.google.com', pagePath: '/run', query: '?project=p' }, { projects: [], page: { multiProject: true, project: { kind: 'googleCloud', key: 'p', pathScope: null }, suggestion: { root: '/w/p', reason: 'project', pathScope: null }, bindings: [] } }, true],
    ['conversationProjectList', { origin: 'https://github.com', pagePath: '/o/r' }, { projects: [], page: null }, true],
    ['conversationProjectList', { origin: 'https://github.com', pagePath: '/o/r' }, { projects: [], page: { multiProject: true, project: null, suggestion: { root: '/w/r', reason: 'guess' }, bindings: [] } }, false],
    ['conversationProjectChoose', {}, { path: '/w' }, true],
    ['conversationProjectChoose', {}, { cancelled: true }, true],
    ['conversationProjectChoose', {}, { unavailable: true }, true],
    ['conversationProjectChoose', {}, {}, false],
    ['conversationCreate', { agentId: 'codex', project: '/w' }, { conversation: { id: 'c', agentId: 'codex', phase: 'idle', project: '/w' } }, true],
    ['conversationCreate', { agentId: 'codex', project: '/w' }, { conversation: { id: 'c', agentId: 'codex', phase: 'idle' } }, false],
    ['inspectProject', { origin: 'http://a', pagePath: '/' }, { binding: null }, true],
    ['inspectProject', { origin: 'http://a', pagePath: '/' }, { binding: { root: '/w', fingerprint: 'f', exists: true } }, true],
    ['inspectProject', { origin: 'http://a', pagePath: '/' }, { binding: { root: '/w' } }, false],
    ['inspectProjectBind', { origin: 'http://a', root: '/w' }, { binding: { origin: 'http://a', root: '/w' } }, true],
  ]) {
    const { bridge, messages } = setup();
    const reply = bridge.request(operation, params);
    bridge.receive({ method: 'agentPanelReply', requestId: messages[0].requestId, result: { schemaVersion: 1, ...result } });
    if (valid) await reply; else await assert.rejects(reply, /Malformed/, `${operation} ${JSON.stringify(result)}`);
  }
});

test('every host operation an extension page calls passes the background page allowlist', async () => {
  const { readFileSync } = await import('node:fs');
  const { pageOperationAllowed, INSPECT_OPERATIONS } = await import('./agent-panel-bridge.js');
  const used = new Set();
  for (const file of ['sidepanel.js', 'project-picker.js', 'resume-picker.js', 'options.js', 'image-attachment.js']) {
    const text = readFileSync(new URL(file, import.meta.url), 'utf8');
    for (const m of text.matchAll(/\b(?:api|inspectRequest)\(\s*'([A-Za-z]+)'/g)) used.add(m[1]);
  }
  for (const operation of ['inspectProject', 'inspectProjectBind', 'conversationProjectList', 'conversationSessionList']) assert.ok(used.has(operation), `${operation} found in the page sources`);
  for (const operation of used) {
    assert.ok(pageOperationAllowed(operation), `${operation} is refused for extension pages`);
    const { bridge } = setup();
    const pending = bridge.request(operation, {});
    pending.catch(() => {});
    assert.equal(bridge.pending.size, 1, `${operation} is not a supported bridge operation`);
  }
  // The authenticated input frame keeps delivery and session binding.
  for (const operation of ['inspectDeliver', 'inspectBind', 'inspectStatus', 'inspectResolve']) {
    assert.ok(INSPECT_OPERATIONS.includes(operation));
    assert.equal(pageOperationAllowed(operation), false, operation);
  }
});
