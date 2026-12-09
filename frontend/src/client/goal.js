// The session's autonomous goals and the live goal changes folded into them.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

// Put the operator's route on a goal request, when they have picked one.
//
// **A goal is work, and work needs a model.** The harness keeps no default model, and a session that
// has never been *sent* a message has no route on the server at all: the composer's pick lives in the
// browser until a request carries it. A send has always carried it; the goal actions carry it the same
// way, which is what lets a goal be created and resumed in a session with no messages in it. Both
// halves are needed, so a half-picked route is left off — the server refuses with a sentence rather
// than running on half a route.
function withRoute(body, route) {
  const provider = typeof route?.provider === 'string' ? route.provider.trim() : '';
  const model = typeof route?.model === 'string' ? route.model.trim() : '';
  if (provider && model) {
    body.provider = provider;
    body.model = model;
  }
  return body;
}

export const goalMethods = {
  // Reconcile a goal payload (from a REST response or a live `GoalChange`) into a
  // session's goal list: replace the goal with the same `goal_id`, or append it. A
  // **finished** goal (phase `complete`) is removed instead of stored — completed
  // goals are transient guidance, so the backend stops listing them and the UI drops
  // them entirely; the conversation keeps the `update_goal` tool call as the record.
  // This keeps the goal panel in lock-step with the backend without polling.
  _upsertGoal(sessionId, payload) {
    const state = this._sessions.get(sessionId);
    if (!state) return;
    if (payload.phase === 'complete') {
      this._dropGoal(sessionId, payload.goal_id);
      return;
    }
    const list = (state.goals = Array.isArray(state.goals) ? state.goals : []);
    // Match by goal id: a goal keeps its identity across revisions, so a revision
    // bump (pause/resume/edit/…) must update the existing entry, not append a copy.
    const idx = list.findIndex((g) => g.goal_id === payload.goal_id);
    // Never let a stale snapshot (an older revision — e.g. a late live event) undo a
    // newer one the caller already applied.
    if (idx >= 0 && (list[idx].revision ?? 0) > (payload.revision ?? 0)) return;
    const goal = {
      goal_id: payload.goal_id,
      revision: payload.revision,
      // Who created it. A user goal and an agent goal look alike in every other field, and the
      // difference is the whole priority rule (an agent goal yields when the user activates one), so
      // the panel can only explain a goal disappearing if it knows this.
      origin: payload.origin ?? 'user',
      objective: payload.objective,
      phase: payload.phase,
      blocker: payload.blocker ?? null,
      max_goal_rounds: payload.max_goal_rounds ?? 0,
      rounds_started: payload.rounds_started ?? 0,
      updated: payload.updated ?? 0,
      created: payload.created ?? null,
      activated: payload.activated ?? false,
    };
    if (idx >= 0) list[idx] = goal;
    else list.push(goal);
  },

  // Remove a goal from a session's list (soft-delete is reflected by the backend
  // returning the new list, but fall back to a local drop for mutations that only
  // return the affected id).
  _dropGoal(sessionId, goalId) {
    const state = this._sessions.get(sessionId);
    if (state) state.goals = (state.goals || []).filter((g) => g.goal_id !== goalId);
  },

  // Load a session's goals (`GET /api/goals?session_id=…`). Stored on the session
  // state and reconciled by live `GoalChange` events. Returns the goal list.
  async loadGoals(sessionId) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/goals?session_id=${encodeURIComponent(sessionId)}`, { credentials: 'same-origin' }),
    );
    const goals = res && Array.isArray(res) ? res : [];
    const state = this._sessions.get(sessionId);
    if (state) state.goals = goals;
    this.notify();
    return goals;
  },

  // Create a goal for a session (`POST /api/goals`). Upserts the returned snapshot
  // so the panel reflects it immediately, without waiting for the live event.
  async createGoal(sessionId, objective, maxGoalRounds, route) {
    const body = withRoute({ session_id: sessionId, objective }, route);
    if (maxGoalRounds !== undefined && maxGoalRounds !== null) body.max_goal_rounds = maxGoalRounds;
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/goals`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(body),
      }),
    );
    if (res && res.goal_id) this._upsertGoal(sessionId, res);
    this.notify();
    return res;
  },

  // Run one goal transition (`POST /api/goals/{id}/transition`). `action` is one of
  // pause/resume/complete/block/clear/edit; `extra` carries the optional revision,
  // new objective (edit) or blocker (block), and — for a resume — the `route` the goal is to run on
  // (`{ provider, model }`, the composer's pick; see `withRoute`). Upserts the returned snapshot.
  async transitionGoal(sessionId, goalId, action, extra = {}) {
    // Resuming a goal is the operator asking for work, and what they were holding goes first:
    // handled over *before* the resume request, so the server drains it before the goal's first
    // round. Otherwise the goal starts a turn and the messages wait for an idle moment the goal
    // never leaves.
    if (action === 'resume') await this.flushQueue(sessionId);
    const body = withRoute({ session_id: sessionId, action }, extra.route);
    if (extra.revision !== undefined) body.revision = extra.revision;
    if (extra.objective !== undefined) body.objective = extra.objective;
    if (extra.blocker !== undefined) body.blocker = extra.blocker;
    // The body whatever the status: a refused transition (a stale revision, a goal a round is
    // driving) carries the sentence to show the operator, and dropping it would leave a modal with
    // nothing to say about a save that did not happen.
    const res = await this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/goals/${encodeURIComponent(goalId)}/transition`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(body),
      }),
    );
    if (res && res.goal_id) this._upsertGoal(sessionId, res);
    this.notify();
    return res;
  },

  // Delete a goal (`DELETE /api/goals/{id}`). The backend removes it and returns the
  // remaining live goals, which replace the local list.
  async deleteGoal(sessionId, goalId) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/goals/${encodeURIComponent(goalId)}`, {
        method: 'DELETE',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ session_id: sessionId }),
      }),
    );
    if (res && Array.isArray(res.goals)) {
      const state = this._sessions.get(sessionId);
      if (state) state.goals = res.goals;
    } else if (res && res.goal_id) {
      this._dropGoal(sessionId, goalId);
    }
    this.notify();
    return res;
  },

  // Apply one lifecycle action to **every** live goal of a session
  // (`POST /api/goals/bulk`): `resume`, `pause`, or `clear`. Backs the goals modal's
  // "Resume all" / "Pause all" / "Remove all" buttons. `route` is the composer's pick, carried for a
  // `resume` exactly as a single one carries it. The backend returns the remaining live goals, which
  // replace the local list; a response without one falls back to a fresh load.
  async bulkGoals(sessionId, action, route) {
    if (action === 'resume') await this.flushQueue(sessionId);
    // The body whatever the status, like a single transition: a refused batch (goals to activate and
    // no model to run them on) carries the sentence to show the operator.
    const res = await this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/goals/bulk`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(withRoute({ session_id: sessionId, action }, route)),
      }),
    );
    if (res && Array.isArray(res.goals)) {
      const state = this._sessions.get(sessionId);
      if (state) state.goals = res.goals;
      this.notify();
    } else if (!res || res.status !== 'error') {
      await this.loadGoals(sessionId);
    }
    return res;
  },
};
