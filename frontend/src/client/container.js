// The container surface: the image catalogue, the registry list, one workspace's
// containers and the Docker admin answer.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

import { sessionState } from './shared.js';
import { workspaceSwitches } from '../fullAccess.js';

export const containerMethods = {
  /**
   * Configure a workspace: its name, whether it has a desktop, or both.
   *
   * A field left out is left as it is, which is what lets the settings dialog send only what the
   * operator changed. The reply carries the configured workspace, so the local list is updated from
   * the backend's answer rather than from what was sent.
   */
  // The harness's image catalogue: what the store holds, for the workspace dialog's image table. Read
  // once and cached, because the table is the same for every workspace and a pull is the only thing
  // that changes it (`loadContainerImages` refreshes it).
  getContainerImages() {
    return this._containerImages || [];
  },

  /// Load the image catalogue from the harness's own API (`GET /api/container-images`).
  async loadContainerImages() {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/container-images`, { credentials: 'same-origin' }),
    );
    this._containerImages = Array.isArray(res?.images) ? res.images : [];
    this.notify();
    return this._containerImages;
  },

  /// The admin endpoint as it was last read, when it has been (`loadContainerAdmin` refreshes it).
  getContainerAdmin() {
    return this._containerAdmin || null;
  },

  /// The registries the deployment can pull from (`GET /api/registries`).
  ///
  /// Deployment-wide, like the providers: a name, a URL and `${VAR}` credentials. The password comes
  /// back as the **reference** that was written, never expanded — the value is in the harness's
  /// environment and has no business in a page.
  async loadRegistries() {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/registries`, { credentials: 'same-origin' }),
    );
    // The list is mapped into this client's camelCase, as every other list is: the page should not have
    // to know which fields the wire spells with underscores.
    this._registries = Array.isArray(res?.registries)
      ? res.registries.map((entry) => ({
          name: entry.name ?? '',
          url: entry.url ?? '',
          username: entry.username ?? '',
          password: entry.password ?? '',
          passwordSet: Boolean(entry.password_set),
          host: entry.host ?? entry.name ?? '',
        }))
      : [];
    this._registriesError = typeof res?.error === 'string' ? res.error : '';
    this.notify();
    return this._registries;
  },

  /// The registries as they were last read.
  getRegistries() {
    return this._registries || [];
  },

  /// Why the last read of the registry list failed, when it did.
  getRegistriesError() {
    return this._registriesError || '';
  },

  /// Add or replace one registry, by name.
  async saveRegistry({ name, url, username, password }) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/registries`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ name, url, username, password }),
      }),
    );
  },

  /// Forget one registry.
  async deleteRegistry(name) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/registries/${encodeURIComponent(name)}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
  },

  /// The containers of one session's workspace (`GET /api/containers?session_id=`).
  ///
  /// **Live**: the harness sweeps every container at shutdown, so what this returns is what exists
  /// right now and nothing else. Read through the session so the backend judges it as that workspace —
  /// the same policy its Docker socket and its agent's tools are held to.
  async loadContainers(sessionId) {
    if (!sessionId) {
      this._containers = [];
      this.notify();
      return this._containers;
    }
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/containers?session_id=${encodeURIComponent(sessionId)}`, {
        credentials: 'same-origin',
      }),
    );
    this._containers = Array.isArray(res?.containers) ? res.containers : [];
    // The backend answers its refusals as `{status: 'error', error: '<sentence>'}` at HTTP 200 — the
    // house shape for this API — and the panel shows the sentence where the list would be.
    this._containersError = typeof res?.error === 'string' ? res.error : '';
    // What **this workspace** may do with containers, from the same answer: the tab offers a control only
    // where the workspace has the grant, and marks an image it may not run.
    this._containerWorkspace = {
      enabled: res?.enabled === true,
      imageAdmin: res?.image_admin === true,
      allowed: new Set(Array.isArray(res?.allowed_images) ? res.allowed_images : []),
    };
    this.notify();
    return this._containers;
  },

  /// The containers as they were last read.
  getContainers() {
    return this._containers || [];
  },

  /// What the session's workspace may do with containers, as the last listing answered it.
  ///
  /// `enabled` is the workspace's `containers` switch, `imageAdmin` the second switch (pull, remove), and
  /// `allowed` the digests it may **run** — which is what marks an image in the store as one it cannot
  /// use. All three come from the backend rather than from a guess at the workspace record, so the tab
  /// and the policy cannot disagree.
  getContainerWorkspace() {
    return this._containerWorkspace || { enabled: false, imageAdmin: false, allowed: new Set() };
  },

  /// Whether one session's workspace has the container feature switched on, for the notebook's tab list.
  ///
  /// Read from the workspace record the sidebar already holds: a tab that cannot do anything should not be
  /// there at all, and the switch is the operator's own answer. The value is the **effective** one: a
  /// full-access workspace has no containers whatever its stored switch says
  /// (`specs/full-access-specs.md` §1.3, §5.2).
  containersEnabledForSession(sessionId) {
    return this.workspaceSwitchesForSession(sessionId).containers;
  },

  /// Why the last listing could not be read, when it could not.
  getContainersError() {
    return this._containersError || '';
  },

  /// Stop (or kill) one container of a session's workspace.
  async stopContainer(sessionId, id, { force = false } = {}) {
    const action = force ? 'kill' : 'stop';
    return this._json(
      await this.fetch(
        `${this.baseUrl}/api/containers/${encodeURIComponent(id)}/${action}?session_id=${encodeURIComponent(sessionId)}`,
        { method: 'POST', credentials: 'same-origin', headers: { 'content-type': 'application/json' }, body: '{}' },
      ),
    );
  },

  /// Remove one container. Its volumes go only when the operator says so.
  async removeContainer(sessionId, id, { volumes = false } = {}) {
    const query = `session_id=${encodeURIComponent(sessionId)}${volumes ? '&volumes=1' : ''}`;
    return this._json(
      await this.fetch(`${this.baseUrl}/api/containers/${encodeURIComponent(id)}?${query}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
  },

  /// One container's log, as the container wrote it.
  async loadContainerLogs(sessionId, id, { tail } = {}) {
    const tailQuery = Number.isFinite(tail) && tail > 0 ? `&tail=${tail}` : '';
    const res = await this._json(
      await this.fetch(
        `${this.baseUrl}/api/containers/${encodeURIComponent(id)}/logs?session_id=${encodeURIComponent(sessionId)}${tailQuery}`,
        { credentials: 'same-origin' },
      ),
    );
    return { logs: typeof res?.logs === 'string' ? res.logs : '', error: typeof res?.error === 'string' ? res.error : '' };
  },

  /// Pull an image into the harness's store, as this workspace (`POST /api/container-images/pull`).
  ///
  /// The workspace must be an **image administrator** (§7.4): the switch is the operator's, and the
  /// backend refuses with a sentence naming it otherwise.
  async pullContainerImage(sessionId, image) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/container-images/pull`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session_id: sessionId, image }),
      }),
    );
  },

  /// Remove an image from the store, as this workspace (an image administrator's verb).
  async removeContainerImage(sessionId, digest) {
    return this._json(
      await this.fetch(
        `${this.baseUrl}/api/container-images/${encodeURIComponent(digest)}?session_id=${encodeURIComponent(sessionId)}`,
        { method: 'DELETE', credentials: 'same-origin' },
      ),
    );
  },

  /// How to point a `docker` client at this deployment (`GET /api/container-admin`).
  ///
  /// The harness serves the admin port only when the operator asked for one (`--docker-port`,
  /// `specs/feature-sandboxed-containers.md` §6.1), so `{ enabled: false }` is an answer rather than an
  /// error: the dialog says the surface is off instead of showing a context line that could not connect.
  async loadContainerAdmin() {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/container-admin`, { credentials: 'same-origin' }),
    );
    this._containerAdmin = res && typeof res === 'object' ? res : { enabled: false };
    this.notify();
    return this._containerAdmin;
  },

  /// Where a workspace's own Docker socket is, and the `DOCKER_HOST` a command inside its sandbox
  /// reaches it by (`GET /api/workspaces/{id}/container-socket`).
  async loadWorkspaceContainerSocket(id) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${encodeURIComponent(id)}/container-socket`, {
        credentials: 'same-origin',
      }),
    );
    return res && typeof res === 'object' ? res : { enabled: false, status: 'error' };
  },

  /// Start (or reuse) a workspace's real BuildKit builder (`POST /api/workspaces/{id}/buildkit`).
  ///
  /// A **Build** act, so the backend checks the workspace's `containers` and `image_admin` switches
  /// before a process starts and refuses with a sentence otherwise. The answer carries the
  /// `docker buildx create --driver remote unix://…` line the operator pastes.
  async startWorkspaceBuildKit(id) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${encodeURIComponent(id)}/buildkit`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: '{}',
      }),
    );
  },

  /// Stop a workspace's BuildKit daemon, keeping its cache for the next start
  /// (`DELETE /api/workspaces/{id}/buildkit`).
  async stopWorkspaceBuildKit(id) {
    return this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${encodeURIComponent(id)}/buildkit`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
  },

  /// Prune a workspace's BuildKit cache (`POST /api/workspaces/{id}/buildkit/prune`), the BuildKit
  /// counterpart of `build prune`. `keepStorage` is a byte floor to keep.
  async pruneWorkspaceBuildKit(id, { keepStorage } = {}) {
    const query = Number.isFinite(keepStorage) && keepStorage > 0 ? `?keep_storage=${keepStorage}` : '';
    return this._json(
      await this.fetch(`${this.baseUrl}/api/workspaces/${encodeURIComponent(id)}/buildkit/prune${query}`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: '{}',
      }),
    );
  },
};
