// The skill library (the Notebook Skills tab).
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const skillMethods = {
  // Load the skill library (`GET /api/skills`). The answer is the whole **inventory** (every
  // skill on disk, with its enablement and any warning) plus the **pending** queue of agent
  // proposals. Skills are global — one enablement for every session — so there is no
  // workspace to pass and nothing to keep per workspace. Kept in the store and returned.
  async loadSkills() {
    const body = await this._jsonAny(
      await this.fetch(`${this.baseUrl}/api/skills`, { credentials: 'same-origin' }),
    );
    if (body && body.status === 'ok') {
      this._skills = body;
      this.notify();
    }
    return body;
  },

  // The library as last loaded, or an empty shell so the tab can render before the first
  // load lands (and so a load that failed leaves a usable surface).
  getSkills() {
    return this._skills ?? { skills: [], pending: [], enabled: 0, loaded: false };
  },

  // Create a skill, or save an edit to an existing one (`POST /api/skills`). A rename is
  // expressed by a `previousName` that differs from `name`, which moves the document and
  // carries the enablement across.
  async saveSkill({ name, previousName, description, whenToUse, instructions }) {
    return this._skillMutation(`${this.baseUrl}/api/skills`, {
      method: 'POST',
      body: JSON.stringify({
        name,
        previousName: previousName || null,
        description,
        whenToUse: whenToUse || null,
        instructions,
      }),
    });
  },

  // Forget a skill: the document, and its enablement.
  async deleteSkill(name) {
    return this._skillMutation(`${this.baseUrl}/api/skills/${encodeURIComponent(name)}`, {
      method: 'DELETE',
    });
  },

  // Enable or disable a skill (the tab's toggle). Disabling hides it from every agent's
  // catalog; the document stays on disk.
  async setSkillEnabled(name, enabled) {
    return this._skillMutation(`${this.baseUrl}/api/skills/${encodeURIComponent(name)}/enabled`, {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    });
  },

  // Promote a pending proposal into the library, enabled for every session. `edits` carries
  // whatever the operator changed in the review card; omitted fields keep the proposal's
  // own text.
  async approveSkill(name, { description, whenToUse, instructions } = {}) {
    const edits = {};
    if (description !== undefined) edits.description = description;
    if (whenToUse !== undefined) edits.whenToUse = whenToUse;
    if (instructions !== undefined) edits.instructions = instructions;
    return this._skillMutation(`${this.baseUrl}/api/skills/pending/${encodeURIComponent(name)}/approve`, {
      method: 'POST',
      body: JSON.stringify(edits),
    });
  },

  // Discard a pending proposal without publishing it.
  async rejectSkill(name) {
    return this._skillMutation(`${this.baseUrl}/api/skills/pending/${encodeURIComponent(name)}/reject`, {
      method: 'POST',
      body: JSON.stringify({}),
    });
  },

  // One skills mutation: POST/DELETE with a JSON body, then adopt the answer (every
  // endpoint answers `{ status, skills, pending, enabled }`) so the tab renders the
  // backend's truth rather than a guess about what changed.
  async _skillMutation(url, { method, body }) {
    const res = await this._jsonAny(
      await this.fetch(url, {
        method,
        headers: body ? { 'Content-Type': 'application/json' } : undefined,
        credentials: 'same-origin',
        body,
      }),
    );
    if (res && res.status === 'ok') {
      this._skills = res;
      this.notify();
    }
    return res;
  },
};
