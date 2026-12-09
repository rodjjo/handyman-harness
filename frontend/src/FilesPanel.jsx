// The **Files** tab of the right panel: the current session's workspace, and one file of it.
//
// It is split in two. The top is the **tree** — the directories and files of the session's
// workspace, directories first, each alphabetically, loading a directory's children the first time
// it is opened (so a big project costs nothing until it is explored) — and it scrolls on its own.
// The bottom is the **viewer**: the file whose name was clicked, highlighted, and read-only.
//
// Three things it deliberately is not:
//
//   * **not editable.** There is no save, no textarea, no input: the files belong to the agent and
//     the operator's editor, and a browser pane is the wrong place to change them;
//   * **not a way out of the workspace.** Every path it sends is relative to the session's workspace
//     root, and the server refuses anything that resolves outside it (see `project.rs`);
//   * **not sessionless.** With no session selected there is no project to show, so the tab is
//     empty — and says so in one line rather than failing.
//
// The file comes back classified (`text` / `image` / `audio` / `video` / `binary`), so a picture is
// drawn, a sound or a film gets the browser's own player, and anything else says so instead of being
// poured into a `<pre>`. A picture and a text file also get a **View** button, which opens them in a
// modal where they can fill the whole browser area (`FileModal.jsx`); a picture opens from a click on
// the picture itself as well, so no image leaves the app for a browser tab. A film gets a **Full
// screen** button instead, because its player is already the whole of it.
//
// A picture's URL carries a **salt** that changes every time the reader opens or reloads the file
// (`readImage.js`): the bytes behind a path can be rewritten while the path stays the same, and a
// `src` that never changes is a `src` the browser never asks for again.

import { useCallback, useEffect, useRef, useState } from 'react';
import CodeView from './CodeView.jsx';
import FileModal from './FileModal.jsx';
import VolumeControl from './VolumeControl.jsx';
import { formatBytes } from './attachments.js';
import { languageOf } from './fileLanguage.js';
import { cacheSalt, sessionFileUrl } from './readImage.js';
import { useStore } from './hooks.js';

/// The root of the tree: the workspace itself, which has no name of its own in the listing.
const ROOT = '';

/// One row's left padding, so depth reads at a glance without a nested box per level.
const INDENT_REM = 0.85;

/// Ask the browser to fill the screen with one element (a film).
///
/// This is the browser's own API — `requestFullscreen`, plus the WebKit-prefixed name the older
/// engines still want — and it returns a promise that *rejects* when a policy forbids it, so a
/// refusal is swallowed: the pane simply stays the size it was. Leaving is the browser's own
/// business too (Escape, or the control its full-screen video chrome carries): while the film *is*
/// the full-screen element this pane is behind it, and a button here could not be pressed anyway.
function enterFullscreen(element) {
  const request = element && (element.requestFullscreen || element.webkitRequestFullscreen);
  if (typeof request !== 'function') return;
  try {
    const started = request.call(element);
    if (started && typeof started.catch === 'function') started.catch(() => {});
  } catch {
    /* a refused fullscreen request leaves the pane alone */
  }
}

function indentOf(depth) {
  return { paddingLeft: `${0.4 + depth * INDENT_REM}rem` };
}

/// One directory's children, rendered from what the panel has loaded so far.
function TreeChildren({ path, depth, tree, expanded, loading, selected, onToggle, onOpen }) {
  const entries = tree[path];
  if (entries === undefined) {
    return (
      <li className="files__note" style={indentOf(depth)}>
        {loading.has(path) ? 'Loading…' : 'Not loaded.'}
      </li>
    );
  }
  if (entries.length === 0) {
    return <li className="files__note" style={indentOf(depth)}>Empty.</li>;
  }
  return entries.map((entry) => (
    <li key={entry.path}>
      {entry.kind === 'directory' ? (
        <>
          <button
            type="button"
            className="files__row files__row--dir"
            style={indentOf(depth)}
            aria-expanded={expanded.has(entry.path)}
            onClick={() => onToggle(entry.path)}
          >
            <span className={`files__caret${expanded.has(entry.path) ? ' files__caret--open' : ''}`} aria-hidden="true" />
            <span className="files__name">{entry.name}</span>
          </button>
          {expanded.has(entry.path) && (
            <ul className="files__children" aria-label={entry.name}>
              <TreeChildren
                path={entry.path}
                depth={depth + 1}
                tree={tree}
                expanded={expanded}
                loading={loading}
                selected={selected}
                onToggle={onToggle}
                onOpen={onOpen}
              />
            </ul>
          )}
        </>
      ) : (
        <button
          type="button"
          className={`files__row files__row--file${selected === entry.path ? ' files__row--active' : ''}`}
          style={indentOf(depth)}
          onClick={() => onOpen(entry.path)}
        >
          <span className="files__name">{entry.name}</span>
        </button>
      )}
    </li>
  ));
}

export default function FilesPanel({ client: clientProp, sessionId = '' }) {
  const client = useStore(clientProp);
  const [tree, setTree] = useState({});          // directory path -> entries
  const [expanded, setExpanded] = useState(() => new Set([ROOT]));
  const [loading, setLoading] = useState(() => new Set());
  const [error, setError] = useState('');        // the tree's own error (a bad session, a refusal)
  const [selected, setSelected] = useState('');
  const [view, setView] = useState(null);        // { state, kind, … }
  const [viewing, setViewing] = useState(null);  // the file open in the modal, if any
  // The mounted `<audio>`/`<video>`, so the volume control drives the element that is on screen
  // (switching files replaces it) — and so **Full screen** knows what to fill the screen with.
  const [media, setMedia] = useState(null);
  const [reloads, setReloads] = useState(0);
  // The salt a picture is fetched under. It changes whenever the reader opens or reloads a file, so
  // "show me it again" reaches the server instead of the browser's copy of the last look.
  const [salt, setSalt] = useState(() => cacheSalt());
  // The viewer's scroll pane. It is the *same* element across files, so opening another one has to
  // put it back at the top by hand — otherwise a file opened after scrolling a long one would start
  // halfway down.
  const bodyRef = useRef(null);

  /// Read one directory into the tree (the root, or a directory just opened).
  const load = useCallback(async (path) => {
    if (!client || !sessionId) return;
    setLoading((set) => new Set(set).add(path));
    const result = await client.listProject(sessionId, path);
    setLoading((set) => {
      const next = new Set(set);
      next.delete(path);
      return next;
    });
    if (result.error) {
      setError(result.error);
      return;
    }
    setError('');
    setTree((all) => ({ ...all, [path]: result.entries }));
  }, [client, sessionId]);

  // A different session is a different project (and no session is no project at all): start over.
  useEffect(() => {
    setTree({});
    setExpanded(new Set([ROOT]));
    setSelected('');
    setView(null);
    setViewing(null);
    setSalt(cacheSalt());
    setError('');
    if (sessionId) load(ROOT);
  }, [sessionId, load]);

  // A different file starts at its top; the *same* file re-read (Reload) keeps the reader's place.
  useEffect(() => {
    const body = bodyRef.current;
    if (body) body.scrollTop = 0;
  }, [selected]);

  // The selected file's contents. `reloads` is the viewer's button: it re-reads the same path, which
  // is what "the agent just changed it" needs.
  useEffect(() => {
    if (!client || !sessionId || !selected) {
      setView(null);
      return undefined;
    }
    let cancelled = false;
    // Reloading the file that is already on screen *keeps* it there while the answer is in flight:
    // unmounting the pane for a placeholder would throw away the reader's scroll position (and
    // flash for no reason). A different file has nothing to keep.
    setView((current) => ({
      state: 'loading',
      path: selected,
      keep: current && current.path === selected && current.state !== 'loading' ? current : null,
    }));
    client.readProjectFile(sessionId, selected).then((result) => {
      if (cancelled) return;
      // A refusal (outside the workspace, gone, unreadable) is an error *state*, not a kind of
      // file: the viewer shows the sentence with the header still naming what was asked for.
      if (result.kind === 'error') setView({ state: 'error', path: selected, error: result.error });
      else setView({ state: 'loaded', path: selected, ...result });
    });
    return () => { cancelled = true; };
  }, [client, sessionId, selected, reloads]);

  const toggle = (path) => {
    setExpanded((set) => {
      const next = new Set(set);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
    if (!(path in tree)) load(path);
  };

  // Opening a file is a fresh look at it: a new salt, so a picture is fetched from the server rather
  // than re-shown out of the browser's cache.
  const openFile = (path) => {
    setSelected(path);
    setSalt(cacheSalt());
  };

  const refreshTree = () => {
    setTree({});
    setExpanded(new Set([ROOT]));
    load(ROOT);
  };

  if (!sessionId) {
    return (
      <section className="files" aria-label="Project files">
        <p className="files__empty" role="status">Select a session to browse its workspace files.</p>
      </section>
    );
  }

  // Reloading a picture has to do two things: re-read the file (the metadata round trip) *and*
  // re-fetch the bytes — a new salt, because the round trip alone cannot change what the browser
  // already drew.
  const reload = () => {
    setSalt(cacheSalt());
    setReloads((n) => n + 1);
  };
  // What the viewer draws: the answered view, or — while the *same* file is being re-read — the copy
  // already on screen, so the pane (and the scroll position) survives the round trip.
  const shown = view?.state === 'loading' ? view.keep : view;
  const reloading = view?.state === 'loading' && Boolean(view.keep);
  // A picture in the dialog: the pane's **View** button and a click on the picture itself are the
  // same act, under the salt the pane drew it with, so the dialog shows those very bytes.
  const openImage = () => setViewing({ path: selected, kind: 'image', bytes: shown?.bytes, salt });
  // Only a browser that can actually do it gets the button: a film in a pane that cannot fill the
  // screen is better off with just its own controls.
  const canFullscreen = Boolean(media && (media.requestFullscreen || media.webkitRequestFullscreen));
  const goFullscreen = () => enterFullscreen(media);

  return (
    <section className="files" aria-label="Project files">
      <div className="files__tree">
        <header className="files__tree-head">
          <span className="files__tree-title">Workspace</span>
          <button
            type="button"
            className="files__reload"
            onClick={refreshTree}
            title="Re-read the workspace tree"
          >
            Refresh
          </button>
        </header>
        {error ? (
          <p className="files__error" role="alert">{error}</p>
        ) : (
          <ul className="files__list" aria-label="Workspace files">
            <TreeChildren
              path={ROOT}
              depth={0}
              tree={tree}
              expanded={expanded}
              loading={loading}
              selected={selected}
              onToggle={toggle}
              onOpen={openFile}
            />
          </ul>
        )}
      </div>

      <div className="files__viewer" aria-label="File contents">
        {!selected ? (
          <p className="files__empty" role="status">Select a file to read it.</p>
        ) : view?.state === 'loading' && !view.keep ? (
          <p className="files__empty" role="status">Loading {selected}…</p>
        ) : shown?.state === 'error' ? (
          <FileHeader path={selected} reloading={reloading} onReload={reload} bodyRef={bodyRef}>
            <p className="files__error" role="alert">{shown.error}</p>
          </FileHeader>
        ) : shown?.kind === 'text' ? (
          <FileHeader
            path={selected}
            bytes={shown.bytes}
            reloading={reloading}
            onReload={reload}
            // The pane is a narrow column and cuts a long file at the cap; the dialog gives the text
            // the room the browser has, with the same highlight.
            onView={() => setViewing({
              path: selected,
              kind: 'text',
              bytes: shown.bytes,
              content: shown.content,
              truncated: shown.truncated,
            })}
            bodyRef={bodyRef}
          >
            {shown.truncated && (
              <p className="files__note" role="status">
                Showing the first {formatBytes(shown.content.length)} of {formatBytes(shown.bytes)}.
              </p>
            )}
            <CodeView text={shown.content} language={languageOf(selected)} />
          </FileHeader>
        ) : shown?.kind === 'image' ? (
          <FileHeader
            path={selected}
            bytes={shown.bytes}
            reloading={reloading}
            onReload={reload}
            onView={openImage}
            bodyRef={bodyRef}
          >
            {/* The picture itself is the way in: it opens the dialog, like the **View** button,
                rather than leaving the app for a browser tab. It is fetched under the pane's salt. */}
            <button
              type="button"
              className="files__image-link"
              onClick={openImage}
              title={`Open ${selected} full size`}
            >
              <img className="files__image" src={sessionFileUrl(sessionId, selected, salt)} alt={selected} />
            </button>
          </FileHeader>
        ) : shown?.kind === 'audio' ? (
          <FileHeader
            path={selected}
            bytes={shown.bytes}
            reloading={reloading}
            onReload={reload}
            bodyRef={bodyRef}
          >
            {/* The browser's own player: it is the one that knows the codec, and it seeks with the
                ranges the file endpoint answers. */}
            <audio className="files__audio" src={sessionFileUrl(sessionId, selected)} controls ref={setMedia} />
            <VolumeControl media={media} className="files__volume" />
          </FileHeader>
        ) : shown?.kind === 'video' ? (
          <FileHeader
            path={selected}
            bytes={shown.bytes}
            reloading={reloading}
            onReload={reload}
            // A film *is* its player, so it does not open a dialog: it fills the screen instead.
            onFullscreen={canFullscreen ? goFullscreen : undefined}
            bodyRef={bodyRef}
          >
            <video className="files__video" src={sessionFileUrl(sessionId, selected)} controls ref={setMedia} />
            <VolumeControl media={media} className="files__volume" />
          </FileHeader>
        ) : shown?.kind === 'binary' ? (
          <FileHeader path={selected} bytes={shown.bytes} reloading={reloading} onReload={reload} bodyRef={bodyRef}>
            <p className="files__note" role="status">
              Not a text file — the viewer reads text and images only.
            </p>
          </FileHeader>
        ) : null}
      </div>

      {viewing && (
        <FileModal sessionId={sessionId} {...viewing} onClose={() => setViewing(null)} />
      )}
    </section>
  );
}

/// The viewer's own header: which file, how big, and the reload that re-reads it. The body is the
// pane's **own** scroll container (`ref`), which is what keeps the tree in place above it.
function FileHeader({ path, bytes, reloading = false, onReload, onView, onFullscreen, bodyRef, children }) {
  return (
    <div className="files__file">
      <header className="files__file-head">
        <span className="files__file-path" title={path}>{path}</span>
        {typeof bytes === 'number' && <span className="files__file-size">{formatBytes(bytes)}</span>}
        {/* What the pane is too narrow for: a file the dialog can show bigger (see `FileModal`), or
            a film the screen can (see `enterFullscreen`). */}
        {onView && (
          <button type="button" className="files__view" onClick={onView} title="Show it bigger">
            View
          </button>
        )}
        {onFullscreen && (
          <button
            type="button"
            className="files__fullscreen"
            onClick={onFullscreen}
            title="Play it filling the whole screen (leave it with Escape)"
          >
            Full screen
          </button>
        )}
        <button
          type="button"
          className="files__reload files__reload--file"
          onClick={onReload}
          disabled={reloading}
          title="Read the file again (the agent may have changed it)"
        >
          {reloading ? 'Reloading…' : 'Reload'}
        </button>
      </header>
      <div className="files__file-body" ref={bodyRef}>{children}</div>
    </div>
  );
}
