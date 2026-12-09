// The MCP bridge (the Notebook MCP tab).
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const mcpMethods = {
  // Load the bridge (`GET /api/mcp`): every declared server with its runtime status and the
  // tools it has bridged, plus the declarations the runtime cannot use. The library of MCP
  // servers belongs to the deployment, so — like skills — there is no session or workspace to
  // pass and nothing to keep per session. Kept in the store and returned.
  async loadMcp() {
    const body = await this._jsonAny(await this.fetch(`${this.baseUrl}/api/mcp`, { credentials: 'same-origin' }));
    if (body && body.status === 'ok' && body.mcp) {
      this._mcp = body.mcp;
      this.notify();
    }
    return body;
  },

  // The bridge as last loaded, or an empty shell so the tab can render before the first load
  // lands (and so a failed load leaves a usable surface).
  getMcp() {
    return this._mcp ?? { servers: [], issues: [], enabled: 0, connected: 0, tools: 0, loaded: false };
  },

  // Declare a server, or save an edit to one (`POST /api/mcp`). The body is the declaration
  // exactly as the editor holds it; the backend validates it as an entry *and* as a set, and
  // refuses an ambiguous set before writing anything.
  async saveMcpServer(config) {
    return this._mcpMutation(`${this.baseUrl}/api/mcp`, { method: 'POST', body: JSON.stringify(config) });
  },

  // Forget a declaration (and stop its server).
  async deleteMcpServer(id) {
    return this._mcpMutation(`${this.baseUrl}/api/mcp/${encodeURIComponent(id)}`, { method: 'DELETE' });
  },

  // Switch one server on or off.
  async setMcpEnabled(id, enabled) {
    return this._mcpMutation(`${this.baseUrl}/api/mcp/${encodeURIComponent(id)}/enabled`, {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    });
  },

  // Restart one server (its process is relaunched, or its socket re-dialled).
  async reconnectMcpServer(id) {
    return this._mcpMutation(`${this.baseUrl}/api/mcp/${encodeURIComponent(id)}/reconnect`, {
      method: 'POST',
      body: JSON.stringify({}),
    });
  },

  // Ask one server to re-list its tools without restarting it.
  async refreshMcpServer(id) {
    return this._mcpMutation(`${this.baseUrl}/api/mcp/${encodeURIComponent(id)}/refresh`, {
      method: 'POST',
      body: JSON.stringify({}),
    });
  },

  // One MCP mutation: POST/DELETE with a JSON body, then adopt the answer (every endpoint
  // answers `{ status, mcp }`) so the tab renders the backend's truth rather than a guess
  // about what changed.
  async _mcpMutation(url, { method, body }) {
    const res = await this._jsonAny(
      await this.fetch(url, {
        method,
        headers: body ? { 'Content-Type': 'application/json' } : undefined,
        credentials: 'same-origin',
        body,
      }),
    );
    if (res && res.status === 'ok' && res.mcp) {
      this._mcp = res.mcp;
      this.notify();
    }
    return res;
  },
};
