import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act, within } from '@testing-library/react';
import WorkspaceModal from '../src/WorkspaceModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The **workspace directory picker**.
 *
 * The field is a path being typed, not a tree being opened, so the listing is a *browse*: what a
 * directory holds, or — when the typed path is not a directory yet — the siblings that complete it.
 * Typing `/home/me/proj` must offer `/home/me/project`, and a path that is not there at all is still
 * a legitimate root: the modal asks before creating it.
 *
 * The REST half is asserted against a real `HarnessClient` (the URL and the body it sends); the
 * modal half is driven with a fake client, so the flow — browse, complete, click, confirm — is what
 * these tests read.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

afterEach(() => cleanup());

/// A browse answer as the endpoint serializes it.
function browse(overrides = {}) {
  return {
    status: 'ok',
    path: '/home/me',
    prefix: null,
    is_directory: true,
    exists: true,
    entries: [],
    ...overrides,
  };
}

/// A fake client whose browse answers are looked up by the exact path asked for.
function fakeClient(answers = {}) {
  const calls = [];
  return {
    calls,
    listDirs: vi.fn(async (path) => {
      calls.push(path);
      const answer = answers[path];
      if (typeof answer === 'function') return answer();
      if (!answer) return { path: '', prefix: null, isDirectory: false, exists: false, entries: [] };
      return {
        path: answer.path ?? path,
        prefix: answer.prefix ?? null,
        isDirectory: answer.is_directory ?? true,
        exists: answer.exists ?? true,
        entries: answer.entries ?? [],
      };
    }),
    createWorkspace: vi.fn(async () => ({ status: 'ok', workspace: { id: 'w1', name: 'x', path: '/' } })),
  };
}

/// Entries under `prefix`, in the shape the endpoint returns them.
const entriesAt = (prefix, ...names) => names.map((name) => ({ path: `${prefix}/${name}`, name }));

async function typePath(value) {
  const field = screen.getByLabelText('Browse');
  fireEvent.change(field, { target: { value } });
  await waitFor(() => expect(field.value).toBe(value));
  return field;
}

describe('HarnessClient — browsing and creating a workspace root', () => {
  it('listDirs reads the browse, not just the entries', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        calls.push(url);
        return { ok: true, json: async () => browse({ path: '/home/me', is_directory: false, exists: false, prefix: 'pro', entries: entriesAt('/home/me', 'project') }) };
      },
      WebSocketImpl: noopWebSocket,
    });

    const result = await client.listDirs('/home/me/pro');
    expect(calls[0]).toBe('/api/dirs?path=%2Fhome%2Fme%2Fpro');
    expect(result).toEqual({
      path: '/home/me',
      prefix: 'pro',
      isDirectory: false,
      exists: false,
      entries: [{ path: '/home/me/project', name: 'project' }],
    });

    // An unreadable path answers in band: an empty browse, never a crash.
    const failing = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({ status: 'error', error: 'not a directory' }) }),
      WebSocketImpl: noopWebSocket,
    });
    expect(await failing.listDirs('/nope/deep')).toEqual({ path: '', prefix: null, isDirectory: false, exists: false, entries: [] });
  });

  it('createWorkspace sends `create` only when the operator agreed to it', async () => {
    const bodies = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        bodies.push(JSON.parse(opts.body));
        return { ok: true, json: async () => ({ status: 'ok', workspace: { id: 'w1', name: 'x', path: '/' } }) };
      },
      WebSocketImpl: noopWebSocket,
    });

    await client.createWorkspace('docs', '/home/me/docs');
    expect(bodies[0]).toEqual({ name: 'docs', path: '/home/me/docs' });

    await client.createWorkspace('new', '/home/me/new');
    expect(bodies[1]).toEqual({ name: 'new', path: '/home/me/new' });

    await client.createWorkspace('new', '/home/me/new', { create: true });
    expect(bodies[2]).toEqual({ name: 'new', path: '/home/me/new', create: true });
  });
});

describe('WorkspaceModal — browsing by typing', () => {
  it('lists a directory and descends when one is clicked', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: entriesAt('', 'home') }),
      '/home': browse({ path: '/home', entries: entriesAt('/home', 'me') }),
      '/home/me': browse({ path: '/home/me', entries: entriesAt('/home/me', 'project', 'photos') }),
    });
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);

    await screen.findByText('home');
    fireEvent.click(screen.getByText('home'));
    await screen.findByText('me');
    fireEvent.click(screen.getByText('me'));

    await screen.findByText('project');
    expect(screen.getByLabelText('Browse').value).toBe('/home/me');
    expect(screen.getByText('photos')).toBeInTheDocument();
    expect(client.calls).toContain('/home/me');
  });

  it('completes a half-typed name with the siblings that match it', async () => {
    // The point of the feature: `/home/me/t` is not a directory, and the answer is the two that
    // start with it — labelled as matches, so a filtered list does not read as a wrong one.
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/t': browse({ path: '/home/me', prefix: 't', is_directory: false, exists: false, entries: entriesAt('/home/me', 'test1', 'test2') }),
    });
    const { container } = render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);
    await typePath('/home/me/t');

    await screen.findByText('test1');
    expect(screen.getByText('test2')).toBeInTheDocument();
    // The list says what it is: the completions of what is being typed, and where it looked.
    const hint = container.querySelector('.modal__hint');
    expect(hint.textContent).toContain('Matches in');
    expect(hint.textContent).toContain('/home/me');
    // The typed path itself is what is selected, and it is announced as absent — not created.
    expect(screen.getByText(/does not exist/)).toBeInTheDocument();

    // Clicking a match completes the path and lists *its* contents.
    fireEvent.click(screen.getByText('test1'));
    await waitFor(() => expect(screen.getByLabelText('Browse').value).toBe('/home/me/test1'));
  });

  it('says so when nothing matches', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/zzz': browse({ path: '/home/me', prefix: 'zzz', is_directory: false, exists: false, entries: [] }),
    });
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);
    await typePath('/home/me/zzz');
    expect(await screen.findByText('No matching directories.')).toBeInTheDocument();
  });

  it('ignores a slow answer for a prefix the operator has already typed past', async () => {
    // One request per keystroke, answered out of order: the newest browse is the one that renders.
    let releaseSlow;
    const slow = new Promise((resolve) => {
      releaseSlow = () => resolve(browse({ path: '/home/me', prefix: 't', is_directory: false, exists: false, entries: entriesAt('/home/me', 'test1') }));
    });
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/t': () => slow,
      '/home/me/te': browse({ path: '/home/me', prefix: 'te', is_directory: false, exists: false, entries: entriesAt('/home/me', 'tennis') }),
    });
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);
    await typePath('/home/me/t');
    await typePath('/home/me/te');

    await screen.findByText('tennis');
    await act(async () => {
      releaseSlow();
      await slow;
    });
    expect(screen.queryByText('test1')).toBeNull();
    expect(screen.getByText('tennis')).toBeInTheDocument();
  });
});

describe('WorkspaceModal — creating a directory that is not there', () => {
  it('asks before creating it, and only creates when the operator agrees', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/new_directory': browse({ path: '/home/me', prefix: 'new_directory', is_directory: false, exists: false, entries: [] }),
    });
    const onClose = vi.fn();
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={onClose} />);
    await typePath('/home/me/new_directory');
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'New' } });

    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    const dialog = await screen.findByRole('dialog', { name: 'Create directory' });
    expect(dialog).toHaveTextContent('"/home/me/new_directory" does not exist. Create it?');
    expect(dialog.querySelector('.confirm__detail').textContent).toBe('/home/me/new_directory');
    expect(client.createWorkspace).not.toHaveBeenCalled();

    // Declining creates nothing (and, with the directory absent, cannot create a workspace at all).
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Create directory' })).toBeNull());
    expect(client.createWorkspace).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    // Agreeing creates the directory (the request carries the flag) and the workspace.
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    const again = await screen.findByRole('dialog', { name: 'Create directory' });
    await act(async () => {
      fireEvent.click(within(again).getByRole('button', { name: 'Create' }));
    });
    await waitFor(() => expect(client.createWorkspace).toHaveBeenCalledWith('New', '/home/me/new_directory', { create: true }));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it('creates an existing directory without asking, and never sends the flag', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/project': browse({ path: '/home/me/project', entries: [] }),
    });
    const onClose = vi.fn();
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={onClose} />);
    await typePath('/home/me/project');

    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    await waitFor(() => expect(client.createWorkspace).toHaveBeenCalledWith('/home/me/project', '/home/me/project', { create: false }));
    // No question was asked: the directory is there.
    expect(screen.queryByRole('dialog', { name: 'Create directory' })).toBeNull();
    expect(onClose).toHaveBeenCalled();
  });

  it('refuses a path that is a file instead of offering to create it', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/home/me/notes.txt': browse({ path: '/home/me', prefix: 'notes.txt', is_directory: false, exists: true, entries: [] }),
    });
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);
    await typePath('/home/me/notes.txt');

    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('is a file, not a directory');
    expect(screen.queryByRole('dialog', { name: 'Create directory' })).toBeNull();
    expect(client.createWorkspace).not.toHaveBeenCalled();
  });

  it('shows the backend\'s own sentence when the creation fails', async () => {
    const client = fakeClient({
      '': browse({ path: '/', entries: [] }),
      '/root/denied': browse({ path: '/root', prefix: 'denied', is_directory: false, exists: false, entries: [] }),
    });
    client.createWorkspace = vi.fn(async () => ({ status: 'error', error: 'Permission denied (os error 13)' }));
    render(<WorkspaceModal client={client} onCreate={() => {}} onClose={() => {}} />);
    await typePath('/root/denied');

    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    const again = await screen.findByRole('dialog', { name: 'Create directory' });
    await act(async () => {
      fireEvent.click(within(again).getByRole('button', { name: 'Create' }));
    });
    expect(await screen.findByRole('alert')).toHaveTextContent('Permission denied (os error 13)');
  });
});
