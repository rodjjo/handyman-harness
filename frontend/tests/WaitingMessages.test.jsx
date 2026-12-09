import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, act } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';
import { HarnessClient, MAX_QUEUED_MESSAGES } from '../src/client.js';

/**
 * Messages written while the session is busy, as the operator sees them.
 *
 * They are **rows of the conversation itself**, at its end, where their own turns will land — not a
 * strip of their own above the composer. While a message is still the operator's (the server has not
 * been given it yet) the row carries Send now / Edit / delete. Once it is handed over the harness is
 * holding it durably: the row then acts *through the server* — Edit rewrites the stored item, delete
 * drops it from the queue, and while a turn is running **Steer** hands it to that turn so the model
 * reads it at its next step. The row disappears when the server echoes the message back as a real
 * user row.
 *
 * The composer's button rules are the operator's:
 *
 *   * something written, session idle (waiting rows or not) -> **Send**;
 *   * something written while busy -> **Queue**;
 *   * nothing written while busy -> **Stop**;
 *   * nothing written while idle -> **Send, disabled**.
 *
 * Send on an idle session with rows already waiting hands those over first, in the order they were
 * written, and the message just written goes last — the queue is a line, and nothing overtakes it.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

function setup({ sending = false, sessionId = 's1' } = {}) {
  const calls = [];
  let minted = 0;
  const fetchImpl = async (url, opts = {}) => {
    const path = String(url);
    const body = opts.body ? JSON.parse(opts.body) : null;
    calls.push({ url: path, method: opts.method ?? 'GET', body });
    // The server answers a turn with the id of the inbox item it stored it as; every later action on
    // that message (edit, delete, steer) addresses it by that id.
    if (path.includes('/api/chat')) {
      minted += 1;
      return { ok: true, json: async () => ({ status: 'accepted', item_id: `msg-${minted}` }) };
    }
    if (path.includes('/api/session?')) return { ok: true, json: async () => ({ id: sessionId, sending }) };
    if (path.includes('/inbox/')) return { ok: true, json: async () => ({ status: 'ok' }) };
    return { ok: true, json: async () => ({}) };
  };
  const client = new HarnessClient({ fetchImpl, WebSocketImpl: noopWebSocket });
  // A route, so the composer's Send is live (the harness keeps no default model).
  client._putSession({ id: sessionId, workspace: 'wp1', name: 'Chat', provider: 'local', model: 'gpt-4', rows: [] });
  client.getSession(sessionId).sending = sending;
  render(<ConversationPanel client={client} sessionId={sessionId} />);
  return { client, calls, session: client.getSession(sessionId) };
}

const input = () => screen.getByLabelText('Message input');
const button = (name) => screen.queryByRole('button', { name });
const type = (value) => fireEvent.change(input(), { target: { value } });

/// Hand the client's promises (the drain, the delivery) a chance to run.
const settle = async () => {
  for (let i = 0; i < 25; i += 1) await Promise.resolve();
};

it('shows the operator\'s own message at once, without waiting for the server to echo it', async () => {
  // Reported from the operator: *"when we have a large context and the user sends a command, the
  // command takes a long while to appear on the conversation."* The idle send used to draw nothing
  // locally and wait for the server's `UserMessage` event — which the server cannot broadcast until
  // it has resolved the transcript and rewritten the session (O(context) each). The operator's own
  // words must not wait for that: the row is drawn at once and the server's echo settles it.
  const { calls } = setup();
  type('hello from a large context');
  fireEvent.click(button('Send'));
  // Synchronously after the click — before any promise has run — the row is in the conversation.
  expect(waitingTexts()).toEqual(['hello from a large context']);
  await settle();
  // …and the POST really went out behind it.
  expect(calls.some((call) => call.url.includes('/api/chat'))).toBe(true);
});

/// The waiting rows, in the conversation.
const waitingRows = () => [...document.querySelectorAll('.chat__messages .msg--waiting')];
const waitingTexts = () => waitingRows().map((row) => row.querySelector('.msg__waiting-text').textContent);

/// Write `text` into the composer and press the composer's own button (Queue while busy) — the
/// waiting rows carry buttons of their own ("Send now"), so this is not "the first button matching".
function writeAndQueue(text) {
  type(text);
  fireEvent.click(document.querySelector('.chat__send'));
}

const sessionEvent = (client, event) => client._onMessage(
  client.getSession('s1'),
  JSON.stringify({ type: 'event', event }),
);

describe('the composer button', () => {
  afterEach(() => cleanup());

  it('offers a disabled Send when there is nothing to send and nothing running', () => {
    setup();
    expect(screen.getByRole('button', { name: 'Send' })).toBeDisabled();
    expect(button('Queue')).toBeNull();
    expect(button('Stop')).toBeNull();
  });

  it('offers Stop when the session is busy and the input is empty', () => {
    setup({ sending: true });
    expect(screen.getByRole('button', { name: 'Stop response' })).toBeTruthy();
    expect(button('Send')).toBeNull();
  });

  it('offers Send when something is written and the session is idle', () => {
    setup();
    type('do the thing');
    expect(screen.getByRole('button', { name: 'Send' })).not.toBeDisabled();
    expect(button('Queue')).toBeNull();
  });

  it('offers Queue when something is written while the session is busy', () => {
    setup({ sending: true });
    type('and then the other thing');
    expect(screen.getByRole('button', { name: 'Queue' })).toBeTruthy();
    // Stop is gone: a written instruction is not thrown away to make room for it.
    expect(button('Stop')).toBeNull();
  });

  it('still offers Send while idle with messages already waiting', () => {
    // The button says what it does. With the session idle the click sends — starting with what is
    // already waiting — so calling it "Queue" made an idle conversation look busy and hid the send.
    const { client, session } = setup();
    act(() => {
      session.queue = [{ id: 'q1', text: 'waiting its turn', attachments: [], sent: false }];
      client.notify();
    });
    type('and this one');
    expect(screen.getByRole('button', { name: 'Send' })).not.toBeDisabled();
    expect(button('Queue')).toBeNull();
    expect(screen.getByTitle(/the messages already waiting go first, in order/)).toBeTruthy();
    // Leave no queue behind for the poll timer to tick over into the next test.
    act(() => {
      session.queue = [];
      client._syncQueueTimer();
    });
  });

  it('sends the waiting messages first, in order, and the new one last', async () => {
    const { calls, client, session } = setup();
    act(() => {
      session.queue = [
        { id: 'q1', text: 'first', attachments: [], sent: false },
        { id: 'q2', text: 'second', attachments: [], sent: false },
      ];
      client.notify();
    });

    await act(async () => {
      writeAndQueue('and this one');
      await settle();
    });

    expect(calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message))
      .toEqual(['first', 'second', 'and this one']);
    expect(session.queue.map((e) => e.text)).toEqual(['first', 'second', 'and this one']);
    // The queue is a line, so the new message is not sent until everything ahead of it was.
    expect(session.queue.every((e) => e.sent)).toBe(true);
    expect(input().value).toBe('');
    act(() => {
      session.queue = [];
      client._syncQueueTimer();
    });
  });

  it('keeps the new message waiting when one ahead of it cannot be delivered', async () => {
    // A delivery that fails stops the line: the message behind it must not overtake it, and what the
    // operator wrote is not lost with the draft.
    const calls = [];
    const fetchImpl = async (url, opts = {}) => {
      const path = String(url);
      calls.push({ url: path, method: opts.method ?? 'GET', body: opts.body ? JSON.parse(opts.body) : null });
      if (path.includes('/api/chat')) return { ok: false, status: 500, json: async () => ({ error: 'refused' }) };
      if (path.includes('/api/session?')) return { ok: true, json: async () => ({ id: 's1', sending: false }) };
      return { ok: true, json: async () => ({}) };
    };
    const client = new HarnessClient({ fetchImpl, WebSocketImpl: noopWebSocket });
    client._putSession({ id: 's1', workspace: 'wp1', name: 'Chat', provider: 'local', model: 'gpt-4', rows: [] });
    render(<ConversationPanel client={client} sessionId="s1" />);
    act(() => {
      client.getSession('s1').queue = [{ id: 'q1', text: 'stuck', attachments: [], sent: false }];
      client.notify();
    });

    await act(async () => {
      writeAndQueue('and this one');
      await settle();
    });

    const session = client.getSession('s1');
    expect(calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message)).toEqual(['stuck']);
    expect(session.queue.map((e) => [e.text, e.sent, Boolean(e.error)]))
      .toEqual([['stuck', false, true], ['and this one', false, false]]);
    expect(waitingTexts()).toEqual(['stuck', 'and this one']);
    act(() => {
      session.queue = [];
      client._syncQueueTimer();
    });
  });

  it('treats whitespace as nothing written', () => {
    setup({ sending: true });
    type('   ');
    expect(screen.getByRole('button', { name: 'Stop response' })).toBeTruthy();
    expect(button('Queue')).toBeNull();
  });
});

describe('a message written while the session is busy', () => {
  afterEach(() => cleanup());

  it('appears as a waiting row at the end of the conversation, not in the transcript', () => {
    const { calls, session } = setup({ sending: true });
    writeAndQueue('the next instruction');

    // Nothing went to the server: this is waiting, not sent.
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(0);
    expect(session.queue.map((e) => e.text)).toEqual(['the next instruction']);
    expect(waitingTexts()).toEqual(['the next instruction']);
    // It is a *waiting* row: the transcript proper does not contain it, and the status bar does not
    // count it as a message of the conversation.
    expect(waitingRows()[0].className).toContain('msg--waiting');
    expect(waitingRows()[0].className).not.toContain('msg--waiting-sent');
    expect(screen.getByText(/0 messages|1 message/)).toBeTruthy();
    expect(input().value).toBe('');
  });

  it('keeps them in the order they were written', () => {
    setup({ sending: true });
    for (const text of ['one', 'two', 'three']) writeAndQueue(text);
    expect(waitingTexts()).toEqual(['one', 'two', 'three']);
  });

  it('is handed over when the turn ends, and the server holds it from then on', async () => {
    const { calls, session, client } = setup({ sending: true });
    writeAndQueue('goes when idle');

    await act(async () => {
      sessionEvent(client, { type: 'TurnComplete' });
      await settle();
    });

    expect(calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message))
      .toEqual(['goes when idle']);
    // Handed over: still on screen, and now addressed through the server's own copy of it.
    expect(waitingTexts()).toEqual(['goes when idle']);
    expect(waitingRows()[0].className).toContain('msg--waiting-sent');
    expect(session.queue[0].sent).toBe(true);
    expect(session.queue[0].itemId).toBe('msg-1');
    expect(screen.getByText(/waiting for its turn/)).toBeTruthy();
    // There is nothing left to promote ("Send now" was for a message still the operator's). The turn
    // that message was handed to is running, so it can still be steered into it — and the stored copy
    // can be rewritten or dropped.
    expect(button('Send now')).toBeNull();
    expect(button('Steer')).toBeTruthy();
    expect(button('Edit')).toBeTruthy();
    expect(button('Delete this waiting message')).toBeTruthy();
  });

  it('gives way to the real row when the server echoes it', async () => {
    const { session, client } = setup({ sending: true });
    writeAndQueue('echo me');
    await act(async () => {
      sessionEvent(client, { type: 'TurnComplete' });
      await settle();
    });
    expect(waitingRows()).toHaveLength(1);

    await act(async () => {
      sessionEvent(client, { type: 'UserMessage', text: 'echo me' });
      await settle();
    });
    expect(waitingRows()).toHaveLength(0);
    expect(session.queue).toHaveLength(0);
  });
});

describe('acting on a waiting message', () => {
  afterEach(() => cleanup());

  function withWaiting(text = 'waiting thing') {
    const context = setup({ sending: true });
    writeAndQueue(text);
    return context;
  }

  it('"Send now" hands it over immediately', async () => {
    const { calls, session } = withWaiting('promote me');
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Send now' }));
      await settle();
    });
    expect(calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message)).toEqual(['promote me']);
    expect(session.queue.map((e) => e.sent)).toEqual([true]);
  });

  it('deletes a waiting message without sending it', () => {
    const { calls, session } = withWaiting('drop me');
    fireEvent.click(screen.getByRole('button', { name: 'Delete this waiting message' }));
    expect(session.queue).toHaveLength(0);
    expect(waitingRows()).toHaveLength(0);
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(0);
  });

  it('edits one in a modal, keeping its place in line', () => {
    const { session } = setup({ sending: true });
    for (const text of ['keep me', 'rewrite me']) writeAndQueue(text);

    fireEvent.click(screen.getAllByRole('button', { name: 'Edit' })[1]);
    const textarea = screen.getByLabelText('Message');
    expect(textarea.value).toBe('rewrite me');
    fireEvent.change(textarea, { target: { value: 'rewritten' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(session.queue.map((e) => e.text)).toEqual(['keep me', 'rewritten']);
    expect(waitingTexts()).toEqual(['keep me', 'rewritten']);
    expect(screen.queryByLabelText('Message')).toBeNull();
  });

  it('cancels an edit, leaving the message as it was', () => {
    withWaiting('leave me alone');
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.change(screen.getByLabelText('Message'), { target: { value: 'changed my mind' } });
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(waitingTexts()).toEqual(['leave me alone']);
  });

  it('cancels an edit on Escape', () => {
    withWaiting('escape me');
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByLabelText('Message')).toBeNull();
  });

  it('will not save a message that says nothing', () => {
    withWaiting('something');
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.change(screen.getByLabelText('Message'), { target: { value: '   ' } });
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
  });

  it('refuses to queue past the cap, and keeps the draft instead of losing it', () => {
    const { session } = setup({ sending: true });
    for (let i = 0; i < MAX_QUEUED_MESSAGES; i += 1) writeAndQueue(`m${i}`);
    expect(session.queue).toHaveLength(MAX_QUEUED_MESSAGES);

    type('one too many');
    const queueButton = screen.getByRole('button', { name: 'Queue' });
    expect(queueButton).toBeDisabled();
    expect(input().value).toBe('one too many');
    fireEvent.keyDown(input(), { key: 'Enter' });
    expect(session.queue).toHaveLength(MAX_QUEUED_MESSAGES);
    expect(input().value).toBe('one too many');
  });
});

describe('acting on a message the server holds', () => {
  afterEach(() => cleanup());

  /// Write a message while busy, then let the turn end so it is handed over and the server holds it.
  async function withHeld(text = 'held thing', context = null) {
    const ctx = context ?? setup({ sending: true });
    writeAndQueue(text);
    await act(async () => {
      sessionEvent(ctx.client, { type: 'TurnComplete' });
      await settle();
    });
    return ctx;
  }

  it('steers it into the turn that is running, without interrupting it', async () => {
    const { calls, session } = await withHeld('steer me');
    // Handing it over started its turn; that turn is what the steer goes into.
    expect(button('Steer')).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Steer' }));
      await settle();
    });

    expect(calls.some((c) => c.url.endsWith(`/inbox/${session.queue[0].itemId}/steer`) && c.method === 'POST'))
      .toBe(true);
    // The same message, now marked as going into the running turn — and the action is spent.
    expect(waitingTexts()).toEqual(['steer me']);
    expect(waitingRows()[0].className).toContain('msg--waiting-steered');
    expect(screen.getByText(/steering the turn that is running/)).toBeTruthy();
    expect(button('Steer')).toBeNull();
  });

  it('keeps the steer action when the server refuses the move, and says so', async () => {
    const context = await withHeld('cannot be moved');
    // The server already claimed the item (its turn is being built): the steer comes back refused,
    // which the harness reports as a 200 with `status: error` — exactly what a stale row must expect.
    context.client.fetch = async () => ({
      ok: true,
      json: async () => ({ status: 'error', error: 'the message is no longer queued' }),
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Steer' }));
      await settle();
    });
    expect(screen.getByText(/not steered: the message is no longer queued/)).toBeTruthy();
    expect(waitingRows()[0].className).not.toContain('msg--waiting-steered');
  });

  it('rewrites the stored message through the inbox, not just on screen', async () => {
    const { calls, session } = await withHeld('rewrite me');
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    });
    expect(screen.getByLabelText('Message').value).toBe('rewrite me');

    await act(async () => {
      fireEvent.change(screen.getByLabelText('Message'), { target: { value: 'rewritten on the server' } });
      fireEvent.click(screen.getByRole('button', { name: 'Save' }));
      await settle();
    });

    expect(calls.some((c) => c.url.endsWith(`/inbox/${session.queue[0].itemId}`) && c.method === 'PATCH'))
      .toBe(true);
    expect(waitingTexts()).toEqual(['rewritten on the server']);
    expect(session.queue[0].text).toBe('rewritten on the server');
  });

  it('drops the stored message from the server queue', async () => {
    const { client, calls, session } = await withHeld('drop me');
    const itemId = session.queue[0].itemId;
    expect(waitingRows()).toHaveLength(1);

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Delete this waiting message' }));
      await settle();
    });

    expect(calls.some((c) => c.url.endsWith(`/inbox/${itemId}`) && c.method === 'DELETE')).toBe(true);
    expect(waitingRows()).toHaveLength(0);
    expect(client.getSession('s1').queue).toHaveLength(0);
  });

  it('says a steering row is steering only while a turn is really running', async () => {
    const { client, session } = setup({ sending: true });
    await act(async () => {
      client._seedSession(session, {
        rows: [],
        sending: true,
        inbox: [{ id: 'msg-12', text: 'going into the turn', placement: 'steering' }],
      });
      client.notify();
      await settle();
    });
    expect(screen.getByText(/steering the turn that is running/)).toBeTruthy();

    // The turn ends with the message still pending: it is waiting for its turn again, not steering a
    // turn that is over.
    await act(async () => {
      sessionEvent(client, { type: 'TurnComplete' });
      await settle();
    });
    expect(screen.queryByText(/steering the turn that is running/)).toBeNull();
    expect(screen.getByText(/waiting for its turn on the server/)).toBeTruthy();
  });

  it('shows the images of a held message but does not pretend they can be dropped', async () => {
    const context = setup({ sending: true });
    context.session.queue = [{
      id: 'local-1',
      text: 'look at this',
      sent: true,
      itemId: 'msg-9',
      attachments: [{ name: 'shot.png', bytes: 12, dataUrl: 'data:image/png;base64,AAAA' }],
    }];
    context.client.notify();
    await act(async () => { await settle(); });

    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    // The row's own preview and the dialog's thumbnail: the bytes are shown, not hidden.
    expect(document.querySelectorAll('.queue-edit__thumb')).toHaveLength(1);
    // …but the bytes are the server's now: there is no per-image drop button in this dialog.
    expect(screen.queryByRole('button', { name: 'Remove shot.png' })).toBeNull();
    expect(screen.getByText(/already stored with this message/)).toBeTruthy();
  });

  it('brings back the messages a reload finds the server still holding', async () => {
    const { client, session } = setup({ sending: false });
    await act(async () => {
      client._seedSession(session, {
        rows: [],
        sending: false,
        inbox: [
          { id: 'msg-11', text: 'still waiting', placement: 'queued' },
          { id: 'msg-12', text: 'going into the turn', placement: 'steering' },
          // Engine context is not the operator's: it never becomes a row here.
          { id: 'msg-13', text: 'a settled job notice', placement: 'context' },
        ],
        inbox_held: true,
      });
      client.notify();
      await settle();
    });

    expect(waitingTexts()).toEqual(['still waiting', 'going into the turn']);
    // A stop holds both rows and says so: "steering the turn that is running" would be a lie with no
    // turn running, and the server has already pushed steering back onto the queue.
    expect(screen.getAllByText(/held by a stop/)).toHaveLength(2);
    expect(screen.queryByText(/steering the turn that is running/)).toBeNull();
    // Held rows are still the server's: they can be edited, dropped, or steered into a running turn.
    expect(screen.getAllByRole('button', { name: 'Edit' })).toHaveLength(2);
    expect(screen.getAllByRole('button', { name: 'Delete this waiting message' })).toHaveLength(2);
  });
});

describe('stop', () => {
  afterEach(() => cleanup());

  it('keeps the waiting messages, and sends nothing until something new arrives', async () => {
    const { calls, client, session } = setup({ sending: true });
    writeAndQueue('kept through the stop');

    await act(async () => {
      sessionEvent(client, { type: 'Stopped' });
      await settle();
    });

    // Nothing was sent, and the row is still there — that is what "keep them" means.
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(0);
    expect(waitingTexts()).toEqual(['kept through the stop']);
    expect(session.queueHeld).toBe(true);

    // Nothing sends on its own afterwards either: the stop holds the queue.
    await act(async () => { await client.drainQueues(); });
    expect(calls.filter((c) => c.url.includes('/api/chat'))).toHaveLength(0);
    expect(waitingTexts()).toEqual(['kept through the stop']);

    // The next instruction releases it and sends the line: the held message goes first, and the
    // message the operator just pressed Send on goes last.
    await act(async () => {
      writeAndQueue('the next instruction');
      await settle();
    });
    expect(calls.filter((c) => c.url.includes('/api/chat')).map((c) => c.body.message))
      .toEqual(['kept through the stop', 'the next instruction']);
    // Both are the server's now — they stay on screen as waiting rows until the transcript echoes
    // them — and the hold the stop left behind is gone.
    expect(session.queue.map((e) => [e.text, e.sent]))
      .toEqual([['kept through the stop', true], ['the next instruction', true]]);
    expect(waitingTexts()).toEqual(['kept through the stop', 'the next instruction']);
    expect(session.queueHeld).toBe(false);
    act(() => {
      session.queue = [];
      client._syncQueueTimer();
    });
  });
});
