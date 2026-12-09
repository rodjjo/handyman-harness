// The left-hand sessions panel.
//
// It is the navigation shell: a search box, a "new workspace" button, one
// expandable folder per workspace (with a rename/delete menu and per-workspace
// "new session"), a session row per conversation (rename / fork / delete), and a
// footer. Workspaces and their sessions are read from the pub/sub client, so the
// panel always reflects what the backend lists.

import { useState, useMemo, useRef, useEffect } from 'react';
import BrandMark from './BrandMark.jsx';
import Menu from './Menu.jsx';
import WorkspaceModal from './WorkspaceModal.jsx';
import WorkspaceInfoModal from './WorkspaceInfoModal.jsx';
import WorkspaceSettingsModal from './WorkspaceSettingsModal.jsx';
import ModelSettingsModal from './ModelSettingsModal.jsx';
import { useConfirmation } from './ConfirmDialog.jsx';
import { FULL_ACCESS_HINT } from './fullAccess.js';
import { useStore } from './hooks.js';

const WP_MENU = 'wp:';
const SE_MENU = 'se:';

// How often the list asks which sessions are working. A working row *fades* (see `sessions.css`), so
// the question is only "should this row be fading at all?" — two seconds is the VM panel's cadence,
// and a mark that arrives one beat into a turn still arrives while the turn is worth watching.
const WORKING_POLL_MS = 2000;

// The one-line rename field both the workspace and the session rows use: Enter (or
// moving focus away) commits, Escape cancels. Committing is guarded so an Enter
// followed by the browser's blur cannot rename twice.
function RenameField({ className, value, onChange, onCommit, onCancel }) {
  const settled = useRef(false);
  const commit = () => {
    if (settled.current) return;
    settled.current = true;
    onCommit();
  };
  return (
    <input
      className={className}
      autoFocus
      value={value}
      onClick={(event) => event.stopPropagation()}
      onChange={(event) => onChange(event.target.value)}
      onBlur={commit}
      onKeyDown={(event) => {
        event.stopPropagation();
        if (event.key === 'Enter') commit();
        if (event.key === 'Escape') {
          settled.current = true;
          onCancel();
        }
      }}
    />
  );
}

// The panel always subscribes, even when a client is injected: a freshly opened
// page auto-selects nothing, so there is no other re-render to deliver the
// workspace list once `loadWorkspaces` resolves. `useStore(undefined)` falls back
// to the production singleton.
export default function SessionsPanel({ client: clientProp, onSelect, selectedId }) {
  const client = useStore(clientProp);
  const [search, setSearch] = useState('');
  const [expanded, setExpanded] = useState(new Set()); // workspace ids
  const [menuId, setMenuId] = useState(null);           // 'wp:id' | 'se:id' | null
  const [edit, setEdit] = useState(null);               // {kind:'wp'|'se', id, draft}
  const [creatingWsId, setCreatingWsId] = useState(null);
  const [sessionDraft, setSessionDraft] = useState('');
  const [showWorkspaceModal, setShowWorkspaceModal] = useState(false);
  const [showModelSettings, setShowModelSettings] = useState(false);
  const [infoWorkspace, setInfoWorkspace] = useState(null);
  // The workspace whose settings dialog is open (rename + desktop switch).
  const [settingsWorkspace, setSettingsWorkspace] = useState(null);
  // What the last session action had to say (a compaction accepted, or the server's refusal):
  // shown under the header, cleared when a menu is opened again.
  const [notice, setNotice] = useState('');
  // The app's one confirmation modal (workspace delete asks through it).
  const { confirm, dialog: confirmDialog } = useConfirmation();

  // Which sessions are working — a turn is open in them — and therefore which rows and which
  // workspaces fade. The panel holds a websocket for the selected session only, so the deployment's
  // own answer covers the rest (`client.refreshWorking`); a hidden page is not looked at, so it is not
  // asked. The first call is immediate, so a reload marks the running rows without waiting a tick.
  useEffect(() => {
    const refresh = () => {
      if (typeof document !== 'undefined' && document.hidden) return;
      Promise.resolve(client.refreshWorking?.()).catch(() => {});
    };
    refresh();
    const timer = setInterval(refresh, WORKING_POLL_MS);
    return () => clearInterval(timer);
  }, [client]);

  const workspaces = client.getWorkspaces();

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return workspaces;
    return workspaces.filter((ws) => {
      const wsMatch = ws.name.toLowerCase().includes(q);
      const sessions = client.getSessions(ws.id).filter((s) => s.name.toLowerCase().includes(q));
      return wsMatch || sessions.length > 0;
    });
  }, [workspaces, search, client]);

  const toggle = (id) => setExpanded((set) => {
    const next = new Set(set);
    next.has(id) ? next.delete(id) : next.add(id);
    return next;
  });

  const openMenu = (id) => { setEdit(null); setNotice(''); setMenuId((m) => (m === id ? null : id)); };
  const closeMenu = () => setMenuId(null);

  const doRename = async (kind, id, draft) => {
    const value = draft.trim();
    if (!value) return;
    if (kind === 'wp') await client.renameWorkspace(id, value);
    else await client.renameSession(id, value);
    setEdit(null);
    closeMenu();
  };

  const createSession = async (wsId, name) => {
    // Trim the draft; an empty/whitespace name must not create a session. The
    // client's `createSession` also guards, so a stray "Untitled" fallback is
    // neither needed nor used here.
    const res = await client.createSession(wsId, name ?? '');
    setCreatingWsId(null);
    setSessionDraft('');
    // Selecting the new session is what enables the conversation panel it was
    // created for: nothing is auto-selected on load, so creation has to hand the
    // fresh id to the app.
    const created = res && res.session;
    if (created && onSelect) onSelect(created.id);
  };

  // Deleting a workspace takes its sessions with it, so it asks first — through the
  // app's own confirmation modal, never the browser's `confirm()`.
  const deleteWorkspace = async (id) => {
    const confirmed = await confirm({
      title: 'Delete workspace',
      message: 'Delete this workspace and all its sessions? This cannot be undone.',
      detail: workspaces?.find?.((w) => w.id === id)?.name,
      confirmLabel: 'Delete',
      danger: true,
    });
    if (confirmed) await client.deleteWorkspace(id);
    closeMenu();
  };

  const forkSession = async (session) => {
    await client.forkSession(session.id, `${session.name} copy`);
    closeMenu();
  };

  // **Compress context**: one manual compaction pass, now, on an idle session that has a
  // conversation. It is the automatic trigger's own pass, forced — the agent stops when it ends.
  // The pass runs in the session's drive task, so the conversation shows the live "deep diving"
  // view while it works; a refusal (the session started working in the meantime, or it has nothing
  // to compress) is the server's sentence, shown under the header.
  const compressContext = async (session) => {
    closeMenu();
    const res = await client.compressContext(session.id);
    if (!res || res.status !== 'ok') {
      setNotice((res && res.error) || 'Could not ask this session to compress its context.');
      return;
    }
    setNotice('Compressing the context — the agent stops when the pass is done.');
  };

  // Deleting a session asks first, through the app's own confirmation modal, and it is a real
  // delete: the conversation, the images it stored and its live runtime go with it. (It used to
  // offer *Archive*, which hid the row and kept everything — a "delete" the operator then had to
  // find a way to make real.)
  const deleteSession = async (session) => {
    const confirmed = await confirm({
      title: 'Delete session',
      message: 'Delete this session and its conversation? This cannot be undone.',
      detail: session.name,
      confirmLabel: 'Delete',
      danger: true,
    });
    if (confirmed) await client.deleteSession(session.id);
    closeMenu();
  };

  return (
    <aside className="sessions-panel">
      {confirmDialog}
      <header className="sessions-panel__header">
        {/* The app brand lives here, at the top of the navigation panel, rather than
            in the conversation panel (which is titled by the active session). The mark is
            the same art as the browser tab's icon (see `BrandMark`). */}
        <h1 className="sessions-panel__brand">
          <BrandMark size={22} />
          <span className="sessions-panel__brand-name">Handyman Harness</span>
        </h1>
        <h2 className="sessions-panel__title">Sessions</h2>
        <div className="sessions-panel__toprow">
          <input
            className="sessions-panel__search"
            aria-label="Search sessions"
            placeholder="Search…"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
          />
          <button className="sessions-panel__new" onClick={() => setShowWorkspaceModal(true)} aria-label="New workspace">
            +
          </button>
        </div>
      </header>

      {/* What the last session action had to say: a compaction accepted, or the server's refusal
          (a session that is working, one with nothing to compress). It sits under the header, where
          the row it is about is still on screen. */}
      {notice && (
        <p className="sessions-panel__notice" role="status">
          {notice}
        </p>
      )}

      <div className="sessions-panel__body">
        {filtered.length === 0 ? (
          <p className="sessions-panel__empty">
            {workspaces.length === 0 ? 'No workspaces yet. Create one to get started.' : 'No matches.'}
          </p>
        ) : filtered.map((ws) => {
          const isOpen = expanded.has(ws.id);
          const sessions = client.getSessions(ws.id);
          // A workspace fades when **any** session inside it is working, so a collapsed folder still
          // says that something in it is running. It is the workspace's whole list that decides it,
          // not the rows a search left: the mark belongs to the folder. `sending` is the same flag the
          // conversation's own header shows as "working…".
          const working = sessions.some((s) => s.sending);
          const filteredSessions = isOpen
            ? sessions
            : sessions.filter((s) => s.name.toLowerCase().includes(search.trim().toLowerCase()));

          return (
            <div key={ws.id} className={`workspace${working ? ' is-working' : ''}`}>
              <div className="workspace__header">
                <button className="workspace__chevron" onClick={() => toggle(ws.id)} aria-label={isOpen ? 'Collapse' : 'Expand'}>
                  {isOpen ? '▾' : '▸'}
                </button>
                <span className="workspace__icon">📁</span>
                {edit && edit.kind === 'wp' && edit.id === ws.id ? (
                  <RenameField
                    className="workspace__rename"
                    value={edit.draft}
                    onChange={(draft) => setEdit({ ...edit, draft })}
                    onCommit={() => doRename('wp', ws.id, edit.draft)}
                    onCancel={() => setEdit(null)}
                  />
                ) : (
                  <button
                    className="workspace__name"
                    onClick={() => toggle(ws.id)}
                    title={working ? 'A session in this workspace is working' : undefined}
                  >
                    {ws.name || ws.path}
                  </button>
                )}
                {/* The workspace-level marker (`specs/full-access-specs.md` §5.3): the sidebar is where
                    an operator scans for the workspace they are about to open, so the mode is named here
                    as well as in the conversation header — the two things that remain after the
                    confirmation was answered once. */}
                {ws.full_access === 'enabled' ? (
                  <span className="workspace__full-access" title={FULL_ACCESS_HINT}>
                    Full access
                  </span>
                ) : null}
                <div className="workspace__spacer" />
                <Menu
                  open={menuId === WP_MENU + ws.id}
                  onClose={closeMenu}
                  items={[
                    { label: 'Info', onClick: () => { setInfoWorkspace(ws); closeMenu(); } },
                    { label: 'Settings', onClick: () => { setSettingsWorkspace(ws); closeMenu(); } },
                    { label: 'Delete', danger: true, onClick: () => deleteWorkspace(ws.id) },
                  ]}
                />
                <button
                  className="workspace__menu"
                  onClick={() => openMenu(WP_MENU + ws.id)}
                  aria-label={`Workspace actions for ${ws.name}`}
                >
                  •••
                </button>
              </div>

              {isOpen && (
                <div className="workspace__sessions">
                  {filteredSessions.length === 0 ? (
                    <p className="workspace__empty">No sessions.</p>
                  ) : (
                    filteredSessions.map((session) => (
                      <SessionRow
                        key={session.id}
                        session={session}
                        selected={selectedId === session.id}
                        onSelect={onSelect}
                        menuId={menuId}
                        openMenu={openMenu}
                        edit={edit}
                        setEdit={setEdit}
                        onRename={(id, draft) => doRename('se', id, draft)}
                        forkSession={forkSession}
                        compressContext={compressContext}
                        onDelete={deleteSession}
                        closeMenu={closeMenu}
                      />
                    ))
                  )}
                  {creatingWsId === ws.id ? (
                    <input
                      className="workspace__session-draft"
                      autoFocus
                      placeholder="Session name"
                      value={sessionDraft}
                      onChange={(e) => setSessionDraft(e.target.value)}
                      onBlur={() => createSession(ws.id, sessionDraft)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter') createSession(ws.id, sessionDraft);
                        if (e.key === 'Escape') { setCreatingWsId(null); setSessionDraft(''); }
                      }}
                    />
                  ) : (
                    <button className="workspace__add-session" onClick={() => setCreatingWsId(ws.id)}>
                      + New session
                    </button>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>

      <footer className="sessions-panel__footer">
        <button
          className="sessions-panel__settings"
          aria-label="Settings"
          title="Model settings (context size, vision)"
          onClick={() => setShowModelSettings(true)}
        >
          ⚙ Settings
        </button>
      </footer>

      {showWorkspaceModal && (
        <WorkspaceModal client={client} onCreate={() => setShowWorkspaceModal(false)} onClose={() => setShowWorkspaceModal(false)} />
      )}

      {showModelSettings && (
        <ModelSettingsModal client={client} onClose={() => setShowModelSettings(false)} />
      )}

      {settingsWorkspace && (
        <WorkspaceSettingsModal
          workspace={settingsWorkspace}
          client={client}
          onSubmit={(changes) => client.configureWorkspace(settingsWorkspace.id, changes)}
          onClose={() => setSettingsWorkspace(null)}
        />
      )}

      {infoWorkspace && (
        <WorkspaceInfoModal
          workspace={infoWorkspace}
          sessionCount={client.getSessions(infoWorkspace.id).length}
          onClose={() => setInfoWorkspace(null)}
        />
      )}
    </aside>
  );
}

function SessionRow({ session, selected, onSelect, menuId, openMenu, edit, setEdit, onRename, forkSession, compressContext, onDelete, closeMenu }) {
  // Renaming replaces the name in place; the row must not also select the session
  // while the field is being edited (the field stops the click itself).
  const renaming = !!edit && edit.kind === 'se' && edit.id === session.id;
  return (
    <div
      className={`session${selected ? ' is-active' : ''}${session.sending ? ' is-working' : ''}`}
      onClick={renaming ? undefined : () => onSelect && onSelect(session.id)}
      role="button"
      tabIndex={onSelect ? 0 : undefined}
      aria-current={selected ? 'true' : undefined}
      // The fade says it too, but a fade is not read aloud and cannot be hovered: the same fact as a
      // hint on the row (the conversation's own header says "working…" in prose).
      title={session.sending ? 'This session is working — a turn is running' : undefined}
    >
      <span className="session__dot" aria-hidden="true" />
      {renaming ? (
        <RenameField
          className="session__rename"
          value={edit.draft}
          onChange={(draft) => setEdit({ ...edit, draft })}
          onCommit={() => onRename(session.id, edit.draft)}
          onCancel={() => setEdit(null)}
        />
      ) : (
        <span className="session__name">{session.name}</span>
      )}
      <div className="session__spacer" />
      <Menu
        open={menuId === SE_MENU + session.id}
        onClose={closeMenu}
        items={[
          { label: 'Rename', onClick: () => setEdit({ kind: 'se', id: session.id, draft: session.name }) },
          { label: 'Fork', onClick: () => forkSession(session) },
          // Manual compaction: the automatic trigger's own pass, forced. It needs an **idle**
          // session (a pass would race the turn writing the context) with a **conversation** to
          // summarize; the reason a disabled entry cannot run is its `title`, and the server refuses
          // the same two cases with a sentence (the panel shows it) — the UI is a convenience here,
          // not the rule.
          {
            label: 'Compress context',
            disabled: session.sending || session.hasMessages === false,
            title: session.sending
              ? 'This session is working — stop it or wait for the turn to finish'
              : session.hasMessages === false
                ? 'This session has no conversation yet — there is nothing to compress'
                : 'Summarize the context now, at any token usage; the agent stops when it is done',
            onClick: () => compressContext(session),
          },
          { label: 'Delete', danger: true, onClick: () => onDelete(session) },
        ]}
      />
      <button className="session__menu" onClick={() => openMenu(SE_MENU + session.id)} aria-label={`Session actions for ${session.name}`}>
        •••
      </button>
    </div>
  );
}
