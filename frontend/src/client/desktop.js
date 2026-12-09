// The desktop surface: whether a session has a screen, starting it and its socket URL.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const desktopMethods = {
  // Load the desktop status. Best-effort: an unreachable backend (or an older one
  // without the endpoint) leaves the feature reported as unavailable rather than
  // breaking the panel.
  async loadDesktop(sessionId) {
    if (!sessionId) return null;
    let res = null;
    try {
      res = await this._json(
        await this.fetch(`${this.baseUrl}/api/desktop?session_id=${encodeURIComponent(sessionId)}`, { credentials: 'same-origin' }),
      );
    } catch {
      res = null;
    }
    const status = res && typeof res.available === 'boolean'
      ? res
      : { available: false, running: false, reason: 'the desktop view is unavailable' };
    this._desktops.set(sessionId, status);
    this.notify();
    return status;
  },

  // One session's desktop status as last loaded (`{ available, running, display, socket,
  // geometry, reason, isolated, runtime_dir, xauthority }`). Each session has its own screen,
  // so there is no global answer to give.
  getDesktop(sessionId) {
    return this._desktops.get(sessionId) ?? null;
  },

  // Start one session's screen (`POST /api/desktop`). Idempotent: the backend returns the
  // status either way, and a deployment without the binaries answers with the reason.
  async startDesktop(sessionId) {
    if (!sessionId) return null;
    let res = null;
    try {
      res = await this._jsonAny(
        await this.fetch(`${this.baseUrl}/api/desktop`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          credentials: 'same-origin',
          body: JSON.stringify({ session_id: sessionId }),
        }),
      );
    } catch {
      res = null;
    }
    if (res && typeof res.available === 'boolean') this._desktops.set(sessionId, res);
    this.notify();
    return res;
  },

  // The WebSocket the browser's noVNC client connects to for one session: the harness serves
  // RFB itself on the in-process backend, and bridges the fallback's `x11vnc` socket on `xvfb`.
  desktopSocketUrl(sessionId) {
    const proto = this._wsProto();
    const host = typeof location !== 'undefined' ? location.host : '127.0.0.1';
    return `${proto}://${host}/ws/vnc?session_id=${encodeURIComponent(sessionId ?? '')}`;
  },
};
