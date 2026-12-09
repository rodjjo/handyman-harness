import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, within } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';
import { HarnessClient } from '../src/client.js';
import {
  applyEvent,
  conversationMessageCount,
  conversationRows,
  isInjectedContext,
  jobNotice,
  resultFailed,
  scheduledJob,
  toolResultsById,
} from '../src/rows.js';

/**
 * The conversation panel's two views of a turn.
 *
 * The **conversation** tab is for reading: turns, replies, and one short line per side
 * effect (an injected frame, a background-job notice, a tool batch with its outcome).
 * The **details** tab is for auditing what the model was given: every injected frame in
 * full, every tool argument and result, with the prose reduced to `<user turn>` /
 * `<assistant turn>` markers — and no input controls. Both share the status bar below.
 */

const JOBS = {
  subscribe() { return () => {}; },
  getSession: () => null,
};

function makeClient(session) {
  return {
    subscribe() { return () => {}; },
    getSession: () => session,
    getContextLength: () => null,
    getProviders: () => [],
    getWorkspaces: () => [],
    connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    setQuestionsEnabled() {}, answerQuestion() {}, cancelQuestion() {},
  };
}

const SESSION = {
  id: 's1',
  name: 'Chat',
  model: 'gpt-4',
  visibility: 'listing',
  created: '',
  workspaceId: 'wp1',
  status: 'online',
  sending: false,
  questionsEnabled: true,
  pendingQuestion: null,
  contextLength: 0,
  pressureTokens: 0,
  rows: [
    {
      id: 'sp',
      type: 'system_prompt',
      text: 'You are a helpful assistant running inside the harness.\nUse `read` instead of cat.',
    },
    {
      id: 'r0',
      type: 'instructions',
      text: '<system-reminder>\nInstructions from: AGENTS.md\n\n# Repo rules\nrun cargo check first\n</system-reminder>',
    },
    { id: 'r1', type: 'user', text: 'do the thing' },
    {
      id: 'r2',
      type: 'user',
      text: 'Time sampled while preparing turn 1, step 1: 2026-09-13 00:00:00 UTC\nElapsed since the preceding step context: none.',
    },
    { id: 'r3', type: 'thinking', text: 'weighing options' },
    { id: 'r4', type: 'tool_calls', tool_calls: [{ index: 0, call_id: 'c1', name: 'read', arguments: '{"file_path":"a.txt"}' }] },
    { id: 'r5', type: 'tool_result', call_id: 'c1', content: "Read 'a.txt':\n  1│hello" },
    { id: 'r6', type: 'tool_calls', tool_calls: [{ index: 0, call_id: 'c2', name: 'bash', arguments: '{"command":"exit 1"}' }] },
    { id: 'r7', type: 'tool_result', call_id: 'c2', content: '(no output) [exit code: 1]' },
    {
      id: 'r8',
      type: 'user',
      text: 'background job bash-1 (bash: make) finished [status: completed, exit 0]. Read its output with job_output.',
    },
    { id: 'r9', type: 'content', text: 'all done' },
  ],
};

describe('rows — the two conversation projections', () => {
  it('decodes a background-job notice without matching an ordinary message', () => {
    const notice = jobNotice('background job bash-7 (bash: make -j4) finished [status: completed, exit 0]. Read its output with job_output.');
    expect(notice).toEqual({ job_id: 'bash-7', status: '[status: completed, exit 0]' });
    expect(jobNotice('please run the background job later')).toBeNull();
    expect(jobNotice('background job bash-1 (bash: x) finished')).toBeNull();
    // A notice is *not* engine context: it is a real (harness-authored) turn.
    expect(isInjectedContext('background job bash-1 (bash: x) finished [status: killed]. Read its output with job_output.')).toBe(false);
  });

  it('recognises a scheduled job and a failed result', () => {
    expect(scheduledJob('started background job bash-3')).toBe('bash-3');
    expect(scheduledJob('(no output)')).toBeNull();

    expect(resultFailed("Error running tool 'read': missing")).toBe(true);
    expect(resultFailed('tool error: unknown tool')).toBe(true);
    expect(resultFailed('(no output) [exit code: 1]')).toBe(true);
    expect(resultFailed('[status: failed, spawn failed: nope]')).toBe(true);
    expect(resultFailed('(no output) [exit code: 0]')).toBe(false);
    expect(resultFailed("Read 'a.txt':\n  1│hello")).toBe(false);
  });

  it('pairs each call with its result, and keeps the engine frames out of the conversation', () => {
    const results = toolResultsById(SESSION.rows);
    expect(results.get('c1')).toContain('hello');
    expect(results.get('c2')).toContain('[exit code: 1]');

    const conversation = conversationRows(SESSION.rows);
    expect(conversation.some((row) => row.type === 'tool_result')).toBe(false);
    expect(conversation.filter((row) => row.type === 'tool_calls')).toHaveLength(2);
    // The engine's injected context frames are debugging information: the conversation
    // does not show them at all (the API's row list keeps them), while the workspace
    // instructions it *names* stay.
    expect(conversation.some((row) => row.type === 'user' && isInjectedContext(row.text))).toBe(false);
    expect(conversation.some((row) => row.type === 'instructions')).toBe(true);

    // A result whose call row is gone (compacted history) is kept, not silently dropped.
    const orphan = { id: 'x', type: 'tool_result', call_id: 'gone', content: 'old' };
    expect(conversationRows([orphan])).toEqual([orphan]);
  });

  it('folds the system-prompt injection into a row of its own', () => {
    // The prompt is never part of the transcript, so this event is the conversation's only
    // trace of it — and it must not be counted as a message either.
    const rows = applyEvent([], { type: 'SystemPrompt', text: 'You are a helpful assistant.' });
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ type: 'system_prompt', text: 'You are a helpful assistant.' });
    expect(conversationMessageCount(rows)).toBe(0);
  });

  it('counts messages, not rows', () => {
    // One command, one reply: the thinking, the tool rows and the injections are parts of
    // the turn, and the job notice was written by the harness.
    expect(conversationMessageCount(SESSION.rows)).toBe(2);
  });
});

describe('ConversationPanel — the conversation view', () => {
  afterEach(() => cleanup());

  it('shows turns and replies, with one short line per side effect', () => {
    render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);

    // The input controls live on this tab.
    expect(screen.getByLabelText('Message input')).toBeInTheDocument();

    // The human's message and the agent's reply are prose.
    expect(screen.getByText('do the thing')).toBeInTheDocument();
    expect(screen.getByText('all done')).toBeInTheDocument();

    // The injected workspace rules are *named*, not repeated: the row says which file was
    // injected, and the frame itself is behind the **Details** button (asserted below).
    const instructions = document.querySelector('.msg--instructions');
    expect(instructions.textContent).toContain('workspace instructions injected');
    expect(instructions.textContent).toContain('AGENTS.md');
    expect(instructions.querySelector('.msg__body')).toBeNull();
    expect(screen.queryByText(/run cargo check first/)).toBeNull();

    // The system prompt is *mentioned* (with its size), never printed.
    const prompt = document.querySelector('.msg--system-prompt');
    expect(prompt.textContent).toContain('system prompt injected');
    expect(prompt.textContent).toContain('characters');
    expect(prompt.querySelector('.msg__body')).toBeNull();
    expect(screen.queryByText(/Use `read` instead of cat/)).toBeNull();

    // The engine's own context frames have no row at all: they are debugging information
    // for the model, and the API's row list is where they stay available.
    expect(document.querySelector('.msg--context')).toBeNull();
    expect(screen.queryByText(/Time sampled while preparing turn 1, step 1/)).toBeNull();
    expect(screen.queryByText(/context injected/)).toBeNull();

    // The job notice is a short line naming the job and its status.
    const job = document.querySelector('.msg--job');
    expect(job.textContent).toContain('background job bash-1 finished');
    expect(job.textContent).toContain('[status: completed, exit 0]');

    // Each tool batch is one line with its outcome, and the outputs are folded in.
    const tools = [...document.querySelectorAll('.msg--tools')];
    expect(tools).toHaveLength(2);
    expect(tools[0].textContent).toContain('read');
    expect(tools[0].textContent).toContain('ok');
    expect(tools[1].textContent).toContain('bash');
    expect(tools[1].textContent).toContain('error');
    expect(tools[1].querySelector('.msg__body').textContent).toContain('[exit code: 1]');
  });

  it('keeps the composer and the status bar while streaming', () => {
    const sending = { ...SESSION, sending: true };
    const { container } = render(<ConversationPanel client={makeClient(sending)} sessionId="s1" />);
    expect(screen.getByRole('button', { name: 'Stop response' })).toBeInTheDocument();
    expect(container.querySelector('.conversation-panel__statusbar').textContent).toContain('working…');
  });
});

describe('ConversationPanel — the frames the conversation keeps a row for', () => {
  afterEach(() => cleanup());

  it('says the rules were injected, and opens the frame the model read in a dialog', () => {
    // The workspace instructions and the system prompt are the operator's business — "what rules is
    // the agent running under?" — but their text is long, so the row states the facts and a
    // **Details** button opens the frame itself in a dialog (inline, a system prompt would push the
    // whole conversation down for something a reader consults once).
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);

    const instructions = container.querySelector('.msg--instructions');
    expect(instructions.querySelector('.msg__note-label').textContent).toBe('workspace instructions injected');
    expect(instructions.querySelector('.msg__note-detail').textContent).toContain('AGENTS.md');
    // The frame's text is not on screen until asked for, and no dialog is open yet.
    expect(container.textContent).not.toContain('run cargo check first');
    expect(screen.queryByRole('dialog')).toBeNull();

    const prompt = container.querySelector('.msg--system-prompt');
    expect(prompt.querySelector('.msg__note-label').textContent).toBe('system prompt injected');
    expect(prompt.querySelector('.msg__note-detail').textContent).toContain('characters');

    // One button per frame, and both announce that they open a dialog.
    const buttons = screen.getAllByRole('button', { name: 'Details' });
    expect(buttons).toHaveLength(2);
    expect(buttons.every((button) => button.getAttribute('aria-haspopup') === 'dialog')).toBe(true);

    // The instructions' own button opens *that* frame…
    fireEvent.click(instructions.querySelector('.msg__details-toggle'));
    const frame = screen.getByRole('dialog', { name: 'Workspace instructions' });
    const text = frame.querySelector('.frame-modal__text');
    expect(text.textContent).toContain('run cargo check first');
    expect(text.textContent).not.toContain('You are a helpful assistant');
    expect(frame.querySelector('.frame-modal__detail').textContent).toContain('AGENTS.md');
    // …and Escape closes it, like every other dialog.
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();

    // The prompt's button opens the prompt, not the instructions, and the × closes it.
    fireEvent.click(prompt.querySelector('.msg__details-toggle'));
    const promptFrame = screen.getByRole('dialog', { name: 'System prompt' });
    expect(promptFrame.querySelector('.frame-modal__text').textContent).toContain('Use `read` instead of cat');
    expect(promptFrame.querySelector('.frame-modal__text').textContent).not.toContain('run cargo check first');
    // Both closes work (the header × and the footer button); the header one is first.
    const closes = within(promptFrame).getAllByRole('button', { name: 'Close' });
    expect(closes).toHaveLength(2);
    fireEvent.click(closes[0]);
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('never shows the engine\'s own injected context frames', () => {
    // The per-step temporal anchors and the runtime snapshots are context the *model* was given,
    // not conversation: they are dropped by the projection, and there is no view that prints them.
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);
    expect(container.querySelector('.msg--context')).toBeNull();
    expect(container.textContent).not.toContain('Time sampled while preparing turn');
  });

  it('is the conversation alone: no tab strip, just the view and its composer', () => {
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);
    expect(screen.getByLabelText('Message input')).toBeInTheDocument();
    // Nothing to switch to: the auditing tab and the composing tab are both gone, the latter's
    // content having moved into the conversation itself.
    expect(container.querySelectorAll('[role="tab"]')).toHaveLength(0);
    expect(container.querySelector('.conversation-panel__statusbar')).toBeInTheDocument();
  });
});

describe('HarnessClient — re-reading a session\'s snapshot', () => {
  const noopWebSocket = () => ({
    onopen: null, onclose: null, onerror: null, onmessage: null,
    send() {}, close() {}, addEventListener() {}, removeEventListener() {},
  });

  it('re-reads the snapshot, picking up frames the stream never broadcast', async () => {
    // A snapshot is the authoritative row list: a per-step temporal anchor is recorded on the log
    // without a live event, so only a re-read carries it.
    const calls = [];
    const snapshot = {
      name: 'Chat',
      rows: [
        { id: 'r1', type: 'user', text: 'hi' },
        { id: 'r2', type: 'user', text: 'Time sampled while preparing turn 1, step 2: 2026-09-13 00:00:00 UTC\nElapsed since the preceding step context: 1s.' },
      ],
      sending: true,
    };
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => snapshot };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 'Chat', visibility: 'listing', created: '', rows: [] });

    const res = await client.refreshSession('s1');
    expect(calls[0].url).toContain('/api/session?session_id=s1');
    expect(res).toEqual(snapshot);
    // Every row is seeded — including the injected frame — and the server's turn state wins.
    expect(client.getSession('s1').rows.map((row) => row.id)).toEqual(['r1', 'r2']);
    expect(client.getSession('s1').sending).toBe(true);
    expect(conversationMessageCount(client.getSession('s1').rows)).toBe(1);

    // An unknown session is a no-op, never a crash.
    expect(await client.refreshSession('nope')).toBeNull();
    expect(calls).toHaveLength(1);
  });
});

describe('ConversationPanel — the connection status', () => {
  afterEach(() => cleanup());

  it('shows it once, in the panel header, with no second copy in the view', () => {
    // Two copies used to say the same thing in different words: "Connected" in the panel header and
    // "Online" inside the conversation view. The header's is the survivor, and the view adds none.
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);

    const statuses = () => container.querySelectorAll('.conversation-panel__status, .chat__status');
    expect(statuses()).toHaveLength(1);
    expect(container.querySelector('.conversation-panel__status').textContent).toBe('Connected');

    // It sits in the panel header, above the view it describes.
    const header = container.querySelector('.conversation-panel__header');
    const body = container.querySelector('.conversation-panel__body');
    expect(header.contains(container.querySelector('.conversation-panel__status'))).toBe(true);
    expect(header.compareDocumentPosition(body) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(container.querySelectorAll('[role="tab"]')).toHaveLength(0);
  });
});

