// The theme combobox at the very bottom of the notebook panel.
//
// Selecting a theme applies it immediately, remembers it in `localStorage`
// (`theme.js`), and therefore also drives the next page load.

import { useEffect, useState } from 'react';
import { THEMES, applyTheme, readTheme, saveTheme } from './theme.js';

export default function ThemeSelect() {
  const [theme, setTheme] = useState(readTheme);

  // Applying on mount is idempotent (the entry point already did it), and it
  // re-asserts the current choice if the control survives a hot reload.
  useEffect(() => {
    applyTheme(theme);
  }, [theme]);

  const change = (id) => {
    setTheme(id);
    applyTheme(id);
    saveTheme(id);
  };

  return (
    <label className="theme-select">
      <span className="theme-select__label">Theme</span>
      <select
        className="theme-select__input"
        value={theme}
        onChange={(e) => change(e.target.value)}
      >
        {THEMES.map((t) => (
          <option key={t.id} value={t.id}>{t.label}</option>
        ))}
      </select>
    </label>
  );
}
