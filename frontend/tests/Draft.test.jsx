import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';
import BrandMark from '../src/BrandMark.jsx';

/**
 * The composer keeps what you typed.
 *
 * Switching to another session changes which conversation the view is showing — and the composer
 * with it — and switching session changes which conversation that view shows. Both used to drop a
 * half-written message on the floor. The draft now lives above the view, keyed by session, so it
 * survives navigation and each session keeps its own.
 *
 * It is a draft, not conversation state: a page reload starts clean (nothing is persisted).
 */

const session = (id, name = 'Chat') => ({
  id,
  name,
  provider: 'local',
  model: 'gpt-4',
  workspaceId: 'wp1',
  status: 'online',
  sending: false,
  questionsEnabled: true,
  pendingQuestion: null,
  contextLength: 0,
  pressureTokens: 0,
  rows: [],
  composing: [],
});

function makeClient(sessions) {
  return {
    subscribe() { return () => {}; },
    getSession: (id) => sessions[id] ?? null,
    getContextLength: () => null,
    getProviders: () => [],
    getWorkspaces: () => [],
    getModelVision: () => null,
    sendMessage: vi.fn(),
    sendWithPending: vi.fn(),
    connect() {}, disconnect() {}, stopSession: vi.fn(),
    setQuestionsEnabled() {}, answerQuestion() {}, cancelQuestion() {},
    refreshSession: () => Promise.resolve(null),
  };
}

const input = () => screen.getByLabelText('Message input');

describe('the composer draft survives navigation', () => {
  afterEach(() => cleanup());

  it('keeps the typed text across a detour through another session', () => {
    const client = makeClient({ s1: session('s1'), s2: session('s2', 'Two') });
    const { rerender } = render(<ConversationPanel client={client} sessionId="s1" />);

    fireEvent.change(input(), { target: { value: 'half a thought' } });
    expect(input().value).toBe('half a thought');

    // Another session shows its own conversation (and its own composer)…
    rerender(<ConversationPanel client={client} sessionId="s2" />);
    expect(input().value).toBe('');

    // Back to the conversation: the half-written message is exactly where it was left.
    rerender(<ConversationPanel client={client} sessionId="s1" />);
    expect(input().value).toBe('half a thought');
  });

  it('gives each session its own draft', () => {
    const client = makeClient({ s1: session('s1', 'One'), s2: session('s2', 'Two') });
    const { rerender } = render(<ConversationPanel client={client} sessionId="s1" />);
    fireEvent.change(input(), { target: { value: 'for session one' } });

    rerender(<ConversationPanel client={client} sessionId="s2" />);
    // The other session starts clean — a draft is not carried across conversations…
    expect(input().value).toBe('');
    fireEvent.change(input(), { target: { value: 'for session two' } });

    // …and coming back finds each one's own text.
    rerender(<ConversationPanel client={client} sessionId="s1" />);
    expect(input().value).toBe('for session one');
    rerender(<ConversationPanel client={client} sessionId="s2" />);
    expect(input().value).toBe('for session two');
  });

  it('consumes the draft when the message is sent', () => {
    const client = makeClient({ s1: session('s1'), s2: session('s2', 'Two') });
    const { rerender } = render(<ConversationPanel client={client} sessionId="s1" />);

    fireEvent.change(input(), { target: { value: 'send me' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));

    // The idle send takes the queue's optimistic path: the row exists locally before the server has
    // been given the message (see `WaitingMessages.test.jsx` for the row itself).
    expect(client.sendWithPending).toHaveBeenCalledTimes(1);
    expect(client.sendWithPending.mock.calls[0][1]).toBe('send me');
    expect(client.sendMessage).not.toHaveBeenCalled();
    // The message is in the transcript now: the composer is empty again (for this session).
    expect(input().value).toBe('');
    // …and switching away and back does not resurrect it.
    rerender(<ConversationPanel client={client} sessionId="s2" />);
    rerender(<ConversationPanel client={client} sessionId="s1" />);
    expect(input().value).toBe('');
  });
});

describe('the brand', () => {
  afterEach(() => cleanup());

  it('draws a worker holding a hammer', () => {
    const { container } = render(<BrandMark size={22} />);
    const mark = screen.getByRole('img', { name: 'Handyman Harness' });
    expect(mark.tagName.toLowerCase()).toBe('svg');
    expect(mark.getAttribute('viewBox')).toBe('0 0 64 64');
    expect(mark.getAttribute('data-mark')).toBe('worker');
    // The figure: head, neck and torso (a bust — a full figure is illegible at tab size).
    expect(mark.querySelectorAll('circle')).toHaveLength(1);
    // The hammer is negative space: a mask holding its head, peen and handle as black shapes,
    // applied to the white figure so the tool shows the plate through it.
    const masked = mark.querySelector('g[mask]');
    expect(masked).toBeTruthy();
    expect(masked.querySelectorAll('circle, rect')).toHaveLength(3);
    const mask = mark.querySelector('mask');
    expect(mask.querySelectorAll('rect')).toHaveLength(4); // the white field + the three tool parts
    expect(mask.querySelector('g').getAttribute('transform')).toBe('translate(32 41) rotate(45)');
    // The plate carries the theme accent, and nothing here links out (the app is offline).
    expect(container.querySelector('linearGradient')).toBeTruthy();
  });
});
