// The provider surface: the declared providers, their advertised models and the saved
// per-model settings.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

import { routeKey } from './shared.js';

export const providerMethods = {
  // Load the provider registry from `GET /api/providers`: every declared provider (its base URL,
  // whether it has a key, and the models it currently advertises) plus the operator's saved
  // per-model settings (`models-settings.yml`). A saved context size wins over an advertised one,
  // because it exists precisely to fill in or override what the provider omits. The backend caches
  // each provider read, so this is cheap to call often; pass `{ refresh: true }` to force a fresh
  // provider read (the settings modal's Refresh). Best-effort: returns `null` when the endpoint is
  // unreachable, in which case the session snapshot's `context_length` is used instead.
  async loadProviders({ refresh = false } = {}) {
    let res;
    try {
      const url = `${this.baseUrl}/api/providers${refresh ? '?refresh=1' : ''}`;
      res = await this._json(await this.fetch(url, { credentials: 'same-origin' }));
    } catch {
      return null;
    }
    this._providers = res && Array.isArray(res.providers) ? res.providers : [];
    this._modelSettings = res && Array.isArray(res.saved) ? res.saved : [];

    // Per-route maps: (**provider**, model) is the key, because two providers may serve a model
    // with the same id and their settings need not agree.
    const byRoute = {};
    const visionByRoute = {};
    for (const provider of this._providers) {
      for (const m of provider.models || []) {
        if (!m || !m.id) continue;
        const ctx = m.context_length ?? m.max_model_len;
        if (ctx) byRoute[routeKey(provider.id, m.id)] = Number(ctx);
      }
    }
    for (const m of this._modelSettings) {
      if (!m || !m.provider || !m.id) continue;
      if (m.context_length) byRoute[routeKey(m.provider, m.id)] = Number(m.context_length);
      if (typeof m.vision === 'boolean') visionByRoute[routeKey(m.provider, m.id)] = m.vision;
    }
    this._contextByRoute = byRoute;
    this._visionByRoute = visionByRoute;

    this.notify();
    return this._providers;
  },

  // Every declared provider, each with the models it offers merged over the operator's saved
  // settings. This is what the picker renders as one group per provider.
  getProviders() {
    const saved = this._modelSettings || [];
    return (this._providers || []).map((p) => {
      const byId = new Map();
      for (const m of p.models || []) {
        if (m && m.id) {
          byId.set(m.id, { id: m.id, contextLength: m.context_length ?? null, vision: null, advertised: true, saved: false });
        }
      }
      for (const m of saved) {
        if (!m || m.provider !== p.id || !m.id) continue;
        const entry = byId.get(m.id) || { id: m.id, contextLength: null, vision: null, advertised: false, saved: false };
        entry.saved = true;
        if (m.context_length) entry.contextLength = m.context_length;
        if (typeof m.vision === 'boolean') entry.vision = m.vision;
        byId.set(m.id, entry);
      }
      return {
        id: p.id,
        name: p.name ?? '',
        label: p.label || p.name || p.id,
        baseUrl: p.base_url ?? '',
        apiKey: p.api_key ?? null,
        hasApiKey: Boolean(p.has_api_key),
        models: [...byId.values()],
      };
    });
  },

  // The provider with `id`, or `null`.
  getProvider(id) {
    return this.getProviders().find((p) => p.id === id) || null;
  },

  // The context window (tokens) for one (**provider**, model); `null` when unknown, so the caller
  // falls back to the session snapshot.
  getContextLength(provider, modelId) {
    const len = this._contextByRoute && this._contextByRoute[routeKey(provider, modelId)];
    return len > 0 ? len : null;
  },

  // Whether the operator declared a route vision-capable; `null` when unset.
  getModelVision(provider, modelId) {
    const v = this._visionByRoute && this._visionByRoute[routeKey(provider, modelId)];
    return typeof v === 'boolean' ? v : null;
  },

  // The saved settings entry for (**provider**, model), or `null`.
  getModelSetting(provider, modelId) {
    return (this._modelSettings || []).find((m) => m && m.provider === provider && m.id === modelId) || null;
  },

  // Save (insert or replace) one model's settings on one provider, and refresh the registry.
  async saveModelSetting({ provider, id, contextLength, vision }) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/models`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ provider, id, context_length: contextLength ?? null, vision: vision ?? null }),
      }),
    );
    if (res && res.status === 'ok') await this.loadProviders();
    return res;
  },

  // Drop one model's saved settings and refresh the registry.
  async deleteModelSetting(provider, id) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/models/${encodeURIComponent(provider)}/${encodeURIComponent(id)}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
    if (res && res.status === 'ok') await this.loadProviders();
    return res;
  },

  // Declare (or edit) one provider. The key is a `${ENV_VAR}` reference or empty — the server
  // refuses a literal secret — and the reply never carries a value.
  async saveProvider({ id, name = '', baseUrl, apiKey = '' }) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/providers`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ id, name, base_url: baseUrl, api_key: apiKey }),
      }),
    );
    if (res && res.status === 'ok') await this.loadProviders();
    return res;
  },

  // Remove a provider and the model settings that named it.
  async deleteProvider(id) {
    const res = await this._json(
      await this.fetch(`${this.baseUrl}/api/providers/${encodeURIComponent(id)}`, {
        method: 'DELETE',
        credentials: 'same-origin',
      }),
    );
    if (res && res.status === 'ok') await this.loadProviders();
    return res;
  },
};
