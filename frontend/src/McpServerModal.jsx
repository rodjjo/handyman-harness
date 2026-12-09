// The MCP server editor.
//
// It edits one *declaration* — the entry that lives in `mcp-servers.yml` — so the fields are the
// declaration's, in the same shape the API exchanges: identity (`id`, `serverName`), transport
// and its endpoint, the environment/headers, the tool-call deadline, and the reconnect policy.
//
// Two deliberate habits, because this form writes a file an operator may also hand-edit:
//
//   * **Lists and maps are text.** `args` is one argument per line and `env`/`headers` are
//     `KEY=VALUE` lines, so an argument containing spaces or a value containing `=` survives the
//     round trip without the operator learning a quoting dialect; blank lines are ignored.
//   * **The backend is the authority.** The obvious mistakes are caught here (a missing id or
//     command), but the name rules, the transport rules, the timeout sanity and the *set-wide*
//     rules (two servers sharing a namespace) come back as the backend's sentence, and the modal
//     stays open on what was typed so it can be fixed.

import { useEffect, useState } from 'react';

/// `KEY=VALUE` lines → an object (blank lines ignored; the first `=` splits).
export function linesToMap(text) {
  const out = {};
  for (const raw of String(text ?? '').split('\n')) {
    const line = raw.trim();
    if (!line) continue;
    const at = line.indexOf('=');
    if (at === -1) {
      out[line] = '';
      continue;
    }
    out[line.slice(0, at).trim()] = line.slice(at + 1).trim();
  }
  return out;
}

/// An object → `KEY=VALUE` lines.
export function mapToLines(map) {
  return Object.entries(map ?? {})
    .map(([key, value]) => `${key}=${value}`)
    .join('\n');
}

/// A list rendered as one entry per line.
export function listToLines(list) {
  return (Array.isArray(list) ? list : []).join('\n');
}

/// One entry per line → a list, dropping blank lines.
export function linesToList(text) {
  return String(text ?? '')
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
}

const TRANSPORTS = [
  { id: 'stdio', label: 'stdio (a local process)' },
  { id: 'streamable-http', label: 'streamable-http (a remote endpoint)' },
];

/// `editing` is explicit rather than inferred from `initial.id`: an *add* form may legitimately
/// carry an id (the operator typed one before changing their mind), and the panel knows which
/// gesture opened the modal.
export default function McpServerModal({ initial = {}, editing = true, onSubmit, onClose }) {
  const [id, setId] = useState(initial.id ?? '');
  const [serverName, setServerName] = useState(initial.serverName ?? '');
  const [transport, setTransport] = useState(initial.transport || 'stdio');
  const [command, setCommand] = useState(initial.command ?? '');
  const [args, setArgs] = useState(listToLines(initial.args));
  const [cwd, setCwd] = useState(initial.cwd ?? '');
  const [env, setEnv] = useState(mapToLines(initial.env));
  const [url, setUrl] = useState(initial.url ?? '');
  const [headers, setHeaders] = useState(mapToLines(initial.headers));
  const [timeoutMs, setTimeoutMs] = useState(String(initial.toolCallTimeoutMs ?? 60000));
  const [failOnStartupError, setFailOnStartupError] = useState(Boolean(initial.failOnStartupError));
  const [reconnect, setReconnect] = useState({
    enabled: initial.reconnect?.enabled ?? true,
    initialDelayMs: String(initial.reconnect?.initialDelayMs ?? 500),
    maxDelayMs: String(initial.reconnect?.maxDelayMs ?? 30000),
    maxAttempts: String(initial.reconnect?.maxAttempts ?? 10),
  });
  const [advanced, setAdvanced] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape' && !busy) onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const submit = async (event) => {
    event.preventDefault();
    if (busy) return;
    const trimmedId = id.trim();
    const trimmedName = serverName.trim();
    if (!trimmedId) return setError('A server needs an id.');
    if (!trimmedName) return setError('A serverName is required: it namespaces the server’s tools.');
    if (transport === 'stdio' && !command.trim()) return setError('A stdio server needs a command.');
    if (transport === 'streamable-http' && !url.trim()) return setError('A streamable-http server needs a url.');

    const config = {
      id: trimmedId,
      serverName: trimmedName,
      enabled: initial.enabled ?? true,
      transport,
      args: linesToList(args),
      env: linesToMap(env),
      headers: linesToMap(headers),
      toolCallTimeoutMs: Number(timeoutMs) || 0,
      failOnStartupError,
      reconnect: {
        enabled: reconnect.enabled,
        initialDelayMs: Number(reconnect.initialDelayMs) || 0,
        maxDelayMs: Number(reconnect.maxDelayMs) || 0,
        maxAttempts: Number(reconnect.maxAttempts) || 0,
      },
    };
    if (command.trim()) config.command = command.trim();
    if (cwd.trim()) config.cwd = cwd.trim();
    if (url.trim()) config.url = url.trim();

    setBusy(true);
    setError('');
    const res = await onSubmit(config);
    setBusy(false);
    if (res && res.status === 'ok') {
      onClose();
      return;
    }
    setError(res?.error || 'The server declaration could not be saved.');
  };

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label={editing ? 'Edit MCP server' : 'Add MCP server'}>
      <form className="modal modal--mcp" onSubmit={submit}>
        <header className="modal__header">
          <h2 className="modal__title">{editing ? 'Edit MCP server' : 'Add MCP server'}</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        <div className="modal__body modal__body--mcp">
          <label className="modal__label" htmlFor="mcp-id">Id</label>
          <input
            id="mcp-id"
            className="modal__input"
            value={id}
            placeholder="github-tools"
            spellCheck={false}
            onChange={(e) => setId(e.target.value)}
          />
          <p className="mcp__hint">The entry’s identity: what the API and this tab address it by.</p>

          <label className="modal__label" htmlFor="mcp-name">Server name (namespace)</label>
          <input
            id="mcp-name"
            className="modal__input"
            value={serverName}
            placeholder="github"
            spellCheck={false}
            onChange={(e) => setServerName(e.target.value)}
          />
          <p className="mcp__hint">
            Prefixes every tool this server publishes: <code>mcp__{serverName || 'server'}__tool</code>. Letters,
            digits, <code>_</code> and <code>-</code>; at most 32 characters.
          </p>

          <label className="modal__label" htmlFor="mcp-transport">Transport</label>
          <select
            id="mcp-transport"
            className="modal__input"
            value={transport}
            onChange={(e) => setTransport(e.target.value)}
          >
            {TRANSPORTS.map((entry) => (
              <option key={entry.id} value={entry.id}>{entry.label}</option>
            ))}
          </select>

          {transport === 'stdio' ? (
            <>
              <label className="modal__label" htmlFor="mcp-command">Command</label>
              <input
                id="mcp-command"
                className="modal__input"
                value={command}
                placeholder="npx"
                spellCheck={false}
                onChange={(e) => setCommand(e.target.value)}
              />
              <p className="mcp__hint">Run directly — never through a shell — so a configured argument cannot become a command.</p>

              <label className="modal__label" htmlFor="mcp-args">Arguments (one per line)</label>
              <textarea
                id="mcp-args"
                className="modal__input mcp__textarea mcp__textarea--short"
                value={args}
                rows={3}
                placeholder={'-y\n@modelcontextprotocol/server-github'}
                spellCheck={false}
                onChange={(e) => setArgs(e.target.value)}
              />

              <label className="modal__label" htmlFor="mcp-cwd">Working directory (optional)</label>
              <input
                id="mcp-cwd"
                className="modal__input"
                value={cwd}
                placeholder="the harness’s own directory"
                spellCheck={false}
                onChange={(e) => setCwd(e.target.value)}
              />

              <label className="modal__label" htmlFor="mcp-env">Environment (KEY=VALUE per line)</label>
              <textarea
                id="mcp-env"
                className="modal__input mcp__textarea mcp__textarea--short"
                value={env}
                rows={3}
                placeholder={'GITHUB_TOKEN=${GITHUB_TOKEN}'}
                spellCheck={false}
                onChange={(e) => setEnv(e.target.value)}
              />
              <p className="mcp__hint">
                The child inherits only a baseline (<code>PATH</code>, <code>HOME</code>, <code>TMPDIR</code>,{' '}
                <code>SHELL</code>, <code>USER</code>) plus these. <code>${'{VAR}'}</code> is read from the harness’s
                environment at connect time, so a token need not be written to disk.
              </p>
            </>
          ) : (
            <>
              <label className="modal__label" htmlFor="mcp-url">URL</label>
              <input
                id="mcp-url"
                className="modal__input"
                value={url}
                placeholder="http://127.0.0.1:4000/mcp"
                spellCheck={false}
                onChange={(e) => setUrl(e.target.value)}
              />

              <label className="modal__label" htmlFor="mcp-headers">Headers (KEY=VALUE per line)</label>
              <textarea
                id="mcp-headers"
                className="modal__input mcp__textarea mcp__textarea--short"
                value={headers}
                rows={3}
                placeholder={'Authorization=Bearer ${DB_SERVICE_KEY}'}
                spellCheck={false}
                onChange={(e) => setHeaders(e.target.value)}
              />
              <p className="mcp__hint">
                Sent with every request. They never reach the model, the transcript or the browser’s telemetry.
              </p>
            </>
          )}

          <label className="modal__label" htmlFor="mcp-timeout">Tool call timeout (ms)</label>
          <input
            id="mcp-timeout"
            className="modal__input"
            value={timeoutMs}
            inputMode="numeric"
            onChange={(e) => setTimeoutMs(e.target.value)}
          />
          <p className="mcp__hint">A call that outlives it is cancelled and reported to the model.</p>

          <label className="mcp__check">
            <input
              type="checkbox"
              id="mcp-fail"
              checked={failOnStartupError}
              onChange={(e) => setFailOnStartupError(e.target.checked)}
            />
            Fail harness startup if this server cannot connect
          </label>

          <button type="button" className="mcp__advanced" onClick={() => setAdvanced((open) => !open)}>
            {advanced ? 'Hide' : 'Show'} reconnect policy
          </button>
          {advanced ? (
            <div className="mcp__reconnect">
              <label className="mcp__check">
                <input
                  type="checkbox"
                  checked={reconnect.enabled}
                  onChange={(e) => setReconnect({ ...reconnect, enabled: e.target.checked })}
                />
                Reconnect automatically when the connection drops
              </label>
              <div className="mcp__reconnect-row">
                <label className="mcp__small" htmlFor="mcp-delay">First delay (ms)</label>
                <input
                  id="mcp-delay"
                  className="modal__input"
                  value={reconnect.initialDelayMs}
                  inputMode="numeric"
                  onChange={(e) => setReconnect({ ...reconnect, initialDelayMs: e.target.value })}
                />
                <label className="mcp__small" htmlFor="mcp-max-delay">Max delay (ms)</label>
                <input
                  id="mcp-max-delay"
                  className="modal__input"
                  value={reconnect.maxDelayMs}
                  inputMode="numeric"
                  onChange={(e) => setReconnect({ ...reconnect, maxDelayMs: e.target.value })}
                />
                <label className="mcp__small" htmlFor="mcp-attempts">Max attempts</label>
                <input
                  id="mcp-attempts"
                  className="modal__input"
                  value={reconnect.maxAttempts}
                  inputMode="numeric"
                  onChange={(e) => setReconnect({ ...reconnect, maxAttempts: e.target.value })}
                />
              </div>
              <p className="mcp__hint">
                The backoff doubles from the first delay to the maximum, and after that many consecutive failures the
                server is given up on and its tools are withdrawn.
              </p>
            </div>
          ) : null}

          {error ? <p className="modal__error" role="alert">{error}</p> : null}
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onClose}>Cancel</button>
          <button type="submit" className="modal__create" disabled={busy}>
            {busy ? 'Saving…' : editing ? 'Save server' : 'Add server'}
          </button>
        </footer>
      </form>
    </div>
  );
}
