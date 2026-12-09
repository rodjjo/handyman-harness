// The right-hand tabbed notebook panel.
//
// Tabs are the panel's own navigation — and the only heading it needs, so there is no title above
// them. The first is **Files**: the selected session's workspace, as a tree with a read-only viewer
// (`FilesPanel.jsx`). It is the one tab that follows the selected session; with none selected it is
// empty.
//
// The **Virtual machines** tab holds the workspace's QEMU machines (`specs/qemu-vms-specs.md` §6.1) as
// a notebook of its own — the machine list, the recipes they are defined from and the image library
// (`VmPanel.jsx`), each with the actions that belong to its selection. Everything in it is gated the
// way the backend decides it: a workspace whose VM switch is off — or a host where QEMU is not
// available — shows the backend's own `reason` where the lists would be.
//
// The tab is **not drawn at all** for a full-access workspace (`specs/full-access-specs.md` §5.2): a
// machine is a sandboxed process on the workspace's network, and a workspace that runs as the operator
// cannot have one. The gate reads the workspace's **effective** switch, which is the same answer the
// backend's tool filter gives.
//
// The session's **desktop** is *not* here: it is one small button in the conversation header, beside
// the connection state (`ConversationPanel.jsx`), which cost a tab and a paragraph of explanation for
// one control.
//
// The **Skills** tab governs the deployment's skill library. It is *global* — one enablement,
// available to every session — so it needs nothing from the agent loop. The deployment's other
// global surface, the **MCP** bridge, lives in the settings modal with the rest of the
// deployment-wide configuration (see `ModelSettingsModal.jsx`).
//
// The footer holds app-wide preferences that belong to the *browser* rather than the
// session — currently the theme combobox.

import { useEffect, useState } from 'react';
import ContainersPanel from './ContainersPanel.jsx';
import FilesPanel from './FilesPanel.jsx';
import SkillsPanel from './SkillsPanel.jsx';
import ThemeSelect from './ThemeSelect.jsx';
import VmPanel from './VmPanel.jsx';
import { useStore } from './hooks.js';

// The tab is the session's **tool box**: the screen and the tools that act on it. It was called
// "Desktop" when a screen was all it held; the desktop button inside it stays, disabled on a
// workspace that has the feature switched off.
const TABS = [
  { id: 'files', label: 'Files' },
  // The machines, their recipes and the image library are one tab with three lists of its own
  // (`VmPanel.jsx`): they are one subject — a machine is defined from a recipe and installs from an
  // image (`specs/virtual-machine-front-end.md` → *Notebook at the right*).
  { id: 'vms', label: 'Virtual machines', needsVm: true },
  // The containers of this session's workspace and the images the harness stores
  // (`specs/feature-sandboxed-containers.md` §8.3): one tab, two lists, because a container comes from an
  // image and the two are read together. Everything in it is scoped to the session, so the backend judges
  // it as that workspace.
  //
  // It is **not offered at all** when the workspace's `containers` switch is off (the operator's ask:
  // *"containers tab should not appear at all if containers are disabled for the workspace"*). The tab is
  // decided from the workspace record the sidebar already holds, so the answer is the operator's own
  // setting rather than a guess — and a workspace that cannot run a container has no container tab, which
  // is more honest than a tab whose every action is refused.
  { id: 'containers', label: 'Containers', needsContainers: true },
  { id: 'skills', label: 'Skills' },
];

export default function Notebook({ client: clientProp, sessionId = '' }) {
  const client = useStore(clientProp);
  const [tab, setTab] = useState('files');

  // The Skills tab's badge (spec §3: `Skills (Active: 3 | Pending: 1)`). The library is
  // global, so it is fetched once however the panel is used — the badge *is* the tab's
  // summary of it, and a badge reading `Active: 0` before anything was loaded would be a
  // lie. The tab body itself renders whatever the client holds (see `SkillsPanel`).
  const library = client?.getSkills?.();
  const activeCount = library?.enabled ?? 0;
  const pendingCount = Array.isArray(library?.pending) ? library.pending.length : 0;

  useEffect(() => {
    client?.loadSkills?.()?.catch?.(() => {});
  }, [client]);

  // The tabs this session actually gets, read from the workspace record the sidebar already holds
  // rather than from a second request (`specs/full-access-specs.md` §5.2): a **full-access** workspace
  // draws neither the machines nor the containers, because it can have neither — while the containers
  // tab stays absent for an ordinary workspace whose container switch is off, exactly as before. The
  // containers answer is the **effective** switch (`containersEnabledForSession`), which the mode makes
  // false; the machines one is the mode itself, because a workspace without the `vm` switch still gets
  // the tab and its own explanation (that is the panel's answer, not the tab's existence).
  const fullAccess = Boolean(client?.fullAccessForSession?.(sessionId));
  const tabs = TABS.filter((entry) => {
    if (entry.needsContainers) return !fullAccess && Boolean(client?.containersEnabledForSession?.(sessionId));
    if (entry.needsVm) return !fullAccess;
    return true;
  });

  // The tab's own data is loaded by the panel that shows it (`FilesPanel`, `VmPanel`, `SkillsPanel`),
  // so this component only decides which one is on screen.

  return (
    <section className="notebook" aria-label="Notebook">
      <header className="notebook__header">
        <div className="notebook__tabs" role="tablist" aria-label="Notebook sections">
          {tabs.map((entry) => (
            <button
              key={entry.id}
              type="button"
              role="tab"
              aria-selected={tab === entry.id}
              className={`notebook__tab${tab === entry.id ? ' notebook__tab--active' : ''}`}
              onClick={() => setTab(entry.id)}
            >
              {entry.label}
              {/* The governance at a glance: how much of the library this workspace
                  exposes, and how much is waiting on the operator. */}
              {entry.id === 'skills' ? (
                <span className="notebook__tab-count">Active: {activeCount} | Pending: {pendingCount}</span>
              ) : null}
            </button>
          ))}
        </div>
      </header>

      <div className="notebook__body">
        {tab === 'files' ? (
          <div className="notebook__panel">
            <FilesPanel client={client} sessionId={sessionId} />
          </div>
        ) : tab === 'vms' ? (
          <div className="notebook__panel">
            <VmPanel client={client} sessionId={sessionId} />
          </div>
        ) : tab === 'containers' ? (
          <div className="notebook__panel">
            <ContainersPanel client={client} sessionId={sessionId} />
          </div>
        ) : (
          <div className="notebook__panel">
            <SkillsPanel client={client} />
          </div>
        )}
      </div>

      <footer className="notebook__footer">
        <ThemeSelect />
      </footer>

    </section>
  );
}
