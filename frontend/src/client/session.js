// The session surface: the lists the sidebar reads and the create/rename/fork/delete
// calls that change them.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const sessionMethods = {
  getSessions(workspaceId) {
    return this._sessionsByWorkspace.get(workspaceId) || [];
  },

  getSession(sessionId) {
    return this._sessions.get(sessionId) || null;
  },

  async listSessions(workspaceId) {
    const res = await this._json(
      await this.fetch(
        `${this.baseUrl}/api/sessions?workspace=${encodeURIComponent(workspaceId)}`,
        { credentials: 'same-origin' },
      ),
    );
    const list = Array.isArray(res) ? res : [];
    // Archived sessions are hidden by the backend; drop any local archived copy
    // so a re-list reflects the current server truth. `_putSession` records the
    // live state as a side effect.
    this._sessionsByWorkspace.set(workspaceId, []);
    list.forEach((s) => this._putSession(s));
    this.notify();
    return list;
  },

  /// The sessions that are **working** right now: a turn is open in them
  /// (`GET /api/sessions/working`).
  ///
  /// The sidebar lists every session of every workspace but holds a websocket for the selected one
  /// alone — and a session is driven by the harness, so a goal keeps running in one no browser has
  /// open. This is therefore the only thing that can tell the list which rows to mark as running.
  ///
  /// It updates **one bit per session** and never rebuilds one: re-listing (as `listSessions` does)
  /// would replace the conversation behind every row, which a poll must never do. A session whose
  /// socket *is* open is left to the websocket — the stream is immediate and this answer is a poll
  /// behind it, so letting the older one win would blink a working row off.
  async refreshWorking() {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/working`, { credentials: 'same-origin' }),
    );
    const working = new Set(Array.isArray(res?.sessions) ? res.sessions : []);
    let changed = false;
    for (const [id, state] of this._sessions) {
      if (this._sockets.has(id)) continue;
      const sending = working.has(id);
      if (state.sending !== sending) {
        state.sending = sending;
        changed = true;
      }
    }
    if (changed) this.notify();
    return working;
  },

  async createSession(workspaceId, name) {
    // Trim the name; an empty/whitespace name must never create a session. Bail
    // without hitting the API so callers can keep their draft input open.
    const trimmed = (name ?? '').trim();
    if (!trimmed) {
      this.notify();
      return null;
    }
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        // The API takes the target workspace id as `path`.
        body: JSON.stringify({ name: trimmed, path: workspaceId }),
      }),
    );
    if (res && res.status === 'ok' && res.session) this._putSession(res.session);
    this.notify();
    return res;
  },

  async renameSession(id, name) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${id}`, {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ name }),
      }),
    );
    const s = this._sessions.get(id);
    if (s) s.name = name;
    this.notify();
    return res;
  },

  /// Ask the harness to compress this session's context **now** — the sidebar's *Compress context*.
  ///
  /// It is the manual half of the harness's compaction: the same pass the automatic trigger runs on
  /// context pressure, forced, with no turn started and no work driven afterwards. The pass itself
  /// runs in the session's own drive task, so the live "deep diving" view arrives over the socket
  /// the way it always does; this call only queues it. The body comes back **whatever the status**
  /// (`_jsonAny`): the server's refusal — a session that is working, or one with no conversation yet
  /// — is a sentence to show, not a silent `null`.
  async compressContext(id) {
    return this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/session/compaction`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ session_id: id }),
      }),
    );
  },

  /// Delete one session (`DELETE /api/sessions/{id}`) and forget it locally.
  ///
  /// This is a *delete*, not an archive: the server removes the conversation, its stored
  /// attachments and its runtime, and the store drops the session from the map and from its
  /// workspace's list in the same pass — so the row goes the moment the answer lands, and a
  /// selection pointing at it is reconciled by the app (see `App`).
  async deleteSession(id) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${id}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
    const s = this._sessions.get(id);
    if (s) {
      const list = this._sessionsByWorkspace.get(s.workspaceId) || [];
      this._sessionsByWorkspace.set(s.workspaceId, list.filter((x) => x.id !== id));
    }
    this._sessions.delete(id);
    this.notify();
    return res;
  },

  async forkSession(id, name) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${id}/fork`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ name }),
      }),
    );
    if (res && res.status === 'ok' && res.session) this._putSession(res.session);
    this.notify();
    return res;
  },
};
