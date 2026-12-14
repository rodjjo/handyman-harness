import { useCallback, useEffect, useRef, useState } from 'react';
import client, { HarnessClient } from './client.js';
import SessionsPanel from './SessionsPanel.jsx';
import ConversationPanel from './ConversationPanel.jsx';
import Notebook from './Notebook.jsx';
import { LEFT, RIGHT, clampPanelWidth, loadPanelWidths, savePanelWidth } from './panelWidths.js';
import './sessions.css';
import './VmModal.css';
import './VmInfoModal.css';
import './VmEditModal.css';
import './VmPanel.css';
import './VmImagesModal.css';
import './VmRecipesModal.css';

// The top-level app. It wires the pub/sub client to the three-panel layout:
// sessions (navigation), conversation (the active session), and the notebook.
//
// `client` is injectable so tests can pass a mock-backed instance; the app
// defaults to the singleton.
export default function App({ client: clientProp }) {
  const c = clientProp || client;
  const [selectedId, setSelectedId] = useState(null);
  // The two dragged widths are a **browser preference**: they come back where they were left
  // (`panelWidths.js` keeps them in `localStorage`, beside the theme and the volume).
  const [leftWidth, setLeftWidth] = useState(() => loadPanelWidths().left);
  const [rightWidth, setRightWidth] = useState(() => loadPanelWidths().right);
  const resizing = useRef(false);
  const resizingRight = useRef(false);

  // Load workspaces + sessions once. Deliberately **no auto-selection**: a freshly
  // opened page shows the conversation panel empty and disabled until the user
  // picks a session (or creates one, which the sessions panel then selects). Also
  // load the model registry (best-effort) so the status bar has a per-model context
  // window for the whole-session usage readout.
  useEffect(() => {
    c.loadWorkspaces().catch(() => {});
    c.loadProviders().catch(() => {});
    // The hold-to-record control and the transcriber settings tab read this deployment setting.
    c.loadTranscriberSettings?.()?.catch?.(() => {});
    // The desktop view is a deployment feature, not a session one: one probe decides
    // whether the notebook's first tab offers it at all.
    // The desktop status is per session, so it is read when a session's Desktop tab is
    // opened (`Notebook`), not once for the app.
  }, []);

  const select = useCallback((id) => setSelectedId(id), []);

  // Reconcile the active selection: if the selected session no longer exists
  // (e.g. its workspace was just deleted) clear it so the center panel recovers
  // instead of staying stuck on a dead session.
  useEffect(() => {
    if (selectedId !== null && !c.getSession(selectedId)) {
      setSelectedId(null);
    }
  }, [selectedId, c]);

  // Fetch the active session's goals whenever the selection changes. They are
  // kept in sync afterward by live `GoalChange` events (handled in the client).
  useEffect(() => {
    if (selectedId) c.loadGoals(selectedId).catch(() => {});
  }, [selectedId, c]);

  // Resizable left column: drag the divider between it and the conversation. The width is remembered
  // when the drag ends, so a reload comes back to the size the operator chose.
  const startResize = useCallback((event) => {
    event.preventDefault();
    resizing.current = true;
    let settled = null;
    const onMove = (move) => {
      if (!resizing.current) return;
      settled = clampPanelWidth(LEFT, move.clientX);
      setLeftWidth(settled);
    };
    const onUp = () => {
      resizing.current = false;
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
      if (settled !== null) savePanelWidth(LEFT, settled);
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
  }, []);

  // Resizable right (notebook) column: the width is measured from the right edge,
  // so the remaining space (the conversation) shrinks/grows as the user drags.
  const startResizeRight = useCallback((event) => {
    event.preventDefault();
    resizingRight.current = true;
    let settled = null;
    const onMove = (move) => {
      if (!resizingRight.current) return;
      settled = clampPanelWidth(RIGHT, window.innerWidth - move.clientX);
      setRightWidth(settled);
    };
    const onUp = () => {
      resizingRight.current = false;
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
      if (settled !== null) savePanelWidth(RIGHT, settled);
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
  }, []);

  return (
    <div className="app">
      <div className="layout">
        <div className="layout__left" style={{ width: leftWidth }}>
          <SessionsPanel client={c} onSelect={select} selectedId={selectedId} />
        </div>
        <div className="layout__divider layout__divider--v" onMouseDown={startResize} aria-label="Resize sessions panel" title="Drag to resize" />
        <div className="layout__center">
          <ConversationPanel client={c} sessionId={selectedId} />
        </div>
        <div className="layout__divider layout__divider--v" onMouseDown={startResizeRight} aria-label="Resize notebook panel" title="Drag to resize" />
        <div className="layout__right" style={{ width: rightWidth }}>
          {/* The Files tab follows the selected session: the project it browses is that
              session's workspace, so the panel is told which one is active. */}
          <Notebook client={c} sessionId={selectedId} />
        </div>
      </div>
    </div>
  );
}

// Re-export the pure row-folding helper for the test suite (mirrors the old
// location it was imported from).
export { applyEvent } from './rows.js';

// A client is provided as an option for tests; this is the production singleton.
export { HarnessClient, client as defaultClient };
