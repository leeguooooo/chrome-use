import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import { resolveSessionTab } from './tab-liveness.js';
import { isRelayTimeoutError } from './relay-timeout.js';
import { isAgentGroupTitle } from './restored-groups.js';
import {
  createTaskTabAudio,
  MUTE_TASK_TABS,
  shouldMuteTaskTabs,
  UnverifiedTaskAudioError,
} from './agent-tab-audio.js';

const taskId = 11;
const personalId = 12;
const extensionId = 'task-extension';

function harness(initialMute, { muteConfirmed = true } = {}) {
  const calls = [];
  const values = {};
  const tabList = new Map([
    [taskId, { id: taskId, mutedInfo: initialMute }],
    [personalId, { id: personalId, mutedInfo: { muted: false } }],
  ]);
  const tabs = {
    get: async (id) => tabList.get(id),
    update: async (id, properties) => {
      calls.push([id, properties]);
      const tab = tabList.get(id);
      if ('muted' in properties) {
        tab.mutedInfo = {
          muted: properties.muted && muteConfirmed,
          reason: 'extension',
          extensionId,
        };
      }
      return tab;
    },
  };
  const storage = {
    get: async (key) => ({ [key]: values[key] }),
    set: async (patch) => Object.assign(values, patch),
    remove: async (key) => { delete values[key]; },
  };
  return { tabs, storage, calls, audio: createTaskTabAudio(tabs, storage, extensionId) };
}

test('new task tabs are muted by default and honor the saved opt-out', async () => {
  const defaults = { get: async (values) => values };
  const optedOut = { get: async () => ({ [MUTE_TASK_TABS]: false }) };
  assert.equal(await shouldMuteTaskTabs(defaults), true);
  assert.equal(await shouldMuteTaskTabs(optedOut), false);
});

test('Chrome mutes the returned task tab and leaves personal tabs alone', async () => {
  const { tabs, audio, calls } = harness();
  await audio.mute(await tabs.get(taskId));
  assert.deepEqual(calls, [[taskId, { muted: true }]]);
  assert.equal((await tabs.get(taskId)).mutedInfo.muted, true);
  assert.equal((await tabs.get(personalId)).mutedInfo.muted, false);
});

test('an unconfirmed browser mute clears the automatic mute record', async () => {
  const { tabs, audio, calls } = harness(undefined, { muteConfirmed: false });
  await assert.rejects(audio.mute(await tabs.get(taskId)), /did not confirm mute/);
  await audio.leaveForUser(taskId);
  assert.deepEqual(calls, [[taskId, { muted: true }]]);
});

test('handoff preserves existing mutes, including one from an explicit call by this extension', async () => {
  for (const mute of [
    { muted: true, reason: 'user' },
    { muted: true, reason: 'extension', extensionId: 'different-extension' },
    { muted: true, reason: 'extension', extensionId },
  ]) {
    const { tabs, audio, calls } = harness(mute);
    await audio.mute(await tabs.get(taskId));
    await audio.leaveForUser(taskId);
    assert.deepEqual(calls, []);
  }
});

test('handoff restores an automatic mute after a worker restart', async () => {
  const { audio, calls, tabs, storage } = harness();
  await audio.mute(await tabs.get(taskId));
  const recovered = createTaskTabAudio(tabs, storage, extensionId);
  await recovered.leaveForUser(taskId);
  assert.equal(await recovered.wasKept(taskId), true);
  assert.deepEqual(calls, [[taskId, { muted: true }], [taskId, { muted: false }]]);
});

test('handoff waits for a browser mute already in flight and blocks later automatic mutes', async () => {
  const { audio, calls, tabs } = harness();
  const update = tabs.update;
  let resumeMute;
  const wait = new Promise((resolve) => { resumeMute = resolve; });
  tabs.update = async (id, properties) => {
    if (properties.muted) await wait;
    return update(id, properties);
  };
  const muting = audio.mute(await tabs.get(taskId));
  await new Promise((resolve) => setImmediate(resolve));
  const handingOff = audio.leaveForUser(taskId);
  assert.ok(await audio.wasKept(taskId));
  resumeMute();
  await Promise.all([muting, handingOff]);
  await audio.mute(await tabs.get(taskId));
  assert.deepEqual(calls, [[taskId, { muted: true }], [taskId, { muted: false }]]);
});

test('a failed audio restore keeps the recorded automatic mute available for retry', async () => {
  const { audio, calls, tabs } = harness();
  await audio.mute(await tabs.get(taskId));
  const update = tabs.update;
  tabs.update = async () => { throw new Error('Chrome rejected unmute'); };
  await assert.rejects(audio.leaveForUser(taskId), /Chrome rejected unmute/);
  assert.equal(await audio.wasKept(taskId), false);
  assert.equal((await tabs.get(taskId)).mutedInfo.muted, true);

  tabs.update = update;
  await audio.leaveForUser(taskId);
  assert.equal(await audio.wasKept(taskId), true);
  assert.deepEqual(calls, [[taskId, { muted: true }], [taskId, { muted: false }]]);
});

test('missing mute metadata cannot erase an automatic mute record', async () => {
  const { tabs, audio } = harness();
  const tab = await tabs.get(taskId);
  await audio.mute(tab);
  const muted = tab.mutedInfo;
  delete tab.mutedInfo;
  await assert.rejects(audio.leaveForUser(taskId), /mute/i);
  tab.mutedInfo = muted;
  await audio.leaveForUser(taskId);
  assert.equal(tab.mutedInfo.muted, false);
});

// Run the actual extension command paths with a synthetic Chrome boundary.
function handoff({ groupId = -1, groupTitle = '', ungroup = async () => {}, detach = async () => {}, save = async () => {}, handOver = async () => {} } = {}) {
  const source = readFileSync(new URL('./background.js', import.meta.url), 'utf8');
  const section = (start, end) => {
    const from = source.indexOf(start);
    const to = source.indexOf(end, from);
    assert.ok(from >= 0 && to > from, start);
    return source.slice(from, to);
  };
  const { tabs, audio, calls } = harness();
  const ownedTabs = new Set([taskId]);
  const context = vm.createContext({
    chrome: {
      tabs: { ungroup, get: async id => ({ ...await tabs.get(id), groupId }) },
      tabGroups: { get: async () => ({ title: groupTitle }) },
      debugger: { detach },
      storage: { local: { set: save }, session: { set: save } },
    },
    taskTabAudio: audio, UnverifiedTaskAudioError, ownedTabs, isAgentGroupTitle, ungroupedTabs: { handOver },
    agentPopups: new Set(), navigationPopups: new Set(), releasedTabs: new Set(),
    AGENT_POPUPS_KEY: 'popups', NAVIGATION_POPUPS_KEY: 'navigation',
    loadOwnedTabs: async () => {}, loadAgentPopups: async () => {},
    idleLeases: { forget() {} }, blankTargetRecovery: { forget() {} },
    userTouched: { removed: () => false }, setTimeout() {}, detachTab() {},
    withRelayTimeout: operation => operation, isRelayTimeoutError, logTaskAudioError() {},
    tabGrants: { load: async () => {}, refusal: () => null },
    resolveSessionTab, sessionToTab: new Map(), childSessionToTab: new Map(),
    tabForTarget: () => null,
  });
  vm.runInContext(section('async function persistOwnedTabs(', '// Closing an agent tab ungroups'), context);
  vm.runInContext(section('function persistAgentPopups(', 'function logTaskAudioError'), context);
  vm.runInContext(section('async function releaseTaskTab(', '// The queue bounds'), context);
  vm.runInContext(section('function guardTab(', 'async function dispatchToTab('), context);
  const send = (method, id = taskId) => context.handleForwardCdpCommand({
    params: { method, sessionId: `cb-tab-${id}`, params: { targetId: 'T1' } },
  });
  return { send, ownedTabs, audio, tabs, calls, context };
}

test('done reports ungroup and debugger failures independently of ownership and audio', async () => {
  const fail = async () => { throw new Error('Chrome rejected the operation'); };
  const { send, ownedTabs, audio, tabs } = handoff({ ungroup: fail, detach: fail });
  await audio.mute(await tabs.get(taskId));
  const group = await send('ABExt.ungroupTab');
  assert.equal(group.ungrouped, false);
  const release = await send('ABExt.releaseOwnedTab');
  assert.equal(release.released, true);
  assert.equal(release.audioRestored, true);
  assert.equal(release.detached, false);
  assert.equal(ownedTabs.has(taskId), false);
  assert.equal((await tabs.get(taskId)).mutedInfo.muted, false);
});

test('done checks the group after ungroup and leaves a user mute alone', async () => {
  for (const groupId of [42, -1]) {
    const { send, tabs, calls } = handoff({ groupId });
    (await tabs.get(taskId)).mutedInfo = { muted: true, reason: 'user' };
    assert.equal((await send('ABExt.ungroupTab')).ungrouped, groupId === -1);
    const release = await send('ABExt.releaseOwnedTab');
    assert.equal(release.detached, true);
    assert.equal(release.audioRestored, true);
    assert.deepEqual(calls, []);
  }
});

test('a tab kept for the user is no longer filed under its session', async () => {
  const handedOver = [];
  const { send } = handoff({ handOver: async id => { handedOver.push(id); } });
  await send('ABExt.ungroupTab', personalId);
  assert.deepEqual(handedOver, []);
  await send('ABExt.ungroupTab');
  assert.deepEqual(handedOver, [taskId]);
});

test('a tab outside extension ownership is neither ungrouped nor detached', async () => {
  const calls = [];
  const { send } = handoff({ ungroup: id => calls.push(id), detach: id => calls.push(id) });
  assert.equal((await send('ABExt.ungroupTab', personalId)).reason, 'not-owned');
  assert.equal((await send('ABExt.releaseOwnedTab', personalId)).reason, 'not-owned');
  assert.deepEqual(calls, []);
});

test('an agent tab the owned set no longer lists still leaves the agent group', async () => {
  // After an extension update the owned set is empty; a popup may be known
  // only as the agent's.
  for (const viaPopup of [false, true]) {
    const calls = [];
    const { send, ownedTabs, context } = handoff({
      ungroup: id => calls.push(id), groupId: 42, groupTitle: viaPopup ? 'Mine' : '✦ work',
    });
    ownedTabs.clear();
    if (viaPopup) context.agentPopups.add(taskId);
    const reply = await send('ABExt.ungroupTab');
    assert.equal(reply.reason, undefined);
    assert.equal(reply.targetId, 'T1');
    assert.equal(reply.audioRestored, null);
    assert.deepEqual(calls, [taskId]);
  }
});

test('the extension keeps ownership and attachment until release restores audio', async () => {
  const detached = [];
  const { send, ownedTabs, audio, tabs } = handoff({ detach: async ({ tabId }) => detached.push(tabId) });
  await audio.mute(await tabs.get(taskId));
  const update = tabs.update;
  tabs.update = async () => { throw new Error('Chrome rejected unmute'); };
  const refused = await send('ABExt.releaseOwnedTab');
  assert.equal(refused.released, false);
  assert.equal(refused.audioRestored, false);
  assert.equal(refused.detached, null);
  assert.equal(ownedTabs.has(taskId), true);
  assert.deepEqual(detached, []);

  tabs.update = update;
  assert.equal((await send('ABExt.releaseOwnedTab')).released, true);
  assert.equal(ownedTabs.has(taskId), false);
  assert.deepEqual(detached, [taskId]);
});

test('missing mute evidence leaves audio unverified and preserves the automatic record for retry', async () => {
  for (const info of [undefined, { muted: true }, { muted: true, reason: 'extension' }]) {
    const detached = [];
    const { send, ownedTabs, audio, tabs, calls } = handoff({ detach: async ({ tabId }) => detached.push(tabId) });
    const tab = await tabs.get(taskId);
    await audio.mute(tab);
    const original = tab.mutedInfo;
    tab.mutedInfo = info;
    assert.equal((await send('ABExt.ungroupTab')).audioRestored, null);
    const release = await send('ABExt.releaseOwnedTab');
    assert.equal(release.audioRestored, null);
    assert.equal(release.released, false);
    assert.equal(release.detached, null);
    assert.equal(ownedTabs.has(taskId), true);
    assert.equal(await audio.wasKept(taskId), false);
    assert.deepEqual(calls, [[taskId, { muted: true }]]);
    assert.deepEqual(detached, []);

    tab.mutedInfo = original;
    assert.equal((await send('ABExt.releaseOwnedTab')).audioRestored, true);
    assert.equal(tab.mutedInfo.muted, false);
    assert.deepEqual(detached, [taskId]);
  }
});

test('unmute without a usable Chrome reply is unverified, a confirmed remaining mute failed', async () => {
  for (const [reply, expected] of [[{ id: taskId }, null], [{ id: taskId, mutedInfo: { muted: true } }, false]]) {
    const { send, audio, tabs, ownedTabs } = handoff();
    await audio.mute(await tabs.get(taskId));
    tabs.update = async () => reply;
    const release = await send('ABExt.releaseOwnedTab');
    assert.equal(release.audioRestored, expected);
    assert.equal(ownedTabs.has(taskId), true);
    assert.equal(await audio.wasKept(taskId), false);
  }
});

test('a timed out detach has an unknown outcome', async () => {
  const { send } = handoff({ detach: async () => {
    throw Object.assign(new Error('timeout'), { name: 'RelayTimeoutError' });
  } });
  assert.equal((await send('ABExt.releaseOwnedTab')).detached, null);
});

test('a failed ownership write is reported even when Chrome detaches', async () => {
  for (const popup of [false, true]) {
    const { send, context } = handoff({ save: async () => { throw new Error('storage full'); } });
    if (popup) {
      context.ownedTabs.clear();
      context.agentPopups.add(taskId);
      context.navigationPopups.add(taskId);
    }
    const result = await send('ABExt.releaseOwnedTab');
    assert.equal(result.released, false);
    assert.equal(result.detached, true);
  }
});
