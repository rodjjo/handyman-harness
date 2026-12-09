import { describe, it, expect, afterEach, beforeEach } from 'vitest';
import { render, fireEvent, cleanup } from '@testing-library/react';
import App from '../src/App.jsx';
import { HarnessClient } from '../src/client.js';
import {
  LEFT,
  PANEL_LIMITS,
  PANEL_WIDTHS_KEY,
  RIGHT,
  clampPanelWidth,
  loadPanelWidths,
  savePanelWidth,
} from '../src/panelWidths.js';

/**
 * The two dragged columns' widths, remembered between visits.
 *
 * They are a browser preference (like the theme and the volume), so they live in `localStorage`; what
 * comes back is clamped, because a width chosen on one screen is not a width that fits another, and the
 * stored entry can say anything at all.
 */

/// A `localStorage` stand-in: the unit tests need to hand the module a storage they can inspect, and a
/// broken one (a private window refuses writes) has to be survivable.
function memoryStorage(seed = {}) {
  const map = new Map(Object.entries(seed));
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => void map.set(key, String(value)),
    removeItem: (key) => void map.delete(key),
    value: (key) => map.get(key),
  };
}

const VIEWPORT = 1024; // jsdom's window.innerWidth

afterEach(cleanup);

describe('panelWidths — the stored widths', () => {
  it('falls back to each panel\'s own default when nothing is stored', () => {
    expect(loadPanelWidths(memoryStorage())).toEqual({ left: 280, right: 320 });
    expect(loadPanelWidths(null)).toEqual({ left: 280, right: 320 });
  });

  it('keeps a width that fits, and clamps one that does not', () => {
    const storage = memoryStorage({ [PANEL_WIDTHS_KEY]: JSON.stringify({ left: 380, right: 400 }) });
    expect(loadPanelWidths(storage)).toEqual({ left: 380, right: 400 });

    // A width from a wider monitor: the ceiling is the panel's own maximum *and* a share of this
    // window (40%), so neither column can grow the conversation away.
    const huge = memoryStorage({ [PANEL_WIDTHS_KEY]: JSON.stringify({ left: 4000, right: 4000 }) });
    const clamped = loadPanelWidths(huge);
    expect(clamped.left).toBe(Math.round(VIEWPORT * PANEL_LIMITS.left.share));
    expect(clamped.right).toBe(Math.round(VIEWPORT * PANEL_LIMITS.right.share));

    // …and a width below the floor is the floor: a one-pixel panel is not a preference.
    const tiny = memoryStorage({ [PANEL_WIDTHS_KEY]: JSON.stringify({ left: 5, right: -100 }) });
    expect(loadPanelWidths(tiny)).toEqual({ left: PANEL_LIMITS.left.min, right: PANEL_LIMITS.right.min });
  });

  it('survives a stored entry that is not a pair of numbers', () => {
    // Hand-edited, or written by an older shape: the answer is the defaults, never a crash and never
    // a `NaN` in a style attribute.
    for (const raw of ['not json', '[]', 'null', '"left"', '{"left": "wide", "right": null}', '{"left": 300}']) {
      const storage = memoryStorage({ [PANEL_WIDTHS_KEY]: raw });
      const widths = loadPanelWidths(storage);
      expect(Number.isFinite(widths.left)).toBe(true);
      expect(Number.isFinite(widths.right)).toBe(true);
    }
  });

  it('writes one side and leaves the other exactly as it was', () => {
    const storage = memoryStorage({ [PANEL_WIDTHS_KEY]: JSON.stringify({ left: 380, right: 400 }) });
    savePanelWidth(LEFT, 300, storage);
    expect(JSON.parse(storage.value(PANEL_WIDTHS_KEY))).toEqual({ left: 300, right: 400 });
    savePanelWidth(RIGHT, 250, storage);
    expect(JSON.parse(storage.value(PANEL_WIDTHS_KEY))).toEqual({ left: 300, right: 250 });
  });

  it('is not an error when the browser refuses to store anything', () => {
    const refusing = {
      getItem: () => null,
      setItem: () => {
        throw new Error('the storage is full');
      },
    };
    expect(() => savePanelWidth(LEFT, 300, refusing)).not.toThrow();
    expect(() => savePanelWidth(RIGHT, 300, null)).not.toThrow();
  });

  it('clamps against a viewport it is given, not only the window', () => {
    expect(clampPanelWidth(LEFT, 900, 2000)).toBe(PANEL_LIMITS.left.max);
    expect(clampPanelWidth(RIGHT, 900, 2000)).toBe(PANEL_LIMITS.right.max);
    expect(clampPanelWidth(LEFT, 500, 600)).toBe(240);
    // No viewport given is "this window", not "no ceiling": jsdom's is 1024, so the share applies.
    expect(clampPanelWidth(LEFT, 500, 0)).toBe(Math.round(VIEWPORT * PANEL_LIMITS.left.share));
  });
});

describe('App — the dragged widths are restored and remembered', () => {
  class FakeWS {
    onopen = null;
    onclose = null;
    onerror = null;
    onmessage = () => {};
    send() {}
    close() {}
  }

  // The app is rendered with a real client whose transport is stubbed: the REST it asks for on mount is
  // answered with an empty list, and no socket is ever opened.
  function renderApp() {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ([]) }),
      WebSocketImpl: () => new FakeWS(),
    });
    return render(<App client={client} />);
  }

  const dividers = (container) => container.querySelectorAll('.layout__divider--v');

  beforeEach(() => localStorage.clear());
  afterEach(() => localStorage.clear());

  it('opens at the widths the browser remembers', () => {
    localStorage.setItem(PANEL_WIDTHS_KEY, JSON.stringify({ left: 380, right: 400 }));
    const { container } = renderApp();
    expect(container.querySelector('.layout__left').style.width).toBe('380px');
    expect(container.querySelector('.layout__right').style.width).toBe('400px');
  });

  it('opens at the defaults when nothing is remembered', () => {
    const { container } = renderApp();
    expect(container.querySelector('.layout__left').style.width).toBe('280px');
    expect(container.querySelector('.layout__right').style.width).toBe('320px');
  });

  it('remembers the left panel when it is dragged, and only when the drag ends', () => {
    const { container } = renderApp();
    const [left] = dividers(container);

    fireEvent.mouseDown(left);
    fireEvent.mouseMove(window, { clientX: 360 });
    expect(container.querySelector('.layout__left').style.width).toBe('360px');
    // Nothing is written until the operator lets go: a width is a preference, not a mouse-move log.
    expect(localStorage.getItem(PANEL_WIDTHS_KEY)).toBeNull();

    fireEvent.mouseUp(window);
    expect(JSON.parse(localStorage.getItem(PANEL_WIDTHS_KEY))).toEqual({ left: 360 });
  });

  it('remembers the right panel, measured from the right edge', () => {
    const { container } = renderApp();
    const [, right] = dividers(container);
    // The right divider's width is what is left of the window: at 1024, dragging to 724 leaves 300.
    fireEvent.mouseDown(right);
    fireEvent.mouseMove(window, { clientX: 724 });
    fireEvent.mouseUp(window);
    expect(JSON.parse(localStorage.getItem(PANEL_WIDTHS_KEY))).toEqual({ right: 300 });
    expect(container.querySelector('.layout__right').style.width).toBe('300px');
  });

  it('clamps what it remembers, so a width from another screen cannot break this one', () => {
    // A stored 900 for the left panel is beyond both its maximum and this window's share of it.
    localStorage.setItem(PANEL_WIDTHS_KEY, JSON.stringify({ left: 900, right: 900 }));
    const { container } = renderApp();
    expect(container.querySelector('.layout__left').style.width).toBe('410px');
    expect(container.querySelector('.layout__right').style.width).toBe('410px');
  });
});
