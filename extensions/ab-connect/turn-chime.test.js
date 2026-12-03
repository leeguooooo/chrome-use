import assert from 'node:assert/strict';
import test from 'node:test';
import { TurnChime, chimePlayer, CHIME_URL } from './turn-chime.js';

const running = { id: 'a', phase: 'running', generation: 1, activeMessageId: 'm1' };
const done = { id: 'a', phase: 'idle', generation: 1, lastTurn: { messageId: 'm1', outcome: 'completed', ended: 5 } };
const waiting = { id: 'a', phase: 'waitingInput', generation: 1, waitingRequest: 3 };

test('a turn that ends or waits while the panel is away chimes once', () => {
  let plays = 0, away = true;
  const chime = new TurnChime({ play: () => { plays++; }, away: () => away });
  assert.equal(chime.observe(done), false, 'the first look only learns the state');
  chime.observe(running);
  assert.equal(chime.observe(waiting), true);
  assert.equal(chime.observe(waiting), false);
  assert.equal(chime.observe(done), true);
  assert.equal(chime.observe(done), false);
  assert.equal(plays, 2);
});

test('no sound while the panel is in view, when turned off, or for full-access waits', () => {
  let plays = 0, away = false;
  const chime = new TurnChime({ play: () => { plays++; }, away: () => away });
  chime.observe(running); chime.observe(done);
  away = true; chime.enabled = false; chime.observe(running); chime.observe({ ...done, lastTurn: { ...done.lastTurn, messageId: 'm2' } });
  chime.enabled = true; chime.observe(running); chime.observe({ ...waiting, fullAccess: true });
  assert.equal(plays, 0);
});

test('a play that is refused does not throw', async () => {
  const chime = new TurnChime({ play: () => Promise.reject(new Error('NotAllowedError')), away: () => true });
  chime.observe(running); assert.equal(chime.observe(done), true);
  const urls = []; class FakeAudio { constructor(url) { urls.push(url); } play() { return Promise.resolve(); } }
  await chimePlayer(FakeAudio)(); assert.deepEqual(urls, [CHIME_URL]);
  assert.equal(chimePlayer(undefined)(), undefined);
});
