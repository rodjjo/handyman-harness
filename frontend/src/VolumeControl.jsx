// The **volume control** for the media players: a slider and a mute toggle.
//
// The browser's own controls carry a volume widget, but it is a hover-only popup inside the
// player's chrome — easy to miss, impossible to reach with the keyboard, and the same one whatever
// the pane's size. A sound or a film shown here therefore gets an explicit control beside it (in
// the Files viewer and again in the media modal), driving the element through its `volume` and
// `muted` properties.
//
// The level is a **browser preference**, not session state: it is remembered in `localStorage`
// under `harness.volume` (like the theme, and with the same never-throw discipline), so a file
// opened later — or in the modal — starts at the level the operator chose. Muting is deliberately
// *not* remembered: a page that comes back silent, with the slider showing a level, is a mystery.

import { useEffect, useRef, useState } from 'react';

/** Where the level is remembered. */
export const VOLUME_KEY = 'harness.volume';

/** The default level, when nothing has been chosen yet (or storage is unavailable). */
export const DEFAULT_VOLUME = 1;

function browserStorage() {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}

/** The remembered level, clamped to `0..1` (`DEFAULT_VOLUME` when there is none or it is nonsense). */
export function readVolume(storage = browserStorage()) {
  try {
    const raw = storage && storage.getItem(VOLUME_KEY);
    // `Number(null)` is 0, which would read as "the operator chose silence" — so an absent or
    // empty value is the default, not a level.
    if (raw === null || raw === undefined || String(raw).trim() === '') return DEFAULT_VOLUME;
    const saved = Number(raw);
    if (Number.isFinite(saved) && saved >= 0 && saved <= 1) return saved;
  } catch {
    /* ignore: fall through to the default */
  }
  return DEFAULT_VOLUME;
}

function saveVolume(level, storage = browserStorage()) {
  try {
    if (storage) storage.setItem(VOLUME_KEY, String(level));
  } catch {
    /* ignore: the choice simply does not persist */
  }
}

/// The mute toggle's glyph for a level (muted wins over the level).
function glyph(muted, level) {
  if (muted || level === 0) return '🔇';
  return level < 0.5 ? '🔉' : '🔊';
}

/**
 * A slider and a mute toggle for one media element.
 *
 * `media` is the `<audio>`/`<video>` to drive, as an **element** (so switching files, which swaps
 * the element, re-applies the level). It is the source of truth for what is playing; this only ever
 * writes to it.
 */
export default function VolumeControl({ media, className = '' }) {
  const [level, setLevel] = useState(readVolume);
  const [muted, setMuted] = useState(false);
  // What to restore when unmuting: the level the operator had before muting (or the last one).
  const beforeMute = useRef(level);

  // Apply the remembered level whenever a media element appears, and read its own state back (the
  // browser may have started it muted, or at a level of its own).
  useEffect(() => {
    if (!media) return;
    media.volume = level;
    media.muted = muted;
    setLevel(media.volume);
    // `level`/`muted` are deliberately not dependencies: this is the "an element appeared" effect,
    // and re-running it on every slider move would fight the element.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [media]);

  const apply = (next) => {
    const clamped = Math.min(1, Math.max(0, next));
    setLevel(clamped);
    if (media) {
      media.volume = clamped;
      // Moving the slider to a level is asking to hear it.
      if (clamped > 0 && media.muted) {
        media.muted = false;
        setMuted(false);
      }
    }
    if (clamped > 0) beforeMute.current = clamped;
    saveVolume(clamped);
  };

  const toggleMute = () => {
    const next = !muted;
    setMuted(next);
    if (media) media.muted = next;
    if (next) {
      beforeMute.current = level > 0 ? level : beforeMute.current;
    } else if (level === 0) {
      // Unmuting a silent slider has to give the sound back at a level.
      apply(beforeMute.current || DEFAULT_VOLUME);
    }
  };

  const percent = Math.round(level * 100);

  return (
    <div className={`volume${className ? ` ${className}` : ''}`}>
      <button
        type="button"
        className="volume__mute"
        aria-pressed={muted}
        aria-label={muted ? 'Unmute' : 'Mute'}
        title={muted ? 'Unmute' : 'Mute'}
        onClick={toggleMute}
      >
        {glyph(muted, level)}
      </button>
      <input
        type="range"
        className="volume__slider"
        min="0"
        max="1"
        step="0.05"
        value={level}
        aria-label="Volume"
        title={`Volume ${percent}%`}
        onChange={(event) => apply(Number(event.target.value))}
      />
      <span className="volume__level">{muted ? 'muted' : `${percent}%`}</span>
    </div>
  );
}
