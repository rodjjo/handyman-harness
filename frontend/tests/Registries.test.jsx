// The settings modal's **Registries** tab (`specs/feature-sandboxed-containers.md` §8.3): the private
// registries the deployment pulls images from, with `${VAR}` credentials.
//
// The tests drive the real modal and the real `HarnessClient` over a fake `fetch`, as the MCP and path
// tabs do: the tab is reached the way an operator reaches it, and what is asserted is what the page shows
// and what it sends — a credential is written and read back as a **reference**, never as a value.

import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import ModelSettingsModal from '../src/ModelSettingsModal.jsx';
import { HarnessClient } from '../src/client.js';

const noopWebSocket = class {
  constructor() {
    this.readyState = 0;
  }
  send() {}
  close() {}
};

afterEach(cleanup);

/// A client whose `/api/registries` answers `body`, recording every request.
function registriesClient(body, handler) {
  const calls = [];
  const client = new HarnessClient({
    fetchImpl: async (url, opts = {}) => {
      calls.push({ url, opts });
      if (handler) return handler(url, opts, body);
      return { ok: true, json: async () => body };
    },
    WebSocketImpl: noopWebSocket,
  });
  return { client, calls };
}

/// Open the modal's Registries tab — the real path to the tab.
function renderTab(client) {
  render(<ModelSettingsModal client={client} onClose={() => {}} />);
  fireEvent.click(screen.getByRole('tab', { name: 'Registries' }));
}

describe('the registries settings tab', () => {
  it('lists the declared registries with their host and token state', async () => {
    const body = {
      status: 'ok',
      registries: [
        { name: 'ghcr.io', url: 'https://ghcr.io', username: '${GHCR_USER}', password: '${GHCR_TOKEN}', password_set: true, host: 'ghcr.io' },
        { name: 'internal', url: 'https://registry.internal:5000', username: null, password: null, password_set: false, host: 'registry.internal:5000' },
      ],
    };
    const { client, calls } = registriesClient(body);
    renderTab(client);

    expect(await screen.findByText('ghcr.io')).toBeTruthy();
    expect(screen.getByText('internal')).toBeTruthy();
    expect(screen.getByText(/registry\.internal:5000/)).toBeTruthy();
    expect(screen.getByText(/ghcr\.io · token/)).toBeTruthy();
    // The modal also reads the providers on open, so the assertion is about the call being made, not
    // about it being first.
    expect(calls.some((call) => call.url === '/api/registries')).toBe(true);
  });

  it('sends a new registry with the credential as a reference, and says what is missing', async () => {
    const { client, calls } = registriesClient(
      { status: 'ok', registries: [] },
      (url, opts, body) => {
        if (url === '/api/registries' && opts?.method === 'POST') {
          return { ok: true, json: async () => ({ status: 'ok' }) };
        }
        return { ok: true, json: async () => body };
      },
    );
    renderTab(client);
    await screen.findByText(/No registries declared/);

    // A name is the one field the backend insists on, and the page says so before sending.
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByText(/needs a name/)).toBeTruthy();
    expect(calls.filter((call) => call.opts?.method === 'POST')).toHaveLength(0);

    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'ghcr.io' } });
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://ghcr.io' } });
    fireEvent.change(screen.getByLabelText('User name'), { target: { value: '${GHCR_USER}' } });
    fireEvent.change(screen.getByLabelText('Password / token'), { target: { value: '${GHCR_TOKEN}' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(calls.some((call) => call.opts?.method === 'POST')).toBe(true));
    const posted = calls.find((call) => call.opts?.method === 'POST');
    expect(posted.url).toBe('/api/registries');
    expect(JSON.parse(posted.opts.body)).toEqual({
      name: 'ghcr.io',
      url: 'https://ghcr.io',
      username: '${GHCR_USER}',
      password: '${GHCR_TOKEN}',
    });
  });

  it('picks a registry into the form and deletes it by name', async () => {
    const entry = {
      name: 'ghcr.io',
      url: 'https://ghcr.io',
      username: 'operator',
      password: '${GHCR_TOKEN}',
      password_set: true,
      host: 'ghcr.io',
    };
    const { client, calls } = registriesClient(
      { status: 'ok', registries: [entry] },
      (url, opts, body) => {
        if (opts?.method === 'DELETE') return { ok: true, json: async () => ({ status: 'ok', removed: 'ghcr.io' }) };
        return { ok: true, json: async () => body };
      },
    );
    renderTab(client);

    fireEvent.click(await screen.findByRole('button', { name: /ghcr\.io/ }));
    expect(screen.getByLabelText('User name').value).toBe('operator');
    expect(screen.getByLabelText('Password / token').value).toBe('${GHCR_TOKEN}');

    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(calls.some((call) => call.opts?.method === 'DELETE')).toBe(true));
    expect(calls.find((call) => call.opts?.method === 'DELETE').url).toBe('/api/registries/ghcr.io');
  });
});
