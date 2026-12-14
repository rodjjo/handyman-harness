import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, within, waitFor, act } from '@testing-library/react';
import ModelSettingsModal from '../src/ModelSettingsModal.jsx';
import McpPanel from '../src/McpPanel.jsx';
import McpServerModal, { linesToMap, mapToLines, linesToList, listToLines } from '../src/McpServerModal.jsx';
import MessageItem from '../src/MessageItem.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The MCP capability's browser half.
 *
 * - The REST methods are asserted against a real `HarnessClient` with a `fetchImpl` mock: the
 *   exact request shapes (URL, method, body) and the store. One test pins the behaviour a silent
 *   client would hide — a rejected declaration answers `400 { status: 'error', error }`, and that
 *   sentence has to reach the operator.
 * - The panel is reached the way an operator reaches it: the **MCP tab of the settings modal**
 *   (the bridge is deployment-wide configuration, so it lives with the other global settings, not
 *   in the per-session notebook panel). The panel itself loads the bridge when it opens.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

// A failed assertion must not leave a rendered tree behind for the next test.
afterEach(() => cleanup());

/// One server as `GET /api/mcp` serializes it (the declaration flattened, plus its status).
function server(partial = {}) {
  return {
    id: 'github-tools',
    serverName: 'github',
    enabled: true,
    transport: 'stdio',
    command: 'npx',
    args: ['-y', '@modelcontextprotocol/server-github'],
    env: { GITHUB_TOKEN: '${GITHUB_TOKEN}' },
    headers: {},
    toolCallTimeoutMs: 60000,
    failOnStartupError: false,
    reconnect: { enabled: true, initialDelayMs: 500, maxDelayMs: 30000, maxAttempts: 10 },
    state: 'ready',
    error: null,
    protocolVersion: '2024-11-05',
    serverInfo: 'github-server 1.2.3',
    attempts: 0,
    tools: [
      { name: 'mcp__github__search', rawName: 'search', description: 'Search issues and pull requests.' },
      { name: 'mcp__github__create_issue', rawName: 'create_issue', description: 'Create an issue.' },
    ],
    ...partial,
  };
}

/// A real client whose fetch always answers a well-formed bridge view.
function mcpClient({ servers = [], issues = [], handler } = {}) {
  const calls = [];
  const body = {
    status: 'ok',
    mcp: {
      servers,
      issues,
      enabled: servers.filter((entry) => entry.enabled).length,
      connected: servers.filter((entry) => entry.state === 'ready').length,
      tools: servers.reduce((total, entry) => total + (entry.tools?.length ?? 0), 0),
    },
  };
  const client = new HarnessClient({
    fetchImpl: async (url, opts = {}) => {
      calls.push({ url, opts });
      if (handler) return handler(url, opts, { servers, issues, body });
      return { ok: true, json: async () => body };
    },
    WebSocketImpl: noopWebSocket,
  });
  return { client, calls };
}

/// Open the settings modal's MCP tab: the real path to the panel.
function renderTab(client) {
  render(<ModelSettingsModal client={client} onClose={() => {}} />);
  fireEvent.click(screen.getByRole('tab', { name: 'MCP' }));
  return screen.getByRole('region', { name: 'MCP servers' });
}

// --- HarnessClient MCP methods ------------------------------------------------

describe('HarnessClient MCP methods', () => {
  it('loadMcp fetches the bridge and stores it', async () => {
    const { client, calls } = mcpClient({ servers: [server()] });
    const body = await client.loadMcp();
    expect(calls[0].url).toBe('/api/mcp');
    expect(body.mcp.servers).toHaveLength(1);
    expect(client.getMcp().servers[0].id).toBe('github-tools');
    expect(client.getMcp().connected).toBe(1);
    expect(client.getMcp().tools).toBe(2);
  });

  it('saveMcpServer posts the declaration the editor holds', async () => {
    const { client, calls } = mcpClient();
    await client.saveMcpServer({
      id: 'github-tools',
      serverName: 'github',
      transport: 'stdio',
      command: 'npx',
      args: ['-y', '@modelcontextprotocol/server-github'],
      env: { GITHUB_TOKEN: '${GITHUB_TOKEN}' },
      toolCallTimeoutMs: 60000,
      reconnect: { enabled: true, initialDelayMs: 500, maxDelayMs: 30000, maxAttempts: 10 },
    });
    expect(calls[0].url).toBe('/api/mcp');
    expect(calls[0].opts.method).toBe('POST');
    const sent = JSON.parse(calls[0].opts.body);
    expect(sent.serverName).toBe('github');
    expect(sent.args).toEqual(['-y', '@modelcontextprotocol/server-github']);
    expect(sent.env.GITHUB_TOKEN).toBe('${GITHUB_TOKEN}');
  });

  it('the per-server actions address the server by id', async () => {
    const { client, calls } = mcpClient();
    await client.setMcpEnabled('github-tools', false);
    await client.reconnectMcpServer('github-tools');
    await client.refreshMcpServer('github-tools');
    await client.deleteMcpServer('github-tools');
    expect(calls[0].url).toBe('/api/mcp/github-tools/enabled');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ enabled: false });
    expect(calls[1].url).toBe('/api/mcp/github-tools/reconnect');
    expect(calls[2].url).toBe('/api/mcp/github-tools/refresh');
    expect(calls[3].url).toBe('/api/mcp/github-tools');
    expect(calls[3].opts.method).toBe('DELETE');
  });

  it('surfaces a rejected declaration: the 400 body reaches the caller', async () => {
    // Regression guard: `_json` returns null on a non-ok status, so a rejected edit would look
    // like a successful save with no body. The MCP API answers 400 with the sentence to show.
    const { client } = mcpClient({
      handler: async () => ({
        ok: false,
        status: 400,
        json: async () => ({ status: 'error', code: 'MCP_CONFIG', error: "serverName: duplicate serverName 'github'" }),
      }),
    });
    const res = await client.saveMcpServer({ id: 'two', serverName: 'github', transport: 'stdio', command: 'x' });
    expect(res.status).toBe('error');
    expect(res.code).toBe('MCP_CONFIG');
    expect(res.error).toContain('duplicate serverName');
    // A failed mutation must not overwrite the bridge the tab is rendering.
    expect(client.getMcp().servers).toEqual([]);
  });
});

// --- the panel -----------------------------------------------------------------

describe('McpPanel — the bridge surface', () => {
  it('lists a connected server with its status pill, endpoint and bridged tools', async () => {
    const { client } = mcpClient({ servers: [server()] });
    renderTab(client);

    await screen.findByText('github-tools');
    expect(screen.getByText('connected')).toBeInTheDocument();
    expect(screen.getByText('mcp__github__')).toBeInTheDocument();
    expect(screen.getByText(/npx -y @modelcontextprotocol\/server-github/)).toBeInTheDocument();
    // The tools are listed under the name the *model* calls, with the server's own name in the
    // tooltip, so what a server contributed is unmistakable.
    expect(screen.getByText('mcp__github__search')).toBeInTheDocument();
    expect(screen.getByText('Search issues and pull requests.')).toBeInTheDocument();
    expect(screen.getByText(/github-server 1\.2\.3/)).toBeInTheDocument();
  });

  it('shows a failed server with its reason and keeps its neighbours working', async () => {
    const { client } = mcpClient({
      servers: [
        server({ id: 'broken', serverName: 'broken', state: 'failed', error: 'MCP server "broken" could not be started: no such file', tools: [], connected: 0 }),
        server({ state: 'connecting', tools: [] }),
      ],
      issues: [{ id: 'typo', field: 'transport', message: "unknown transport 'pigeon' (expected `stdio` or `streamable-http`)" }],
    });
    renderTab(client);

    await screen.findByText('broken');
    expect(screen.getByText('failed')).toBeInTheDocument();
    expect(screen.getByText(/could not be started/)).toBeInTheDocument();
    // The unusable declaration is named with the field to fix…
    expect(screen.getByText('typo')).toBeInTheDocument();
    expect(screen.getByText('transport')).toBeInTheDocument();
    expect(screen.getByText(/unknown transport 'pigeon'/)).toBeInTheDocument();
    // …and the healthy one is still governed.
    expect(screen.getByText('connecting')).toBeInTheDocument();
  });

  it('toggles, reconnects and refreshes a server through the client', async () => {
    const seen = [];
    const { client } = mcpClient({
      servers: [server()],
      handler: async (url, opts, ctx) => {
        seen.push({ url, opts });
        if (url.endsWith('/enabled')) {
          return { ok: true, json: async () => ({ ...ctx.body, mcp: { ...ctx.body.mcp, servers: [{ ...ctx.servers[0], enabled: false, state: 'disabled', tools: [] }] } }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);
    await screen.findByText('github-tools');

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Disable' }));
    });
    expect(JSON.parse(seen.find((call) => call.url.endsWith('/enabled')).opts.body)).toEqual({ enabled: false });
    await waitFor(() => expect(screen.getByText('disabled')).toBeInTheDocument());
    // A disabled server offers Enable, and neither Reconnect nor Refresh (nothing to talk to).
    expect(screen.getByRole('button', { name: 'Enable' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Reconnect' }).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Refresh' }).disabled).toBe(true);
  });

  it('deletes a server only after the confirmation', async () => {
    const seen = [];
    const { client } = mcpClient({
      servers: [server()],
      handler: async (url, opts, ctx) => {
        seen.push({ url, opts });
        if (opts.method === 'DELETE') {
          return { ok: true, json: async () => ({ ...ctx.body, mcp: { ...ctx.body.mcp, servers: [], tools: 0, connected: 0, enabled: 0 } }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);
    await screen.findByText('github-tools');

    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    const dialog = await screen.findByRole('dialog', { name: "Delete MCP server 'github-tools'?" });
    expect(seen.some((call) => call.opts.method === 'DELETE')).toBe(false);

    // Declining changes nothing…
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /Delete MCP server/ })).toBeNull());
    expect(seen.some((call) => call.opts.method === 'DELETE')).toBe(false);

    // …accepting forgets the declaration.
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    const again = await screen.findByRole('dialog', { name: /Delete MCP server/ });
    await act(async () => {
      fireEvent.click(within(again).getByRole('button', { name: 'Delete' }));
    });
    await waitFor(() => expect(seen.some((call) => call.opts.method === 'DELETE')).toBe(true));
    await waitFor(() => expect(screen.getByText(/No MCP servers are declared/)).toBeInTheDocument());
  });

  it('adds a server from the editor and keeps it open when the backend refuses', async () => {
    const seen = [];
    let refuse = true;
    const { client } = mcpClient({
      handler: async (url, opts, ctx) => {
        seen.push({ url, opts });
        if (opts.method === 'POST' && url === '/api/mcp') {
          if (refuse) {
            return { ok: false, status: 400, json: async () => ({ status: 'error', error: "serverName: duplicate serverName 'github'" }) };
          }
          return { ok: true, json: async () => ({ ...ctx.body, mcp: { ...ctx.body.mcp, servers: [server({ id: 'local-tools', serverName: 'local' })], enabled: 1, connected: 1, tools: 2 } }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);
    await screen.findByText(/No MCP servers are declared/);

    fireEvent.click(screen.getByRole('button', { name: '+ Add server' }));
    const dialog = screen.getByRole('dialog', { name: 'Add MCP server' });
    fireEvent.change(within(dialog).getByLabelText('Id'), { target: { value: 'local-tools' } });
    fireEvent.change(within(dialog).getByLabelText('Server name (namespace)'), { target: { value: 'local' } });
    fireEvent.change(within(dialog).getByLabelText('Command'), { target: { value: 'harness-mcp-fixture' } });
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Add server' }));
    });

    // The backend's sentence is shown, and what was typed is still there to fix.
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(/duplicate serverName/);
    expect(within(dialog).getByDisplayValue('local-tools')).toBeInTheDocument();

    refuse = false;
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Add server' }));
    });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add MCP server' })).toBeNull());
    expect(screen.getByText('local-tools')).toBeInTheDocument();
  });

  it('edits an existing declaration with its stored values', async () => {
    const { client } = mcpClient({ servers: [server()] });
    renderTab(client);
    await screen.findByText('github-tools');

    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    const dialog = screen.getByRole('dialog', { name: 'Edit MCP server' });
    expect(within(dialog).getByDisplayValue('github-tools')).toBeInTheDocument();
    expect(within(dialog).getByDisplayValue('github')).toBeInTheDocument();
    expect(within(dialog).getByDisplayValue('npx')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Arguments (one per line)').value).toBe('-y\n@modelcontextprotocol/server-github');
    expect(within(dialog).getByDisplayValue(/GITHUB_TOKEN=\$\{GITHUB_TOKEN\}/)).toBeInTheDocument();
    expect(within(dialog).getByLabelText(/Fail harness startup/).checked).toBe(false);
  });

  it('converges off "connecting" without the operator doing anything', async () => {
    // Regression: a mutation answers with the state at that instant, and a server that was just
    // added or enabled is still `connecting` when that answer is written — the connection itself
    // happens in the background. A tab that stored the answer and never re-read sat on
    // "connecting" forever after the bridge had already connected.
    let reads = 0;
    const { client } = mcpClient({
      handler: async (url, opts, ctx) => {
        // Only the bridge reads count: the notebook also loads the skill library on mount.
        if (!url.endsWith('/api/mcp')) {
          return { ok: true, json: async () => ({ status: 'ok', skills: [], pending: [], enabled: 0 }) };
        }
        reads += 1;
        // Reads 1 and 2 are the page load and the tab being opened (both still connecting);
        // only a *poll* after that sees the bridge settled.
        const ready = reads > 3;
        return {
          ok: true,
          json: async () => ({
            ...ctx.body,
            mcp: {
              ...ctx.body.mcp,
              connected: ready ? 1 : 0,
              tools: ready ? 1 : 0,
              servers: [server({ state: ready ? 'ready' : 'connecting', tools: ready ? ctx.servers[0]?.tools ?? [{ name: 'mcp__github__search', rawName: 'search', description: 'Search.' }] : [] })],
            },
          }),
        };
      },
    });
    renderTab(client);

    // The stored view is the "connecting" snapshot a mutation would have left behind…
    await waitFor(() => expect(client.getMcp().servers[0]?.state).toBe('connecting'));
    expect(screen.getByText('connecting')).toBeInTheDocument();
    // …and the tab converges on its own, with no further interaction, because it re-reads while
    // a server is still coming up.
    await waitFor(() => expect(screen.getByText('connected')).toBeInTheDocument(), { timeout: 5000 });
    expect(screen.getByText('mcp__github__search')).toBeInTheDocument();
    expect(reads).toBeGreaterThan(3);
  });

  it('is one of the settings tabs, and shows the bridge counts in its own toolbar', async () => {
    const { client } = mcpClient({ servers: [server()] });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    const tabs = screen.getAllByRole('tab').map((tab) => tab.textContent.trim());
    // `Registries` is the container feature's settings surface (`specs/feature-sandboxed-containers.md`
    // §8.3), beside the MCP bridge and the providers.
    expect(tabs).toEqual(['Providers', 'Models', 'Path restrictions', 'System prompt', 'Transcriber', 'MCP', 'Registries']);
    fireEvent.click(screen.getByRole('tab', { name: 'MCP' }));
    // The panel's own toolbar counts what the bridge is serving.
    await waitFor(() => expect(screen.getByText('1 connected · 2 tools')).toBeInTheDocument());
  });
});

// --- the chat's origin tags -------------------------------------------------------

describe('MessageItem — MCP origin tags', () => {
  it('tags a bridged tool call with its server, and leaves native tools untagged', () => {
    render(
      <MessageItem
        item={{
          id: 'row-1',
          type: 'tool_calls',
          tool_calls: [
            { call_id: 'c1', name: 'mcp__github__search', arguments: '{"q":"x"}' },
            { call_id: 'c2', name: 'read', arguments: '{"file_path":"a"}' },
          ],
        }}
      />,
    );
    // The tag appears on the collapsed summary and on the expanded row (both name the call).
    expect(screen.getAllByText('mcp:github').length).toBeGreaterThan(0);
    // …and the harness's own tool is not attributed to any server: every tag on the row is the
    // bridged call's.
    expect(screen.getAllByText(/^mcp:/).every((node) => node.textContent === 'mcp:github')).toBe(true);
  });
});

// --- the editor's text forms -----------------------------------------------------

describe('McpServerModal', () => {
  it('round-trips maps and lists through their text forms', () => {
    expect(linesToMap('A=1\nB=two words\n\nC=')).toEqual({ A: '1', B: 'two words', C: '' });
    expect(linesToMap('VALUE=with=equals')).toEqual({ VALUE: 'with=equals' });
    expect(mapToLines({ A: '1', B: 'two words' })).toBe('A=1\nB=two words');
    expect(linesToList('-y\n\n@scope/pkg\n')).toEqual(['-y', '@scope/pkg']);
    expect(listToLines(['-y', '@scope/pkg'])).toBe('-y\n@scope/pkg');
  });

  it('does not call the backend for an obviously empty form', async () => {
    let submitted = 0;
    render(<McpServerModal initial={{}} editing={false} onSubmit={async () => { submitted += 1; return { status: 'ok' }; }} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'Add server' }));
    expect(submitted).toBe(0);
    expect(screen.getByRole('alert')).toHaveTextContent('A server needs an id.');
  });

  it('switches the endpoint fields with the transport', () => {
    render(<McpServerModal initial={{ id: 's', serverName: 's', transport: 'stdio' }} onSubmit={async () => ({ status: 'ok' })} onClose={() => {}} />);
    expect(screen.getByLabelText('Command')).toBeInTheDocument();
    expect(screen.queryByLabelText('URL')).toBeNull();
    fireEvent.change(screen.getByLabelText('Transport'), { target: { value: 'streamable-http' } });
    expect(screen.getByLabelText('URL')).toBeInTheDocument();
    expect(screen.getByLabelText(/Headers/)).toBeInTheDocument();
    expect(screen.queryByLabelText('Command')).toBeNull();
  });

  it('asks for the field a stdio server is missing, before calling the backend', async () => {
    let submitted = 0;
    render(<McpServerModal initial={{ id: 's', serverName: 's', transport: 'stdio' }} editing={false} onSubmit={async () => { submitted += 1; return { status: 'ok' }; }} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'Add server' }));
    expect(submitted).toBe(0);
    expect(screen.getByRole('alert')).toHaveTextContent('A stdio server needs a command.');
  });

  it('sends the reconnect policy the advanced section holds', async () => {
    let sent = null;
    render(
      <McpServerModal
        initial={{ id: 's', serverName: 's', transport: 'stdio', command: 'run' }}
        editing={false}
        onSubmit={async (config) => { sent = config; return { status: 'ok' }; }}
        onClose={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole('button', { name: /Show reconnect policy/ }));
    fireEvent.change(screen.getByLabelText('Max attempts'), { target: { value: '3' } });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Add server' }));
    });
    expect(sent.reconnect.maxAttempts).toBe(3);
    expect(sent.reconnect.enabled).toBe(true);
  });
});
