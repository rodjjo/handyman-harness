// The two resizable columns' widths, remembered in the browser.
//
// The left panel (the sessions) and the right one (the notebook) are dragged by hand, and the size an
// operator settles on is a **browser preference** — this person's two panels on this machine — not
// session state, so it lives in `localStorage` beside the theme (`theme.js`) and the volume
// (`VolumeControl.jsx`) rather than in the database.
//
// What is stored is a number of pixels; what is **restored is clamped**. A width chosen on a wide
// monitor is not a width that fits a laptop, the stored entry can be hand-edited to anything at all,
// and the conversation in the middle needs room of its own — so every read and every drag goes
// through the same clamp, and a storage that cannot be read (or written, as in a private window) is
// simply no preference at all.

/// Where the two widths live in `localStorage`.
export const PANEL_WIDTHS_KEY = 'harness.panelWidths';

/// The two sides, as they are named in the stored object and in the limits.
export const LEFT = 'left';
export const RIGHT = 'right';

/// How far each column may be dragged, how wide it is when nothing is stored, and the share of the
/// window it may take — the conversation keeps the rest, so neither panel can grow the middle away.
export const PANEL_LIMITS = {
  left: { min: 200, max: 500, fallback: 280, share: 0.4 },
  right: { min: 200, max: 600, fallback: 320, share: 0.4 },
};

function browserStorage() {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}

function viewportWidth() {
  const width = Number(globalThis?.innerWidth);
  return Number.isFinite(width) && width > 0 ? width : 0;
}

/// One column's width, clamped to what this window can give it.
///
/// The ceiling is the column's own maximum **and** a share of the window, whichever is smaller: a
/// 600-pixel notebook is right on a wide monitor and most of the screen on a laptop.
export function clampPanelWidth(side, width, viewport) {
  const limits = PANEL_LIMITS[side] ?? PANEL_LIMITS.left;
  const window_width = Number(viewport) > 0 ? Number(viewport) : viewportWidth();
  const ceiling = window_width > 0
    ? Math.max(limits.min, Math.min(limits.max, Math.round(window_width * limits.share)))
    : limits.max;
  const value = Number(width);
  // Nothing usable stored (or dragged): the panel's own default, itself inside the ceiling.
  if (!Number.isFinite(value)) return Math.min(limits.fallback, ceiling);
  return Math.max(limits.min, Math.min(ceiling, Math.round(value)));
}

/// Both widths, as the browser remembers them: what was stored where it makes sense, and each side's
/// default everywhere else — a missing entry, a different shape, a corrupt value.
export function loadPanelWidths(storage = browserStorage()) {
  const stored = read(storage);
  return {
    left: clampPanelWidth(LEFT, stored?.[LEFT]),
    right: clampPanelWidth(RIGHT, stored?.[RIGHT]),
  };
}

/// Remember one column's width, leaving the other one exactly as it was.
///
/// Called when a drag **ends**, not on every mouse move: a width is a preference, and a write per
/// pixel of travel is not how a preference is kept.
export function savePanelWidth(side, width, storage = browserStorage()) {
  if (!storage || (side !== LEFT && side !== RIGHT)) return;
  const next = { ...read(storage), [side]: clampPanelWidth(side, width) };
  try {
    storage.setItem(PANEL_WIDTHS_KEY, JSON.stringify(next));
  } catch {
    /* a storage that refuses the write is no preference, not an error the operator has to see */
  }
}

function read(storage) {
  if (!storage) return {};
  try {
    const raw = storage.getItem(PANEL_WIDTHS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' ? parsed : {};
  } catch {
    return {};
  }
}
