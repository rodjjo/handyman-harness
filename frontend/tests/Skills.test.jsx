import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, within, waitFor, act } from '@testing-library/react';
import Notebook from '../src/Notebook.jsx';
import SkillModal from '../src/SkillModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The Skills capability's browser half.
 *
 * - The REST methods are asserted against a real `HarnessClient` with a `fetchImpl` mock,
 *   so the exact request shapes (URL, method, body) and the store are covered. Skills are
 *   **global** — one library, one enablement, no workspace anywhere in the API — which one
 *   test also pins explicitly. Another pins the behaviour a silent client would hide: the
 *   backend answers a rejected edit with `400 { status: 'error', error }`, and that sentence
 *   has to reach the operator.
 * - `SkillsPanel` is present-only (the client owns the state), so its interactions
 *   (toggle, modal editing, approval, rejection, deletion) are driven through a real
 *   client whose fetch mock answers with the library the backend would. The panel is
 *   reached the way an operator reaches it — through `Notebook`'s Skills tab, which is also
 *   what loads the library the tab's badge counts — so the tab wiring is covered here too.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

// A failed assertion must not leave a rendered tree behind for the next test.
afterEach(() => cleanup());

// One inventory entry shaped like `harness-skills` serializes `SkillEntry`.
function entry(partial = {}) {
  return {
    name: 'database-migration',
    description: 'PostgreSQL schema updates and rollback checks.',
    origin: 'user',
    bundle: true,
    body: '1. Verify the connection.\n2. Apply migrations.',
    enabled: true,
    ...partial,
  };
}

// One staged proposal, shaped like `PendingSkill` (`whenToUse` camel-case).
function proposal(partial = {}) {
  return {
    name: 'docker-multi-stage',
    description: 'Optimized multi-stage Dockerfile workflow.',
    whenToUse: '',
    instructions: '1. Build the builder stage.',
    rationale: 'Smaller images.',
    generated: '2026-09-13 00:00:00 UTC',
    ...partial,
  };
}

// A real client with a fetch mock that always answers a well-formed library body.
function skillClient({ skills = [], pending = [], handler } = {}) {
  const calls = [];
  const body = { status: 'ok', skills, pending, enabled: skills.filter((s) => s.enabled).length };
  const client = new HarnessClient({
    fetchImpl: async (url, opts = {}) => {
      calls.push({ url, opts });
      if (handler) return handler(url, opts, { skills, pending, body });
      return { ok: true, json: async () => body };
    },
    WebSocketImpl: noopWebSocket,
  });
  return { client, calls };
}

// Render the Notebook and open its Skills tab: the real path to the panel, whose library
// the tab's owner loads (the panel is present-only, like every other panel here).
function renderTab(client) {
  render(<Notebook client={client} />);
  fireEvent.click(screen.getByRole('tab', { name: /Skills/ }));
  return screen.getByRole('region', { name: 'Skill library' });
}

// --- HarnessClient skills REST methods ---------------------------------------

describe('HarnessClient skills REST methods', () => {
  it('loadSkills fetches the global library and stores it', async () => {
    const skills = [entry()];
    const pending = [proposal()];
    const { client, calls } = skillClient({ skills, pending });
    const body = await client.loadSkills();
    expect(calls[0].url).toBe('/api/skills');
    expect(body.skills).toHaveLength(1);
    expect(client.getSkills().pending[0].name).toBe('docker-multi-stage');
    // Nothing names a workspace: the library is the same for every session.
    expect(calls[0].url).not.toContain('workspace');
    expect(client.getSkills().enabled).toBe(1);
  });

  it('saveSkill posts every editor field, and a rename as previousName', async () => {
    const { client, calls } = skillClient();
    await client.saveSkill({
      name: 'log-triage',
      previousName: 'database-migration',
      description: 'Triage application logs by severity.',
      whenToUse: 'When a request fails.',
      instructions: '1. Read the log.',
    });
    const call = calls[0];
    expect(call.url).toBe('/api/skills');
    expect(call.opts.method).toBe('POST');
    expect(JSON.parse(call.opts.body)).toEqual({
      name: 'log-triage',
      previousName: 'database-migration',
      description: 'Triage application logs by severity.',
      whenToUse: 'When a request fails.',
      instructions: '1. Read the log.',
    });
  });

  it('setSkillEnabled posts the toggle to the named skill', async () => {
    const { client, calls } = skillClient();
    await client.setSkillEnabled('database-migration', false);
    expect(calls[0].url).toBe('/api/skills/database-migration/enabled');
    expect(calls[0].opts.method).toBe('POST');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ enabled: false });
  });

  it('approveSkill sends only the fields the operator edited', async () => {
    const { client, calls } = skillClient();
    await client.approveSkill('docker-multi-stage', {
      description: 'Reviewed summary.',
      instructions: undefined,
    });
    expect(calls[0].url).toBe('/api/skills/pending/docker-multi-stage/approve');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ description: 'Reviewed summary.' });
  });

  it('deleteSkill and rejectSkill target the document and the staged proposal', async () => {
    const { client, calls } = skillClient();
    await client.deleteSkill('database-migration');
    await client.rejectSkill('docker-multi-stage');
    expect(calls[0].url).toBe('/api/skills/database-migration');
    expect(calls[0].opts.method).toBe('DELETE');
    expect(calls[1].url).toBe('/api/skills/pending/docker-multi-stage/reject');
    expect(JSON.parse(calls[1].opts.body)).toEqual({});
  });

  it('surfaces a rejected mutation: the 400 body reaches the caller', async () => {
    // Regression: `_json` returns null on a non-ok status, so a rejected edit used to look
    // like a successful save with no body. The skills API answers 400 with the sentence to
    // show, and the tab must be able to show it.
    const { client } = skillClient({
      handler: async () => ({
        ok: false,
        status: 400,
        json: async () => ({ status: 'error', error: 'Description must be between 10 and 300 characters (got 4)' }),
      }),
    });
    const res = await client.saveSkill({ name: 'x', description: 'tiny', instructions: 'x' });
    expect(res.status).toBe('error');
    expect(res.error).toContain('between 10 and 300');
    // A failed mutation must not overwrite the library the tab is rendering.
    expect(client.getSkills().skills).toEqual([]);
  });
});

// --- the panel ---------------------------------------------------------------

describe('SkillsPanel — the global library', () => {
  it('governs the library without any session being selected', async () => {
    // Regression: the tab used to be scoped to the selected session's workspace, so with no
    // session it could only say "select a session". The library is global now.
    const { client } = skillClient({ skills: [entry()] });
    render(<Notebook client={client} />);
    fireEvent.click(screen.getByRole('tab', { name: /Skills/ }));
    expect(screen.getByRole('region', { name: 'Skill library' })).toBeInTheDocument();
    expect(await screen.findByText('database-migration')).toBeInTheDocument();
    cleanup();
  });

  it('lists the inventory with its state and toggles enablement', async () => {
    const skills = [
      entry(),
      entry({ name: 'security-audit', description: 'Dependency scanning checklist.', enabled: false, body: '1. Scan.' }),
    ];
    const seen = [];
    const { client } = skillClient({
      skills,
      handler: async (url, opts, ctx) => {
        seen.push({ url, opts });
        if (url.includes('/enabled')) {
          const toggled = ctx.skills.map((s) => (s.name === 'security-audit' ? { ...s, enabled: true } : s));
          return { ok: true, json: async () => ({ ...ctx.body, skills: toggled, enabled: 2 }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);

    await screen.findByText('database-migration');
    expect(screen.getByLabelText('Enable database-migration').checked).toBe(true);
    expect(screen.getByLabelText('Enable security-audit').checked).toBe(false);

    await act(async () => {
      fireEvent.click(screen.getByLabelText('Enable security-audit'));
    });
    const toggleCall = seen.find((call) => call.url.includes('/enabled'));
    expect(JSON.parse(toggleCall.opts.body)).toEqual({ enabled: true });
    await waitFor(() => expect(screen.getByLabelText('Enable security-audit').checked).toBe(true));
    cleanup();
  });

  it('lists a malformed document with its warning and refuses to enable it', async () => {
    const skills = [entry({ name: 'broken-one', description: '', body: '', enabled: false, warning: 'frontmatter is not valid YAML' })];
    const { client } = skillClient({ skills });
    renderTab(client);

    await screen.findByText('broken-one');
    expect(screen.getByText(/frontmatter is not valid YAML/)).toBeInTheDocument();
    expect(screen.getByLabelText('Enable broken-one').disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Edit' }).disabled).toBe(true);
    cleanup();
  });

  it('renders the pending queue and approves a proposal after review', async () => {
    const pending = [proposal()];
    const approved = entry({ name: 'docker-multi-stage', description: 'Optimized multi-stage Dockerfile workflow.', origin: 'agent', enabled: true });
    const calls = [];
    const { client } = skillClient({
      pending,
      handler: async (url, opts, ctx) => {
        calls.push({ url, opts });
        if (url.includes('/approve')) {
          return { ok: true, json: async () => ({ ...ctx.body, skills: [approved], pending: [], enabled: 1 }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);

    await screen.findByText('docker-multi-stage');
    expect(screen.getByText('Smaller images.')).toBeInTheDocument();

    // The card opens the full instructions for review, and the operator can edit them.
    fireEvent.click(screen.getByRole('button', { name: /Review & Approve/ }));
    const dialog = screen.getByRole('dialog', { name: 'Review skill suggestion' });
    expect(within(dialog).getByDisplayValue('1. Build the builder stage.')).toBeInTheDocument();
    fireEvent.change(within(dialog).getByLabelText('Instructions (markdown)'), {
      target: { value: '1. Build.\n2. Copy the artifact.' },
    });
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Approve skill' }));
    });

    const approve = calls.find((call) => call.url.includes('/approve'));
    const sent = JSON.parse(approve.opts.body);
    expect(sent.instructions).toBe('1. Build.\n2. Copy the artifact.');
    // The modal closes on success and the proposal leaves the queue.
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Review skill suggestion' })).toBeNull());
    await waitFor(() => expect(screen.queryByText('Smaller images.')).toBeNull());
    expect(screen.getByText('agent')).toBeInTheDocument();
    cleanup();
  });

  it('rejects a proposal only after the confirmation', async () => {
    const calls = [];
    const { client } = skillClient({
      pending: [proposal()],
      handler: async (url, opts, ctx) => {
        calls.push({ url, opts });
        if (url.includes('/reject')) return { ok: true, json: async () => ({ ...ctx.body, pending: [] }) };
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);

    await screen.findByText('docker-multi-stage');
    fireEvent.click(screen.getByRole('button', { name: 'Reject / Dismiss' }));
    const dialog = await screen.findByRole('dialog', { name: "Dismiss 'docker-multi-stage'?" });
    expect(calls.some((call) => call.url.includes('/reject'))).toBe(false);

    // Declining changes nothing…
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /Dismiss/ })).toBeNull());
    expect(calls.some((call) => call.url.includes('/reject'))).toBe(false);

    // …accepting discards the staged proposal.
    fireEvent.click(screen.getByRole('button', { name: 'Reject / Dismiss' }));
    const again = await screen.findByRole('dialog', { name: /Dismiss/ });
    await act(async () => {
      fireEvent.click(within(again).getByRole('button', { name: 'Dismiss' }));
    });
    await waitFor(() => expect(calls.some((call) => call.url.includes('/reject'))).toBe(true));
    await waitFor(() => expect(screen.queryByText('Smaller images.')).toBeNull());
    cleanup();
  });

  it('creates a skill from the editor and keeps it open when the backend refuses', async () => {
    const calls = [];
    let refuse = true;
    const created = entry({ name: 'log-triage', description: 'Triage application logs by severity.', enabled: false });
    const { client } = skillClient({
      handler: async (url, opts, ctx) => {
        calls.push({ url, opts });
        if (opts.method === 'POST' && url === '/api/skills') {
          if (refuse) {
            return { ok: false, status: 400, json: async () => ({ status: 'error', error: 'Invalid skill name: must be lowercase alphanumeric with single hyphens' }) };
          }
          return { ok: true, json: async () => ({ ...ctx.body, skills: [created] }) };
        }
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);
    await screen.findByText(/no skills yet/);

    fireEvent.click(screen.getByRole('button', { name: '+ New skill' }));
    const dialog = screen.getByRole('dialog', { name: 'New skill' });
    fireEvent.change(within(dialog).getByLabelText('Name'), { target: { value: 'Log Triage' } });
    fireEvent.change(within(dialog).getByLabelText('Description'), { target: { value: 'Triage application logs by severity.' } });
    fireEvent.change(within(dialog).getByLabelText('Instructions (markdown)'), { target: { value: '1. Read the log.' } });
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Create skill' }));
    });

    // The backend's own sentence is shown, and what was typed is still there to fix.
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(/lowercase alphanumeric/);
    expect(within(dialog).getByDisplayValue('Log Triage')).toBeInTheDocument();

    // A create sends no previousName: it is not a rename.
    const first = calls.find((call) => call.url === '/api/skills' && call.opts.method === 'POST');
    expect(JSON.parse(first.opts.body).previousName).toBeNull();

    refuse = false;
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Create skill' }));
    });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'New skill' })).toBeNull());
    expect(screen.getByText('log-triage')).toBeInTheDocument();
    cleanup();
  });

  it('edits a skill with its document loaded, then deletes it after a confirmation', async () => {
    const calls = [];
    const { client } = skillClient({
      skills: [entry()],
      handler: async (url, opts, ctx) => {
        calls.push({ url, opts });
        if (opts.method === 'POST' && url === '/api/skills') {
          const sent = JSON.parse(opts.body);
          return { ok: true, json: async () => ({ ...ctx.body, skills: [entry({ name: sent.name, body: sent.instructions })] }) };
        }
        if (opts.method === 'DELETE') return { ok: true, json: async () => ({ ...ctx.body, skills: [], enabled: 0 }) };
        return { ok: true, json: async () => ctx.body };
      },
    });
    renderTab(client);
    await screen.findByText('database-migration');

    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    const dialog = screen.getByRole('dialog', { name: 'Edit skill' });
    // The inventory carries the body, so the editor opens on the real document.
    expect(within(dialog).getByDisplayValue(/Apply migrations/)).toBeInTheDocument();
    fireEvent.change(within(dialog).getByLabelText('Name'), { target: { value: 'database-migration-v2' } });
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Save changes' }));
    });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Edit skill' })).toBeNull());
    const saved = calls.find((call) => call.url === '/api/skills' && call.opts.method === 'POST');
    expect(JSON.parse(saved.opts.body).previousName).toBe('database-migration');

    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    const confirm = await screen.findByRole('dialog', { name: "Delete 'database-migration-v2'?" });
    await act(async () => {
      fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
    });
    const removed = calls.find((call) => call.opts.method === 'DELETE');
    expect(removed.url).toBe('/api/skills/database-migration-v2');
    await waitFor(() => expect(screen.getByText(/no skills yet/)).toBeInTheDocument());
    cleanup();
  });

  it('shows the library counts on the Notebook tab', async () => {
    const skills = [entry(), entry({ name: 'security-audit', description: 'Dependency scanning checklist.', enabled: false, body: 'x' })];
    const { client } = skillClient({ skills, pending: [proposal()] });
    render(<Notebook client={client} />);

    // The library is loaded for the badge as soon as the panel exists (the tab need not be
    // opened): the counts are the tab's summary of what the agent can see.
    await waitFor(() => expect(screen.getByText('Active: 1 | Pending: 1')).toBeInTheDocument());
    cleanup();
  });
});

// --- the editor modal --------------------------------------------------------

describe('SkillModal', () => {
  it('does not call the backend for an obviously empty form', async () => {
    const onSubmit = vi.fn();
    render(<SkillModal mode="new" initial={{}} onSubmit={onSubmit} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'Create skill' }));
    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByRole('alert')).toHaveTextContent('A skill needs a name.');
    cleanup();
  });

  it('closes on Escape and reports the description budget', () => {
    const onClose = vi.fn();
    render(<SkillModal mode="edit" initial={entry()} onSubmit={async () => ({ status: 'ok' })} onClose={onClose} />);
    expect(screen.getByText(/\d+ \/ 300 characters/)).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
    cleanup();
  });
});
