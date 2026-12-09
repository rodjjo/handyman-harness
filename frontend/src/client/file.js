// The directory picker and the session's own project tree and files.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const fileMethods = {
  /// Browse for the workspace picker (`GET /api/dirs`).
  ///
  /// The path is what the operator is **typing**, so the answer is a *browse*, not a listing: it
  /// carries the directory that was read (`path`), the incomplete name it filtered by (`prefix`),
  /// whether the typed path is a directory (`isDirectory`) or exists at all (`exists`), and the
  /// matching subdirectories. Those last two are what let the modal offer to create a path that is
  /// not there — and refuse to for one that is a file.
  async listDirs(path) {
    const res = await this._json(
      await this.fetch(
        `${this.baseUrl}/api/dirs?path=${encodeURIComponent(path)}`,
        { credentials: 'same-origin' },
      ),
    );
    if (!res || res.status !== 'ok') {
      return { path: '', prefix: null, isDirectory: false, exists: false, entries: [] };
    }
    return {
      path: res.path ?? '',
      prefix: typeof res.prefix === 'string' ? res.prefix : null,
      isDirectory: Boolean(res.is_directory),
      exists: Boolean(res.exists),
      entries: Array.isArray(res.entries) ? res.entries : [],
    };
  },

  /// One directory of a session's workspace (`GET /api/sessions/{id}/tree`).
  ///
  /// `path` is relative to the workspace root (`''` is the root itself). The answer is the entries —
  /// directories first, then files, each alphabetically — or an `error` sentence the tab shows
  /// (an unknown session, a path that leaves the workspace, a directory that is not there).
  async listProject(sessionId, path = '') {
    const res = await this._json(
      await this.fetch(
        `${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/tree?path=${encodeURIComponent(path)}`,
        { credentials: 'same-origin' },
      ),
    );
    if (!res || res.status !== 'ok') {
      return { path, entries: [], error: (res && res.error) || 'Could not read the workspace.' };
    }
    return { path: res.path ?? path, entries: Array.isArray(res.entries) ? res.entries : [] };
  },

  /// One file of it (`GET /api/sessions/{id}/text`), classified by the server.
  ///
  /// The result is `{ kind: 'text', content, truncated, bytes }`, `{ kind: 'image', format, bytes }`
  /// — the viewer draws it from the session's file endpoint — `{ kind: 'binary', bytes }`, or
  /// `{ kind: 'error', error }`.
  async readProjectFile(sessionId, path) {
    const res = await this._json(
      await this.fetch(
        `${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/text?path=${encodeURIComponent(path)}`,
        { credentials: 'same-origin' },
      ),
    );
    if (!res || res.status !== 'ok') {
      return { kind: 'error', path, error: (res && res.error) || 'Could not read the file.' };
    }
    return res;
  },
};
