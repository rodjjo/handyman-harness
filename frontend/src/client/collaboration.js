// The small collaboration calls: killing a background job and the
// ask_user_question handshake.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const collaborationMethods = {
  // Stop one of the session's background jobs from the browser (`POST
  // /api/sessions/{id}/jobs/{job_id}/kill`). The job's status follows from the live
  // `JobChange` event the harness broadcasts once its process tree is gone.
  async killJob(sessionId, jobId) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/jobs/${encodeURIComponent(jobId)}/kill`, {
        method: 'POST',
        credentials: 'same-origin',
      }),
    );
  },

  // Submit the user's answers to the pending question (`POST
  // …/user-question/answer`). The local pending question is cleared by the live
  // `UserQuestionResolved` event the backend broadcasts, so a rejected batch (a 400)
  // correctly leaves the card in place.
  async answerQuestion(sessionId, answers) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/user-question/answer`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ answers }),
      }),
    );
  },

  // Dismiss the pending question — "Chat about it" / the Abort button. The tool call
  // fails with ASK_CANCELLED and the normal composer comes back.
  async cancelQuestion(sessionId) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/user-question/cancel`, {
        method: 'POST',
        credentials: 'same-origin',
      }),
    );
  },

  // Switch whether the model may ask questions in this session. Off means the tool
  // refuses with QUESTIONS_DISABLED instead of suspending the turn on a user who is
  // away.
  async setQuestionsEnabled(sessionId, enabled) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/user-question/enabled`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ enabled }),
      }),
    );
    const s = this._sessions.get(sessionId);
    if (s) s.questionsEnabled = res && typeof res.questions_enabled === 'boolean' ? res.questions_enabled : enabled;
    this.notify();
    return res;
  },
};
