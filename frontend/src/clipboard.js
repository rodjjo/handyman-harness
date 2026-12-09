// Copying text to the clipboard.
//
// `navigator.clipboard` is the modern path, but it is only available in a secure
// context (and can be blocked by permissions), so a `document.execCommand('copy')`
// fallback keeps the button working when the harness is served over plain HTTP on a
// non-localhost host. Both paths are injected-friendly for the tests.

export async function copyText(text, { nav = defaultNavigator(), doc = defaultDocument() } = {}) {
  const value = text ?? '';
  try {
    if (nav && nav.clipboard && typeof nav.clipboard.writeText === 'function') {
      await nav.clipboard.writeText(value);
      return true;
    }
  } catch {
    /* fall through to the legacy path */
  }
  return legacyCopy(value, doc);
}

function legacyCopy(value, doc) {
  if (!doc || !doc.body || typeof doc.execCommand !== 'function') return false;
  const area = doc.createElement('textarea');
  area.value = value;
  area.setAttribute('readonly', '');
  area.style.position = 'fixed';
  area.style.top = '-1000px';
  area.style.opacity = '0';
  doc.body.appendChild(area);
  let ok = false;
  try {
    area.select();
    ok = doc.execCommand('copy') === true;
  } catch {
    ok = false;
  }
  doc.body.removeChild(area);
  return ok;
}

function defaultNavigator() {
  return typeof navigator !== 'undefined' ? navigator : null;
}

function defaultDocument() {
  return typeof document !== 'undefined' ? document : null;
}
