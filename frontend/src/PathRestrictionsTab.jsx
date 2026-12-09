/** The agent's global path-restrictions tab. */

import { useEffect, useState } from 'react';

/** Split a textarea's content into trimmed, non-empty lines. */
function linesToPaths(text) {
  return text
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
}

/** Render a path list into the textarea's one-per-line shape. */
function pathsToLines(paths) {
  return Array.isArray(paths) ? paths.join('\n') : '';
}

export default function PathRestrictionsTab({ client }) {  const [blocked, setBlocked] = useState('');
  const [allowRead, setAllowRead] = useState('');
  const [allowListOnly, setAllowListOnly] = useState(false);
  const [status, setStatus] = useState(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const apply = (res) => {
    if (!res || res.status !== 'ok') {
      setError((res && res.error) || 'Could not load the path restrictions.');
      return;
    }
    setError('');
    setBlocked(pathsToLines(res.blocked));
    setAllowRead(pathsToLines(res.allow_read));
    setAllowListOnly(Boolean(res.allow_list_only));
    setStatus(res);
  };

  useEffect(() => {
    let cancelled = false;
    client
      .loadPathRestrictions()
      .then((res) => {
        if (!cancelled) apply(res);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [client]);

  const save = async () => {
    setBusy(true);
    const res = await client.savePathRestrictions({
      blocked: linesToPaths(blocked),
      allow_read: linesToPaths(allowRead),
      allow_list_only: allowListOnly,
    });
    setBusy(false);
    apply(res);
  };

  const effective = Array.isArray(status?.effective_read_roots) ? status.effective_read_roots : [];
  const listing = Array.isArray(status?.effective_list_roots) ? status.effective_list_roots : [];
  const systemRoots = Array.isArray(status?.system_read_roots) ? status.system_read_roots : [];
  const restricted = Boolean(status?.read_restricted);

  return (
    <>
      <div className="modal__body settings__grid settings__grid--pair">
        <p className="path-restrictions__intro">
          The agent may always read and write inside a session&apos;s workspace. Outside it, reads
          follow the rules below; <strong>writes outside the workspace are always refused</strong>.
        </p>

        <div className="settings__field">
          <label className="modal__label" htmlFor="path-blocked">Blocked paths (no access at all)</label>
          <textarea
            id="path-blocked"
            className="modal__input path-restrictions__textarea"
            rows={8}
            placeholder={'/home/me/private\n/var/secrets'}
            value={blocked}
            onChange={(e) => setBlocked(e.target.value)}
          />
        </div>

        <div className="settings__field">
          <label className="modal__label" htmlFor="path-allow">Allowed paths (read outside the workspace)</label>
          <textarea
            id="path-allow"
            className="modal__input path-restrictions__textarea"
            rows={8}
            placeholder={'/home/me/docs'}
            value={allowRead}
            onChange={(e) => setAllowRead(e.target.value)}
          />
          {/* The homes are closed by the sandbox itself (documents, keys, an editor's tokens), so this
              is the list that has to say how to reach a work tree that lives under one. */}
          <p className="path-restrictions__note">
            A path inside a home — <code>/home/me/projects</code>, a checkout, a shared library — re-opens
            exactly that subtree; the rest of the home stays closed. A home itself is refused, as is
            anything that contains one.
          </p>
        </div>

        <label className="modal__check">
          <input type="checkbox" checked={allowListOnly} onChange={(e) => setAllowListOnly(e.target.checked)} />
          <span>Restrict outside reads to the allowed paths (no general read of /)</span>
        </label>

        {restricted && (
          <p className="path-restrictions__note" role="status">
            Outside reads are in allow-list mode: the agent can only read the system base and the allowed paths below.
            Landlock cannot deny a subpath of an allowed root, so a blocked path must not sit inside an allowed one.
          </p>
        )}

        {!restricted && blocked.trim() !== '' && (
          <p className="path-restrictions__note" role="status">
            A blocked path is subtracted: everything else outside the workspace stays readable. Landlock cannot hide a
            blocked entry&apos;s <em>name</em>, so the directories around it — and the blocked directory itself — stay
            listable; no file inside it can be opened.
          </p>
        )}

        {systemRoots.length > 0 && (
          <p className="path-restrictions__system">
            Always readable (system base): <code>{systemRoots.join('  ')}</code>
          </p>
        )}
        {effective.length > 0 && (
          <p className="path-restrictions__effective">
            Effective read roots: <code>{effective.join('  ')}</code>
          </p>
        )}
        {listing.length > 0 && (
          <p className="path-restrictions__listing">
            Listing-only roots (directory names visible, file contents still denied): <code>{listing.join('  ')}</code>
          </p>
        )}

        {error && <p className="modal__error" role="alert">{error}</p>}
      </div>

      <footer className="modal__footer">
        <button type="button" className="modal__create" onClick={save} disabled={busy}>Save restrictions</button>
      </footer>
    </>
  );
}
