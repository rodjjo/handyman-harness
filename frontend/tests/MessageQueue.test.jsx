import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { HarnessClient, MAX_QUEUED_MESSAGES } from '../src/client.js';

/**
 * The **message queue**: instructions written while a session is busy.
 *
 * The composer cannot simply send while a turn is streaming (that interrupts the turn the operator
 * is watching), so a message is queued instead: it waits, in order, and is handed to the server as
 * soon as the session goes idle — exactly as if it had been typed then.
 *
 * These tests drive a real `HarnessClient` against a fake `fetch`, because the interesting part is
 * *when* the queue moves and *what* it does when a delivery fails — not what any component draws
 * (that is `WaitingMessages.test.jsx`).
 *
 * The counts are asserted, never the clock: the tick is an interval, and a test that sleeps for it
 * would be measuring the machine.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

/// The fake server: it accepts turns, stores them in a durable inbox, and it can be told to refuse.
function fakeFetch({ refuse = false, sessions = {} } = {}) {
  const calls = [];
  let minted = 0;
  const fetchImpl = async (url, opts = {}) => {
    const path = String(url);
    calls.push({ url: path, method: opts.method ?? 'GET', body: opts.body ? JSON.parse(opts.body) : null });
    if (path.includes('/api/chat')) {
      if (refuse) return { ok: false, json: async () => ({ error: 'the model is unavailable' }) };
      // An accepted turn *starts*: the session is busy until the test says the turn ended. The
      // snapshot must reflect that, or a poll taken in the moment after the accept would report an
      // idle session and hand over the next element of the queue too.
      const id = opts.body ? JSON.parse(opts.body).session_id : null;
      if (sessions[id]) sessions[id].sending = true;
      // The id of the inbox item the message was stored as: the endpoints that edit, drop or steer
      // it address it by that id.
      minted += 1;
      return { ok: true, json: async () => ({ status: 'accepted', item_id: `msg-${minted}` }) };
    }
    if (path.includes('/api/session?')) {
      const id = new URL(path, 'http://x').searchParams.get('session_id');
      return { ok: true, json: async () => sessions[id] ?? { id, sending: false } };
    }
    if (path.includes('/inbox/')) return { ok: true, json: async () => ({ status: 'ok' }) };
    return { ok: true, json: async () => ({}) };
  };
  return { fetchImpl, calls, sessions };
}

/// A client with one session, idle, no websocket (so "idle" comes from the session poll).
function makeClient({ refuse = false, sessions = {} } = {}) {
  const { fetchImpl, calls, sessions: snapshots } = fakeFetch({ refuse, sessions });
  const client = new HarnessClient({ fetchImpl, WebSocketImpl: noopWebSocket });
  client._sessions.set('s1', {
    id: 's1', workspaceId: 'wp1', name: 'Chat', model: null,
    rows: [], status: 'idle', sending: false, queue: [],
  });
  return { client, calls, snapshots };
}

/// The chat requests a client sent, in order, as their message text.
const sent = (calls) => calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message);

/// Let the client's own promises (the drain, the delivery) settle. This is deliberately *only*
/// microtasks: nothing in the queue path waits on a clock, so no test here has to sleep.
const settle = async () => {
  for (let i = 0; i < 25; i += 1) await Promise.resolve();
};

describe('the message queue', () => {
  // Timers are faked and never advanced, so the idle-polling interval cannot fire on its own and
  // races the assertions. Every drain in these tests is explicit.
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it('queues a message in order, and leaves the session exactly as busy as it was', () => {
    const { client } = makeClient();
    client.enqueueMessage('s1', '  first  ');
    client.enqueueMessage('s1', 'second');

    const queue = client.getSession('s1').queue;
    expect(queue.map((e) => e.text)).toEqual(['first', 'second']);
    // Queuing is not sending: no request was made, and the session is not marked busy.
    expect(client.getSession('s1').sending).toBe(false);
  });

  it('handles an empty or whitespace-only message as "nothing to queue"', () => {
    const { client } = makeClient();
    expect(client.enqueueMessage('s1', '   ')).toBeNull();
    expect(client.getSession('s1').queue).toHaveLength(0);
    // …unless it carries an image: an image alone is a message the model can see.
    const withImage = client.enqueueMessage('s1', '  ', [{ name: 'shot.png', bytes: 10 }]);
    expect(withImage).not.toBeNull();
    expect(client.getSession('s1').queue).toHaveLength(1);
  });

  it('bounds the queue rather than growing without limit', () => {
    const { client } = makeClient();
    for (let i = 0; i < MAX_QUEUED_MESSAGES; i += 1) {
      expect(client.enqueueMessage('s1', `m${i}`)).not.toBeNull();
    }
    expect(client.enqueueMessage('s1', 'one too many')).toBeNull();
    expect(client.getSession('s1').queue).toHaveLength(MAX_QUEUED_MESSAGES);
    // …and the refusal did not disturb what was already there.
    expect(client.getSession('s1').queue[0].text).toBe('m0');
  });

  it('settles a message the server received even when the delivery failed on this side', async () => {
    // Reported from the operator: *"I stop, and terminate the server; as I return I send a message to
    // make it start — the message appears on the front-end steering like it was on a queue, while the
    // same message was sent and started the [turn]."* A POST can fail **here** while the server read
    // it and started the turn (the connection died after the request arrived, or the server was
    // coming up). The element is then marked `sent: false, error: …`, and it used to be exempt from
    // settlement for ever — so the row stayed in the queue, labelled "not sent yet", next to the turn
    // it had actually started. The transcript is the authority on what the server has: when the
    // server is working and the message is in it, the row goes.
    const { client } = makeClient({ refuse: true, sessions: { s1: { id: 's1', sending: false } } });
    await client.sendWithPending('s1', 'start working', [], 'local', 'gpt-x');
    const failed = client.getSession('s1').queue;
    expect(failed).toHaveLength(1);
    expect(failed[0].sent).toBe(false);
    expect(failed[0].error).toBeTruthy();

    // …and the server did get it: the turn it started is running and the transcript holds the row.
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'init',
      session: {
        id: 's1',
        sending: true,
        rows: [{ id: 'r1', type: 'user', text: 'start working', seq: 3 }],
      },
    }));
    expect(client.getSession('s1').queue).toEqual([]);
  });

  it('keeps a failed message the server never got, and settles it on a row newer than the hand-over', async () => {
    // The other half of the rule above: an undelivered message is the operator's, and an **older**,
    // identical row in the transcript must not settle it. The row sequence recorded at the hand-over
    // is what tells them apart — and because it is the sequence, the settlement also works when the
    // turn has already finished by the time the page catches up.
    const { client } = makeClient({ refuse: true, sessions: { s1: { id: 's1', sending: false } } });
    const state = client.getSession('s1');
    state.rows = [{ id: 'old', type: 'user', text: 'hello', seq: 7 }];
    await client.sendWithPending('s1', 'hello', [], 'local', 'gpt-x');
    expect(state.queue).toHaveLength(1);
    expect(state.queue[0].handedOverAtSeq).toBe(7);

    // A snapshot showing only that older row — even with the server working — leaves it alone.
    client._onMessage(state, JSON.stringify({
      type: 'init',
      session: { id: 's1', sending: true, rows: [{ id: 'old', type: 'user', text: 'hello', seq: 7 }] },
    }));
    expect(state.queue).toHaveLength(1);

    // A row the server appended after the hand-over is this message: it goes, turn finished or not.
    client._onMessage(state, JSON.stringify({
      type: 'init',
      session: {
        id: 's1',
        sending: false,
        rows: [
          { id: 'old', type: 'user', text: 'hello', seq: 7 },
          { id: 'new', type: 'user', text: 'hello', seq: 9 },
        ],
      },
    }));
    expect(state.queue).toEqual([]);
  });

  it('hands one element to the server per idle window, keeping the order', async () => {
    const { client, calls, snapshots } = makeClient({ sessions: { s1: { id: 's1', sending: false } } });
    client.enqueueMessage('s1', 'first');
    client.enqueueMessage('s1', 'second');

    await settle();
    // Exactly one went: the server's accepted turn has not finished, so the next must wait…
    expect(sent(calls)).toEqual(['first']);
    // …and the one that went is still listed, marked as handed over, until the server picks it up.
    expect(client.getSession('s1').queue.map((e) => [e.text, e.sent]))
      .toEqual([['first', true], ['second', false]]);

    // The server picks it up (the live `UserMessage` event), the turn ends, and the next follows.
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'UserMessage', text: 'first' },
    }));
    expect(client.getSession('s1').queue.map((e) => e.text)).toEqual(['second']);
    snapshots.s1.sending = false;
    await client.drainQueues();
    await settle();
    expect(sent(calls)).toEqual(['first', 'second']);
    expect(client.getSession('s1').queue.map((e) => [e.text, e.sent])).toEqual([['second', true]]);
  });

  it('keeps a handed-over message visible until the server echoes it', async () => {
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    const element = client.enqueueMessage('s1', 'the one I promoted');
    await client.sendQueuedNow('s1', element.id);
    await settle();

    // Handed over, still listed, and addressed through the id the server stored it under.
    const queued = client.getSession('s1').queue;
    expect(sent(calls)).toEqual(['the one I promoted']);
    expect(queued).toHaveLength(1);
    expect(queued[0].sent).toBe(true);
    expect(queued[0].itemId).toBe('msg-1');

    // The server's own row for it replaces the placeholder.
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'UserMessage', text: 'the one I promoted' },
    }));
    expect(client.getSession('s1').queue).toHaveLength(0);
  });

  it('edits and drops a handed-over message through the durable inbox', async () => {
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    const element = client.enqueueMessage('s1', 'the server holds this');
    await client.sendQueuedNow('s1', element.id);
    await settle();
    const itemId = client.getSession('s1').queue[0].itemId;

    // Editing the server's copy: a local-only edit would lie, because a reload would bring the old
    // text back from the inbox.
    await client.updateQueuedMessage('s1', element.id, { text: '  rewritten  ' });
    expect(calls.some((c) => c.url.endsWith(`/inbox/${itemId}`) && c.method === 'PATCH')).toBe(true);
    expect(client.getSession('s1').queue[0].text).toBe('rewritten');

    // Deleting it drops it from the inbox, so nothing resurrects it either.
    await client.removeQueuedMessage('s1', element.id);
    expect(calls.some((c) => c.url.endsWith(`/inbox/${itemId}`) && c.method === 'DELETE')).toBe(true);
    expect(client.getSession('s1').queue).toHaveLength(0);
  });

  it('steers a message the server already holds into the running turn', async () => {
    // Idle when it was written, so the drain handed it over as its own turn rather than a steer.
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: false } } });
    const element = client.enqueueMessage('s1', 'held by the server');
    await settle();
    const queued = client.getSession('s1').queue[0];
    expect(queued.sent).toBe(true);
    expect(queued.steered).toBe(false);
    expect(calls.some((c) => c.url.includes('/steer'))).toBe(false);

    // A turn is running again (the one this message started): steering moves the *same* item onto
    // that turn's next step, so nothing is re-sent and the order is kept.
    client.getSession('s1').sending = true;
    await client.steerQueuedMessage('s1', element.id);
    expect(calls.some((c) => c.url.endsWith(`/inbox/${queued.itemId}/steer`) && c.method === 'POST')).toBe(true);
    expect(client.getSession('s1').queue.map((e) => [e.text, e.steered]))
      .toEqual([['held by the server', true]]);
  });

  it('hands the held drafts over when the operator resumes a goal', async () => {
    // A stop leaves drafts in the client queue. Resuming a goal is the operator asking for work, so
    // the drafts go to the server *before* the resume request — the server drains them before the
    // goal's first round, instead of the goal running ahead of messages the operator can see.
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'first');
    client.enqueueMessage('s1', 'second');
    await settle();
    client._onMessage(client.getSession('s1'), JSON.stringify({ type: 'event', event: { type: 'Stopped' } }));
    expect(client.getSession('s1').queueHeld).toBe(true);
    expect(sent(calls)).toEqual([]);

    await client.transitionGoal('s1', 'g1', 'resume');
    await settle();

    // In order, and every hand-over precedes the resume that wakes the goal.
    expect(sent(calls)).toEqual(['first', 'second']);
    const goalAt = calls.findIndex((c) => c.url.includes('/transition'));
    const lastChatAt = calls.map((c) => c.url.includes('/api/chat')).lastIndexOf(true);
    expect(goalAt).toBeGreaterThan(-1);
    expect(lastChatAt).toBeLessThan(goalAt);
    expect(client.getSession('s1').queueHeld).toBe(false);
  });

  it('keeps a queue the server is holding held across a reload', async () => {
    // A stop holds the queue on the *server* (durably), so a page that reloads into it must neither
    // forget the pending message nor hand anything over behind the stop.
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: false } } });
    const state = client.getSession('s1');
    client._seedSession(state, {
      rows: [],
      sending: false,
      inbox: [{ id: 'msg-1', text: 'held through the stop', placement: 'queued' }],
      inbox_held: true,
    });

    expect(state.queueHeld).toBe(true);
    // The message the server holds is visible again as a row of its own (it is not in the transcript).
    expect(state.queue.map((e) => [e.text, e.sent, e.itemId]))
      .toEqual([['held through the stop', true, 'msg-1']]);

    await client.drainQueues();
    await settle();
    expect(sent(calls)).toEqual([]);

    // The operator's next instruction *is* the resume: it lifts the local hold, and the server's own
    // hold is released by the request itself.
    client.enqueueMessage('s1', 'carry on');
    expect(client.getSession('s1').queueHeld).toBe(false);
  });

  it('takes the hold from the live inbox event, but never flashes a row for its own send', async () => {
    const { client } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    const state = client.getSession('s1');

    // Another browser's message: mirrored in `inbox`, but it does not become a local row — the
    // client only builds rows from a snapshot, so a message this page sends cannot flash "waiting".
    client._onMessage(state, JSON.stringify({
      type: 'event',
      event: { type: 'Inbox', messages: [{ id: 'msg-7', text: 'from elsewhere', placement: 'queued' }], held: false },
    }));
    expect(state.inbox.map((e) => e.id)).toEqual(['msg-7']);
    expect(state.queue).toHaveLength(0);

    // A stop set in another browser holds this page's queue too.
    client._onMessage(state, JSON.stringify({
      type: 'event',
      event: { type: 'Inbox', messages: [{ id: 'msg-7', text: 'from elsewhere', placement: 'queued' }], held: true },
    }));
    expect(state.queueHeld).toBe(true);
  });

  it('settles one placeholder per echo, so the same text twice keeps its second copy', async () => {
    const { client } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    const first = client.enqueueMessage('s1', 'same words');
    const second = client.enqueueMessage('s1', 'same words');
    await client.sendQueuedNow('s1', first.id);
    await client.sendQueuedNow('s1', second.id);
    await settle();

    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'UserMessage', text: 'same words' },
    }));
    expect(client.getSession('s1').queue.map((e) => e.text)).toEqual(['same words']);
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'UserMessage', text: 'same words' },
    }));
    expect(client.getSession('s1').queue).toHaveLength(0);
  });

  it('does not send while the session is busy', async () => {
    // The session is busy according to the server (this is what a session with no websocket knows).
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'while busy');

    await settle();
    expect(sent(calls)).toEqual([]);
    expect(client.getSession('s1').queue).toHaveLength(1);
  });

  it('asks the server whether a session it is not watching is idle', async () => {
    // A session with no websocket: only a poll can say whether its turn is over. The snapshot says
    // it is still running, so the queue must wait.
    const { client, calls, snapshots } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'queued');
    await settle();
    expect(sent(calls)).toEqual([]);
    expect(client.getSession('s1').sending).toBe(true);
    expect(client.getSession('s1').queue).toHaveLength(1);

    // The turn ends; the next poll says so, and the message goes (and stays listed as handed over
    // until the server echoes it back).
    snapshots.s1.sending = false;
    await client.drainQueues();
    await settle();
    expect(sent(calls)).toEqual(['queued']);
    expect(client.getSession('s1').queue.map((e) => [e.text, e.sent])).toEqual([['queued', true]]);
  });

  it('leaves a queue alone when the harness cannot be reached', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => { throw new Error('offline'); },
      WebSocketImpl: noopWebSocket,
    });
    client._sessions.set('s1', {
      id: 's1', workspaceId: 'wp1', rows: [], status: 'idle', sending: false, queue: [],
    });
    client.enqueueMessage('s1', 'waiting for the server');
    await settle();
    // An unreachable server is not an idle one: the element stays, unflagged (it is not a refusal).
    const queue = client.getSession('s1').queue;
    expect(queue).toHaveLength(1);
    expect(queue[0].error).toBeUndefined();
  });

  it('flags a refused element and stops retrying it until the operator acts', async () => {
    const { client, calls } = makeClient({ refuse: true });
    client.enqueueMessage('s1', 'refused');

    await settle();
    const queue = client.getSession('s1').queue;
    expect(queue).toHaveLength(1);
    // Flagged, so the operator sees it did not go and can retry or delete it.
    expect(queue[0].error).toBeTruthy();
    // The session is idle again — the failed delivery did not leave it looking busy…
    expect(client.getSession('s1').sending).toBe(false);

    // …and the next drain does not hammer the server with the same element.
    await client.drainQueues();
    await settle();
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(1);
  });

  it('sends the head again once the operator clears the failure', async () => {
    const { client, calls } = makeClient({ refuse: true });
    client.enqueueMessage('s1', 'refused');
    await settle();
    const element = client.getSession('s1').queue[0];

    // The operator retries: the flag goes, and the element is delivered ("Send now" does this too).
    client._sessions.get('s1').queue = [{ id: element.id, text: element.text }];
    await client.sendQueuedNow('s1', element.id);
    // Still refused, so it lands back at the head — flagged, and still the only one.
    const queue = client.getSession('s1').queue;
    expect(queue).toHaveLength(1);
    expect(queue[0].error).toBeTruthy();
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(2);
  });

  it('"Send now" hands an element over immediately, ahead of what is still queued', async () => {
    // Busy server-side, so nothing drains on its own — this is about the explicit promotion.
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'first');
    client.enqueueMessage('s1', 'second');
    await settle();
    expect(sent(calls)).toEqual([]);
    const second = client.getSession('s1').queue[1];

    await client.sendQueuedNow('s1', second.id);
    await settle();

    // The promoted element went without waiting for idle; the one written before it still waits.
    expect(sent(calls)).toEqual(['second']);
    expect(client.getSession('s1').queue.map((e) => [e.text, e.sent]))
      .toEqual([['first', false], ['second', true]]);
  });

  it('a stop holds the queue: what is waiting goes nowhere until something new arrives', async () => {
    const { client, calls } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'waiting through the stop');
    await settle();
    expect(sent(calls)).toEqual([]);

    // The operator stops the turn. The message stays — and stays put.
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'Stopped' },
    }));
    await client.drainQueues();
    await settle();
    expect(sent(calls)).toEqual([]);
    expect(client.getSession('s1').queue.map((e) => e.text)).toEqual(['waiting through the stop']);

    // A new instruction is what a stop waits for: it releases the hold, and the held element goes
    // first because it was written first.
    const released = makeClient({ sessions: { s1: { id: 's1', sending: false } } });
    released.client.getSession('s1').queueHeld = true;
    released.client.getSession('s1').queue = [{ id: 'q1', text: 'held', attachments: [], sent: false }];
    released.client.enqueueMessage('s1', 'the new instruction');
    await settle();
    expect(sent(released.calls)).toEqual(['held']);
    expect(released.client.getSession('s1').queue.map((e) => [e.text, e.sent]))
      .toEqual([['held', true], ['the new instruction', false]]);
  });

  it('a goal continuation releases the hold too', async () => {
    const { client, calls, snapshots } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'held for a goal');
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'Stopped' },
    }));
    await settle();
    expect(sent(calls)).toEqual([]);

    // The harness started a turn of its own (a goal continuation): that is the "or goal" half of
    // "wait for the next instruction or goal". The hold is off at once — the message itself goes as
    // soon as that turn ends, because the session is busy with the goal meanwhile.
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'AttributedGoalMessage', text: 'goal continuation' },
    }));
    await settle();
    expect(client.getSession('s1').queueHeld).toBe(false);
    expect(sent(calls)).toEqual([]);

    snapshots.s1.sending = false; // the goal's turn is over
    client._onMessage(client.getSession('s1'), JSON.stringify({
      type: 'event', event: { type: 'TurnComplete' },
    }));
    await settle();
    expect(sent(calls)).toEqual(['held for a goal']);
  });

  it('edits and deletes exactly the element it is given', () => {
    const { client } = makeClient();
    client.enqueueMessage('s1', 'one');
    client.enqueueMessage('s1', 'two');
    const [first, second] = client.getSession('s1').queue;

    client.updateQueuedMessage('s1', second.id, { text: '  two, revised  ' });
    expect(client.getSession('s1').queue.map((e) => e.text)).toEqual(['one', 'two, revised']);

    client.removeQueuedMessage('s1', first.id);
    expect(client.getSession('s1').queue.map((e) => e.id)).toEqual([second.id]);
  });

  it('only polls while something is queued', async () => {
    // Busy: the element stays, which is what starts the polling in the first place.
    const { client } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    // Nothing queued: no timer at all, so an idle page is not polling anything.
    expect(client._queueTimer).toBeNull();

    const element = client.enqueueMessage('s1', 'queued');
    await settle();
    expect(client.getSession('s1').queue).toHaveLength(1);
    expect(client._queueTimer).not.toBeNull();

    // Deleting the last element stops the polling immediately.
    client.removeQueuedMessage('s1', element.id);
    expect(client._queueTimer).toBeNull();
  });

  it('keeps a queue across a sidebar re-list (a session list knows nothing about it)', () => {
    const { client } = makeClient({ sessions: { s1: { id: 's1', sending: true } } });
    client.enqueueMessage('s1', 'survives the re-list');

    // The sidebar refreshes: the same session comes back as a bare list entry.
    client._putSession({ id: 's1', workspace: 'wp1', name: 'Chat' });

    const state = client.getSession('s1');
    expect(state.queue.map((e) => e.text)).toEqual(['survives the re-list']);
    expect(state.rows).toEqual([]);
  });
});
