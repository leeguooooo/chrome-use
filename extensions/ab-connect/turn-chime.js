// A short sound when the conversation the side panel shows finishes a turn or
// starts waiting for an approval while the panel is out of sight (hidden, or
// its window unfocused). It plays next to the desktop notification
// (turn-notifications.js); the setting "Play a sound" turns it off.
//
// sounds/turn-chime.wav is synthesized for chrome-use (two sine tones), no
// third-party audio.

import { turnEvent } from './turn-notifications.js';

export const CHIME_KEY = 'ab_turn_sound';
export const CHIME_URL = 'sounds/turn-chime.wav';

export class TurnChime {
  /**
   * @param play  plays the sound; may return a promise
   * @param away  whether the user cannot see the panel now (may resolve later)
   */
  constructor({ play, away }) { this.play = play; this.away = away; this.tokens = new Map(); this.enabled = true; }
  /** Look at the latest summary of a conversation; true when it may chime (if away). */
  observe(conversation) {
    const id = conversation?.id;
    if (!id) return false;
    const event = turnEvent(conversation);
    const seen = this.tokens.has(id), previous = this.tokens.get(id);
    this.tokens.set(id, event?.token ?? null);
    // The first look only learns where the conversation is.
    if (!seen || !event || event.token === previous) return false;
    if (!this.enabled) return false;
    let away;
    try { away = this.away(); } catch { return false; }
    void Promise.resolve(away).then(out => { if (out) return this.play(); }).catch(() => {});
    return true;
  }
}

/** The panel's sound: an Audio element per play, failures ignored. */
export function chimePlayer(AudioClass = globalThis.Audio) {
  return () => { if (typeof AudioClass !== 'function') return; const audio = new AudioClass(CHIME_URL); audio.volume = 0.6; return audio.play(); };
}
