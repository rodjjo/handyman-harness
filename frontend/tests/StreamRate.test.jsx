import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, act } from '@testing-library/react';
import ConversationPanel, { streamRateLabel } from '../src/ConversationPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The status bar's **tokens per second** — "how fast is it writing?".
 *
 * Two sources, one number: while the model streams, the provider reports nothing, so the rate
 * is a windowed estimate priced from the streamed characters (`≈` marks it); when the response
 * ends, the provider's own output count over the measured window makes it exact. The last
 * measurement stays on screen, labelled, so an idle bar still answers how fast the last reply
 * was written.
 */

describe('streamRateLabel', () => {
  it('marks an estimate and states an exact measurement', () => {
    expect(streamRateLabel({ tokens_per_second: 42.4, tokens: 900, exact: false }, true)).toBe('≈42 tok/s');
    expect(streamRateLabel({ tokens_per_second: 42.4, tokens: 900, exact: true }, true)).toBe('42 tok/s');
  });

  it('keeps one decimal while the rate is slow, and drops it once it is fast', () => {
    expect(streamRateLabel({ tokens_per_second: 6.44, tokens: 30, exact: true }, true)).toBe('6.4 tok/s');
    expect(streamRateLabel({ tokens_per_second: 123.6, tokens: 900, exact: true }, true)).toBe('124 tok/s');
  });

  it('labels the measurement once the turn is over, and says nothing without one', () => {
    expect(streamRateLabel({ tokens_per_second: 42, tokens: 900, exact: true }, false)).toBe('42 tok/s (last reply)');
    expect(streamRateLabel(null, false)).toBeNull();
    expect(streamRateLabel({ tokens_per_second: 0, tokens: 0 }, true)).toBeNull();
  });
});

describe('HarnessClient — the streaming rate', () => {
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
      streamRate: null,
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

  it('stores the live measurement and keeps it after the turn ends', () => {
    const { client, ws } = connected();
    act(() => ws.receive(event({ type: 'StreamRate', tokens_per_second: 41.6, tokens: 512, exact: false })));
    expect(client.getSession('s1').streamRate).toEqual({ tokens_per_second: 41.6, tokens: 512, exact: false });

    // The provider's own count replaces the estimate for the same reply.
    act(() => ws.receive(event({ type: 'StreamRate', tokens_per_second: 39.2, tokens: 500, exact: true })));
    expect(client.getSession('s1').streamRate.exact).toBe(true);

    // Unlike the composing buffer, the measurement survives the turn: the idle status bar still
    // says how fast that reply was written.
    act(() => ws.receive(event({ type: 'TurnEnd', reason: 'finished' })));
    expect(client.getSession('s1').streamRate).toEqual({ tokens_per_second: 39.2, tokens: 500, exact: true });

    // It is metadata: never a conversation row.
    expect(client.getSession('s1').rows).toHaveLength(0);
  });

  it('seeds the rate from the snapshot, so a mid-stream reload shows it at once', () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', rows: [], status: 'idle', sending: false, streamRate: null });
    client._seedSession(client.getSession('s1'), {
      rows: [],
      sending: true,
      stream_rate: { tokens_per_second: 55.5, tokens: 200, exact: false },
    });
    expect(client.getSession('s1').streamRate).toEqual({ tokens_per_second: 55.5, tokens: 200, exact: false });

    // A backend that predates the field sends nothing, which leaves the live measurement alone.
    client._seedSession(client.getSession('s1'), { rows: [], sending: true });
    expect(client.getSession('s1').streamRate.tokens_per_second).toBe(55.5);
  });
});

describe('ConversationPanel — the status bar rate', () => {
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
    contextLength: 128000,
    pressureTokens: 3200,
    rows: [{ id: 'r1', type: 'user', text: 'write it' }],
    composing: [],
    streamRate: { tokens_per_second: 41.6, tokens: 512, exact: false },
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

  function statusbar(container) {
    return container.querySelector('.conversation-panel__statusbar');
  }

  it('shows the live rate next to the context numbers', () => {
    const { container } = render(<ConversationPanel client={makeClient(SESSION)} sessionId="s1" />);
    const bar = statusbar(container);
    expect(bar.textContent).toContain('working…');
    expect(bar.textContent).toContain('≈42 tok/s');
    expect(bar.textContent).toContain('3,200 used');
    expect(bar.textContent).toContain('128,000 context');
    // The token count behind the rate is a hover away, so the bar itself stays compact.
    expect(container.querySelector('.conversation-panel__rate').getAttribute('title')).toContain('512 tokens so far');
  });

  it('drops the estimate mark when the provider makes the measurement exact', () => {
    const exact = { ...SESSION, streamRate: { tokens_per_second: 39.2, tokens: 500, exact: true } };
    const { container } = render(<ConversationPanel client={makeClient(exact)} sessionId="s1" />);
    expect(statusbar(container).textContent).toContain('39 tok/s');
    expect(statusbar(container).textContent).not.toContain('≈');
  });

  it('keeps the last reply\'s rate visible once the turn is over', () => {
    const idle = { ...SESSION, sending: false, streamRate: { tokens_per_second: 39.2, tokens: 500, exact: true } };
    const { container } = render(<ConversationPanel client={makeClient(idle)} sessionId="s1" />);
    expect(statusbar(container).textContent).toContain('39 tok/s (last reply)');
    expect(statusbar(container).textContent).not.toContain('working…');
  });

  it('says nothing about a rate when none has been measured', () => {
    const fresh = { ...SESSION, sending: false, streamRate: null };
    const { container } = render(<ConversationPanel client={makeClient(fresh)} sessionId="s1" />);
    expect(statusbar(container).textContent).not.toContain('tok/s');
    // There is no other view to switch to: the bar is what the panel shows, always.
    expect(container.querySelectorAll('[role="tab"]')).toHaveLength(0);
  });
});
