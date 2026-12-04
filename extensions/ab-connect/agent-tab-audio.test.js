import assert from 'node:assert/strict';
import test from 'node:test';
import {
  createTaskTabAudio,
  MUTE_TASK_TABS,
  navigateMutedTaskTab,
  shouldMuteTaskTabs,
} from './agent-tab-audio.js';

const taskId = 11;
const personalId = 12;
const taskUrl = 'https://example.test/video';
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

test('Chrome confirms the mute before navigation starts', async () => {
  const { tabs, audio, calls } = harness();
  const update = tabs.update;
  let confirmMute;
  const pendingMute = new Promise((resolve) => { confirmMute = resolve; });
  tabs.update = async (id, properties) => {
    const result = await update(id, properties);
    if (properties.muted) await pendingMute;
    return result;
  };

  const navigating = navigateMutedTaskTab(tabs, audio.mute, taskId, taskUrl);
  await new Promise((resolve) => setImmediate(resolve));
  try {
    assert.deepEqual(calls, [[taskId, { muted: true }]]);
  } finally {
    confirmMute();
    await navigating;
  }
  assert.deepEqual(calls, [[taskId, { muted: true }], [taskId, { url: taskUrl }]]);
  assert.equal((await tabs.get(personalId)).mutedInfo.muted, false);
});

test('a new blank task tab does not require a second navigation', async () => {
  const { tabs, audio, calls } = harness();
  await navigateMutedTaskTab(tabs, audio.mute, taskId, 'about:blank');
  assert.deepEqual(calls, [[taskId, { muted: true }]]);
});

test('an unconfirmed browser mute leaves the task tab blank', async () => {
  const { tabs, audio, calls } = harness(undefined, { muteConfirmed: false });
  await assert.rejects(navigateMutedTaskTab(tabs, audio.mute, taskId, taskUrl), /did not confirm mute/);
  assert.deepEqual(calls, [[taskId, { muted: true }]]);
});

test('handoff preserves existing mutes, including one from an explicit call by this extension', async () => {
  for (const mute of [
    { muted: true, reason: 'user' },
    { muted: true, reason: 'extension', extensionId: 'different-extension' },
    { muted: true, reason: 'extension', extensionId },
  ]) {
    const { tabs, audio, calls } = harness(mute);
    await navigateMutedTaskTab(tabs, audio.mute, taskId, taskUrl);
    await audio.leaveForUser(taskId);
    assert.deepEqual(calls, [[taskId, { url: taskUrl }]]);
  }
});

test('handoff restores an automatic mute after a worker restart', async () => {
  const { audio, calls, tabs, storage } = harness();
  await audio.mute(taskId);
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
  const muting = audio.mute(taskId);
  await new Promise((resolve) => setImmediate(resolve));
  const handingOff = audio.leaveForUser(taskId);
  assert.ok(await audio.wasKept(taskId));
  resumeMute();
  await Promise.all([muting, handingOff]);
  await audio.mute(taskId);
  assert.deepEqual(calls, [[taskId, { muted: true }], [taskId, { muted: false }]]);
});
