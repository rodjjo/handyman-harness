// The workspace's QEMU machines: their status, consoles, disks and lifecycle.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const machineMethods = {
  // `GET /api/vms?session_id=…`: the whole status — the switch, whether QEMU can run here, the
  // backend's reason when it cannot, and every machine of the workspace.
  async loadVms(sessionId) {
    if (!sessionId) return null;
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(`${this.baseUrl}/api/vms?session_id=${encodeURIComponent(sessionId)}`, { credentials: 'same-origin' }),
      );
    } catch {
      body = null;
    }
    const status = body && typeof body.available === 'boolean'
      ? body
      : {
          status: 'error',
          error: body?.error ?? 'the VM manager is unavailable',
          workspace: false,
          available: false,
          reason: body?.error ?? 'the VM manager is unavailable',
          vms: [],
        };
    this._vms.set(sessionId, status);
    this.notify();
    return status;
  },

  // This session's VM status as last loaded (`{ workspace, available, reason, vms }`), or `null`
  // before the first load so the button can say "checking" instead of inventing a reason.
  getVms(sessionId) {
    return this._vms.get(sessionId) ?? null;
  },

  // The WebSocket that relays one machine's serial console: the guest's bytes are text frames both
  // ways, and the relay's own position in the stream rides back on a **binary** frame (eight bytes,
  // little-endian). A new viewer starts at the beginning of the relay's bounded scrollback, so a
  // terminal that opens late — or opens again — is shown what the guest printed in the meantime.
  vmSocketUrl(sessionId, vmId) {
    const proto = this._wsProto();
    const host = typeof location !== 'undefined' ? location.host : '127.0.0.1';
    return `${proto}://${host}/ws/vm?session_id=${encodeURIComponent(sessionId ?? '')}&vm=${encodeURIComponent(vmId ?? '')}`;
  },

  // Open the console relay through the injected constructor. A component must not reach for the
  // global `WebSocket`: the same injection that lets the rest of the client be tested offline
  // applies here (and a browser without it falls back to polling the text endpoint).
  openVmSocket(sessionId, vmId) {
    return this.WebSocketImpl(this.vmSocketUrl(sessionId, vmId));
  },

  // The WebSocket a graphical machine's screen is relayed on: **RFB bytes both ways**, with the
  // harness enforcing view-only until the viewer sends `{"control":true}` on a text frame
  // (`specs/qemu-vms-specs.md` §6.2). noVNC is handed this socket rather than a URL, so the same
  // component that renders the screen can ask for control.
  vmScreenSocketUrl(sessionId, vmId) {
    const proto = this._wsProto();
    const host = typeof location !== 'undefined' ? location.host : '127.0.0.1';
    return `${proto}://${host}/ws/vm-vnc?session_id=${encodeURIComponent(sessionId ?? '')}&vm=${encodeURIComponent(vmId ?? '')}`;
  },

  openVmScreenSocket(sessionId, vmId) {
    return this.WebSocketImpl(this.vmScreenSocketUrl(sessionId, vmId));
  },

  // `GET /api/vms/{id}/screen?session_id=…`: what the **guest is using** (`§6.2`). Every machine has a
  // screen, so the dialog asks whether anything is drawn on it (`available`) and whether anything has
  // arrived on its serial line (`console.available`) — the two panes are offered on those answers.
  async getVmScreen(sessionId, vmId) {
    return this._vmSend(
      'GET',
      `/api/vms/${encodeURIComponent(vmId)}/screen?session_id=${encodeURIComponent(sessionId ?? '')}`,
    );
  },

  // `GET /api/vms/{id}/screenshot?session_id=…`: one PNG of a graphical machine's screen.
  vmScreenshotUrl(sessionId, vmId, { region = null, scale = null } = {}) {
    const query = new URLSearchParams({ session_id: sessionId ?? '' });
    if (region) query.set('region', `${region.x},${region.y},${region.width},${region.height}`);
    if (scale) query.set('scale', String(scale));
    return `${this.baseUrl}/api/vms/${encodeURIComponent(vmId)}/screenshot?${query.toString()}`;
  },

  // `GET /api/vms/{id}/console?session_id=…&max_bytes=…&cursor=…`: the console text and the cursor it
  // was read to. The polling fallback for a browser whose websocket cannot be opened — and the
  // terminal names its own `cursor`, because a fresh pane asks from `0`, which is the whole scrollback
  // the harness still holds for the machine (`§5`).
  async readVmConsole(sessionId, vmId, { maxBytes = 65536, cursor } = {}) {
    const from = Number.isFinite(cursor) ? `&cursor=${encodeURIComponent(cursor)}` : '';
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vms/${encodeURIComponent(vmId)}/console?session_id=${encodeURIComponent(sessionId ?? '')}&max_bytes=${encodeURIComponent(maxBytes)}${from}`,
          { credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    return body;
  },

  // `POST /api/vms/{id}/console`: the bytes the operator typed, **verbatim** — a keystroke, a control
  // character (`Ctrl+C` is one), a line the terminal's own editing produced. `newline` is for callers
  // that send a line rather than a terminal's own bytes.
  async writeVmConsole(sessionId, vmId, text, { newline = false } = {}) {
    return this._vmPost(`/api/vms/${encodeURIComponent(vmId)}/console`, { session_id: sessionId, text, newline });
  },

  // Define a machine (`POST /api/vms`). Exactly one of `image_id`, `installer_id` or `recipe`
  // says what it is made of; the rest are the definition's knobs.
  async createVm(sessionId, spec = {}) {
    return this._vmPost('/api/vms', { session_id: sessionId, ...spec });
  },

  // Change a stopped machine's own fields (`PATCH /api/vms/{id}`): its name, memory, CPUs, screen or
  // port mappings. The backend refuses while it runs — memory and the screen are argv facts — so the
  // UI only offers this on a machine that is not running.
  async updateVm(sessionId, vmId, changes = {}) {
    const body = await this._vmSend('PATCH', `/api/vms/${encodeURIComponent(vmId)}`, {
      session_id: sessionId,
      ...changes,
    });
    if (body?.status === 'ok') await this.loadVms(sessionId);
    return body;
  },

  // Start / stop / reset one machine (`POST /api/vms/{id}/{action}`). Reset carries the
  // explicit `confirm: true` the contract asks for; start and stop take their optional waits.
  async startVm(sessionId, vmId, { waitMs } = {}) {
    return this._vmPost(`/api/vms/${encodeURIComponent(vmId)}/start`, {
      session_id: sessionId,
      ...(waitMs === undefined ? {} : { wait_ms: waitMs }),
    });
  },

  async stopVm(sessionId, vmId, { timeoutMs } = {}) {
    return this._vmPost(`/api/vms/${encodeURIComponent(vmId)}/stop`, {
      session_id: sessionId,
      ...(timeoutMs === undefined ? {} : { timeout_ms: timeoutMs }),
    });
  },

  async resetVm(sessionId, vmId) {
    return this._vmPost(`/api/vms/${encodeURIComponent(vmId)}/reset`, { session_id: sessionId, confirm: true });
  },

  // Create (or replace) a machine's target disk. Refused while the machine runs unless `force`,
  // which is the backend's rule; the UI only offers it on a stopped machine.
  async createVmDisk(sessionId, vmId, { sizeGb, baseImageId, force = false } = {}) {
    const body = { session_id: sessionId, size_gb: sizeGb };
    if (baseImageId) body.base_image_id = baseImageId;
    if (force) body.force = true;
    return this._vmPost(`/api/vms/${encodeURIComponent(vmId)}/disks`, body);
  },

  // Forget a machine. The target disk goes with it only when the operator asked for that (the
  // confirmation names it), because the definition is cheap to rebuild and the disk is not.
  async deleteVm(sessionId, vmId, { deleteDisk = false } = {}) {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vms/${encodeURIComponent(vmId)}?session_id=${encodeURIComponent(sessionId ?? '')}&delete_disk=${deleteDisk ? 'true' : 'false'}`,
          { method: 'DELETE', credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    if (!body) return { status: 'error', error: 'the machine could not be deleted' };
    if (body.status === 'ok') await this.loadVms(sessionId);
    return body;
  },

  // One JSON mutation of the VM surface, so the error sentence the backend sends is never
  // thrown away by `_json`'s "not ok means null".
  async _vmPost(path, payload) {
    return this._vmSend('POST', path, payload);
  },

  // The same mutation with another verb: a recipe is edited in place (`PATCH`) and removed
  // (`DELETE`), and both answer the same `{status, error}` shape.
  async _vmSend(method, path, payload) {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(`${this.baseUrl}${path}`, {
          method,
          headers: { 'Content-Type': 'application/json' },
          credentials: 'same-origin',
          ...(payload === undefined ? {} : { body: JSON.stringify(payload) }),
        }),
      );
    } catch {
      body = null;
    }
    if (!body) return { status: 'error', error: 'the VM request could not reach the backend' };
    return body;
  },
};
