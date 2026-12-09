import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, cleanup, act } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';
import ComposingPanel from '../src/ComposingPanel.jsx';
import DeepDiving from '../src/DeepDiving.jsx';
import { HarnessClient } from '../src/client.js';
import {
  compactionCharacters,
  compactionThinkingCharacters,
  deepDiving,
  endCompaction,
  hasCompaction,
  isCompacting,
  isCompactionThinking,
  noteCompactionProgress,
  noteCompactionPruned,
  noteCompactionThinking,
  startCompaction,
} from '../src/composing.js';

/**
 * **Compaction feedback**: watching the harness compress its own context.
 *
 * Stage 2 of compaction is a *model call* — the harness sends the span it wants to forget and
 * asks for a checkpoint — so on a large context it is tens of seconds in which the transcript
 * stops moving and the context meter only drops at the end. Before this the operator could not
 * tell a working harness from a hung one.
 *
 * The backend streams that call (`CompactionProgress` / `CompactionThinking`), the third tab
 * renders it live, and the "deep diving…" strip gets a compaction headline of its own.
 */

/** A checkpoint fragment whose length is computed, so the assertions cannot drift from it. */
const CHECKPOINT = 'Session passphrase: ZEBRA-7. Codename: MERIDIAN-7.';

describe('compaction — folding the stream', () => {
  it('accumulates the checkpoint, keeping the reasoning apart', () => {
    // The reasoning is not the checkpoint: a reasoning model deliberates over what to keep
    // before writing a word, and mixing the two would corrupt the checkpoint the operator reads.
    let state = startCompaction(null);
    expect(state).toMatchObject({ active: true, text: '', thinking: '' });

    state = noteCompactionThinking(state, 'The user asked for a passphrase');
    state = noteCompactionThinking(state, ' — keep it verbatim.');
    state = noteCompactionProgress(state, 'Session passphrase: ZEBRA-1.');
    state = noteCompactionProgress(state, ' Codename: MERIDIAN-1.');

    expect(compactionCharacters(state)).toBe('Session passphrase: ZEBRA-1. Codename: MERIDIAN-1.'.length);
    expect(compactionThinkingCharacters(state)).toBe('The user asked for a passphrase — keep it verbatim.'.length);
    expect(state.text).toContain('ZEBRA-1');
    expect(state.text).not.toContain('deliberates');
    expect(isCompacting(state)).toBe(true);
    // Reasoning first, then the checkpoint: the phase the strip names flips when it starts.
    expect(isCompactionThinking({ thinking: 'hmm', text: '' })).toBe(true);
    expect(isCompactionThinking(state)).toBe(false);
  });

  it('carries the Stage-1 prune count across the pass start, and clears the view when it ends', () => {
    // The pruner runs *before* the plan is announced, so its event arrives first: a start that
    // wiped the count would lose the only record of what pruning did.
    let state = noteCompactionPruned(null, 3);
    expect(state.pruned).toBe(3);
    state = startCompaction(state);
    expect(state.pruned).toBe(3);
    state = noteCompactionProgress(state, 'checkpoint');
    expect(isCompacting(state)).toBe(true);
    // The end of the pass is the end of the live view: a finished compaction must not keep
    // occupying the strip or the Composing tab (that was the bug — the strip went on saying
    // "compacting context…" so "deep diving…" never came back for the rest of the turn).
    expect(endCompaction(state)).toBeNull();
    // A pass with neither text nor reasoning is still worth showing while it is fresh, because it
    // pruned something; it is retired at the next step boundary (see the client test below).
    expect(hasCompaction({ active: false, text: '', thinking: '', pruned: 1 })).toBe(true);
    expect(hasCompaction({ active: false, text: '', thinking: '', pruned: 0 })).toBe(false);
    expect(hasCompaction(null)).toBe(false);
  });
});

describe('compaction — the strip', () => {
  it('leaves the strip for the checkpoint being written (the view has it)', () => {
    // The composing view draws the reasoning and the checkpoint, so the strip must not say the same
    // thing above it — no headline, and no character count to duplicate.
    const state = deepDiving({ sending: true, calls: [], compaction: { active: true, text: 'x'.repeat(120), thinking: '' }, lastActivity: Date.now() });
    expect(state.active).toBe(false);

    const thinking = deepDiving({ sending: true, calls: [], compaction: { active: true, text: '', thinking: 'y'.repeat(40) }, lastActivity: Date.now() });
    expect(thinking.active).toBe(false);
  });

  it('hands the strip back as soon as the pass is over', () => {
    // The regression: a finished pass kept the strip. Once `active` is false the ordinary rule
    // owns it again — "waiting for the model" when the stream is quiet, and nothing while prose is
    // streaming.
    expect(deepDiving({ sending: true, calls: [], compaction: { active: false, text: 'a checkpoint', thinking: 'some reasoning' }, lastActivity: Date.now() }).active).toBe(false);
    expect(deepDiving({ sending: true, calls: [], compaction: { active: false, text: 'a checkpoint' }, lastActivity: Date.now() - 5000 })).toEqual({ active: true, quiet: true });
    // …and a tool call being written shows its own view, not a stale compaction headline.
    expect(deepDiving({ sending: true, calls: [{ index: 0, name: 'write', arguments: '{"a":' }], compaction: { active: false, text: 'a checkpoint' }, lastActivity: Date.now() }).active).toBe(false);
  });

  it('stays out while a pass runs, and while the turn is over', () => {
    // Both can be true (a call finished streaming, the step then compacts): the checkpoint view
    // shows it either way.
    const both = deepDiving({
      sending: true,
      calls: [{ index: 0, name: 'write', arguments: '{"a":' }],
      compaction: { active: true, text: 'cp', thinking: '' },
      lastActivity: Date.now(),
    });
    expect(both.active).toBe(false);
    // Not sending: never, whatever the leftover state says.
    expect(deepDiving({ sending: false, calls: [], compaction: { active: true, text: 'cp' }, lastActivity: 0 }).active).toBe(false);
  });

  it('renders nothing while a pass runs, so the checkpoint view is the only thing saying it', () => {
    const { container } = render(
      <DeepDiving
        sending
        composing={[]}
        compaction={{ active: true, text: CHECKPOINT, thinking: '' }}
        lastActivity={Date.now()}
      />,
    );
    expect(container.querySelector('.chat__deep-diving')).toBeNull();
    cleanup();
  });
});

describe('ComposingPanel — the live checkpoint', () => {
  it('shows the reasoning, then the checkpoint, with the pass phase', () => {
    render(
      <ComposingPanel
        sending
        composing={[]}
        compaction={{ active: true, text: CHECKPOINT, thinking: 'Keep the passphrase.', pruned: 2 }}
      />,
    );
    expect(screen.getByText('context compaction')).toBeTruthy();
    expect(screen.getByText(new RegExp(`writing the checkpoint · ${CHECKPOINT.length} characters · 2 tool results pruned`))).toBeTruthy();
    expect(screen.getByLabelText('compaction reasoning being written').textContent).toBe('Keep the passphrase.');
    expect(screen.getByLabelText('context checkpoint being written').textContent).toBe(CHECKPOINT);
    cleanup();
  });

  it('folds to one line, previewing the checkpoint as it is written', () => {
    // The compaction pass is foldable like the composing view and the thinking row: folded it is
    // one summary line — the phase, and the newest characters of what the summarizer is writing —
    // and opening it shows the reasoning and the checkpoint themselves.
    const { container } = render(
      <ComposingPanel
        sending
        composing={[]}
        compaction={{ active: true, text: CHECKPOINT, thinking: 'Keep the passphrase.', pruned: 2 }}
      />,
    );
    const panel = container.querySelector('.composing__call--compaction');
    expect(panel.tagName).toBe('DETAILS');
    expect(panel.classList.contains('foldable')).toBe(true);
    expect(panel.open).toBe(false);
    const summary = panel.querySelector('.composing__summary');
    expect(summary.querySelector('.msg__caret')).toBeTruthy();
    expect(summary.querySelector('.composing__count').textContent).toContain('writing the checkpoint');
    const tail = summary.querySelector('.composing__tail');
    expect(tail.getAttribute('aria-label')).toBe('Current checkpoint');
    expect(tail.textContent.endsWith(CHECKPOINT.slice(-20))).toBe(true);
    // The full text is still there for the expansion.
    expect(container.querySelector('.composing__body').textContent).toBe('Keep the passphrase.');
    cleanup();
  });

  it('previews the reasoning before there is a checkpoint, and nothing once the pass is over', () => {
    // A reasoning model deliberates before writing a word: that is what the folded line shows while
    // it does. A finished pass has nothing being written, so it keeps only its phase line.
    const { container } = render(
      <ComposingPanel sending composing={[]} compaction={{ active: true, text: '', thinking: 'Weighing what to keep and what to drop.' }} />,
    );
    const tail = container.querySelector('.composing__tail');
    expect(tail.getAttribute('aria-label')).toBe('Current compaction reasoning');
    expect(tail.textContent).toBe('Weighing what to keep and what to drop.');
    cleanup();

    const done = render(
      <ComposingPanel sending={false} composing={[]} compaction={{ active: false, text: CHECKPOINT, thinking: 'done thinking' }} />,
    );
    expect(done.container.querySelector('.composing__tail')).toBeNull();
    expect(done.container.querySelector('.composing__summary').textContent).toContain('checkpoint committed');
    cleanup();
  });

  it('renders nothing at all for a pass that is over and left no note', () => {
    // The view is for what is being written *now*: a committed checkpoint is a context node, and a
    // finished pass must not leave a panel behind — nor an empty state where the composer goes.
    const { container } = render(<ComposingPanel sending composing={[]} compaction={null} />);
    expect(screen.queryByText('context compaction')).toBeNull();
    expect(container.querySelector('.chat__composing')).toBeNull();
    cleanup();
  });

  it('explains a pass that produced no checkpoint (pruning alone was enough)', () => {
    render(<ComposingPanel sending composing={[]} compaction={{ active: false, text: '', thinking: '', pruned: 4 }} />);
    expect(screen.getByText(/checkpoint committed · 4 tool results pruned/)).toBeTruthy();
    expect(screen.getByText(/No checkpoint text was needed/)).toBeTruthy();
    cleanup();
  });

  it('renders nothing while the session is idle', () => {
    const { container } = render(<ComposingPanel sending={false} composing={[]} compaction={null} />);
    expect(container.querySelector('.chat__composing')).toBeNull();
    cleanup();
  });

  it('draws the running pass in the conversation, with no tab to light', () => {
    const session = {
      id: 's1',
      name: 'Chat',
      workspaceId: 'wp1',
      status: 'online',
      sending: true,
      questionsEnabled: true,
      pendingQuestion: null,
      contextLength: 0,
      pressureTokens: 0,
      rows: [],
      composing: [],
      compaction: { active: true, text: 'checkpoint so far', thinking: '' },
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      getWorkspaces: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
      setQuestionsEnabled() {}, answerQuestion() {}, cancelQuestion() {},
    };
    const { container } = render(<ConversationPanel client={client} sessionId="s1" />);
    expect(container.querySelectorAll('[role="tab"]')).toHaveLength(0);
    expect(container.querySelector('.chat__composing')).not.toBeNull();
    expect(screen.getByText('context compaction')).toBeTruthy();
    expect(screen.getByText(/writing the checkpoint/)).toBeTruthy();
    cleanup();
  });
});

describe('HarnessClient — the compaction buffer', () => {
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
      compaction: null,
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

  it('folds the prune, start, progress, thinking and end events in order', () => {
    const { client, ws } = connected();
    // The real order: Stage 1 prunes (it runs first), then the plan announces the pass, and only
    // then does the summarizer start writing.
    act(() => ws.receive(event({ type: 'CompactionPrune', shadowed_price: 10, pruned: [{ call_id: 'c1' }, { call_id: 'c2' }] })));
    act(() => ws.receive(event({ type: 'CompactionStart' })));
    act(() => ws.receive(event({ type: 'CompactionThinking', text: 'deciding what to keep' })));
    act(() => ws.receive(event({ type: 'CompactionProgress', text: 'Session passphrase: ZEBRA-2.' })));
    act(() => ws.receive(event({ type: 'CompactionProgress', text: ' Codename: MERIDIAN-2.' })));

    let compaction = client.getSession('s1').compaction;
    expect(compaction).toMatchObject({ active: true, pruned: 2, thinking: 'deciding what to keep' });
    expect(compaction.text).toBe('Session passphrase: ZEBRA-2. Codename: MERIDIAN-2.');

    // The pass ends: the live view goes with it, so the strip and the tab go back to normal.
    act(() => ws.receive(event({ type: 'CompactionEnd', error: null })));
    expect(client.getSession('s1').compaction).toBeNull();
  });

  it('retires the finished pass through the real reducer, leaving the strip for silence', () => {
    // The reported symptom, end to end on the client side: the pass runs, ends, and the model goes
    // on to write a tool call. The *view* shows the checkpoint while it is written and the call
    // afterwards; the strip is only for the silent moment in between.
    const { client, ws } = connected();
    act(() => ws.receive(event({ type: 'CompactionStart' })));
    act(() => ws.receive(event({ type: 'CompactionProgress', text: 'Session passphrase: ZEBRA-5.' })));
    let session = client.getSession('s1');
    // A running pass is the view's business, not the strip's.
    expect(deepDiving({ sending: true, calls: session.composing, compaction: session.compaction, lastActivity: Date.now() }).active).toBe(false);
    expect(session.compaction.text).toContain('ZEBRA-5');

    act(() => ws.receive(event({ type: 'CompactionEnd', error: null })));
    act(() => ws.receive(event({ type: 'ToolCall', index: 0, call_id: 'c9', name: 'write', arguments: '{"file_path":' })));
    session = client.getSession('s1');
    const strip = deepDiving({ sending: true, calls: session.composing, compaction: session.compaction, lastActivity: Date.now() });
    expect(strip.active).toBe(false);

    // …and an idle moment after the pass says "waiting for the model", never the pass's own words.
    expect(deepDiving({ sending: true, calls: [], compaction: client.getSession('s1').compaction, lastActivity: Date.now() - 5000 })).toEqual({ active: true, quiet: true });
  });

  it('retires a prune-only note at the next step boundary', () => {
    // A pass that only pruned tool results announces no start and no end, so its note would
    // otherwise sit in the Composing tab for the rest of the turn.
    const { client, ws } = connected();
    act(() => ws.receive(event({ type: 'CompactionPrune', shadowed_price: 10, pruned: [{ call_id: 'c1' }] })));
    expect(client.getSession('s1').compaction.pruned).toBe(1);
    act(() => ws.receive(event({ type: 'StepStart' })));
    expect(client.getSession('s1').compaction).toBeNull();
    // A *running* pass survives the step boundary, of course.
    act(() => ws.receive(event({ type: 'CompactionStart' })));
    act(() => ws.receive(event({ type: 'CompactionProgress', text: 'half a checkpoint' })));
    act(() => ws.receive(event({ type: 'StepStart' })));
    expect(client.getSession('s1').compaction.text).toBe('half a checkpoint');
  });

  it('clears at the turn boundaries, so nothing lingers into the next turn', () => {
    const { client, ws } = connected();
    for (const end of [
      { type: 'TurnComplete' },
      { type: 'TurnEnd', reason: 'finished' },
      { type: 'Stopped' },
      { type: 'Error', message: 'boom' },
    ]) {
      act(() => ws.receive(event({ type: 'CompactionStart' })));
      act(() => ws.receive(event({ type: 'CompactionProgress', text: 'checkpoint' })));
      expect(client.getSession('s1').compaction).toBeTruthy();
      act(() => ws.receive(event(end)));
      expect(client.getSession('s1').compaction).toBeNull();
    }
  });

  it('seeds the pass from the snapshot, and clears it when the snapshot no longer carries one', () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', rows: [], status: 'idle', sending: false, composing: [], compaction: null });
    client._seedSession(client.getSession('s1'), {
      rows: [],
      sending: true,
      compaction: { active: true, text: 'checkpoint so far', thinking: 'thinking so far' },
    });
    const session = client.getSession('s1');
    expect(session.compaction).toMatchObject({ active: true, text: 'checkpoint so far', thinking: 'thinking so far' });
    // A snapshot that carries no pass is authoritative: the backend omits the field exactly when
    // no pass is live, so coming back to a session whose pass ended while it was unselected must
    // not keep the panel.
    client._seedSession(session, { rows: [], sending: true });
    expect(session.compaction).toBeNull();
  });

  it('clears a pass that ended while the session was not being watched', () => {
    // Regression: the backend omits `compaction` when nothing is live, and the client used to
    // clear its state only when the key was *present*. A pass that finished while another session
    // was selected — no socket open, so no `CompactionEnd` ever arrived — therefore kept its
    // "context compaction" panel on screen when the operator switched back; the handshake
    // snapshot that followed carried no key to clear it with.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', rows: [], status: 'idle', sending: true, composing: [], compaction: null });
    const session = client.getSession('s1');
    client._onMessage(session, event({ type: 'CompactionStart' }));
    client._onMessage(session, event({ type: 'CompactionProgress', text: 'half a checkpoint' }));
    expect(session.compaction.active).toBe(true);

    // The pass ends while this session is not being watched, and the handshake that brings it
    // back is the snapshot the server has: no `compaction` key at all.
    client._seedSession(session, { rows: [], sending: false });
    expect(session.compaction).toBeNull();
  });

  it('takes the panel down when the snapshot reports no live pass', () => {
    // The reported symptom through the real view: the "context compaction" panel must go when the
    // server says nothing is compressing, whatever the live stream left behind.
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => [] }),
      WebSocketImpl: () => new FakeWS(),
    });
    client._putSession({ id: 's1', workspaceId: 'wp1', name: 'New', visibility: 'listing', created: '', rows: [], goals: [] });
    render(<ConversationPanel client={client} sessionId="s1" />);

    const session = client.getSession('s1');
    act(() => client._onMessage(session, event({ type: 'CompactionStart' })));
    act(() => client._onMessage(session, event({ type: 'CompactionProgress', text: 'half a checkpoint' })));
    expect(screen.getByText('context compaction')).toBeTruthy();

    act(() => client._onMessage(session, JSON.stringify({
      type: 'init',
      session: { id: 's1', rows: [], sending: false },
    })));
    expect(screen.queryByText('context compaction')).toBeNull();
  });
});
