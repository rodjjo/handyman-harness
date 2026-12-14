// The isolated API client for the harness front end.
//
// It is the single place the browser talks to the backend (`harness-httpd`),
// whether over REST or WebSocket, and it owns the shared application state
// (workspaces, their sessions, and each live conversation's rows/status).
//
// It is a **pub/sub** store: components call `subscribe(fn)` (adding a listener)
// and, when state changes, every listener is notified so they can re-render.
// The front end therefore never calls the API from a component — it asks the
// client, which fans the change out to whoever is listening. This is what lets
// many sessions live side by side: each owns its own WebSocket and its own rows,
// and nothing here ever touches another session's messages.
//
// `fetch` and the WebSocket constructor are injected so the client (and the
// components) can be unit-tested offline with deterministic mocks.
//
// The transport and the shared state helpers live in `./client/shared.js`; one module per domain
// lives under `./client/`, and this file mixes them onto the one prototype below — so the client
// is still a single object with a single constructor, whatever the file layout.

import { DEFAULT_BASE_URL, defaultFetch, defaultWebSocket, scheduleFrame, sessionState } from './client/shared.js';
import { workspaceMethods } from './client/workspace.js';
import { containerMethods } from './client/container.js';
import { sessionMethods } from './client/session.js';
import { providerMethods } from './client/provider.js';
import { desktopMethods } from './client/desktop.js';
import { machineMethods } from './client/machine.js';
import { vmLibraryMethods } from './client/vmLibrary.js';
import { settingsMethods } from './client/settings.js';
import { skillMethods } from './client/skill.js';
import { mcpMethods } from './client/mcp.js';
import { fileMethods } from './client/file.js';
import { goalMethods } from './client/goal.js';
import { queueMethods } from './client/queue.js';
import { collaborationMethods } from './client/collaboration.js';
import { streamMethods } from './client/stream.js';

export class HarnessClient {
  constructor({
    fetchImpl = defaultFetch,
    WebSocketImpl = defaultWebSocket,
    XMLHttpRequestImpl = typeof XMLHttpRequest === 'function' ? XMLHttpRequest : null,
    baseUrl = DEFAULT_BASE_URL,
  } = {}) {
    this.fetch = fetchImpl;
    this.WebSocketImpl = WebSocketImpl;
    this.baseUrl = baseUrl;

    // Shared state.
    this._workspaces = [];
    this._sessionsByWorkspace = new Map(); // workspaceId -> SessionState[]
    this._sessions = new Map();            // sessionId     -> SessionState
    // `-machine help` per architecture: the list is the host's QEMU, so it is cached beside the other
    // host facts (the capability probe) and shared by every dialog that asks. See
    // `loadVmMachineTypes`.
    this._machineTypes = new Map();        // arch -> the answer body

    // Per-session live WebSocket connections.
    this._sockets = new Map();
    // A socket that dropped on its own is retried (see `_scheduleReconnect`): the pending timer per
    // session, and how many attempts in a row it has made (for the backoff).
    this._reconnects = new Map();
    this._retries = new Map();
    // The queue drain is re-entrant by nature (an event, a tick and a new enqueue can all ask for
    // it at once), so one drain at a time — with the requests that arrive meanwhile *remembered*
    // rather than dropped — and a timer that only exists while a queue is waiting.
    this._draining = false;
    this._drainAgain = false;
    this._queueTimer = null;

    // Pub/sub listeners.
    this._listeners = new Set();
    // Whether this frame's drawing has already happened, and whether tokens arrived after it (see
    // `notifySoon`).
    this._frameDrawing = false;
    this._missedNotify = false;

    // The declared providers (`GET /api/providers`), each with the models it advertises. The
    // harness can talk to many at once, so nothing here is "the" endpoint.
    this._providers = [];
    // `provider\u0000model -> contextLength (tokens)`, merged from the saved per-model settings
    // (`models-settings.yml`) and whatever that provider's `/models` registry advertises. The status
    // bar uses this as the per-route denominator when it is available; otherwise it falls back to
    // the session snapshot's `context_length`.
    this._contextByRoute = {};
    // The saved settings entries (`{provider, id, context_length?, vision?}`), authoritative from
    // the backend after each save.
    this._modelSettings = [];
    // `provider\u0000model -> boolean` vision capability, from the saved settings only (a provider
    // registry does not carry it).
    this._visionByRoute = {};

    // The operator's desktop view (`GET /api/desktop?session_id=…`), keyed by session:
    // whether this deployment can show a screen at all (the in-process backend always can; the
    // fallback needs `Xvfb` + `x11vnc` + `xauth`), whether *that session's*
    // screen is up, and the reason when it is not. Every session has its own pair, so
    // there is no deployment-wide answer to keep.
    this._desktops = new Map();

    // The skill library (`{ skills, pending, enabled }`), global to the deployment.
    // The Skills tab owns no state of its own: it renders whatever the last
    // `GET /api/skills` (or mutation) answered, so the tab and the backend can never
    // disagree about what is enabled.
    this._skills = null;

    // The MCP bridge (`{ servers, issues, enabled, connected, tools }`), global like the
    // skill library and owned the same way: the MCP tab renders the backend's last answer.
    this._mcp = null;

    // The audio-transcriber settings (`transcriber-settings.yml`): whether the composer offers
    // hold-to-record, and the whisper.cpp server the harness forwards the recording to. Hidden
    // until the first load so a deployment with transcription switched off never flashes the mic.
    this._transcriber = { enabled: false, url: 'http://127.0.0.1:1929' };

    // The workspace's QEMU machines (`GET /api/vms?session_id=…`), keyed by session. The answer
    // carries the whole status — whether the workspace has the VM switch on (`workspace`),
    // whether this host can run QEMU (`available`), the backend's sentence when it cannot
    // (`reason`) and the machines themselves — so the Tool box button and the VM modal read the
    // same truth. A workspace's VMs belong to the workspace, but the endpoint is session-scoped,
    // so the key is the session that asked.
    this._vms = new Map();
    // The media library (`GET /api/vm-images`), keyed by session like the VM status. It is
    // global to the deployment, but loaded through whatever session the operator is looking at.
    this._vmImages = new Map();

    // The XHR constructor the image upload uses (progress needs `upload.onprogress`, which
    // `fetch` cannot report). Injected so a test can drive an upload without a real network.
    this.XMLHttpRequestImpl = XMLHttpRequestImpl;
  }

  // --- pub/sub --------------------------------------------------------------

  subscribe(fn) {
    this._listeners.add(fn);
    return () => this._listeners.delete(fn);
  }

  /**
   * Tell every listener the state changed, **now**.
   *
   * This is everything that is not the model's own writing: the operator's click, a fetch that
   * landed, a job that settled. It is never held back — and the drawing catches up with the state,
   * so any coalesced drawing the frame still owed is spent.
   */
  notify() {
    this._missedNotify = false;
    for (const fn of this._listeners) fn();
  }

  /**
   * Draw the **model's writing** at most once a frame.
   *
   * A reply arrives as a burst of deltas — hundreds of `Content`/`Thinking`/`ToolCall` events for
   * one answer — and the browser cannot paint twice in a frame, so folding and re-drawing the
   * conversation once per token is work nobody can see. It is also work that grows with the
   * conversation: every token re-renders a list as tall as the whole history, so a session left
   * open on screen fell further behind the faster the model wrote.
   *
   * Coalescing bounds that drawing by the *frame rate* rather than by the token rate, so a long
   * conversation degrades by dropping frames instead of by falling behind the stream. The state
   * itself is still folded synchronously, event by event, so a listener only ever reads the newest
   * state — this is about how often it is asked to draw it.
   */
  notifySoon() {
    if (this._frameDrawing) {
      // The frame is already drawn: the tokens so far are in the state, and the frame's end draws
      // them (together with whatever else arrived in the meantime).
      this._missedNotify = true;
      return;
    }
    this._frameDrawing = true;
    this._missedNotify = false;
    for (const fn of this._listeners) fn();
    scheduleFrame(() => {
      this._frameDrawing = false;
      if (!this._missedNotify) return;
      this._missedNotify = false;
      this.notify();
    });
  }

  // --- small helpers --------------------------------------------------------

  _wsProto() {
    return typeof location !== 'undefined' && location.protocol === 'https:' ? 'wss' : 'ws';
  }

  async _json(res) {
    return res.ok ? res.json() : null;
  }

  // Parse the body whatever the status: the skills endpoints answer a `400` with the
  // sentence to show the operator (`{ status: 'error', error }`), and a UI that turned
  // that into a silent `null` would have nothing to say about a rejected edit.
  async _jsonAny(res) {
    if (!res) return null;
    try {
      return await res.json();
    } catch {
      return null;
    }
  }

  _putWorkspace(ws) {
    let found = this._workspaces.find((w) => w.id === ws.id);
    if (found) Object.assign(found, ws);
    else this._workspaces.push(ws);
  }

  _putSession(s) {
    const state = sessionState(s);
    // A session *list* is not a session snapshot: it carries names and ids, and knows nothing about
    // what is queued locally. The queue (and the element ids in it) is carried over, because
    // re-listing the sidebar must never silently drop instructions the operator wrote while the
    // session was busy.
    const previous = this._sessions.get(state.id);
    if (previous) state.queue = previous.queue ?? [];
    this._sessions.set(state.id, state);
    const list = this._sessionsByWorkspace.get(state.workspaceId) || [];
    const idx = list.findIndex((x) => x.id === state.id);
    if (idx === -1) list.unshift(state);
    else list[idx] = state;
    this._sessionsByWorkspace.set(state.workspaceId, list);
  }
}

// One prototype, assembled from one module per domain. Every method keeps its name and its
// bound `this`, so the public surface of the client is exactly what it was.
Object.assign(
  HarnessClient.prototype,
  workspaceMethods,
  containerMethods,
  sessionMethods,
  providerMethods,
  desktopMethods,
  machineMethods,
  vmLibraryMethods,
  settingsMethods,
  skillMethods,
  mcpMethods,
  fileMethods,
  goalMethods,
  queueMethods,
  collaborationMethods,
  streamMethods
);

export { MAX_QUEUED_MESSAGES } from './client/shared.js';
export { applyEvent } from './rows.js';

export const client = new HarnessClient();

export default client;
