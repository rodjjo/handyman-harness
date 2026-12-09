import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, act, waitFor } from '@testing-library/react';
import JobsPanel, { isActive, needsCommandFold, statusLabel, visibleJobs } from '../src/JobsPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * Background jobs (`bash(run_in_background: true)`, `job_output`/`job_list`/`job_kill`).
 *
 * - The label/active helpers are asserted directly (they decode the backend's
 *   `{ state, exit_code? }` status).
 * - The REST surface and the live-event fold are asserted against a real
 *   `HarnessClient` (the same `init` snapshot + `JobChange` stream the browser sees).
 * - The panel is rendered with a fake client so the band, the status pills, the
 *   inline output and the Stop button are covered without a server.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

const RUNNING = {
  id: 'bash-1',
  kind: 'bash',
  label: 'Build the backend service',
  command: 'mvn clean install -DskipTests',
  status: { state: 'running' },
  output: 'Compiling crate core v0.1.0...\n',
  spill_path: '/tmp/harness-jobs-1-bash-1.log',
};

const LONG_COMMAND = {
  id: 'bash-3',
  kind: 'bash',
  label: 'Run the whole suite',
  command: 'npm run build && npm run test -- --coverage && ./scripts/check.sh --all --verbose --json > report.json',
  status: { state: 'running' },
  output: '',
  spill_path: '/tmp/harness-jobs-1-bash-3.log',
};

const COMPLETED = {
  id: 'bash-2',
  kind: 'bash',
  label: 'Lint the frontend',
  command: 'npm run lint',
  status: { state: 'completed', exit_code: 0 },
  output: 'no problems\n',
  spill_path: '/tmp/harness-jobs-1-bash-2.log',
};

describe('background-job status helpers', () => {
  it('renders the backend status as a short label', () => {
    expect(statusLabel({ state: 'running' })).toBe('running');
    expect(statusLabel({ state: 'stopping' })).toBe('stopping');
    expect(statusLabel({ state: 'completed', exit_code: 0 })).toBe('completed, exit 0');
    expect(statusLabel({ state: 'completed', exit_code: 137 })).toBe('completed, exit 137');
    expect(statusLabel({ state: 'completed' })).toBe('completed');
    expect(statusLabel({ state: 'killed' })).toBe('killed');
    expect(statusLabel({ state: 'failed', reason: 'spawn failed: ENOENT' })).toBe('failed: spawn failed: ENOENT');
  });

  it('knows which jobs are still occupying a process tree', () => {
    expect(isActive({ state: 'running' })).toBe(true);
    expect(isActive({ state: 'stopping' })).toBe(true);
    for (const settled of ['completed', 'killed', 'failed']) {
      expect(isActive({ state: settled })).toBe(false);
    }
  });

  it('folds only a command that is too long for one line', () => {
    expect(needsCommandFold('sleep 10;echo task number 3')).toBe(false);
    expect(needsCommandFold('a'.repeat(61))).toBe(true);
    expect(needsCommandFold('echo one\necho two')).toBe(true);
    expect(needsCommandFold('')).toBe(false);
  });

  it('only surfaces the jobs that are still running', () => {
    // A settled job is no longer work in flight: the band drops it (the model can still
    // read its output with `job_output`, and `job_list` still reports it).
    expect(visibleJobs([RUNNING, COMPLETED, { ...RUNNING, id: 'bash-3', status: { state: 'stopping' } }]).map((job) => job.id)).toEqual([
      'bash-1',
      'bash-3',
    ]);
    expect(visibleJobs([COMPLETED, { ...COMPLETED, id: 'bash-4', status: { state: 'killed' } }])).toEqual([]);
    expect(visibleJobs(undefined)).toEqual([]);
  });
});

describe('JobsPanel', () => {
  afterEach(() => cleanup());

  function renderPanel(jobs, client = {}) {
    const session = { id: 's1', jobs };
    const fake = { getSession: () => session, subscribe: () => () => {}, ...client };
    return render(<JobsPanel client={fake} sessionId="s1" />);
  }

  it('renders nothing when the session has no jobs', () => {
    const { container } = renderPanel([]);
    expect(container.querySelector('.jobspanel')).toBeNull();
  });

  it('renders nothing when every job has already finished', () => {
    const { container } = renderPanel([COMPLETED, { ...COMPLETED, id: 'bash-3', status: { state: 'killed' } }]);
    expect(container.querySelector('.jobspanel')).toBeNull();
  });

  it('lists the running jobs with their id, label and status', () => {
    const { container } = renderPanel([RUNNING, COMPLETED]);
    expect(screen.getByText('Background jobs')).toBeTruthy();
    expect(container.querySelector('.jobspanel__count').textContent).toBe('1 running');
    expect(screen.getByText('bash-1')).toBeTruthy();
    expect(screen.getByText('Build the backend service')).toBeTruthy();
    // The finished job is not there.
    expect(screen.queryByText('bash-2')).toBeNull();
    expect(screen.queryByText('completed, exit 0')).toBeNull();
  });

  it('shows the command that is running, not just the label', () => {
    const { container } = renderPanel([RUNNING]);
    // The row leads with the command (the thing the user would be stopping)…
    expect(container.querySelector('.jobspanel__command').textContent).toBe('mvn clean install -DskipTests');
    // …with the model's description dimmed underneath.
    expect(container.querySelector('.jobspanel__label').textContent).toBe('Build the backend service');
    // A short command needs no fold.
    expect(container.querySelector('.jobspanel__command-fold')).toBeNull();
  });

  it('folds a long command into a scrollable block', () => {
    const { container } = renderPanel([LONG_COMMAND]);
    const fold = container.querySelector('.jobspanel__command-fold');
    expect(fold.open).toBe(false);
    expect(container.querySelector('.jobspanel__command-full').textContent).toBe(LONG_COMMAND.command);
  });

  it('asks before stopping a job, showing the command it is about to kill', async () => {
    const killJob = vi.fn();
    renderPanel([RUNNING, COMPLETED], { killJob });
    const stops = screen.getAllByRole('button', { name: /^Stop / });
    expect(stops).toHaveLength(1);

    fireEvent.click(stops[0]);
    // The app's modal asks — never the browser's confirm().
    const dialog = await screen.findByRole('dialog', { name: 'Stop bash-1?' });
    expect(dialog.textContent).toContain('will be terminated');
    // It shows the exact command, so the user knows what they are killing.
    expect(dialog.querySelector('.confirm__detail').textContent).toBe('mvn clean install -DskipTests');
    expect(killJob).not.toHaveBeenCalled();

    // Declining runs nothing…
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    });
    expect(killJob).not.toHaveBeenCalled();

    // …and confirming stops the job.
    fireEvent.click(stops[0]);
    await screen.findByRole('dialog', { name: 'Stop bash-1?' });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Stop job' }));
    });
    expect(killJob).toHaveBeenCalledWith('s1', 'bash-1');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('shows the recent output in a fold, so watching a job does not hide the chat', () => {
    const { container } = renderPanel([RUNNING]);
    const fold = container.querySelector('.jobspanel__output-fold');
    expect(fold.open).toBe(false);
    expect(container.querySelector('.jobspanel__output').textContent).toContain('Compiling crate core');
  });
});

describe('HarnessClient (background jobs)', () => {
  class FakeWS {
    onopen = null;
    onclose = null;
    onerror = null;
    onmessage = () => {};
    constructor() { FakeWS.instances.push(this); }
    send() {}
    receive(data) { this.onmessage({ data }); }
    close() {}
  }
  FakeWS.instances = [];

  function connected() {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', workspaceId: 'wp1', name: 'New', rows: [], status: 'idle', sending: false });
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    return { client, ws: FakeWS.instances[0] };
  }

  afterEach(() => {
    cleanup();
    FakeWS.instances = [];
  });

  it('killJob POSTs to the session job endpoint', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.killJob('s1', 'bash-2');
    expect(calls[0].url).toBe('/api/sessions/s1/jobs/bash-2/kill');
    expect(calls[0].opts.method).toBe('POST');
  });

  it('seeds the jobs from the init snapshot', () => {
    const { client, ws } = connected();
    act(() =>
      ws.receive(
        JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing', jobs: [RUNNING] } }),
      ),
    );
    expect(client.getSession('s1').jobs.map((job) => job.id)).toEqual(['bash-1']);
  });

  it('drops a job from the band the moment it settles', () => {
    // The behaviour the band exists for: a running job is visible, and the instant it
    // finishes it is gone — the notice in the conversation is what reports the result.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', workspaceId: 'wp1', name: 'New', rows: [], status: 'idle', sending: false });
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    render(<JobsPanel client={client} sessionId="s1" />);

    act(() => client.connect(client.getSession('s1')));
    const ws = FakeWS.instances[FakeWS.instances.length - 1];
    act(() =>
      ws.receive(
        JSON.stringify({
          type: 'init',
          session: { rows: [], name: 'New', model: null, visibility: 'listing', jobs: [RUNNING, COMPLETED] },
        }),
      ),
    );
    // Only the running one is on screen.
    expect(screen.getByText('bash-1')).toBeTruthy();
    expect(screen.queryByText('bash-2')).toBeNull();

    act(() =>
      ws.receive(
        JSON.stringify({
          type: 'event',
          event: { type: 'JobChange', job: { ...RUNNING, status: { state: 'completed', exit_code: 0 }, output: 'done\n' } },
        }),
      ),
    );
    expect(screen.queryByText('bash-1')).toBeNull();
    expect(document.querySelector('.jobspanel')).toBeNull();
    // The store still holds it (the registry does), it is just not rendered.
    expect(client.getSession('s1').jobs.map((job) => job.id)).toEqual(['bash-1', 'bash-2']);
  });

  it('upserts a JobChange by id instead of appending duplicates', () => {
    const { client, ws } = connected();
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'JobChange', job: RUNNING } })));
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'JobChange', job: { ...RUNNING, status: { state: 'killed' } } } })));
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'JobChange', job: COMPLETED } })));

    const jobs = client.getSession('s1').jobs;
    expect(jobs.map((job) => job.id)).toEqual(['bash-1', 'bash-2']);
    expect(jobs[0].status.state).toBe('killed');
    // A job is metadata, never a conversation row.
    expect(client.getSession('s1').rows).toEqual([]);
  });
});
