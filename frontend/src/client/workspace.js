// The workspace surface: the list the pickers and the settings dialog read, and the
// create/rename/delete/configure calls that change it.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

import { fullAccessEnabled, workspaceSwitches } from '../fullAccess.js';

export const workspaceMethods = {
  getWorkspaces() {
    return this._workspaces;
  },

  /// The workspace record one session belongs to, from what the page already holds.
  ///
  /// A session's state names its workspace `workspaceId` (`sessionState`), and the sidebar holds the
  /// workspace records: this is the join the notebook's tab gates and the conversation header make,
  /// rather than a second request per session. `null` while the list is still loading, or for a
  /// workspace the operator can no longer see.
  workspaceForSession(sessionId) {
    const session = this.getSession(sessionId);
    if (!session) return null;
    return (this._workspaces || []).find((entry) => entry.id === session.workspaceId) ?? null;
  },

  /// Whether one session's workspace runs as the operator (`specs/full-access-specs.md`).
  fullAccessForSession(sessionId) {
    return fullAccessEnabled(this.workspaceForSession(sessionId));
  },

  /// The **effective** switches of one session's workspace: what the backend's own accessors say, so
  /// the front end hides exactly what the tool filter withholds (`§1.3`, `§5.2`). No workspace (the
  /// list has not arrived, or the session is unknown) reads as the sandboxed default, which is the
  /// safe direction for a control.
  workspaceSwitchesForSession(sessionId) {
    return workspaceSwitches(this.workspaceForSession(sessionId));
  },

  // Load all workspaces and, for each, its sessions (so the panel has names and
  // ids to render). Returns the workspace list.
  async loadWorkspaces() {
    const res = await this._json(await this.fetch(`${this.baseUrl}/api/workspaces`, { credentials: 'same-origin' }));
    this._workspaces = res || [];
    for (const ws of this._workspaces) this._sessionsByWorkspace.set(ws.id, []);
    await Promise.all(this._workspaces.map((ws) => this.listSessions(ws.id)));
    this.notify();
    return this._workspaces;
  },

  /// Create a workspace. `create` is the operator's answer to "create this directory?": the
  /// picker only sends it after asking, and the backend never makes a directory without it.
  async createWorkspace(name, path, { create = false } = {}) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(create ? { name, path, create: true } : { name, path }),
      }),
    );
    if (res && res.status === 'ok' && res.workspace) {
      this._putWorkspace(res.workspace);
      this._sessionsByWorkspace.set(res.workspace.id, []);
    }
    this.notify();
    return res;
  },

  async configureWorkspace(id, { name, desktop, geometry, gpu, vm, containers, allowedImages, imageAdmin, env, fullAccess } = {}) {
    const body = {};
    if (typeof name === 'string') body.name = name;
    if (typeof desktop === 'boolean') body.desktop = desktop;
    // The workspace's desktop resolution (`"1920x1080"`). Omitted leaves it as it is; the backend
    // validates it and answers with the sentence when it cannot be a screen.
    if (typeof geometry === 'string' && geometry.trim() !== '') body.geometry = geometry.trim();
    // The workspace's GPU switch. Omitted leaves it as it is, like every other field here.
    if (typeof gpu === 'boolean') body.gpu = gpu;
    // The workspace's VM switch (`specs/qemu-vms-specs.md` §2.1). Omitted leaves it as it is;
    // with it on, the workspace's sessions may run QEMU machines and the agent gets the VM tools.
    if (typeof vm === 'boolean') body.vm = vm;
    // The container feature (`specs/feature-sandboxed-containers.md` §7.4). Omitted leaves it as it is;
    // with `containers` on, the workspace's sessions may run containers and the agent gets the tools.
    if (typeof containers === 'boolean') body.containers = containers;
    // The **image administrator** switch: a second, independent decision (running an allowed image and
    // changing what every workspace can run are different powers).
    if (typeof imageAdmin === 'boolean') body.image_admin = imageAdmin;
    // The **full-access** switch (`specs/full-access-specs.md` §1.1): one of two words, sent as the word
    // the combobox showed. Omitted leaves it as it is, like every other field here; a value the backend
    // does not know is refused by name, and a write that would contradict it comes back as a 409 whose
    // sentence the dialog shows.
    if (typeof fullAccess === 'string' && fullAccess.trim() !== '') body.full_access = fullAccess.trim();
    // The images this workspace may run, as the dialog's table shows them: one entry per checked
    // image, each naming the rule the operator saw (`rule`) and, for a digest, the digest itself. A
    // list **replaces** the set, so an omitted one leaves it as it is and an empty one clears it.
    if (Array.isArray(allowedImages)) {
      body.allowed_images = allowedImages.map(({ rule, digest }) =>
        digest ? { rule: String(rule), digest: String(digest) } : { rule: String(rule) },
      );
    }
    // The workspace's **environment variables**: the whole table, as the dialog shows it. A list
    // replaces the set (an empty one clears it), so an omitted `env` leaves them as they are and the
    // backend refuses a name the harness owns or one set twice with a sentence to show.
    if (Array.isArray(env)) body.env = env.map(({ name: key, value }) => ({ name: key, value: String(value ?? '') }));
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${id}`, {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify(body),
      }),
    );
    if (res?.status === 'ok') {
      this._workspaces.forEach((w) => {
        if (w.id !== id) return;
        if (typeof res.name === 'string') w.name = res.name;
        if (typeof res.desktop === 'boolean') w.desktop = res.desktop;
        if ('desktop_geometry' in res) w.desktop_geometry = res.desktop_geometry;
        if (typeof res.gpu === 'boolean') w.gpu = res.gpu;
        if (typeof res.containers === 'boolean') w.containers = res.containers;
        if (typeof res.image_admin === 'boolean') w.image_admin = res.image_admin;
        if (Array.isArray(res.allowed_images)) w.allowed_images = res.allowed_images;
        // The reply carries the switch the backend actually stored, so the dialog that reopens
        // from this list shows the truth rather than what was sent.
        if (typeof res.vm === 'boolean') w.vm = res.vm;
        // The mode itself: the effective switches are derived from it in one place
        // (`fullAccess.js`'s `workspaceSwitches`), which is also what the list loaded at start-up
        // carries — so the notebook's tab gates and the dialog read one source either way
        // (`specs/full-access-specs.md` §5.1, §5.2). The reply's own `*_effective` fields say the same
        // thing for a caller that would rather read them.
        if (typeof res.full_access === 'string') w.full_access = res.full_access;
        // …and the variables, as stored (the backend's list, not the one that was sent).
        if (Array.isArray(res.env)) w.env = res.env;
      });
      this.notify();
    }
    return res;
  },

  async renameWorkspace(id, name) {
    return this.configureWorkspace(id, { name });
  },

  async setWorkspaceVisibility(id, visibility) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${id}`, {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ name: visibility, action: 'visibility' }),
      }),
    );
    this._workspaces.forEach((w) => (w.id === id && (w.visibility = visibility)));
    this.notify();
    return res;
  },

  async deleteWorkspace(id) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${id}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
    // Drop every session that belonged to the deleted workspace from both the
    // per-workspace list and the per-session map, so a reload or a live client
    // no longer surfaces their rows. The caller reconciles an affected
    // selection, so the center panel recovers.
    for (const [sid, state] of this._sessions) {
      if (state.workspaceId === id) this._sessions.delete(sid);
    }
    this._workspaces = this._workspaces.filter((w) => w.id !== id);
    this._sessionsByWorkspace.delete(id);
    this.notify();
    return res;
  },
};
