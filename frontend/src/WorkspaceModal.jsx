// The "create workspace" modal.
//
// The backend can't create a workspace from nothing — it needs a root directory — so the user picks
// one by **typing a path**. The field is a path being typed, not a tree being opened, so
// `GET /api/dirs` answers a *browse*: the contents of a directory the operator typed, or — when what
// they typed is not a directory yet — the siblings whose names start with the incomplete last
// component. Typing `/` lists the root; typing `/home/me/proj` offers `/home/me/project` and
// `/home/me/projects`. That is what makes a half-remembered path findable instead of an empty box.
//
// The listing is **directories only**: a workspace root is a directory (files are noise) and hidden
// directories (`.git`, `.venv`) are never what someone means — unless the operator types the dot
// themselves, which is a deliberate request and is answered.
//
// A path that is not there is still a legitimate answer, so confirming one asks first: the modal
// offers to **create** the directory, and only then does the request carry `create`. A path that
// exists as a *file* is refused with a sentence rather than offered as creatable.

import { useState, useEffect, useRef } from 'react';
import { useConfirmation } from './ConfirmDialog.jsx';

const DIR_ICON = '📁';

const EMPTY_BROWSE = { path: '', prefix: null, isDirectory: false, exists: false, entries: [] };

export default function WorkspaceModal({ client, onCreate, onClose }) {
  const [name, setName] = useState('');
  const [dir, setDir] = useState('');              // the path being typed / browsed
  const [selected, setSelected] = useState('');    // the chosen root (the typed path, or a click)
  const [browse, setBrowse] = useState(EMPTY_BROWSE);
  const [error, setError] = useState('');
  // The confirmation for creating a directory that is not there.
  const { confirm, dialog: confirmDialog } = useConfirmation();
  // Only the newest browse may render: typing fires a request per keystroke, and a slow answer for
  // an earlier prefix must not overwrite the current one.
  const requestRef = useRef(0);

  useEffect(() => {
    const seq = (requestRef.current += 1);
    client.listDirs(dir).then((result) => {
      if (seq !== requestRef.current) return;
      setBrowse(result);
      // The typed path is the selection: descending into a suggestion sets `dir` to it.
      setSelected(dir);
    });
  }, [dir, client]);

  const entries = browse.entries;

  /// Finish the creation: `create` says whether the operator agreed to make the directory.
  const finish = async (create) => {
    const res = await client.createWorkspace(name.trim() || selected, selected, { create });
    if (res && res.status === 'ok') {
      onCreate?.();
      onClose();
      return;
    }
    setError((res && res.error) || 'Could not create the workspace.');
  };

  const create = async () => {
    if (!selected) return;
    setError('');
    if (browse.isDirectory) {
      await finish(false);
      return;
    }
    // Something is there and it is not a directory: never offer to make it one.
    if (browse.exists) {
      setError(`"${selected}" is a file, not a directory.`);
      return;
    }
    const agreed = await confirm({
      title: 'Create directory',
      message: `"${selected}" does not exist. Create it?`,
      detail: selected,
      confirmLabel: 'Create',
    });
    if (agreed) await finish(true);
  };

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Create workspace">
      {confirmDialog}
      <div className="modal">
        <header className="modal__header">
          <h2 className="modal__title">Create workspace</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        <div className="modal__body">
          <label className="modal__label" htmlFor="ws-name">Name</label>
          <input
            id="ws-name"
            className="modal__input"
            value={name}
            placeholder="Workspace name"
            onChange={(e) => setName(e.target.value)}
          />

          <label className="modal__label" htmlFor="ws-path">Browse</label>
          <div className="modal__browse">
            <input
              id="ws-path"
              className="modal__input modal__input--grow"
              value={dir}
              placeholder="/path/to/folder"
              onChange={(e) => setDir(e.target.value)}
              onKeyDown={(e) => { if (e.key === 'Enter') setDir(e.target.value); }}
            />
            <button type="button" className="modal__go" onClick={() => setDir(dir || '/')}>Go</button>
          </div>

          {/* What the list below is: the directory's contents, or the completions of what is being
              typed. Saying which is what keeps a filtered list from looking like a wrong one. */}
          {browse.prefix !== null && (
            <p className="modal__hint" aria-live="polite">
              Matches in <code>{browse.path}</code>:
            </p>
          )}

          <div className="modal__entries" aria-label="Directory listing">
            {entries.length === 0 ? (
              <p className="modal__empty">
                {browse.prefix !== null ? 'No matching directories.' : 'No directories listed.'}
              </p>
            ) : (
              <ul className="modal__list">
                {entries.map((entry) => (
                  <li
                    key={entry.path}
                    className="modal__item modal__item--dir"
                    onClick={() => {
                      setDir(entry.path); // descend (or complete the typed name)
                      setSelected(entry.path);
                    }}
                  >
                    <span className="modal__icon">{DIR_ICON}</span>
                    <span className="modal__name">{entry.name || entry.path}</span>
                  </li>
                ))}
              </ul>
            )}
          </div>

          {/* A path that is not a directory yet: the button is still the way forward, and the click
              asks whether to create it. */}
          {selected && !browse.isDirectory && !browse.exists && (
            <p className="modal__note" role="status">
              <code>{selected}</code> does not exist — creating the workspace will offer to make it.
            </p>
          )}

          {error && <p className="modal__error" role="alert">{error}</p>}
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onClose}>Cancel</button>
          <button type="button" className="modal__create" onClick={create} disabled={!selected}>
            Create
          </button>
        </footer>
      </div>
    </div>
  );
}
