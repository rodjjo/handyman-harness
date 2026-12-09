import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { waitFor } from '@testing-library/react';
import { HarnessClient } from '../src/client.js';

/**
 * A token stream is drawn once a frame, and nothing else waits for one.
 *
 * The browser cannot paint twice in a frame, so re-drawing the conversation for every token of a
 * reply is work nobody can see — and on a long conversation every token re-renders a list as tall
 * as the whole history, so the page fell behind the faster the model wrote. The client therefore
 * folds every event **synchronously** (a listener always reads the newest state) but asks the
 * listeners to draw the model's own writing at most once a frame.
 *
 * Everything else keeps drawing at once: a click, a fetch that landed, a job that settled. That is
 * the difference these tests pin — the batch is for the model's deltas, not for the operator.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

function makeClient() {
  const client = new HarnessClient({ fetchImpl: async () => ({ ok: true, json: async () => ({}) }), WebSocketImpl: noopWebSocket });
  client._sessions.set('s1', {
    id: 's1', workspaceId: 'wp1', name: 'Chat', model: null,
    rows: [], status: 'idle', sending: false, queue: [],
  });
  return { client, state: client.getSession('s1') };
}

const event = (client, state, payload) => client._onMessage(state, JSON.stringify({ type: 'event', event: payload }));

describe('drawing a stream', () => {
  let draws = 0;
  beforeEach(() => { draws = 0; });
  afterEach(() => { vi.useRealTimers(); });

  it('folds every token at once, and draws a burst of them once more', async () => {
    const { client, state } = makeClient();
    client.subscribe(() => { draws += 1; });

    // Three tokens in the same tick: the state is current after each one…
    event(client, state, { type: 'Content', text: 'one ' });
    event(client, state, { type: 'Content', text: 'two ' });
    event(client, state, { type: 'Content', text: 'three' });
    expect(state.rows[state.rows.length - 1].text).toBe('one two three');

    // …drawn once when the first arrived, and once more at the end of the frame.
    expect(draws).toBe(1);
    await waitFor(() => expect(draws).toBe(2));
  });

  it('draws a message the operator sent at once, in the middle of a stream', async () => {
    const { client, state } = makeClient();
    client.subscribe(() => { draws += 1; });

    event(client, state, { type: 'Thinking', text: 'thinking' });
    expect(draws).toBe(1);
    // Not the model's writing: the operator's own message is never held for a frame.
    event(client, state, { type: 'UserMessage', text: 'stop that' });
    expect(draws).toBe(2);
    // The frame's end draws nothing further: the immediate drawing caught up with the state.
    await new Promise((resolve) => { setTimeout(resolve, 40); });
    expect(draws).toBe(2);
  });

  it('keeps a thinking stream to one drawing per frame', async () => {
    const { client, state } = makeClient();
    client.subscribe(() => { draws += 1; });

    // Twenty tokens without yielding: the first draws, the frame's end draws the rest.
    for (let i = 0; i < 20; i += 1) event(client, state, { type: 'Thinking', text: `${i} ` });
    expect(draws).toBe(1);
    await waitFor(() => expect(draws).toBe(2));
    expect(state.rows[state.rows.length - 1].text).toContain('19');
  });
});
