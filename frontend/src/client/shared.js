// The helpers every domain module shares: the injected transport defaults, the shape of one
// session's client state, and the queue and reconnect constants.

const DEFAULT_BASE_URL = '';

function defaultFetch(url, opts) {
  return globalThis.fetch(url, opts);
}

function defaultWebSocket(url) {
  return new WebSocket(url);
}

/// Run `fn` at the end of this frame — `requestAnimationFrame` where there is one (a browser, and
/// the test environment), a task otherwise. See [`HarnessClient.notify`].
function scheduleFrame(fn) {
  if (typeof requestAnimationFrame === 'function') {
    requestAnimationFrame(() => fn());
    return;
  }
  setTimeout(fn, 0);
}

/// The key one (**provider**, model) route is looked up under. The separator cannot appear in a
/// provider id (it is operator-chosen and validated) nor in a model id in practice, and a key that
/// collided would only ever mix up two models' context windows.
function routeKey(provider, model) {
  return `${provider ?? ''}\u0000${model ?? ''}`;
}

function sessionState(s = {}) {
  return {
    id: s.id,
    workspaceId: s.workspace ?? '',
    name: s.name ?? '',
    provider: s.provider ?? null,
    model: s.model ?? null,
    visibility: s.visibility ?? 'listing',
    created: s.created ?? '',
    // The visible rows (from the authoritative `init` snapshot + live stream). The snapshot is a
    // **window** of the conversation — its newest turns — so this array is what the reader has
    // loaded, not necessarily everything the session holds (see `rowsHasMore`).
    rows: s.rows ?? [],
    // The sequence of the oldest row this client holds: the cursor `loadOlder` asks *before*. The
    // server names it in the snapshot (`rows_base_seq`) and in every page it returns. `null` when
    // the conversation is short enough that the snapshot held all of it.
    rowsBaseSeq: s.rows_base_seq ?? null,
    // Whether the server holds rows older than `rowsBaseSeq` (the "See more" button's condition).
    rowsHasMore: Boolean(s.rows_has_more),
    // How many messages of this conversation the client has **not** loaded: the server's own count
    // for the whole conversation minus the count of the rows it shipped (see `_seedSession`). The
    // status bar adds it to the rows it holds, so the number stays right behind a window — and it
    // still moves live as a turn streams, because the rows it holds grow.
    messagesHidden: 0,
    // Whether an older page is in flight: the button says so and refuses a second request.
    loadingOlder: false,
    // `idle` (not yet connected) | `connecting` | `online` | `disconnected`
    status: s.rows ? 'online' : 'idle',
    // Whether a turn is currently streaming for this session.
    sending: false,
    // Whether this session has a **conversation** at all — the sidebar's *Compress context* has
    // nothing to compress without one. `null` means "not known here" (a session this page created
    // and has not re-listed), which the UI treats as "let the server decide"; the list endpoint
    // carries each session's messages, so a normal listing answers it.
    hasMessages: Array.isArray(s.messages) ? s.messages.length > 0 : null,
    // Whole-session cumulative token usage (numerator for the status bar), when
    // the backend tracks metering. `null` for sessions predating metering.
    usage: null,
    // The messages pending in the agent's inbox on the *server* (from the snapshot and the live
    // `Inbox` event), in delivery order. The client's own `queue` holds what has not been handed
    // over yet; this is what the harness is holding, and it is what the Agent picks up at the next
    // boundary.
    inbox: [],
    // The context window size in tokens (denominator for the status bar).
    contextLength: 0,
    // The tokens the current prompt-side context occupies (numerator for the status
    // bar): system prompt + tool schemas + transcript. This is a *window* quantity,
    // not the cumulative billed total — it is what the next request will send, so it
    // belongs beside the window (and the percentage means "how full is the window").
    pressureTokens: 0,
    // The session's autonomous goals (from `GET /api/goals`), kept in sync with
    // live `GoalChange` events. Surfaced by the goal panel, never a row.
    goals: s.goals ?? [],
    // The agent's task list (`todo_write`): the whole list as last written, retired by
    // the backend at the turn after a cleanly finished one and kept when that turn was
    // interrupted. Surfaced by the todo panel, never a row.
    todos: s.todos ?? [],
    // Whether the model may ask the user questions in this session (the composer's
    // toggle for when the user steps away). Defaults to on.
    questionsEnabled: s.questions_enabled ?? true,
    // The session's background jobs (`bash(run_in_background: true)`), with their
    // statuses and recent output. Metadata, never a row: surfaced by the jobs panel.
    jobs: s.jobs ?? [],
    // The `ask_user_question` the turn is suspended on, if any:
    // `{ question_id, questions: [...] }`. While set, the composer is replaced by the
    // question card; it comes from the websocket `init` snapshot (so a reload
    // re-renders it) and from the live `UserQuestion` event.
    pendingQuestion: s.pending_question ?? null,
    // The tool calls the model is *still writing*: the argument characters streamed so far,
    // one entry per call index (`{ index, call_id, name, arguments }`). Never a row — the
    // assembled call is what the transcript records — but it is what the Composing tab shows
    // and what the "deep diving…" strip summarises. Seeded from the snapshot (so a reload
    // mid-composition is not blind) and folded from live `ToolCall` deltas.
    composing: s.composing ?? [],
    // The compaction pass the harness is running on its own context: the reasoning and the
    // checkpoint as the summarizer writes them (`{ active, text, thinking, pruned }`). Never a
    // row — the committed checkpoint is a context node, and these fragments are display state —
    // but it is what the Composing tab shows and what the "compacting context…" strip
    // summarises. Seeded from the snapshot so a reload mid-pass is not blind, and cleared at the
    // end of the turn.
    compaction: s.compaction
      ? {
          active: Boolean(s.compaction.active),
          text: s.compaction.text ?? '',
          thinking: s.compaction.thinking ?? '',
          pruned: 0,
        }
      : null,
    // The provider request the harness is **retrying** (`{ attempt, delayMs, error }`), from the live
    // `ProviderRetry` event and — so a browser that connects mid-wait is not blind — the snapshot.
    // Never a row: a turn that is going to be retried has not failed. Cleared as soon as the provider
    // answers or the turn ends; what it is for is telling a waiting turn apart from a frozen one.
    retry: s.retry
      ? {
          attempt: s.retry.attempt ?? 1,
          delayMs: s.retry.delay_ms ?? 0,
          error: s.retry.error ?? '',
        }
      : null,
    // When the last websocket event arrived (ms epoch). The "deep diving…" strip uses it to
    // tell "tokens are arriving" from "we are waiting on the provider".
    lastActivity: 0,
    // How fast the model is writing (`{ tokens_per_second, tokens, exact }`), from the live
    // `StreamRate` event and the snapshot. Ephemeral like the other live state, but it is kept
    // after a turn so the status bar can still say how fast the last reply was written.
    streamRate: s.stream_rate ?? null,
    // Messages the operator wrote while the session was busy: `[{ id, text, attachments, sent }]`.
    // One is handed to the server each time the session goes idle (see `drainQueues`), so the
    // operator can keep writing without stopping the turn that is running. Deliberately in memory
    // only, like the composer draft: a queue is pending work, not conversation state.
    //
    // An element stays in the list after it is handed over (`sent: true`) and only leaves when the
    // server echoes the message back as a `UserMessage` event: that is what makes "waiting for its
    // turn on the server" visible in the conversation instead of a message that vanishes for a
    // while. It also serialises the queue by itself — the next element cannot go while the head is
    // still waiting to be picked up.
    queue: [],
    // Set by a stop: the waiting messages are kept, but nothing is handed over until something new
    // arrives — the operator's next instruction (or a goal, which is the operator asking for work
    // again). A background job settling does **not** release it either: the stop stops the session's
    // screen, so a GUI application dies with it, and waking on that settle would start the turn the
    // operator just stopped. "Stop" means stopped.
    queueHeld: false,
  };
}

/// How often to look for a session that went idle with something queued. Only runs while a queue is
/// non-empty, and it is the *fallback*: the live websocket drains the session being watched
/// immediately, this covers the ones that have no socket.
const QUEUE_TICK_MS = 1500;

/// The longest wait between retries of a session's dropped websocket (see `_scheduleReconnect`).
/// The first retry is immediate-ish, then the delay doubles to this cap, so a harness that is down
/// for a while is polled every few seconds instead of hammered.
const RECONNECT_MAX_MS = 8000;

/// How many messages one session may hold in its queue. A bound, not a policy: a queue is a way to
/// line up the next few instructions, not a backlog to plan a week with.
export const MAX_QUEUED_MESSAGES = 20;

/// A fresh queue element id (unique within the page, which is all it needs to be).
let queueSeq = 0;
function nextQueueId() {
  queueSeq += 1;
  return `q${Date.now().toString(36)}-${queueSeq}`;
}

export {
  DEFAULT_BASE_URL,
  defaultFetch,
  defaultWebSocket,
  scheduleFrame,
  routeKey,
  sessionState,
  QUEUE_TICK_MS,
  RECONNECT_MAX_MS,
  nextQueueId,
};