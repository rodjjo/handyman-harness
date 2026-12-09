// The **MCP tab** of the settings modal: the deployment's bridge to external Model Context
// Protocol servers. It is global (one declaration set serves every session), which is why it lives
// with the rest of the deployment-wide configuration rather than in the per-session panel.
//
// An MCP server is an external process or service that publishes tools. The harness connects
// to it, and every tool it publishes becomes a native tool (`mcp__<serverName>__<toolName>`)
// the model can call like any other — so this tab is the operator's half of that bargain:
//
//   * every declared server is listed with a **status pill** (connected, connecting,
//     reconnecting, failed, disabled) and the reason when it is not connected, so a server
//     that is down is visible instead of silently missing tools;
//   * its **bridged tools** are listed under it with the name the model sees, so it is obvious
//     what a server actually contributed;
//   * the actions are the ones an operator needs: enable/disable, Reconnect, Refresh (re-list
//     a server's tools without restarting it), Edit and Delete;
//   * a declaration the runtime cannot use is shown with the field to fix rather than being
//     hidden — the neighbouring servers keep working either way.
//
// All state is the client's: every mutation answers with the whole bridge, so the panel renders
// the backend's truth after each action and can never drift from it. The panel also *loads* it:
// opening the tab reads `/api/mcp`, and while a server is still coming up it re-reads on a slow
// tick — a mutation answers with the state at that instant, so a tab that stored that answer and
// never looked again would sit on "connecting" after the bridge had already connected.

import { useEffect, useState } from 'react';
import { useConfirmation } from './ConfirmDialog.jsx';
import McpServerModal from './McpServerModal.jsx';
import { useStore } from './hooks.js';

/// The status pill's label and tone for one state.
const STATE = {
  ready: { label: 'connected', tone: 'ok' },
  connecting: { label: 'connecting', tone: 'busy' },
  reconnecting: { label: 'reconnecting', tone: 'busy' },
  failed: { label: 'failed', tone: 'bad' },
  disabled: { label: 'disabled', tone: 'off' },
};

/// One declared server, described in the operator's terms.
function endpoint(config) {
  return config.transport === 'stdio'
    ? [config.command, ...(config.args ?? [])].filter(Boolean).join(' ')
    : (config.url ?? '');
}

/// The *declaration* half of a server view.
///
/// The API flattens the declaration into the view (so the tab renders one object), and the
/// editor must send back only the declaration: the status fields are the runtime's to own.
function declarationOf(server) {
  return {
    id: server.id,
    serverName: server.serverName,
    enabled: server.enabled,
    transport: server.transport,
    command: server.command,
    args: server.args ?? [],
    cwd: server.cwd,
    env: server.env ?? {},
    url: server.url,
    headers: server.headers ?? {},
    toolCallTimeoutMs: server.toolCallTimeoutMs,
    failOnStartupError: server.failOnStartupError ?? false,
    reconnect: server.reconnect,
  };
}

/// How often the bridge is re-read while a server is connecting or reconnecting: fine enough that a
/// status pill converges while the operator watches it, coarse enough to be free.
const MCP_POLL_MS = 1000;

export default function McpPanel({ client: clientProp }) {
  const client = useStore(clientProp);
  const bridge = client?.getMcp?.() ?? { servers: [], issues: [], enabled: 0, connected: 0, tools: 0 };
  const servers = Array.isArray(bridge.servers) ? bridge.servers : [];
  const issues = Array.isArray(bridge.issues) ? bridge.issues : [];

  // Opening the tab reads the bridge, so it never shows a snapshot taken at page load.
  useEffect(() => {
    client?.loadMcp?.()?.catch?.(() => {});
  }, [client]);

  // Keep it fresh **while something is still coming up** (see the note above). Polling stops as
  // soon as every server has settled, so an idle deployment makes no requests.
  const starting = servers.some((server) => server.state === 'connecting' || server.state === 'reconnecting');
  useEffect(() => {
    if (!starting) return undefined;
    const timer = setInterval(() => {
      client?.loadMcp?.()?.catch?.(() => {});
    }, MCP_POLL_MS);
    return () => clearInterval(timer);
  }, [client, starting]);

  // The declaration being edited (`null` when the modal is closed), with the gesture that
  // opened it — the editor labels itself and its submit button from that.
  const [editor, setEditor] = useState(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState('');
  const { confirm, dialog: confirmDialog } = useConfirmation();

  // Every mutation answers with the new bridge; a failure answers with the sentence to show.
  const apply = async (result) => {
    const res = await result;
    setError(res && res.status === 'error' ? res.error || 'The MCP bridge could not be changed.' : '');
    return res;
  };

  // A one-off action (reconnect, refresh) is marked busy while it runs, so a slow process
  // launch cannot be mistaken for a dead button.
  const run = async (key, action) => {
    setBusy(key);
    await apply(action);
    setBusy('');
  };

  const toggle = (server) => run(`${server.id}:toggle`, client.setMcpEnabled(server.id, !server.enabled));

  const remove = async (server) => {
    const ok = await confirm({
      title: `Delete MCP server '${server.id}'?`,
      message: 'The declaration is removed and the server is disconnected. Its tools stop being available to the model.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    await run(`${server.id}:delete`, client.deleteMcpServer(server.id));
  };

  const save = async (config) => {
    const res = await apply(client.saveMcpServer(config));
    return res;
  };

  const blank = {
    id: '',
    serverName: '',
    enabled: true,
    transport: 'stdio',
    command: '',
    args: [],
    cwd: '',
    env: {},
    url: '',
    headers: {},
    toolCallTimeoutMs: 60000,
    failOnStartupError: false,
    reconnect: { enabled: true, initialDelayMs: 500, maxDelayMs: 30000, maxAttempts: 10 },
  };

  return (
    <section className="mcp" aria-label="MCP servers">
      {confirmDialog}

      <div className="mcp__toolbar">
        <h3 className="mcp__title">MCP servers</h3>
        <span className="mcp__count" title="Connected servers and the tools they bridge">
          {bridge.connected ?? 0} connected · {bridge.tools ?? 0} tools
        </span>
        <button type="button" className="mcp__new" onClick={() => setEditor({ config: blank, editing: false })}>
          + Add server
        </button>
      </div>

      {error ? <p className="mcp__error" role="alert">{error}</p> : null}

      {/* A declaration the runtime cannot use: the whole set is still governed, so the tab says
          which entry to fix instead of failing the others with it. */}
      {issues.length > 0 ? (
        <ul className="mcp__issues">
          {issues.map((issue) => (
            <li key={`${issue.id}:${issue.field}`} className="mcp__issue">
              <strong>{issue.id || 'mcp-servers.yml'}</strong>
              <span className="mcp__issue-field">{issue.field}</span>
              {issue.message}
            </li>
          ))}
        </ul>
      ) : null}

      {servers.length === 0 ? (
        <p className="mcp__empty">
          No MCP servers are declared. Add one with <strong>+ Add server</strong>: the tools it
          publishes become native tools the model can call.
        </p>
      ) : (
        <ul className="mcp__list">
          {servers.map((server) => {
            const state = STATE[server.state] ?? { label: server.state ?? 'unknown', tone: 'off' };
            const tools = Array.isArray(server.tools) ? server.tools : [];
            return (
              <li key={server.id} className="mcp__card">
                <div className="mcp__card-head">
                  <span className={`mcp__pill mcp__pill--${state.tone}`}>{state.label}</span>
                  <code className="mcp__name">{server.id}</code>
                  <span className="mcp__namespace" title="The prefix every bridged tool name carries">
                    mcp__{server.serverName}__
                  </span>
                  <span className="mcp__spacer" />
                  <span className="mcp__transport">{server.transport}</span>
                </div>

                <code className="mcp__endpoint" title={endpoint(server)}>{endpoint(server)}</code>

                {server.error ? <p className="mcp__state-error">⚠ {server.error}</p> : null}
                {server.state === 'reconnecting' && server.attempts ? (
                  <p className="mcp__attempts">retry {server.attempts} · backoff is exponential up to the configured ceiling</p>
                ) : null}
                {server.serverInfo ? <p className="mcp__meta">{server.serverInfo} · {server.protocolVersion}</p> : null}

                <div className="mcp__tools">
                  {tools.length === 0 ? (
                    <p className="mcp__tools-empty">No tools bridged from this server.</p>
                  ) : (
                    <ul className="mcp__tool-list">
                      {tools.map((tool) => (
                        <li key={tool.name} className="mcp__tool">
                          <code className="mcp__tool-name" title={`The server's own name: ${tool.rawName}`}>
                            {tool.name}
                          </code>
                          <span className="mcp__tool-desc">{tool.description}</span>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>

                <div className="mcp__actions">
                  <button
                    type="button"
                    className="mcp__action"
                    disabled={busy === `${server.id}:toggle`}
                    onClick={() => toggle(server)}
                  >
                    {server.enabled ? 'Disable' : 'Enable'}
                  </button>
                  <button
                    type="button"
                    className="mcp__action"
                    disabled={!server.enabled || busy === `${server.id}:reconnect`}
                    title={server.enabled ? 'Stop and start this server again' : 'Enable it first'}
                    onClick={() => run(`${server.id}:reconnect`, client.reconnectMcpServer(server.id))}
                  >
                    {busy === `${server.id}:reconnect` ? 'Reconnecting…' : 'Reconnect'}
                  </button>
                  <button
                    type="button"
                    className="mcp__action"
                    disabled={server.state !== 'ready' || busy === `${server.id}:refresh`}
                    title={server.state === 'ready' ? 'Re-list this server’s tools' : 'Only a connected server can refresh'}
                    onClick={() => run(`${server.id}:refresh`, client.refreshMcpServer(server.id))}
                  >
                    Refresh
                  </button>
                  <button
                    type="button"
                    className="mcp__action"
                    onClick={() => setEditor({ config: declarationOf(server), editing: true })}
                  >
                    Edit
                  </button>
                  <button type="button" className="mcp__action mcp__action--danger" onClick={() => remove(server)}>
                    Delete
                  </button>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {editor ? (
        <McpServerModal
          initial={editor.config}
          editing={editor.editing}
          onSubmit={save}
          onClose={() => setEditor(null)}
        />
      ) : null}
    </section>
  );
}
