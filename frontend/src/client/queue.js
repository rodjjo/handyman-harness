// One session's message queue: what the operator wrote while a turn was running, when it
// is handed over, and the delivery bookkeeping around it.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

import { QUEUE_TICK_MS, MAX_QUEUED_MESSAGES, nextQueueId } from './shared.js';
import { attachmentPayload, attachmentUrl } from '../attachments.js';

export const queueMethods = {
  /** Queue a message on `sessionId`, returning the element (or `null` when the queue is full). */
  enqueueMessage(sessionId, text, attachments = []) {
    const state = this._sessions.get(sessionId);
    if (!state) return null;
    const trimmed = String(text ?? '').trim();
    if (!trimmed && attachments.length === 0) return null;
    const queue = state.queue ?? [];
    if (queue.length >= MAX_QUEUED_MESSAGES) return null;
    const element = { id: nextQueueId(), text: trimmed, attachments, sent: false };
    state.queue = [...queue, element];
    // A new instruction is exactly what a stop was waiting for: writing it releases what the stop
    // had held (which then goes first, because it was written first).
    state.queueHeld = false;
    this.notify();
    // A session that is already idle should not wait for the next tick.
    this.drainQueues();
    return element;
  },

  /**
   * Replace one waiting element's text (the edit modal's save) — and, while it is still the
   * operator's, its attachments.
   *
   * A message that has not been handed over is a local draft and is edited locally. One the server
   * already holds is the server's copy: the edit goes to the durable inbox (`PATCH`), which is why a
   * reload cannot resurrect the old text. That endpoint takes text only — an attachment change would
   * mean re-uploading bytes — so images are left alone for a `sent` element.
   */
  async updateQueuedMessage(sessionId, id, { text, attachments }) {
    const state = this._sessions.get(sessionId);
    if (!state) return;
    const element = (state.queue ?? []).find((queued) => queued.id === id);
    if (!element) return;
    // A handed-over message is the server's copy: the edit goes to the durable inbox (text only —
    // an attachment change re-uploads bytes). One that is still the operator's is edited locally.
    if (element.sent && element.itemId) {
      const trimmed = String(text ?? '').trim();
      if (!trimmed) return;
      const res = await this._json(
        await this.fetch(`${this.baseUrl}/api/sessions/${sessionId}/inbox/${element.itemId}`, {
          method: 'PATCH',
          headers: { 'Content-Type': 'application/json' },
          credentials: 'same-origin',
          body: JSON.stringify({ text: trimmed }),
        }),
      );
      if (res?.status !== 'ok') {
        state.queue = (state.queue ?? []).map((queued) =>
          queued.id === id ? { ...queued, error: res?.error || 'could not edit the message' } : queued);
        this.notify();
        return res;
      }
      state.queue = (state.queue ?? []).map((queued) => (queued.id === id ? { ...queued, text: trimmed, error: '' } : queued));
      this.notify();
      return res;
    }
    state.queue = (state.queue ?? []).map((queued) =>
      queued.id === id && !queued.sent
        ? { ...queued, text: String(text ?? '').trim(), attachments: attachments ?? queued.attachments }
        : queued,
    );
    this.notify();
    return null;
  },

  /** Drop one waiting element (locally, and from the durable inbox when the server already has it). */
  async removeQueuedMessage(sessionId, id) {
    const state = this._sessions.get(sessionId);
    if (!state) return;
    const element = (state.queue ?? []).find((queued) => queued.id === id);
    // A handed-over message is dropped from the durable inbox, so a reload cannot resurrect it.
    if (element?.sent && element.itemId) {
      await this._json(
        await this.fetch(`${this.baseUrl}/api/sessions/${sessionId}/inbox/${element.itemId}`, {
          method: 'DELETE',
          credentials: 'same-origin',
        }),
      );
    }
    state.queue = (state.queue ?? []).filter((queued) => queued.id !== id);
    // Deleting the last element stops the idle-polling timer immediately, rather than leaving it to
    // tick once more before it notices there is nothing left to drain.
    this._syncQueueTimer();
    this.notify();
  },

  /**
   * Hand over everything this client is holding — drafts and anything a stop left queued — **now**,
   * in the order it was written, without waiting for the session to go idle.
   *
   * The server's inbox is the queue, so handing a message over and running it are separate steps:
   * it is stored in order and claimed at the next boundary. That is what lets a resume put the
   * pending work *first* — the operator asked for work, so the messages they were already holding go
   * before the goal (or the command) that resume starts, instead of waiting for an idle moment a
   * running goal will not leave. A delivery that fails stops the flush: the messages behind it must
   * not overtake it.
   */
  async flushQueue(sessionId) {
    const state = this._sessions.get(sessionId);
    if (!state) return;
    // The operator asking for work releases a stop's hold, exactly like typing a new instruction.
    state.queueHeld = false;
    for (const element of [...(state.queue ?? [])]) {
      if (element.sent || element.error) continue;
      await this._deliver(sessionId, element);
      // `_deliver` marks the *state's* copy, not this object: read it back to see whether the
      // hand-over actually landed. A failure stops the flush — the messages behind it must not
      // overtake it.
      const delivered = (state.queue ?? []).find((queued) => queued.id === element.id);
      if (!delivered?.sent) break;
    }
    this.notify();
  },

  /**
   * Send one message **behind** everything still waiting.
   *
   * The composer's Send is live while the session is idle even with messages pending, so this is
   * what it means: the messages already written go over first, in the order they were written, and
   * this one goes last. Messages the server already holds need nothing — they are ahead of this one
   * in its durable inbox already — so only the drafts this page is still holding are flushed. A
   * hand-over that fails stops the line: this message must not overtake it (the queue's own rule),
   * and the caller keeps the draft.
   *
   * The route the operator has selected now applies to all of them, so a message that waited is not
   * run on a model the picker has since left.
   */
  async sendWithPending(sessionId, text, attachments = [], provider, model) {
    const state = this._sessions.get(sessionId);
    if (!state) return null;
    const chosenProvider = typeof provider === 'string' ? provider.trim() : provider;
    const chosenModel = typeof model === 'string' ? model.trim() : model;
    if (chosenProvider) state.provider = chosenProvider;
    if (chosenModel) state.model = chosenModel;
    // The operator asking for work releases a stop's hold, exactly like typing a new instruction.
    state.queueHeld = false;
    // This message is placed at the end of the line **before** anything is handed over: if a message
    // ahead of it is refused, it waits on screen with the rest instead of the operator's words being
    // lost with the draft they were typed in. It is a *send*, not a new draft, so the queue's
    // capacity bound does not apply — its placeholder lives only until the server echoes it back.
    const element = { id: nextQueueId(), text: String(text ?? '').trim(), attachments, sent: false };
    state.queue = [...(state.queue ?? []), element];
    this.notify();
    this._syncQueueTimer();
    for (const queued of [...(state.queue ?? [])]) {
      // Everything already in the queue goes first, in inclusion order; the new one is last by
      // construction, so the walk stops when it reaches it.
      if (queued.id === element.id) break;
      if (queued.sent || queued.error) continue;
      await this._deliver(sessionId, queued);
      const delivered = (state.queue ?? []).find((current) => current.id === queued.id);
      // A hand-over that failed stops the line: this message must not overtake it (the queue's own
      // rule), and it stays queued for the operator to retry.
      if (!delivered?.sent) return null;
    }
    return this._deliver(sessionId, element);
  },

  /**
   * Hand one queued element to the server **now**, without waiting for idle.
   *
   * While a turn is running this **steers**: the message is admitted at the running turn's next
   * step boundary, so the agent picks it up without the in-flight request being interrupted — the
   * operator's "Send now" is a steer, not a queue-jump. An idle session has no turn to steer, so it
   * simply opens one.
   */
  async sendQueuedNow(sessionId, id) {
    const state = this._sessions.get(sessionId);
    const element = (state?.queue ?? []).find((queued) => queued.id === id);
    if (!state || !element || element.sent) return null;
    // Handing one over *is* the operator asking for work, so it releases a hold a stop left behind.
    state.queueHeld = false;
    return this._deliver(sessionId, element, state.sending ? 'steer' : null);
  },

  /**
   * Move one message the server already holds onto the running turn's steering list.
   *
   * This is the same message, admitted at the next step instead of in its own turn — the server
   * moves it in the durable inbox, so nothing is re-sent and the order is preserved.
   */
  async steerQueuedMessage(sessionId, id) {
    const state = this._sessions.get(sessionId);
    const element = (state?.queue ?? []).find((queued) => queued.id === id);
    if (!state || !element?.itemId) return null;
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${sessionId}/inbox/${element.itemId}/steer`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: '{}',
      }),
    );
    if (res?.status === 'ok') {
      state.queue = (state.queue ?? []).map((queued) =>
        queued.id === element.id ? { ...queued, steered: true, error: '' } : queued);
    } else {
      // Refused — most often because the turn already claimed the item, so there is nothing left to
      // move. Say so on the row instead of leaving a button that quietly does nothing.
      state.queue = (state.queue ?? []).map((queued) =>
        queued.id === element.id ? { ...queued, error: res?.error || 'could not steer the message' } : queued);
    }
    this.notify();
    return res;
  },

  /**
   * Hand the head of every idle session's queue to the server.
   *
   * Called after each event and on a timer (only while some queue is non-empty). One element per
   * session per idle window: the turn it starts must finish before the next one goes, which is
   * what keeps the queue from colliding with itself.
   */
  async drainQueues() {
    // A drain that is already running would skip the queue this call came for (its idle check ran
    // before the state changed), so the request is remembered instead of dropped: the running pass
    // goes round once more on its way out. Without this, a "Queue" click that lands while a turn is
    // ending waits for the next tick — up to a poll interval — before its element goes.
    if (this._draining) {
      this._drainAgain = true;
      return;
    }
    this._draining = true;
    try {
      for (const [sessionId, state] of this._sessions) {
        if (!state.queue || state.queue.length === 0) continue;
        // A stop holds the queue: the messages are kept, but nothing goes until something new
        // arrives (a new instruction, or a turn an operator/goal started).
        if (state.queueHeld) continue;
        const head = state.queue[0];
        // The head is already with the server and has not been picked up yet: the next element must
        // not overtake it.
        if (head.sent) continue;
        // An element whose delivery failed waits for the operator (retry or delete) rather than
        // being retried on every tick.
        if (head.error) continue;
        let idle = false;
        try {
          idle = await this._isIdle(sessionId, state);
        } catch {
          idle = false;
        }
        if (!idle) continue;
        try {
          await this._deliver(sessionId, head);
        } catch {
          // `_deliver` handles its own failures; this is the belt to its braces, so one session
          // cannot stop the others from draining.
        }
      }
    } finally {
      this._draining = false;
      const again = this._drainAgain;
      this._drainAgain = false;
      this._syncQueueTimer();
      if (again) await this.drainQueues();
    }
  },

  /** Whether a session is idle: the live flag when we are watching it, a poll when we are not. */
  async _isIdle(sessionId, state) {
    if (this._sockets.has(sessionId)) return !state.sending;
    try {
      const snapshot = await this._json(
        await this.fetch(`${this.baseUrl}/api/session?session_id=${encodeURIComponent(sessionId)}`, {
          credentials: 'same-origin',
        }),
      );
      state.sending = Boolean(snapshot?.sending);
      return !state.sending;
    } catch {
      // An unreachable server is not an idle one: leave the queue alone and try again next tick.
      return false;
    }
  },

  /**
   * Hand one element to the server.
   *
   * It stays in the queue marked `sent` until the server echoes it back — that placeholder is the
   * "waiting for its turn" row the operator sees at the bottom of the conversation. A delivery that
   * fails is un-marked and flagged in place (the element keeps its position at the head), so the
   * operator can retry or delete it instead of it being retried on every tick against a server that
   * is refusing.
   */
  async _deliver(sessionId, element, mode = null) {
    const images = (element.attachments ?? []).map(attachmentPayload);
    const state = this._sessions.get(sessionId);
    // Optimistic: the turn is on its way, so the next tick must not hand over another element
    // before the server's first event arrives to say so itself.
    if (state) {
      const handedOverAtSeq = this._rowsHighSeq(state);
      state.queue = (state.queue ?? []).map((queued) =>
        queued.id === element.id ? { ...queued, sent: true, error: '', handedOverAtSeq } : queued);
      state.sending = true;
    }
    this.notify();
    let res = null;
    let failure = '';
    try {
      res = await this.sendMessage(sessionId, element.text, state?.provider, state?.model, images, mode);
    } catch (err) {
      failure = err?.message || 'the harness could not be reached';
    }
    if (!failure && res && res.status === 'accepted') {
      // Remember the server's identity for this message: the inbox endpoints address it by that
      // id (edit, remove, steer), and the optimistic row keeps working against the server's copy.
      if (res.item_id && state) {
        state.queue = (state.queue ?? []).map((queued) =>
          queued.id === element.id ? { ...queued, itemId: res.item_id, steered: mode === 'steer' } : queued);
      }
      return res;
    }
    if (state) {
      const message = failure || res?.error || 'could not be sent';
      state.queue = (state.queue ?? []).map((queued) =>
        queued.id === element.id ? { ...queued, sent: false, error: message } : queued);
      state.sending = false;
      this.notify();
    }
    return res;
  },

  /** The highest row sequence this client holds (`0` when the transcript is a live one, with no seqs). */
  _rowsHighSeq(state) {
    let high = 0;
    for (const row of state.rows ?? []) {
      if (typeof row?.seq === 'number' && row.seq > high) high = row.seq;
    }
    return high;
  },

  /**
   * Drop the placeholders the server has caught up with: one element per user message the
   * conversation now shows.
   *
   * Called for a live `UserMessage` event (exactly one per message) and for a snapshot (where the
   * count and the row sequence are what can be compared). Matching on the text is enough: the
   * placeholders are the messages this client handed over, in order, and the server echoes them in
   * that order. The one thing it cannot tell apart is the *same* text sent twice in a session: a
   * snapshot may settle a placeholder against an older, identical row. That costs nothing but a row
   * that appears a little later than it could, because the message itself is already with the server.
   *
   * An element whose delivery **failed here** (`error` set) settles too. That failure is this
   * side's knowledge only: a POST can die after the server read it, so the message may be in the
   * transcript with the turn it started already running — reported by the operator as a row that sat
   * in the queue ("steering, like it was on a queue") while the same message ran. The transcript is
   * the authority on what the server has, and the **row sequence** is what tells a row this message
   * produced apart from an older, identical one the operator really did not deliver: an element
   * records the transcript's high-water mark when it is handed over (`handedOverAtSeq`), and only a
   * row the server appended **after** that can be this message. The older one is kept, for retry or
   * deletion, rather than silently dropped.
   *
   * `echoes` is a list of `{ text, seq }` (a bare string means "newest", which is what a live event
   * is; a row the client holds from a live event carries no sequence either, and reads as newest).
   */
  _settleQueue(state, echoes) {
    const queue = state.queue ?? [];
    if (queue.length === 0) return;
    const remaining = (echoes ?? []).map((echo) =>
      (typeof echo === 'string' ? { text: echo, seq: Infinity } : { text: echo?.text ?? '', seq: echo?.seq ?? Infinity }));
    const kept = [];
    for (const element of queue) {
      if (element.sent || element.error) {
        const at = remaining.findIndex((echo) =>
          echo.text === element.text
          // A delivered element settles on any matching echo. A **failed** one needs a row the
          // server appended after the hand-over: an older identical row is not this message.
          && (!element.error || echo.seq > (element.handedOverAtSeq ?? 0)));
        // One echo settles one placeholder — the same message sent twice keeps the second one.
        if (at !== -1) {
          remaining.splice(at, 1);
          continue;
        }
      }
      kept.push(element);
    }
    if (kept.length !== queue.length) {
      state.queue = kept;
      this._syncQueueTimer();
    }
  },

  /**
   * Adopt the server's pending inbox into the queue the conversation renders.
   *
   * The queue has two sources: the drafts this page has not handed over yet, and the messages the
   * **server** is holding — which is what a reload, a second browser, or this page's own hand-over
   * leaves behind. A server-held message is not in the transcript, so it has to keep a row of its
   * own: without this, reloading the page hid work the harness was still holding (and a stop's held
   * queue looked like nothing at all).
   *
   * Matching is by the server's item id, so a draft (no id yet) is never touched and a handed-over
   * message is only updated in place — another browser may have edited it or steered it. Nothing is
   * *removed* here: a message that left the inbox has either become a transcript row (which settles
   * its placeholder) or was deleted, which the caller does locally.
   *
   * `add: false` is for the live event: a message this page just sent is already on its way to the
   * transcript and must not flash a "waiting" row on the way, so new rows are only ever built from a
   * snapshot (a reload, or a switch back to the session).
   */
  _adoptInbox(state, messages = [], { add = true } = {}) {
    const queue = state.queue ?? [];
    const byItem = new Map();
    for (const element of queue) if (element.itemId) byItem.set(element.itemId, element);
    const updates = new Map();
    const added = [];
    for (const item of messages) {
      // Engine-supplied context (a settled job's notice) was never the operator's row.
      if (item.placement === 'context') continue;
      const existing = byItem.get(item.id);
      if (existing) {
        const text = item.text ?? existing.text;
        const steered = item.placement === 'steering';
        if (text !== existing.text || steered !== Boolean(existing.steered)) {
          updates.set(existing.id, { ...existing, text, steered });
        }
        continue;
      }
      if (!add) continue;
      added.push({
        id: item.id,
        itemId: item.id,
        text: item.text ?? '',
        sent: true,
        steered: item.placement === 'steering',
        // The bytes are the server's, so the row points at them by name instead of holding a copy.
        attachments: (item.images ?? []).map((image) => ({
          name: image.name,
          bytes: image.bytes,
          dataUrl: attachmentUrl(state.id, image.name),
        })),
      });
    }
    if (updates.size === 0 && added.length === 0) return;
    state.queue = [...queue.map((element) => updates.get(element.id) ?? element), ...added];
    this._syncQueueTimer();
  },

  /** Keep the drain timer running exactly while some session has a queue. */
  _syncQueueTimer() {
    const wanted = [...this._sessions.values()].some((state) => (state.queue ?? []).length > 0);
    if (wanted && this._queueTimer == null) {
      this._queueTimer = setInterval(() => this.drainQueues(), QUEUE_TICK_MS);
    } else if (!wanted && this._queueTimer != null) {
      clearInterval(this._queueTimer);
      this._queueTimer = null;
    }
  },

  // Enqueue a user message on one session (never another). The **route** — the provider and the
  // model — is recorded on the session so subsequent turns use it too.
  //
  // Both halves are required by the server: the harness keeps no default model, so a turn without a
  // route is refused with a sentence. A blank half is omitted rather than sent (an empty model name
  // is a 400 on strict providers).
  async sendMessage(sessionId, message, provider, model, images = [], mode = null) {
    const chosenProvider = typeof provider === 'string' ? provider.trim() : provider;
    const override = typeof model === 'string' ? model.trim() : model;
    if (chosenProvider || override) {
      const s = this._sessions.get(sessionId);
      if (s) {
        if (chosenProvider) s.provider = chosenProvider;
        if (override) s.model = override;
      }
    }
    const payload = { session_id: sessionId, message };
    if (chosenProvider) payload.provider = chosenProvider;
    if (override) payload.model = override;
    // Image attachments (`[{ data, media_type }]`): base64 data URLs the backend decodes, bounds
    // to a 1080×1080 pixel budget and stores. Omitted entirely when there are none, so a text-only
    // message sends
    // exactly the body it always did.
    if (images.length > 0) payload.images = images;
    // `steer` admits the message at the running turn's next step; omitted (the default) means the
    // queue. The server rejects anything else, so a typo cannot silently pick a mode.
    if (mode) payload.mode = mode;
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/chat`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(payload),
      }),
    );
    // A message the user just sent is activity: the turn is starting, so the "deep diving…"
    // strip should wait for the *provider's* silence rather than for the first event.
    const state = this._sessions.get(sessionId);
    if (state) state.lastActivity = Date.now();
    this.notify();
    return res;
  },

  // Ask the orchestrator to stop this session's in-flight turn.
  //
  // Deliberately does **not** clear `sending` locally. The turn is over when the server
  // says so (its `Stopped` / `TurnComplete` / `Error` event, or a fresh `init` snapshot),
  // and flipping the flag here made a stop the server had not honoured look done: the
  // composer said Send, the next message queued behind the still-running turn, and
  // returning to the session brought Stop back. Until then the button stays Stop, so the
  // user can press it again.
  async stopSession(sessionId) {
    await this.fetch(`${this.baseUrl}/api/stop`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'same-origin',
      body: JSON.stringify({ session_id: sessionId }),
    });
  },
};
