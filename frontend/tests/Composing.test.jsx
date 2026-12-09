import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, act } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';
import { HarnessClient } from '../src/client.js';
import {
  bindComposedCalls,
  callCharacters,
  composingCharacters,
  composingName,
  deepDiving,
  isComposing,
  settleComposedCall,
  upsertComposedCall,
} from '../src/composing.js';

/**
 * The **Composing** view: the tokens the model is spending while it writes a tool call.
 *
 * A tool call streams in as argument deltas (`ToolCall` events). They are never conversation
 * rows — the assembled `ToolCalls` event is what the transcript records — so before this the
 * operator watched nothing at all while a large file or command was generated. The projection
 * accumulates them per call index, the third tab renders them verbatim, the "deep diving…"
 * strip summarises them, and each entry clears when its own tool result arrives.
 */

describe('composing — folding the deltas', () => {
  it('groups deltas by call index, merging id, name and arguments', () => {
    // A delta carries the id/name only sometimes (typically the first) and the arguments only
    // sometimes, so every field merges; grouping is by index, not arrival order.
    let calls = upsertComposedCall([], { index: 0, call_id: 'c1', name: 'write', arguments: '{"file_path":' });
    calls = upsertComposedCall(calls, { index: 0, call_id: '', name: null, arguments: '"a.txt"' });
    calls = upsertComposedCall(calls, { index: 1, call_id: 'c2', name: 'bash', arguments: '{"command":"make' });
    calls = upsertComposedCall(calls, { index: 0, call_id: '', name: null, arguments: ',"content":"hi"}' });

    expect(calls).toHaveLength(2);
    expect(calls[0]).toMatchObject({ index: 0, call_id: 'c1', name: 'write' });
    expect(calls[0].arguments).toBe('{"file_path":"a.txt","content":"hi"}');
    expect(calls[1]).toMatchObject({ index: 1, call_id: 'c2', name: 'bash', arguments: '{"command":"make' });
    // A call with no delta yet is still addressable by its index.
    expect(composingName({ index: 3 })).toBe('tool #3');
    expect(isComposing(calls)).toBe(true);
    expect(isComposing([])).toBe(false);
    expect(callCharacters(calls[0])).toBe(36);
    expect(composingCharacters(calls)).toBe(36 + 16);
  });

  it('binds the authoritative ids from the assembled call, then clears per call', () => {
    // The argument deltas often carry no id at all, so `ToolCalls` closes that gap: clearing is
    // by `call_id`, and the backend reconciles the same way.
    let calls = upsertComposedCall([], { index: 0, name: 'write', arguments: '{"a":1}' });
    calls = upsertComposedCall(calls, { index: 1, name: 'bash', arguments: '{"b":2}' });
    calls = bindComposedCalls(calls, {
      calls: [
        { index: 0, call_id: 'c1', name: 'write', arguments: '{"a":1}' },
        { index: 1, call_id: 'c2', name: 'bash', arguments: '{"b":2}' },
      ],
    });
    expect(calls.map((call) => call.call_id)).toEqual(['c1', 'c2']);

    // One result clears exactly its own entry, so parallel calls clear independently…
    calls = settleComposedCall(calls, 'c1');
    expect(calls.map((call) => call.call_id)).toEqual(['c2']);
    // …and a result for a call that never streamed (no deltas at all) is a no-op.
    expect(settleComposedCall(calls, 'nope')).toHaveLength(1);
    expect(settleComposedCall(calls, '')).toHaveLength(1);
    expect(settleComposedCall(settleComposedCall(calls, 'c2'), 'c2')).toHaveLength(0);
  });
});

describe('composing — the deep diving rule', () => {
  const calls = [{ index: 0, name: 'write', arguments: '{"a":' }];

  it('stays out of the way while a call is being written', () => {
    // The composing view (inline at the bottom of the conversation) shows those tokens, so a strip
    // saying "composing write · 5 characters" above it would be the same sentence twice.
    expect(deepDiving({ sending: true, calls, lastActivity: Date.now() })).toEqual({ active: false, quiet: false });
  });

  it('stays out of the way while the harness compacts its own context', () => {
    // …for the same reason: the composing view draws the checkpoint being written.
    const compaction = { active: true, text: 'checkpoint so far', thinking: '', pruned: 0 };
    expect(deepDiving({ sending: true, calls: [], compaction, lastActivity: 0 }).active).toBe(false);
  });

  it('appears when the stream goes quiet, which is the wait for the provider', () => {
    // Nothing to read and nothing to watch, with the turn still open: the one state that looks like
    // a hung harness. It is the strip's whole job now.
    const state = deepDiving({ sending: true, calls: [], lastActivity: Date.now() - 5000 });
    expect(state).toEqual({ active: true, quiet: true });
    // Not sending: never. Prose or reasoning streaming (recent activity): not silent.
    expect(deepDiving({ sending: false, calls: [], lastActivity: 0 }).active).toBe(false);
    expect(deepDiving({ sending: true, calls: [], lastActivity: Date.now() }).active).toBe(false);
    // The threshold is configurable so the test does not race the clock.
    expect(deepDiving({ sending: true, calls: [], lastActivity: 100, now: 130, quietAfterMs: 50 }).active).toBe(false);
    expect(deepDiving({ sending: true, calls: [], lastActivity: 100, now: 200, quietAfterMs: 10 }).active).toBe(true);
  });
});

describe('HarnessClient — the composing buffer', () => {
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
    client._sessions.set('s1', {
      id: 's1',
      workspaceId: 'wp1',
      name: 'New',
      rows: [],
      status: 'idle',
      sending: false,
      composing: [],
    });
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    return { client, ws: FakeWS.instances[0] };
  }

  const event = (payload) => JSON.stringify({ type: 'event', event: payload });

  afterEach(() => {
    cleanup();
    FakeWS.instances = [];
  });

  it('accumulates the deltas and clears each call when its result lands', () => {
    const { client, ws } = connected();
    act(() => ws.receive(event({ type: 'UserMessage', text: 'write the file' })));
    act(() => ws.receive(event({ type: 'ToolCall', index: 0, call_id: 'c1', name: 'write', arguments: '{"file_' })));
    act(() => ws.receive(event({ type: 'ToolCall', index: 0, call_id: '', name: null, arguments: 'path":"a"}' })));

    let composing = client.getSession('s1').composing;
    expect(composing).toHaveLength(1);
    expect(composing[0].arguments).toBe('{"file_path":"a"}');
    expect(client.getSession('s1').sending).toBe(true);

    // The assembled call binds the id, and the deltas never became rows: the conversation
    // records the call, not its fragments.
    act(() => ws.receive(event({ type: 'ToolCalls', calls: [{ index: 0, call_id: 'c1', name: 'write', arguments: '{"file_path":"a"}' }] })));
    expect(client.getSession('s1').composing).toHaveLength(1);
    expect(client.getSession('s1').rows.some((row) => row.type === 'tool_calls')).toBe(true);

    act(() => ws.receive(event({ type: 'ToolResult', call_id: 'c1', content: 'wrote a' })));
    expect(client.getSession('s1').composing).toHaveLength(0);
    expect(client.getSession('s1').rows.some((row) => row.type === 'tool_result')).toBe(true);
  });

  it('clears on the turn boundaries, so nothing lingers into the next turn', () => {
    const { client, ws } = connected();
    for (const end of [
      { type: 'TurnComplete' },
      { type: 'TurnEnd', reason: 'finished' },
      { type: 'Stopped' },
      { type: 'Error', message: 'boom' },
    ]) {
      act(() => ws.receive(event({ type: 'ToolCall', index: 0, call_id: 'c1', name: 'bash', arguments: 'make' })));
      expect(client.getSession('s1').composing).toHaveLength(1);
      act(() => ws.receive(event(end)));
      expect(client.getSession('s1').composing).toHaveLength(0);
    }
  });

  it('shows the provider retry while the harness is waiting, and clears it when it answers', () => {
    // The turn is not failing — it is waiting — so there is no row for it, and what tells a waiting
    // turn from a frozen one is this metadata event (`harness_client::retry`'s schedule).
    const { client, ws } = connected();
    act(() => ws.receive(event({
      type: 'ProviderRetry',
      attempt: 1,
      delay_ms: 5000,
      error: 'http error: error sending request for url (https://api.example.com/v1/chat/completions)',
    })));

    const waiting = client.getSession('s1');
    expect(waiting.retry).toEqual({
      attempt: 1,
      delayMs: 5000,
      error: 'http error: error sending request for url (https://api.example.com/v1/chat/completions)',
    });
    expect(waiting.rows.some((row) => row.type === 'error')).toBe(false, 'a retry is not an error row');

    // The second failure moves the count and the wait on (10 s), and the third to 20.
    act(() => ws.receive(event({ type: 'ProviderRetry', attempt: 2, delay_ms: 10000, error: 'http error: refused' })));
    expect(client.getSession('s1').retry).toMatchObject({ attempt: 2, delayMs: 10000 });
    act(() => ws.receive(event({ type: 'ProviderRetry', attempt: 3, delay_ms: 20000, error: 'http error: refused' })));
    expect(client.getSession('s1').retry).toMatchObject({ attempt: 3, delayMs: 20000 });

    // The provider answered: the wait is over.
    act(() => ws.receive(event({ type: 'Content', text: 'hello' })));
    expect(client.getSession('s1').retry).toBeNull();

    // …and a turn that ends while waiting clears it too.
    act(() => ws.receive(event({ type: 'ProviderRetry', attempt: 1, delay_ms: 5000, error: 'http error: refused' })));
    act(() => ws.receive(event({ type: 'Stopped' })));
    expect(client.getSession('s1').retry).toBeNull();
  });

  it('drops the partial answer a retried attempt had streamed, and keeps one that streamed nothing', () => {
    // A provider whose body stops mid-answer (`http error: error decoding response body`) never
    // finished that reply. The retry carries `discard_partial`, and the content/thinking rows and
    // composing tool call it had streamed are dropped — the retried answer is the only one on
    // screen. A connect failure, which streamed nothing, carries no flag and discards nothing.
    const { client, ws } = connected();
    act(() => ws.receive(event({ type: 'Thinking', text: 'half a thought' })));
    act(() => ws.receive(event({ type: 'Content', text: 'half an answer' })));
    act(() => ws.receive(event({ type: 'ToolCall', index: 0, call_id: 'c1', name: 'read', arguments: '{"pa' })));
    expect(client.getSession('s1').rows.some((row) => row.type === 'content')).toBe(true);
    expect(client.getSession('s1').composing).toHaveLength(1);

    act(() => ws.receive(event({
      type: 'ProviderRetry',
      attempt: 1,
      delay_ms: 5000,
      error: 'http error: error decoding response body',
      discard_partial: true,
    })));
    const retried = client.getSession('s1');
    expect(retried.rows.some((row) => row.type === 'content' || row.type === 'thinking')).toBe(false, 'the dead attempt is gone');
    expect(retried.composing).toHaveLength(0);
    expect(retried.retry).toMatchObject({ attempt: 1, error: 'http error: error decoding response body' });

    // The provider that was never reached produced nothing, so the flag is absent and nothing is
    // dropped: the retry rule is not "clear the screen", it is "discard the unfinished attempt".
    act(() => ws.receive(event({ type: 'Content', text: 'still here' })));
    act(() => ws.receive(event({ type: 'ProviderRetry', attempt: 2, delay_ms: 10000, error: 'http error: refused' })));
    expect(client.getSession('s1').rows.some((row) => row.type === 'content' && row.text === 'still here')).toBe(true);
  });

  it('seeds the retry line from the snapshot, so connecting mid-wait is not blind', () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', rows: [], status: 'idle', sending: false, composing: [] });
    client._seedSession(client.getSession('s1'), {
      rows: [{ id: 'r1', type: 'user', text: 'hi' }],
      sending: true,
      retry: { attempt: 4, delay_ms: 60000, error: 'http error: error sending request for url (…)' },
    });
    expect(client.getSession('s1').retry).toEqual({
      attempt: 4,
      delayMs: 60000,
      error: 'http error: error sending request for url (…)',
    });
  });

  it('seeds the buffer from the snapshot, so a reload mid-composition is not blind', () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', rows: [], status: 'idle', sending: false, composing: [] });
    client._seedSession(client.getSession('s1'), {
      rows: [{ id: 'r1', type: 'user', text: 'hi' }],
      sending: true,
      composing: [{ index: 0, call_id: 'c1', name: 'write', arguments: '{"file_path":"a.txt"' }],
    });
    const session = client.getSession('s1');
    expect(session.sending).toBe(true);
    expect(session.composing[0].arguments).toBe('{"file_path":"a.txt"');
    expect(composingCharacters(session.composing)).toBe(20);
  });
});

describe('ConversationPanel — the composing view', () => {
  const SESSION = {
    id: 's1',
    name: 'Chat',
    model: 'gpt-4',
    visibility: 'listing',
    created: '',
    workspaceId: 'wp1',
    status: 'online',
    sending: true,
    questionsEnabled: true,
    pendingQuestion: null,
    contextLength: 0,
    pressureTokens: 0,
    rows: [{ id: 'r1', type: 'user', text: 'write the file' }],
    composing: [
      { index: 0, call_id: 'c1', name: 'write', arguments: '{"file_path":"a.txt","content":"hello' },
      { index: 1, call_id: '', name: null, arguments: '{"command":"make -j4' },
    ],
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

  afterEach(() => cleanup());

  it('is one view: the conversation, with no tab to switch to', () => {
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);
    expect(container.querySelectorAll('[role="tab"]')).toHaveLength(0);
    expect(screen.getByLabelText('Message input')).toBeInTheDocument();
    expect(container.querySelector('.conversation-panel__statusbar')).toBeInTheDocument();
  });

  it('shows every token of each call being written, verbatim, at the bottom of the conversation', () => {
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);

    const panels = container.querySelectorAll('.composing__call');
    expect(panels).toHaveLength(2);
    // The argument text is verbatim — the point is the token stream, not a parsed document.
    expect(panels[0].querySelector('.composing__name').textContent).toBe('write');
    expect(panels[0].querySelector('.composing__body').textContent).toBe('{"file_path":"a.txt","content":"hello');
    expect(panels[0].querySelector('.composing__count').textContent).toContain('37 characters');
    // A call whose name has not streamed in yet is still labelled and shown.
    expect(panels[1].querySelector('.composing__name').textContent).toBe('tool #1');
    expect(panels[1].querySelector('.composing__body').textContent).toBe('{"command":"make -j4');

    // It sits in the conversation, above the composer, after the transcript.
    const list = container.querySelector('.chat__messages');
    const view = container.querySelector('.chat__composing');
    const composer = container.querySelector('.chat__composer');
    expect(view).not.toBeNull();
    expect(list.compareDocumentPosition(view) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(view.compareDocumentPosition(composer) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it('folds each call to one line, previewing what is being written, and opens to the text', () => {
    // The composing view is foldable like everything else long in the conversation: folded it is
    // one summary line — the tool's name, how much has streamed, and the newest characters of the
    // arguments (the same one-line preview the thinking row shows). Opening it shows the arguments
    // verbatim and gives the rail that folds it back.
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);
    const panel = container.querySelector('.composing__call');
    expect(panel.tagName).toBe('DETAILS');
    expect(panel.classList.contains('foldable')).toBe(true);
    expect(panel.open).toBe(false);
    const summary = panel.querySelector('.composing__summary');
    expect(summary.querySelector('.msg__caret')).toBeTruthy();
    expect(summary.querySelector('.composing__name').textContent).toBe('write');
    expect(summary.querySelector('.composing__count').textContent).toContain('37 characters');
    // The tail is the arguments so far, on one line (short enough here that nothing is elided).
    const tail = summary.querySelector('.composing__tail');
    expect(tail.textContent).toBe('{"file_path":"a.txt","content":"hello');
    // Folded: no rail yet (nothing to fold back from), and the body is there for the expansion.
    expect(panel.querySelector('.fold-rail')).toBeNull();
    expect(panel.querySelector('.composing__body').textContent).toBe('{"file_path":"a.txt","content":"hello');

    panel.open = true;
    fireEvent(panel, new Event('toggle'));
    expect(screen.getByRole('button', { name: 'Collapse the call being written' })).toBeTruthy();
  });

  it('previews the *end* of a long call, elided at the start, on one line', () => {
    // The preview follows the stream: the newest characters are the ones worth watching, so a
    // past-the-limit body is clipped at the start (CSS clips it on the left — `.fold-tail`).
    const session = {
      ...SESSION,
      composing: [{ index: 0, call_id: 'c1', name: 'write', arguments: `${'x'.repeat(400)}\nTHE END` }],
    };
    const { container } = render(<ConversationPanel client={makeClient(session)} sessionId="s1" />);
    const tail = container.querySelector('.composing__tail');
    expect(tail.textContent.startsWith('…')).toBe(true);
    expect(tail.textContent.endsWith('THE END')).toBe(true);
    expect(tail.textContent.includes('\n')).toBe(false);
  });

  it('shows no preview for a call that has streamed nothing yet', () => {
    const session = { ...SESSION, composing: [{ index: 0, call_id: 'c1', name: 'bash', arguments: '' }] };
    const { container } = render(<ConversationPanel client={makeClient(session)} sessionId="s1" />);
    const summary = container.querySelector('.composing__summary');
    expect(summary.querySelector('.composing__count').textContent).toContain('0 characters');
    expect(summary.querySelector('.composing__tail')).toBeNull();
  });

  it('renders nothing at all when there is nothing being composed', () => {
    // "Appears only during its generation": no placeholder, no strip over a live stream.
    const idle = { ...SESSION, sending: false, composing: [] };
    const { container } = render(<ConversationPanel client={makeClient(idle)} sessionId="s1" />);
    expect(container.querySelector('.chat__composing')).toBeNull();
    expect(container.querySelector('.chat__deep-diving')).toBeNull();
    // …and the composer is still there, exactly where it was.
    expect(screen.getByLabelText('Message input')).toBeInTheDocument();
  });

  it('gives way to the strip when the stream goes quiet', () => {
    // With nothing being written and no activity for a while, the composing view has nothing to
    // say — the strip is what tells the operator the turn has not hung.
    const quiet = { ...SESSION, composing: [], lastActivity: 0 };
    const { container } = render(<ConversationPanel client={makeClient(quiet)} sessionId="s1" />);
    const strip = container.querySelector('.chat__deep-diving');
    expect(strip).not.toBeNull();
    expect(strip.textContent).toContain('deep diving…');
    expect(strip.textContent).toContain('waiting for the model');
    expect(container.querySelector('.chat__composing')).toBeNull();
  });

  it('hides the strip while there is nothing being composed and the stream is live', () => {
    // Prose/reasoning streaming is feedback already, so the strip stays out of the way (it
    // reappears only when the stream goes quiet — see the `deepDiving` unit tests).
    const live = { ...SESSION, composing: [], lastActivity: Date.now() };
    const { container } = render(<ConversationPanel client={makeClient(live)} sessionId="s1" />);
    expect(container.querySelector('.chat__deep-diving')).toBeNull();
  });

  it('stays away while the turn is suspended on a question', () => {
    // The harness is waiting on the *user* then, not the model, and the question card is the
    // feedback — "waiting for the model" would be a lie, and the composing view would be stale.
    const asking = {
      ...SESSION,
      composing: [],
      lastActivity: 0,
      pendingQuestion: { question_id: 'q1', questions: [{ question: 'Which one?', options: [] }] },
    };
    const { container } = render(<ConversationPanel client={makeClient(asking)} sessionId="s1" />);
    expect(container.querySelector('.chat__deep-diving')).toBeNull();
  });
});

describe('ConversationPanel — the provider retry', () => {
  class FakeWS {
    onopen = null; onclose = null; onerror = null; onmessage = () => {};
    constructor() { FakeWS.instances.push(this); }
    send() {} receive(data) { this.onmessage({ data }); } close() {}
  }
  FakeWS.instances = [];

  it('draws the wait with its interval, its attempt and the provider\u2019s own words', async () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', {
      id: 's1',
      workspaceId: 'wp1',
      name: 'Chat',
      rows: [],
      status: 'idle',
      sending: false,
      composing: [],
    });
    client._workspaces = [];
    client.connect(client.getSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);

    act(() => FakeWS.instances[0].receive(JSON.stringify({
      type: 'event',
      event: {
        type: 'ProviderRetry',
        attempt: 1,
        delay_ms: 5000,
        error: 'http error: error sending request for url (https://api.example.com/v1/chat/completions)',
      },
    })));

    expect(await screen.findByText('provider connection')).toBeInTheDocument();
    expect(screen.getByText('retrying in 5s · attempt 1')).toBeInTheDocument();
    expect(screen.getByText(/error sending request for url/)).toBeInTheDocument();

    // The provider answers: the wait goes, and the reply takes its place.
    act(() => FakeWS.instances[0].receive(JSON.stringify({ type: 'event', event: { type: 'Content', text: 'hello' } })));
    expect(screen.queryByText('provider connection')).toBeNull();
    expect(screen.getByText('hello')).toBeInTheDocument();
  });
});
