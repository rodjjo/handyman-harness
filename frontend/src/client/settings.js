// The deployment settings a dialog writes: path restrictions and the agent's system
// prompt.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const settingsMethods = {
  // Load the agent's global path restrictions (`GET /api/path-restrictions`). The
  // response carries what the operator configured (`blocked`, `allow_read`,
  // `allow_list_only`) plus what it means (`read_restricted`, `system_read_roots`, the
  // `effective_read_roots` the sandbox will grant for contents, and the
  // `effective_list_roots` it grants for listing/traversal only).
  async loadPathRestrictions() {
    return this._json(await this.fetch(`${this.baseUrl}/api/path-restrictions`, { credentials: 'same-origin' }));
  },

  // Replace them (`POST /api/path-restrictions`): `{ blocked, allow_read,
  // allow_list_only }` (path lists as string arrays). Returns the resulting body, or an
  // error body (`{ status: 'error', error }`) when the policy is unenforceable.
  //
  // The body **whatever the status** (`_jsonAny`), like the goal transitions: a `400` carries the
  // sentence the tab has to show — "a blocked path inside an allowed one", "a whole home cannot be
  // opened" — and a client that turned it into a silent `null` left the operator with a generic
  // failure and a list they could not fix.
  async savePathRestrictions({ blocked, allow_read, allow_list_only }) {
    return this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/path-restrictions`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ blocked, allow_read, allow_list_only }),
      }),
    );
  },

  // The prompt every request carries, the default a reset restores, and whether the
  // prompt in force is the operator's own (`GET /api/system-prompt`).
  async loadSystemPrompt() {
    return this._json(await this.fetch(`${this.baseUrl}/api/system-prompt`, { credentials: 'same-origin' }));
  },

  // Set it (`POST /api/system-prompt` with `{ prompt }`) or reset it to the default
  // (`{ reset: true }`). Returns the resulting body.
  async saveSystemPrompt({ prompt, reset = false } = {}) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/system-prompt`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(reset ? { reset: true } : { prompt }),
      }),
    );
  },

  // The audio-transcriber settings: whether the composer offers the hold-to-record button and the
  // whisper.cpp server URL the harness forwards each recording to (`GET /api/transcriber-settings`).
  getTranscriberSettings() {
    return { ...this._transcriber };
  },

  async loadTranscriberSettings() {
    let res;
    try {
      res = await this._json(
        await this.fetch(`${this.baseUrl}/api/transcriber-settings`, { credentials: 'same-origin' }),
      );
    } catch {
      return null;
    }
    if (res && res.status === 'ok') {
      this._transcriber = { enabled: Boolean(res.enabled), url: res.url ?? '' };
      this.notify();
    }
    return res;
  },

  // Enable/disable the control and set the transcriber URL. The server validates and normalizes the
  // URL; a refused save returns the sentence the tab shows, and the old setting stays in force.
  async saveTranscriberSettings({ enabled, url }) {
    const res = await this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/transcriber-settings`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ enabled: Boolean(enabled), url }),
      }),
    );
    if (res && res.status === 'ok') {
      this._transcriber = { enabled: Boolean(res.enabled), url: res.url ?? '' };
      this.notify();
    }
    return res;
  },

  // Send one held recording to the harness's in-memory proxy (`POST /api/transcribe`). The harness
  // forwards it to the configured whisper server and returns `{ status, text }`; the browser never
  // talks to whisper directly and the audio is not stored.
  async transcribeAudio(audio) {
    return this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/transcribe`, {
        method: 'POST',
        headers: { 'Content-Type': audio.type || 'application/octet-stream' },
        credentials: 'same-origin',
        body: audio,
      }),
    );
  },
};
