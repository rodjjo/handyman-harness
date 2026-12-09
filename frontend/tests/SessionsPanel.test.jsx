import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent, act, waitFor } from '@testing-library/react';
import SessionsPanel from '../src/SessionsPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The running marks in the sessions panel, and its session menu.
 *
 * A session with a turn open *fades*, and so does the workspace that holds one; the panel has a
 * websocket for the selected session only, so the marks for the rest come from the deployment's own
 * answer (`client.refreshWorking`, `GET /api/sessions/working`) on a poll. These tests pin the marks
 * themselves, the poll that feeds them, the fact that an idle session is left alone, and **Compress
 * context** — the manual compaction the session menu offers.
 */

const WORKSPACE = { id: 'ws-1', name: 'plain', path: '/proj/plain', visibility: 'listing', created: '' };

const session = (id, name, sending = false, hasMessages = true) => ({ id, workspaceId: 'ws-1', name, sending, hasMessages });

/// A client the panel can drive: a real subscription, so the answer a poll brings re-renders the list
/// exactly as the production client's `notify` does, and a `working` set the test can move between
/// ticks to say what the deployment reports.
function fakeClient(sessions = [session('s-1', 'chat'), session('s-2', 'other')]) {
  const listeners = new Set();
  const client = {
    subscribe: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    notify: () => listeners.forEach((fn) => fn()),
    getWorkspaces: () => [WORKSPACE],
    getSessions: () => sessions,
    // The manual compaction the session menu asks for; each test decides what the server answers.
    compressContext: vi.fn(async () => ({ status: 'ok', session_id: 's-1' })),
    working: new Set(),
    refreshWorking: vi.fn(async () => {
      let changed = false;
      for (const s of sessions) {
        const sending = client.working.has(s.id);
        if (s.sending !== sending) {
          s.sending = sending;
          changed = true;
        }
      }
      if (changed) client.notify();
      return client.working;
    }),
  };
  return client;
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe('SessionsPanel — the running marks', () => {
  it('marks the working session and, one level up, the workspace that holds it', () => {
    const client = fakeClient([session('s-1', 'chat', true), session('s-2', 'other')]);
    // What the deployment reports agrees with the rows: a poll answers "s-1 is working", which is how
    // the mark survives the immediate ask the panel makes on mount.
    client.working = new Set(['s-1']);
    const { container } = render(<SessionsPanel client={client} onSelect={vi.fn()} selectedId="s-2" />);

    // A **collapsed** workspace still says something inside it is working — that is the point of the
    // mark being on the folder as well as the row.
    const workspace = container.querySelector('.workspace');
    expect(workspace.className).toContain('is-working');
    expect(screen.getByRole('button', { name: 'plain' }).getAttribute('title')).toMatch(/working/i);
    expect(container.querySelectorAll('.session')).toHaveLength(0);

    // Opened, the running row fades and the idle one does not, and the row says it in words too (a
    // fade is not read aloud).
    fireEvent.click(screen.getByRole('button', { name: 'Expand' }));
    const rows = [...container.querySelectorAll('.session')];
    expect(rows).toHaveLength(2);
    expect(rows[0].className).toContain('is-working');
    expect(rows[0].getAttribute('title')).toMatch(/working/i);
    expect(rows[1].className).not.toContain('is-working');
    expect(rows[1].getAttribute('title')).toBeNull();
  });

  it('keeps the workspace marked when the search leaves only its idle session', () => {
    // The mark is decided from the workspace's **whole** session list, not from whatever the search
    // left: this folder is rendered only because the *idle* session's name matched, and it must still
    // fade — something inside it is running.
    const client = fakeClient([session('s-1', 'chat', true), session('s-2', 'other')]);
    client.working = new Set(['s-1']);
    const { container } = render(<SessionsPanel client={client} onSelect={vi.fn()} />);

    fireEvent.change(screen.getByLabelText('Search sessions'), { target: { value: 'other' } });

    expect(container.querySelector('.workspace').className).toContain('is-working');
    expect(screen.getByRole('button', { name: 'plain' }).getAttribute('title')).toMatch(/working/i);
    expect(container.querySelectorAll('.session')).toHaveLength(0);
  });

  it('asks which sessions are working as soon as it is shown, and again on the poll', async () => {
    vi.useFakeTimers();
    const client = fakeClient();
    const { container } = render(<SessionsPanel client={client} onSelect={vi.fn()} />);
    fireEvent.click(screen.getByRole('button', { name: 'Expand' }));

    // Nothing is running: the first ask happens immediately, so a reload marks the rows without
    // waiting for a tick.
    expect(client.refreshWorking).toHaveBeenCalledTimes(1);
    expect(container.querySelector('.workspace').className).not.toContain('is-working');
    expect(container.querySelector('.session').className).not.toContain('is-working');

    // The deployment answers that one session has a turn open, and the next tick marks it.
    client.working = new Set(['s-1']);
    await act(async () => {
      vi.advanceTimersByTime(2000);
      await Promise.resolve();
    });

    expect(client.refreshWorking).toHaveBeenCalledTimes(2);
    expect(container.querySelector('.workspace').className).toContain('is-working');
    const rows = [...container.querySelectorAll('.session')];
    expect(rows[0].className).toContain('is-working');
    expect(rows[1].className).not.toContain('is-working');
  });

  it('does not ask while the page is hidden', async () => {
    // A hidden page is not looked at, so the poll stops asking until it is shown again — the same
    // question the browser itself answers for an idle tab.
    vi.useFakeTimers();
    const client = fakeClient();
    render(<SessionsPanel client={client} onSelect={vi.fn()} />);
    expect(client.refreshWorking).toHaveBeenCalledTimes(1);

    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    await act(async () => {
      vi.advanceTimersByTime(6000);
      await Promise.resolve();
    });
    expect(client.refreshWorking).toHaveBeenCalledTimes(1);

    delete document.hidden;
    await act(async () => {
      vi.advanceTimersByTime(2000);
      await Promise.resolve();
    });
    expect(client.refreshWorking).toHaveBeenCalledTimes(2);
  });
});

describe('SessionsPanel — Compress context', () => {
  /// Open the `•••` menu of the first session row.
  const openSessionMenu = (client, sessions = [session('s-1', 'chat')]) => {
    const instance = fakeClient(sessions);
    // The panel's first ask recomputes `sending` from the deployment's answer, so a fixture that is
    // meant to be working must say so there too.
    instance.working = new Set(sessions.filter((s) => s.sending).map((s) => s.id));
    Object.assign(instance, client);
    render(<SessionsPanel client={instance} onSelect={vi.fn()} />);
    fireEvent.click(screen.getByRole('button', { name: 'Expand' }));
    fireEvent.click(screen.getByRole('button', { name: 'Session actions for chat' }));
    return instance;
  };

  it('offers the compaction beside rename, fork and delete, and asks the harness for it', async () => {
    const client = openSessionMenu({});
    const item = screen.getByRole('menuitem', { name: 'Compress context' });
    expect(item.getAttribute('aria-disabled')).toBeNull();
    expect(item.getAttribute('title')).toMatch(/at any token usage/i);

    fireEvent.click(item);
    await waitFor(() => expect(client.compressContext).toHaveBeenCalledWith('s-1'));
    // The pass runs on the harness, so the panel says what it asked for (and that the agent stops).
    expect(await screen.findByRole('status')).toHaveTextContent('Compressing the context');
  });

  it('refuses to offer it while the session is working', () => {
    const client = openSessionMenu({}, [session('s-1', 'chat', true)]);
    const item = screen.getByRole('menuitem', { name: 'Compress context' });
    expect(item.className).toContain('menu__item--disabled');
    expect(item.getAttribute('aria-disabled')).toBe('true');
    expect(item.getAttribute('title')).toMatch(/is working/i);

    // Inert: clicking it asks for nothing, and the menu stays open so another action can be picked.
    fireEvent.click(item);
    expect(client.compressContext).not.toHaveBeenCalled();
    expect(screen.getByRole('menuitem', { name: 'Compress context' })).toBeInTheDocument();
  });

  it('refuses to offer it when the session has no conversation yet', () => {
    const client = openSessionMenu({}, [session('s-1', 'chat', false, false)]);
    const item = screen.getByRole('menuitem', { name: 'Compress context' });
    expect(item.getAttribute('aria-disabled')).toBe('true');
    expect(item.getAttribute('title')).toMatch(/no conversation yet/i);
    fireEvent.click(item);
    expect(client.compressContext).not.toHaveBeenCalled();
  });

  it('shows the server\'s own refusal when it says no', async () => {
    // The UI is a convenience, not the rule: the server refuses the same two cases, and its sentence
    // is what the operator reads — e.g. a session that started working between the poll and the click.
    const client = openSessionMenu({
      compressContext: vi.fn(async () => ({
        status: 'error',
        error: 'this session is working: stop it or wait for the turn to finish, then compress the context',
      })),
    });
    fireEvent.click(screen.getByRole('menuitem', { name: 'Compress context' }));
    expect(await screen.findByRole('status')).toHaveTextContent('stop it or wait for the turn to finish');
  });

  it('a real client posts to the compaction endpoint and keeps a refusal body', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: false, status: 409, json: async () => ({ status: 'error', error: 'no conversation yet' }) };
      },
      WebSocketImpl: () => ({ onopen: null, onclose: null, onerror: null, onmessage: null, send() {}, close() {}, addEventListener() {}, removeEventListener() {} }),
    });
    const res = await client.compressContext('s-9');
    expect(res).toEqual({ status: 'error', error: 'no conversation yet' });
    expect(calls[0].url.endsWith('/api/session/compaction')).toBe(true);
    expect(calls[0].opts.method).toBe('POST');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ session_id: 's-9' });
  });
});
