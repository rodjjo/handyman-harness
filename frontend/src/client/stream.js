// One session's websocket: the connection, its reconnect backoff, the snapshot seed and
// the live event folding.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

import { RECONNECT_MAX_MS } from './shared.js';
import { applyEvent, conversationMessageCount, discardPartialAttempt } from '../rows.js';
import { endCompaction, noteCompactionProgress, noteCompactionPruned, noteCompactionThinking, startCompaction, bindComposedCalls, settleComposedCall, upsertComposedCall } from '../composing.js';

export const streamMethods = {
  connect(state) {
    // Nothing to do if a connection already exists for this session.
    if (this._sockets.has(state.id)) {
      state.status = 'online';
      this.notify();
      return;
    }
    // An explicit connect supersedes a retry that is waiting to fire.
    this._cancelReconnect(state.id);
    state.status = 'connecting';
    this.notify();

    const proto = this._wsProto();
    const ws = this.WebSocketImpl(`${proto}://${location.host}/ws?session_id=${encodeURIComponent(state.id)}`);

    // Only the socket currently registered for this session may drive its state.
    // A replaced or deliberately closed socket still fires `onclose` later; without
    // this guard that stale close overwrote a healthy connection's status with
    // "disconnected" ("Reconnecting…"), even though the new socket was streaming.
    const current = () => this._sockets.get(state.id) === ws;

    ws.onopen = () => {
      if (!current()) return;
      state.status = 'online';
      // A connection that came up is the end of the outage: the next drop starts a fresh backoff.
      this._retries.delete(state.id);
      this.notify();
    };
    ws.onclose = () => {
      if (!current()) return;
      this._sockets.delete(state.id);
      // A socket that dropped on its own — the harness restarted, the network blipped, the server
      // closed a client it could not keep up with — must not leave the page stale. Without a retry
      // the panel keeps rendering the last state it happened to receive, and only a manual reload
      // ever catches up: that is exactly how a goal the server created went missing. The `init`
      // snapshot the retry receives re-seeds the conversation, the goals and the pending inbox.
      state.status = 'connecting';
      this.notify();
      this._scheduleReconnect(state.id);
    };
    ws.onerror = () => {
      if (!current()) return;
      state.status = 'error';
      this.notify();
    };
    ws.onmessage = (ev) => {
      if (!current()) return;
      this._onMessage(state, ev.data);
    };

    this._sockets.set(state.id, ws);
  },

  /// Retry a session's dropped socket (see [`HarnessClient::connect`]), with a bounded backoff.
  ///
  /// Only one retry is ever pending per session, and it gives up on a session that was removed from
  /// the store or deliberately disconnected in the meantime. The backoff doubles to a cap, so a
  /// harness that is down for a while is polled every few seconds rather than hammered.
  _scheduleReconnect(sessionId) {
    if (this._reconnects.has(sessionId)) return;
    const attempt = (this._retries.get(sessionId) ?? 0) + 1;
    this._retries.set(sessionId, attempt);
    const delay = Math.min(1000 * 2 ** (attempt - 1), RECONNECT_MAX_MS);
    const timer = setTimeout(() => {
      this._reconnects.delete(sessionId);
      const state = this._sessions.get(sessionId);
      // Gone from the store, or deliberately disconnected while the timer ran: nothing to retry.
      if (!state || state.status === 'idle' || this._sockets.has(sessionId)) return;
      this.connect(state);
    }, delay);
    this._reconnects.set(sessionId, timer);
  },

  /// Drop a pending reconnect for one session (an explicit connect or disconnect supersedes it).
  _cancelReconnect(sessionId) {
    const timer = this._reconnects.get(sessionId);
    if (timer !== undefined) {
      clearTimeout(timer);
      this._reconnects.delete(sessionId);
    }
    this._retries.delete(sessionId);
  },

  disconnect(sessionId) {
    const ws = this._sockets.get(sessionId);
    // Unregister *before* closing, so the close handler sees a stale socket and
    // leaves the state alone (the panel can reconnect this session immediately).
    this._sockets.delete(sessionId);
    this._cancelReconnect(sessionId);
    if (ws) {
      try { ws.close(); } catch { /* already closed */ }
    }
    // An intentional disconnect is not a dropped connection: show "Not connected"
    // rather than "Reconnecting…".
    const state = this._sessions.get(sessionId);
    if (state && state.status !== 'idle') {
      state.status = 'idle';
      this.notify();
    }
  },

  /// Fold a session snapshot into the store's session state.
  ///
  /// Used by the websocket `init` and by [`HarnessClient::refreshSession`] — the two
  /// places an authoritative snapshot arrives. The backend builds it from the transcript,
  /// so it carries every row the session has, including the frames the engine injected for the
  /// model: the store keeps *all* of them and the view decides (the conversation drops the
  /// per-step context frames, names an injected workspace-instruction frame in one line, and
  /// keeps that frame's text one **Details** click away).
  _seedSession(state, snapshot) {
    if (!snapshot) return;
    // The snapshot is a **window** of the conversation: its newest turns. Rows this client already
    // holds *older* than that window survive the seed — paging back is the operator's work, and a
    // reconnect (or a return to this session) must not throw it away. Everything from the window's
    // cursor on is the snapshot's, which is authoritative for it.
    if (snapshot.rows) {
      const base = typeof snapshot.rows_base_seq === 'number' ? snapshot.rows_base_seq : null;
      const older = base == null
        ? []
        : (state.rows ?? []).filter((row) => typeof row?.seq === 'number' && row.seq < base);
      state.rows = [...older, ...snapshot.rows];
      if (typeof snapshot.rows_has_more === 'boolean') state.rowsHasMore = snapshot.rows_has_more;
      // The cursor of what we hold is the *oldest* row we kept, which a loaded page can reach
      // further back than the snapshot's own base. A snapshot with no base holds the whole
      // conversation, so there is no cursor at all.
      const oldest = base == null ? null : (state.rows ?? []).find((row) => typeof row?.seq === 'number');
      state.rowsBaseSeq = oldest ? oldest.seq : base;
    }
    // A page in flight belongs to the rows we just replaced: the next render is a fresh handshake.
    state.loadingOlder = false;
    // The conversation's own length is the server's: what it did *not* ship is what the status bar
    // has to add to the rows we hold (a snapshot after a long session is a window, so counting the
    // rows alone would report a fraction of the conversation).
    if (typeof snapshot.message_count === 'number') {
      state.messagesHidden = Math.max(0, snapshot.message_count - conversationMessageCount(state.rows ?? []));
    }
    // A snapshot is a second opinion on what the server has: a message handed over while this client
    // was looking elsewhere may already be in the transcript, so its placeholder goes.
    this._settleQueue(
      state,
      (state.rows ?? [])
        .filter((row) => row.type === 'user')
        .map((row) => ({ text: row.text ?? '', seq: typeof row.seq === 'number' ? row.seq : Infinity })),
    );
    state.name = snapshot.name ?? state.name;
    state.provider = snapshot.provider ?? state.provider;
    state.model = snapshot.model ?? state.model;
    state.visibility = snapshot.visibility ?? state.visibility;
    // Whole-session token usage + context window (metering). Backwards compatible:
    // sessions predating metering send neither, so `usage` stays null and the status bar
    // shows only the message count.
    state.usage = snapshot.usage ?? null;
    // The goals are part of the snapshot, and this is the page's only chance to catch up on one the
    // server created while nothing was watching this socket — an initial connect, a switch back to
    // the session, or the re-sync a socket that fell behind gets. Live `GoalChange` events keep the
    // list current from there; without this, a dropped event left the panel stale until a reload.
    state.goals = Array.isArray(snapshot.goals) ? snapshot.goals : state.goals;
    state.inbox = snapshot.inbox ?? [];
    // A stop holds the queue on the *server* too, and that hold is durable: the snapshot says so, so
    // a reload keeps showing a stopped queue as stopped instead of looking ready to run.
    if (typeof snapshot.inbox_held === 'boolean') state.queueHeld = snapshot.inbox_held;
    // …and the messages the server is holding become rows again: they are not in the transcript, so
    // without this a reload hid work the harness was still holding.
    this._adoptInbox(state, snapshot.inbox ?? []);
    state.contextLength = snapshot.context_length ?? state.contextLength ?? 0;
    state.pressureTokens = snapshot.pressure_tokens ?? state.pressureTokens ?? 0;
    // The task list is metadata too: the snapshot seeds it, the live `Todos` event keeps
    // it current.
    state.todos = snapshot.todos ?? [];
    // The question toggle and any pending question are seeded the same way: a reload with
    // a suspended turn must re-render the question card.
    state.questionsEnabled = snapshot.questions_enabled ?? state.questionsEnabled ?? true;
    state.pendingQuestion = snapshot.pending_question ?? null;
    // …and the background jobs: the snapshot seeds them, the live `JobChange` event keeps
    // them current (a reload with work in flight shows the same list).
    state.jobs = snapshot.jobs ?? [];
    // What the model is writing right now: the backend keeps the same in-flight buffer, so a
    // reload (or a switch away and back) mid-composition shows the tokens that already
    // streamed instead of an empty view.
    state.composing = snapshot.composing ?? [];
    // The compaction pass in flight: the backend keeps the same buffer, so a reload while the
    // harness compresses its own context shows the tokens that already streamed rather than a
    // transcript that has simply stopped moving. The snapshot is **authoritative**, and the
    // backend omits the field when no pass is live — so an absent field means "no pass" and has
    // to clear whatever the live stream left. Only clearing when the key was *present* was the
    // reported bug: a pass that ended while another session was selected (that socket was closed,
    // so no `CompactionEnd` ever arrived) kept its panel on screen when the operator switched
    // back, and a pass that ended before a lagging socket's re-sync did the same on a socket that
    // was open.
    state.compaction = snapshot.compaction
      ? {
          active: Boolean(snapshot.compaction.active),
          text: snapshot.compaction.text ?? '',
          thinking: snapshot.compaction.thinking ?? '',
          pruned: state.compaction?.pruned ?? 0,
        }
      : null;
    // The provider request being retried: the backend keeps the same answer, so a browser that
    // connects (or reconnects) during a wait shows the line the live stream would have given it —
    // and an absent field means the wait is over, which is exactly what a snapshot taken after the
    // provider answered must say.
    state.retry = snapshot.retry
      ? {
          attempt: snapshot.retry.attempt ?? 1,
          delayMs: snapshot.retry.delay_ms ?? 0,
          error: snapshot.retry.error ?? '',
        }
      : null;
    // …and the streaming rate: a reconnect mid-stream shows it immediately, and it survives
    // the end of the turn (the idle bar keeps the last reply's number). A backend that predates
    // the field sends nothing, which leaves whatever the live stream measured.
    state.streamRate = snapshot.stream_rate ?? state.streamRate ?? null;
    // Whether a turn is in flight is *server* state, not a local guess: switching to
    // another session closes this socket, and the snapshot a return triggers would
    // otherwise report an idle session and offer Send for a turn that is still streaming.
    // Older backends send no flag, which reads as idle.
    state.sending = snapshot.sending ?? false;
  },

  /// Re-read one session's snapshot (`GET /api/session`).
  ///
  /// The websocket stream carries the live conversation; a snapshot is the authoritative row list
  /// (it also carries the context frames the engine records on the log without an event), which is
  /// what a caller wants when it needs the session re-read rather than followed.
  async refreshSession(sessionId) {
    const state = this._sessions.get(sessionId);
    if (!state) return null;
    const snapshot = await this._json(
      await this.fetch(`${this.baseUrl}/api/session?session_id=${encodeURIComponent(sessionId)}`, { credentials: 'same-origin' }),
    );
    this._seedSession(state, snapshot);
    this.notify();
    return snapshot;
  },

  /// Fetch and prepend one **older page** of the conversation (`GET /api/session/page`).
  ///
  /// The snapshot ships only the newest turns (see `rowsBaseSeq`), so this is how the reader walks
  /// back through a long conversation. The server cuts a page at a turn start, which is what keeps
  /// a tool call and its result in the same fetch. Returns the page, or `null` when there is nothing
  /// older or a page is already in flight.
  async loadOlder(sessionId) {
    const state = this._sessions.get(sessionId);
    if (!state || state.loadingOlder) return null;
    const cursor = state.rowsBaseSeq;
    if (cursor == null || !state.rowsHasMore) return null;
    state.loadingOlder = true;
    this.notify();
    try {
      const page = await this._json(
        await this.fetch(
          `${this.baseUrl}/api/session/page?session_id=${encodeURIComponent(sessionId)}&before_seq=${cursor}`,
          { credentials: 'same-origin' },
        ),
      );
      // A snapshot has landed while the page was in flight (a reconnect, a reload, a return to the
      // session): its window is a newer opinion on the same rows, so this answer is stale. Dropping
      // it is what keeps a page from doubling a range the snapshot just replaced.
      if (state.rowsBaseSeq !== cursor) return null;
      if (!page || page.status === 'error') return null;
      const rows = Array.isArray(page.rows) ? page.rows : [];
      if (rows.length === 0) {
        // The server has nothing older: the conversation is fully loaded.
        state.rowsHasMore = false;
        return page;
      }
      state.rows = [...rows, ...(state.rows ?? [])];
      state.rowsBaseSeq = typeof page.base_seq === 'number' ? page.base_seq : rows[0].seq ?? null;
      state.rowsHasMore = Boolean(page.has_more);
      // The conversation's length is the server's; what just arrived is no longer hidden above.
      if (typeof page.message_count === 'number') {
        state.messagesHidden = Math.max(0, page.message_count - conversationMessageCount(state.rows));
      }
      return page;
    } finally {
      state.loadingOlder = false;
      this.notify();
    }
  },

  _onMessage(state, raw) {
    let msg;
    try { msg = JSON.parse(raw); } catch { return; }
    if (!msg) return;

    if (msg.type === 'init') {
      this._seedSession(state, msg.session);
      state.status = 'online';
      // A fresh handshake is activity: whatever the snapshot says, the clock starts now.
      state.lastActivity = Date.now();
      // Whether a turn is in flight is *server* state, not a local guess: switching to
      // another session closes this socket, and the `init` a return triggers would
      // otherwise report an idle session and offer Send for a turn that is still
      // streaming. Older backends send no flag, which reads as idle.
      state.sending = msg.session?.sending ?? false;
      this.notify();
    } else if (msg.type === 'event') {
      const type = msg.event?.type;
      // Every event is activity: the "deep diving…" strip uses this to tell "tokens are
      // arriving" (something is streaming) from "we are waiting on the provider" (nothing
      // has for a while), so it only appears when there is genuinely no feedback.
      state.lastActivity = Date.now();
      // "sending" tracks the turn: on while it streams, off when done. The boundaries are the
      // server's own definition of an open turn — the snapshot's `sending` is `TurnStart` without
      // its `TurnEnd` — because not every turn is opened by a message *this* socket can catch: a
      // resumed goal (the engine opens the turn, then emits the attributed goal message), a
      // background-job notice, or another browser's message starts a turn with `TurnStart` and no
      // `UserMessage` at all. Keying only on `UserMessage` left `sending` false for the whole
      // autonomous round, so the composer offered a disabled Send and the operator had no Stop.
      if (type === 'TurnStart') {
        state.sending = true;
      } else if (type === 'UserMessage') {
        state.sending = true;
        // The server has picked the message up: its placeholder gives way to the real row.
        // A live echo is the newest row there is: it settles a failed delivery too.
        this._settleQueue(state, [{ text: msg.event?.text ?? '', seq: Infinity }]);
      } else if (type === 'TurnComplete' || type === 'TurnEnd' || type === 'Error' || type === 'Stopped') {
        state.sending = false;
      }
      // A stop holds what is waiting: the operator asked this session to stop working, so the
      // queue waits for the next instruction (or for a goal/notice to start a turn of its own)
      // rather than spending the stop's silence on the next message.
      if (type === 'Stopped') state.queueHeld = true;
      // …and anything that *does* start a turn is that new arrival, releasing the hold: a user
      // message (this client's, another browser's, or a background-job notice), a goal continuation,
      // or the first step of a turn this client did not start.
      if (state.queueHeld
          && (state.sending || type === 'AttributedGoalMessage' || type === 'StepStart')) {
        state.queueHeld = false;
        // The hold is off: if that arrival left the session idle, what it was holding goes now.
        this.drainQueues();
      }

      // The composing buffer: the tool-call argument deltas the model is still writing. It is
      // *independent* of the row folding below (a delta is never a row — the assembled
      // `ToolCalls` event is), so these run on their own and the chain below still folds every
      // event into the conversation.
      if (type === 'ToolCall') {
        state.composing = upsertComposedCall(state.composing, msg.event);
      } else if (type === 'ToolCalls') {
        // The assembled calls are authoritative: bind the ids the argument deltas may not
        // have carried, so the per-call clear can match them.
        state.composing = bindComposedCalls(state.composing, msg.event);
      } else if (type === 'ToolResult') {
        // That tool ran: its composition is spent, so its entry goes (parallel calls clear
        // independently), exactly as the backend's own buffer does.
        state.composing = settleComposedCall(state.composing, msg.event?.call_id);
      } else if (type === 'CompactionStart') {
        state.compaction = startCompaction(state.compaction);
      } else if (type === 'CompactionProgress') {
        state.compaction = noteCompactionProgress(state.compaction, msg.event?.text ?? '');
      } else if (type === 'CompactionThinking') {
        state.compaction = noteCompactionThinking(state.compaction, msg.event?.text ?? '');
      } else if (type === 'CompactionPrune') {
        // Stage 1 truncated `pruned.length` tool results (it arrives just before the pass's
        // `CompactionStart`, and is itself the whole story when pruning alone was enough).
        state.compaction = noteCompactionPruned(state.compaction, (msg.event?.pruned ?? []).length || 1);
      } else if (type === 'CompactionEnd') {
        // The pass is over, so its live view goes with it: the strip must go back to the ordinary
        // "deep diving…" feedback and the composing view must stop showing a committed pass.
        state.compaction = endCompaction(state.compaction);
      } else if (type === 'StepStart' && !state.compaction?.active) {
        // A new step retires a stale view that no `CompactionEnd` will clear: a pass that only
        // pruned tool results announces no start, so its "N results pruned" note would otherwise
        // sit in the composing view for the rest of the turn.
        state.compaction = null;
      } else if (type === 'ProviderRetry') {
        // The provider could not be reached and the harness is waiting to try again (5 s, 10 s, 20 s,
        // then a minute each time). Metadata, never a row — the turn has not failed — and it is what
        // the composing view draws so a stalled turn is visibly *retrying*.
        if (msg.event?.discard_partial) {
          // …unless the attempt being retried had already streamed part of an answer before its
          // body stopped: that attempt never finished, so its rows are dropped (the backend did
          // the same) and the retried answer is the only one on screen. Composing tool-call
          // arguments belong to the same spent attempt.
          state.rows = discardPartialAttempt(state.rows ?? []);
          state.composing = [];
        }
        state.retry = {
          attempt: msg.event?.attempt ?? 1,
          delayMs: msg.event?.delay_ms ?? 0,
          error: msg.event?.error ?? '',
        };
      } else if (type === 'Content' || type === 'Thinking' || type === 'ToolCalls') {
        // The provider answered: the wait is over, and the retry line goes with it. (A *later* failure
        // sets it again — one line per wait, not one per turn.)
        state.retry = null;
      } else if (type === 'TurnComplete' || type === 'TurnEnd' || type === 'Stopped' || type === 'Error') {
        // The turn (or the round that ended it) is over: nothing is being composed any more, and
        // the checkpoint a compaction pass wrote belongs to this turn's live view.
        state.composing = [];
        state.compaction = null;
        state.retry = null;
      }

      // Row folding, the `sending` flag and the usage meter are independent, so
      // each arm runs. `GoalChange` is metadata (never a row): reconcile it into
      // the session's goal list so the goal panel updates from the live stream.
      // `Usage` is metadata too: it carries the freshly committed cumulative
      // totals (+ context window) so the status bar tracks the turn live rather
      // than only knowing the numbers at connect time. Everything else folds into
      // a conversation row — including `AttributedGoalMessage`, which is the goal
      // continuation the engine injected as a user turn (skipping it left the
      // injected turn invisible until a reload).
      if (type === 'GoalChange') {
        this._upsertGoal(state.id, msg.event.change);
      } else if (type === 'StreamRate') {
        // Tokens per second, live: an estimate while the model writes, exact once the provider
        // reports the request's own output count. Metadata — never a conversation row — and it
        // is deliberately *not* cleared with the composing buffer: the status bar keeps saying
        // how fast the last reply was written until the next one is measured.
        state.streamRate = {
          tokens_per_second: msg.event.tokens_per_second ?? 0,
          tokens: msg.event.tokens ?? 0,
          exact: msg.event.exact ?? false,
        };
      } else if (type === 'Inbox') {
        // The pending inbox changed (queued, steered, edited, removed, or claimed). Metadata, never
        // a row: a claimed message arrives as an ordinary `UserMessage`. The list is the server's,
        // so it also brings the rows for messages this page never held, and the hold a stop left —
        // which another browser may have set or lifted.
        state.inbox = msg.event.messages ?? [];
        if (typeof msg.event.held === 'boolean') state.queueHeld = msg.event.held;
        this._adoptInbox(state, state.inbox, { add: false });
      } else if (type === 'Usage') {
        state.usage = msg.event.usage ?? state.usage;
        state.contextLength = msg.event.context_length ?? state.contextLength;
      } else if (type === 'ContextPressure') {
        // The occupancy moved (a step appended context, compaction shrank it, or the
        // model's window changed): the status bar's numerator follows live.
        state.pressureTokens = msg.event.current_tokens ?? state.pressureTokens;
        state.contextLength = msg.event.context_window ?? state.contextLength;
      } else if (type === 'Todos') {
        // The agent's task list changed (every write replaces the whole list). An empty
        // one means a new turn retired a cleanly finished checklist; an interrupted turn
        // keeps its list, so no clear arrives and the plan survives a stop or a restart.
        state.todos = msg.event.todos ?? [];
      } else if (type === 'UserQuestion') {
        // The turn is now suspended on a question: the composer is replaced by the
        // question card (see `Chat`).
        state.pendingQuestion = { question_id: msg.event.question_id, questions: msg.event.questions ?? [] };
      } else if (type === 'UserQuestionResolved') {
        // Answered, aborted, or dismissed: the normal composer comes back.
        state.pendingQuestion = null;
      } else if (type === 'UserQuestionsEnabled') {
        state.questionsEnabled = msg.event.enabled ?? state.questionsEnabled;
      } else if (type === 'JobChange') {
        // A job started or settled: upsert by id, so a settle lands on the entry the
        // start created. The store keeps settled jobs (the registry does), but the band
        // only *renders* the ones still running.
        const job = msg.event.job;
        if (job) {
          const list = Array.isArray(state.jobs) ? state.jobs : [];
          const idx = list.findIndex((entry) => entry.id === job.id);
          state.jobs = idx >= 0 ? list.map((entry) => (entry.id === job.id ? job : entry)) : [...list, job];
        }
      } else {
        state.rows = applyEvent(state.rows, msg.event);
      }
      // A turn that just ended makes this session idle, which is the moment its queue moves.
      if (type === 'TurnComplete' || type === 'TurnEnd' || type === 'Stopped' || type === 'Error'
          || type === 'UserMessage') {
        this.drainQueues();
      }
      // The model's own writing is the one thing that arrives *in bursts* (see `notify`): a token
      // is drawn with the rest of the frame's tokens, not once per token. Everything else — a
      // message the operator sent, a job that settled, a goal that changed — is drawn at once.
      if (type === 'Content' || type === 'Thinking' || type === 'ToolCall') this.notifySoon();
      else this.notify();
    }
  },
};
