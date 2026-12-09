// The UI theme is a *user preference*, not session state: it lives in the
// browser's `localStorage` and is applied to `<html data-theme="…">`, which is
// what the CSS custom properties in `index.css` key off. No server round trip and
// no participation in the pub/sub client — a theme is per browser, not per
// session.
//
// `index.html` carries a tiny inline copy of the read+apply for the very first
// paint (before the bundle loads), so a light-theme user never sees a dark flash;
// this module is the source of truth for everything after that.

export const STORAGE_KEY = 'harness.theme';

// The two originals first, then seven more: four dark (a deep indigo, Nord, Gruvbox and a mauve
// rose) and three light (Solarized Light, a warm paper, and a white/green Verdant). The order is the
// order of the combobox.
export const THEMES = [
  { id: 'dark', label: 'Dark' },
  { id: 'light', label: 'Light' },
  { id: 'midnight', label: 'Midnight' },
  { id: 'nord', label: 'Nord' },
  { id: 'gruvbox', label: 'Gruvbox' },
  { id: 'rose', label: 'Rosé Pine' },
  { id: 'solarized', label: 'Solarized Light' },
  { id: 'paper', label: 'Paper' },
  { id: 'verdant', label: 'Verdant' },
];

export const DEFAULT_THEME = 'dark';

export function isTheme(id) {
  return THEMES.some((t) => t.id === id);
}

// Tests can pass a plain object as `{ id: storage }`. Read failures (storage
// disabled, quota, private mode) fall back to the default rather than throwing.
export function readTheme(storage = browserStorage()) {
  try {
    const saved = storage && storage.getItem(STORAGE_KEY);
    if (isTheme(saved)) return saved;
  } catch {
    /* ignore: fall through to the default */
  }
  return DEFAULT_THEME;
}

export function saveTheme(id, storage = browserStorage()) {
  const next = isTheme(id) ? id : DEFAULT_THEME;
  try {
    if (storage) storage.setItem(STORAGE_KEY, next);
  } catch {
    /* ignore: the choice simply does not persist */
  }
  return next;
}

// Apply a theme to an element (the document root by default).
export function applyTheme(id, root = defaultRoot()) {
  if (!root) return DEFAULT_THEME;
  const next = isTheme(id) ? id : DEFAULT_THEME;
  root.dataset.theme = next;
  return next;
}

// Apply the stored theme; called once at startup before the first render.
export function initTheme() {
  return applyTheme(readTheme());
}

function defaultRoot() {
  return typeof document !== 'undefined' ? document.documentElement : null;
}

function browserStorage() {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}
