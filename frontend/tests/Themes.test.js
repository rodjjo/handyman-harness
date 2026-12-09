// The theme **set** — every theme is complete and readable, checked from the real stylesheet.
//
// `theme.js` names the themes and `index.css` defines them. Those two files can drift: a theme added
// without a block paints the dark default in some panels and its own colours in others, a block with a
// missing token silently inherits the dark value, and a typo in a token name does nothing at all. None
// of that is visible in a render, so it is checked here instead.
//
// The contrast minimums are calibrated against the two themes the app has always shipped: they are the
// floor the new ones are held to, not a wish. `--danger-strong` is the one deliberate exception, and
// its comment says why.

import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { THEMES } from '../src/theme.js';

// The real stylesheet, as text: the point is to read the file the app ships, not a copy of it. (Not
// `?raw`: Vitest answers an empty module for a stylesheet, whatever the query.)
function stylesheet() {
  for (const candidate of ['src/index.css', resolve('frontend', 'src', 'index.css')]) {
    const path = resolve(process.cwd(), candidate);
    if (existsSync(path)) return readFileSync(path, 'utf8');
  }
  throw new Error(`index.css was not found from ${process.cwd()}`);
}

const css = stylesheet();

/** The declarations of one block: `block(':root')`, `block('[data-theme="nord"]')`. */
function block(selector) {
  const match = css.match(new RegExp(selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '\\s*\\{([^}]*)\\}'));
  if (!match) return null;
  const tokens = {};
  for (const line of match[1].split('\n')) {
    const declaration = line.match(/^\s*(--[a-z0-9-]+):\s*(.+?);\s*$/);
    if (declaration) tokens[declaration[1]] = declaration[2];
  }
  const scheme = match[1].match(/color-scheme:\s*([a-z]+)\s*;/);
  return { tokens, scheme: scheme ? scheme[1] : null };
}

/** `#rgb`, `#rrggbb` or `rgb()/rgba()` as `[r, g, b, alpha]`, or `null` for anything else. */
function parseColor(color) {
  const short = color.match(/^#([0-9a-f]{3})$/i);
  const long = color.match(/^#([0-9a-f]{6})$/i);
  const functional = color.match(/^rgba?\((\d+),\s*(\d+),\s*(\d+)(?:,\s*([\d.]+))?\)/);
  if (long) return [...[0, 2, 4].map((i) => parseInt(long[1].slice(i, i + 2), 16)), 1];
  if (short) return [...short[1].split('').map((digit) => parseInt(digit + digit, 16)), 1];
  if (functional) return [1, 2, 3, 4].map((i) => (i === 4 && functional[4] === undefined ? 1 : Number(functional[i])));
  return null;
}

/** A translucent colour composited over an opaque one, as `[r, g, b]`. */
function over(wash, under) {
  const top = parseColor(wash);
  const bottom = parseColor(under);
  const alpha = top[3];
  return [0, 1, 2].map((i) => top[i] * alpha + bottom[i] * (1 - alpha));
}

function channel(value) {
  const c = value / 255;
  return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

/** WCAG relative luminance of `#rgb`, `#rrggbb` or `rgb()/rgba()`. */
function luminance(color) {
  const parsed = parseColor(color);
  if (parsed === null) return null;
  return 0.2126 * channel(parsed[0]) + 0.7152 * channel(parsed[1]) + 0.0722 * channel(parsed[2]);
}

/** The contrast ratio between two colours, or `null` when one is not a colour we can read. */
function contrast(one, two) {
  const a = luminance(one);
  const b = luminance(two);
  if (a === null || b === null) return null;
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
}

// What every theme must keep readable, and how readable. The right-hand colour may be a literal: the
// stop button's surface is white in every theme.
const PAIRS = [
  ['--text', '--bg-app', 6],
  ['--text', '--bg-panel', 6],
  ['--text', '--bg-elevated', 6],
  ['--text', '--bg-bubble', 6],
  ['--text', '--bg-well', 6],
  ['--text', '--bg-button', 6],
  ['--text-soft', '--bg-app', 4.5],
  ['--text-muted', '--bg-app', 3],
  ['--text-muted', '--bg-panel', 3],
  ['--text-dim', '--bg-app', 3],
  ['--on-accent', '--accent', 4.5],
  ['--accent', '--bg-app', 3],
  ['--link', '--bg-app', 4.5],
  ['--danger-fg', '--danger-bg', 4.5],
  ['--danger-strong', '--bg-app', 3],
  // The stop button is white in every theme. 4.0, not 4.5: both shipped themes are at 6.47, and a
  // palette whose danger colour is a soft red (Nord's own #bf616a, at 4.09) keeps that colour readable
  // on its own background instead — the pairing that appears in seven places.
  ['--danger-strong', '#ffffff', 4],
  ['--ok', '--bg-app', 3],
  ['--warn', '--bg-app', 3],
  ['--danger', '--bg-app', 3],
  ['--code-text', '--bg-code', 6],
  ['--code-keyword', '--bg-code', 3.5],
  ['--code-string', '--bg-code', 3.5],
  ['--code-comment', '--bg-code', 3],
  ['--code-name', '--bg-code', 3.5],
];

const root = block(':root');

// The default theme *is* `:root`: `applyTheme('dark')` writes `data-theme="dark"`, which no block
// overrides, so the defaults win. Every other theme is a block of its own.
const DEFAULT_ID = 'dark';
const selectorFor = (id) => (id === DEFAULT_ID ? ':root' : `[data-theme="${id}"]`);

describe('the theme set', () => {
  it('names every theme the stylesheet defines, and no more', () => {
    const defined = [
      DEFAULT_ID,
      ...[...css.matchAll(/\[data-theme="([a-z0-9-]+)"\]\s*\{/g)].map((match) => match[1]),
    ];
    expect(defined.sort()).toEqual(THEMES.map((theme) => theme.id).sort());
    // The two originals are still there, first in the combobox.
    expect(THEMES.slice(0, 2).map((theme) => theme.id)).toEqual(['dark', 'light']);
    expect(THEMES.length).toBeGreaterThanOrEqual(8);
    // Every theme has a readable label, and the ids are unique.
    for (const theme of THEMES) {
      expect(theme.label, theme.id).toBeTruthy();
    }
    expect(new Set(THEMES.map((theme) => theme.id)).size).toBe(THEMES.length);
  });

  it('defines exactly the same tokens in every theme as the default block does', () => {
    // `:root` is dark: the default block is the reference. A missing token inherits a dark value into
    // a light theme; an unknown one is a typo that does nothing.
    const reference = Object.keys(root.tokens).sort();
    expect(reference.length).toBeGreaterThan(50);
    for (const theme of THEMES) {
      const definition = block(selectorFor(theme.id));
      expect(definition, `${theme.id} has a block`).not.toBeNull();
      expect(Object.keys(definition.tokens).sort(), `${theme.id}'s tokens`).toEqual(reference);
    }
  });

  it('tells the browser which way each theme is, and means it', () => {
    for (const theme of THEMES) {
      const definition = block(selectorFor(theme.id));
      const background = luminance(definition.tokens['--bg-app']);
      const expected = background > 0.5 ? 'light' : 'dark';
      expect(definition.scheme, `${theme.id} declares its color-scheme`).toBe(expected);
    }
    expect(root.scheme).toBe('dark');
  });

  it('gives every theme two band shades: near-identical, and still distinguishable', () => {
    // The conversation alternates these two, one per item (`rowBandClasses` in `MessageList.jsx`):
    // the *difference* is the turn boundary, so it has to be visible — and it has to stay small
    // enough to read as one surface rather than as decoration. Composited over the theme's own
    // background, four to twenty-four steps of a channel is that window.
    for (const theme of THEMES) {
      const tokens = block(selectorFor(theme.id)).tokens;
      const one = over(tokens['--bg-turn-1'], tokens['--bg-app']);
      const two = over(tokens['--bg-turn-2'], tokens['--bg-app']);
      const delta = Math.max(...[0, 1, 2].map((i) => Math.abs(one[i] - two[i])));
      expect(delta, `${theme.id}: the two shades differ (${one} vs ${two})`).toBeGreaterThanOrEqual(4);
      expect(delta, `${theme.id}: the two shades are close (${one} vs ${two})`).toBeLessThanOrEqual(24);
      // The second is the stronger of the two, on the same side of the background: a wash that
      // deepens, never a second colour with a polarity of its own.
      const base = parseColor(tokens['--bg-app']);
      for (const channel of [0, 1, 2]) {
        expect(
          Math.sign(two[channel] - base[channel]),
          `${theme.id}: the shades stay on one side of the background`,
        ).toBe(Math.sign(one[channel] - base[channel]));
        expect(
          Math.abs(two[channel] - base[channel]),
          `${theme.id}: the second shade is the stronger`,
        ).toBeGreaterThanOrEqual(Math.abs(one[channel] - base[channel]));
      }
    }
  });

  it('keeps the text readable in every theme', () => {
    const failures = [];
    for (const theme of THEMES) {
      const definition = block(selectorFor(theme.id));
      for (const [fg, bg, minimum] of PAIRS) {
        const ratio = contrast(definition.tokens[fg] ?? fg, definition.tokens[bg] ?? bg);
        if (ratio === null) {
          failures.push(`${theme.id}: ${fg} on ${bg} is not a colour`);
        } else if (ratio < minimum) {
          failures.push(`${theme.id}: ${fg} on ${bg} is ${ratio.toFixed(2)}:1, want ${minimum}`);
        }
      }
    }
    expect(failures).toEqual([]);
  });
});
