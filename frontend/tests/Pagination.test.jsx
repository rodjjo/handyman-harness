import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import MessageList from '../src/MessageList.jsx';
import ConversationPanel from '../src/ConversationPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * A **long conversation**: the snapshot ships a tail window, and the reader asks for the turns
 * behind it.
 *
 * The window is a payload decision — a session with hundreds of steps must not send all of them on
 * every connect — but it must not be visible as a loss of history or a jump of the scroll: the
 * client pages with a cursor, prepends a turn-aligned page, and puts the reader's row back where it
 * was. These tests cover the three halves of that: the store (`client.loadOlder`), the button the
 * reader presses, and the scroll anchoring that keeps the page from moving under them.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

/// A session row, as the server's window and pages ship them: a type, a text, and the log sequence
/// the paging cursor is made of.
function row(seq, type = 'user', text = `row ${seq}`) {
  return { id: `r${seq}`, seq, type, text };
}

/// A client whose `/api/session/page` answers `page` (a function may inspect the request).
function makeClient(page) {
  const calls = [];
  const fetchImpl = async (url, opts = {}) => {
    const path = String(url);
    calls.push({ url: path, method: opts.method ?? 'GET' });
    if (path.includes('/api/session/page')) {
      return { ok: true, json: async () => (typeof page === 'function' ? page(path) : page) };
    }
    return { ok: true, json: async () => ({}) };
  };
  const client = new HarnessClient({ fetchImpl, WebSocketImpl: noopWebSocket });
  return { client, calls };
}

/// Register a live session state, as the websocket `init` would have seeded it.
function seed(client, patch = {}) {
  const state = {
    id: 's1',
    workspaceId: '',
    name: 'Long',
    model: null,
    rows: [],
    status: 'idle',
    sending: false,
    queue: [],
    rowsBaseSeq: null,
    rowsHasMore: false,
    messagesHidden: 0,
    loadingOlder: false,
    ...patch,
  };
  client._sessions.set('s1', state);
  return state;
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('the client pages back through a long conversation', () => {
  it('prepends an older page and moves the cursor to the page that is now oldest', async () => {
    const { client, calls } = makeClient({
      status: 'ok',
      rows: [row(300), row(301, 'content')],
      messages: [],
      base_seq: 300,
      has_more: true,
      message_count: 6,
    });
    const state = seed(client, {
      rows: [row(500), row(501, 'content')],
      rowsBaseSeq: 500,
      rowsHasMore: true,
    });
    let notified = 0;
    client.subscribe(() => { notified += 1; });

    const page = await client.loadOlder('s1');

    expect(page.base_seq).toBe(300);
    expect(state.rows.map((r) => r.seq)).toEqual([300, 301, 500, 501]);
    expect(state.rowsBaseSeq).toBe(300);
    expect(state.rowsHasMore).toBe(true);
    // Four messages are loaded of the six the server reported: the two behind the window are what
    // the status bar adds to the rows it holds.
    expect(state.messagesHidden).toBe(2);
    expect(state.loadingOlder).toBe(false);
    expect(calls.map((c) => c.url)).toEqual(['/api/session/page?session_id=s1&before_seq=500']);
    // The button's own state is published (it goes disabled while the page is in flight, and comes
    // back), so the list re-renders without a second click.
    expect(notified).toBeGreaterThanOrEqual(2);
  });

  it('says there is nothing older when the page comes back empty', async () => {
    const { client } = makeClient({ status: 'ok', rows: [], messages: [], has_more: false });
    const state = seed(client, { rows: [row(500)], rowsBaseSeq: 500, rowsHasMore: true });

    await client.loadOlder('s1');

    expect(state.rows.map((r) => r.seq)).toEqual([500]);
    expect(state.rowsHasMore).toBe(false);
    expect(state.loadingOlder).toBe(false);
  });

  it('does not ask twice, and does not ask at all once the history is complete', async () => {
    const { client, calls } = makeClient({ status: 'ok', rows: [row(300)], base_seq: 300, has_more: false, message_count: 2 });
    // Nothing older: no request is made.
    seed(client, { rows: [row(500)], rowsBaseSeq: 500, rowsHasMore: false });
    expect(await client.loadOlder('s1')).toBeNull();
    expect(calls).toHaveLength(0);
    // A page already in flight: the second click is a no-op, not a second request.
    const state = seed(client, { rows: [row(500)], rowsBaseSeq: 500, rowsHasMore: true, loadingOlder: true });
    expect(await client.loadOlder('s1')).toBeNull();
    expect(calls).toHaveLength(0);
    expect(state.loadingOlder).toBe(true);
  });

  it('drops a page a snapshot overtook while it was in flight', async () => {
    // The reader clicks, and a reconnect lands a fresh window before the answer: the cursor moved,
    // so the answer belongs to a range the snapshot has already replaced.
    const { client } = makeClient(() => {
      const state = client._sessions.get('s1');
      state.rows = [row(600)];
      state.rowsBaseSeq = 600;
      return { status: 'ok', rows: [row(300)], base_seq: 300, has_more: true, message_count: 9 };
    });
    seed(client, { rows: [row(500)], rowsBaseSeq: 500, rowsHasMore: true });

    expect(await client.loadOlder('s1')).toBeNull();
    const state = client._sessions.get('s1');
    expect(state.rows.map((r) => r.seq)).toEqual([600]);
    expect(state.rowsBaseSeq).toBe(600);
    // The newer snapshot is the authority on whether older rows remain.
    expect(state.rowsHasMore).toBe(true);
    expect(state.loadingOlder).toBe(false);
  });

  it('leaves the cursor alone when the page request fails', async () => {
    const { client } = makeClient({ status: 'error', error: "unknown session 's1'" });
    const state = seed(client, { rows: [row(500)], rowsBaseSeq: 500, rowsHasMore: true });

    expect(await client.loadOlder('s1')).toBeNull();

    expect(state.rows.map((r) => r.seq)).toEqual([500]);
    expect(state.rowsBaseSeq).toBe(500);
    expect(state.rowsHasMore).toBe(true);
    expect(state.loadingOlder).toBe(false);
  });
});

describe('a snapshot seeds the window without throwing the loaded history away', () => {
  it('keeps rows older than the window and reports what is still behind them', () => {
    const { client } = makeClient({});
    const state = seed(client, {
      rows: [row(100), row(101, 'content'), row(500), row(501, 'content')],
      rowsBaseSeq: 100,
      rowsHasMore: true,
    });

    client._seedSession(state, {
      id: 's1',
      rows: [row(500, 'user', 'a fresh copy'), row(501, 'content')],
      rows_base_seq: 500,
      rows_has_more: true,
      message_count: 10,
      inbox: [],
    });

    // The loaded prefix survives (its ids/text are exactly what the reader was reading)…
    expect(state.rows.map((r) => r.seq)).toEqual([100, 101, 500, 501]);
    expect(state.rows[0].text).toBe('row 100');
    // …the window itself is the snapshot's copy…
    expect(state.rows[2].text).toBe('a fresh copy');
    // …and the cursor still points at the oldest row this client holds.
    expect(state.rowsBaseSeq).toBe(100);
    expect(state.rowsHasMore).toBe(true);
    expect(state.messagesHidden).toBe(6);
  });

  it('replaces everything when the snapshot carries the whole conversation', () => {
    const { client } = makeClient({});
    const state = seed(client, {
      rows: [row(100), row(500)],
      rowsBaseSeq: 100,
      rowsHasMore: true,
      loadingOlder: true,
    });

    client._seedSession(state, {
      id: 's1',
      rows: [row(100, 'user', 'the only copy'), row(500)],
      rows_base_seq: null,
      rows_has_more: false,
      message_count: 2,
      inbox: [],
    });

    expect(state.rows.map((r) => r.seq)).toEqual([100, 500]);
    expect(state.rows[0].text).toBe('the only copy');
    expect(state.rowsBaseSeq).toBeNull();
    expect(state.rowsHasMore).toBe(false);
    expect(state.messagesHidden).toBe(0);
    expect(state.loadingOlder).toBe(false);
  });
});

describe('the "See more" button', () => {
  const items = [row(500), row(501, 'content'), row(502, 'user')];

  function list(props = {}) {
    const onLoadOlder = vi.fn();
    const utils = render(
      <MessageList
        items={items}
        conversationId="s1"
        hasMore
        onLoadOlder={onLoadOlder}
        {...props}
      />,
    );
    return { onLoadOlder, ...utils };
  }

  it('is the first thing in the transcript', () => {
    const { container } = list();
    expect(container.querySelector('.chat__messages').firstElementChild).toHaveClass('chat__more');
    expect(screen.getByRole('button', { name: 'See more' })).toBeInTheDocument();
  });

  it('is absent when the conversation fits one window', () => {
    list({ hasMore: false });
    expect(screen.queryByRole('button', { name: 'See more' })).not.toBeInTheDocument();
  });

  it('asks for the page once, and refuses to ask again while it is coming', () => {
    const { onLoadOlder, rerender } = list();
    fireEvent.click(screen.getByRole('button', { name: 'See more' }));
    expect(onLoadOlder).toHaveBeenCalledTimes(1);

    // The page is in flight: the button says so, and a second press does nothing.
    rerender(
      <MessageList items={items} conversationId="s1" hasMore loadingOlder onLoadOlder={onLoadOlder} />,
    );
    const loading = screen.getByRole('button', { name: 'Loading older…' });
    expect(loading).toBeDisabled();
    fireEvent.click(loading);
    expect(onLoadOlder).toHaveBeenCalledTimes(1);
  });
});

describe('the scroll stays where the reader left it', () => {
  // happy-dom lays nothing out, so the geometry is faked: every row is `ROW_HEIGHT` tall and rows
  // sit in their list order. That is exactly the property the anchoring relies on — a prepend
  // pushes every row that was already there down by the height of what arrived above it.
  const ROW_HEIGHT = 20;

  function fakeLayout() {
    return vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function measure() {
      const parent = this.parentElement;
      const index = parent ? Array.prototype.indexOf.call(parent.children, this) : 0;
      const top = this.tagName === 'OL' ? 0 : index * ROW_HEIGHT;
      return {
        top, bottom: top + ROW_HEIGHT, left: 0, right: 0,
        width: 0, height: ROW_HEIGHT, x: 0, y: top,
        toJSON() { return { top }; },
      };
    });
  }

  /// Give the list a scroll position and a scrollable size happy-dom would otherwise not keep, and
  /// tell it the reader has scrolled up — the list follows the stream only while it is at the bottom.
  function scrollable(list, top, { height = 2000, client = 100 } = {}) {
    Object.defineProperty(list, 'scrollTop', { value: top, writable: true, configurable: true });
    Object.defineProperty(list, 'scrollHeight', { value: height, configurable: true });
    Object.defineProperty(list, 'clientHeight', { value: client, configurable: true });
  }

  it('puts the row the reader was on back where it was when a page lands above it', () => {
    const spy = fakeLayout();
    const onLoadOlder = vi.fn();
    const window = [row(500), row(501, 'content'), row(502, 'user')];
    const { container, rerender } = render(
      <MessageList items={window} conversationId="s1" hasMore onLoadOlder={onLoadOlder} />,
    );
    const list = container.querySelector('.chat__messages');
    scrollable(list, 200);

    fireEvent.click(screen.getByRole('button', { name: 'See more' }));
    expect(onLoadOlder).toHaveBeenCalledTimes(1);

    // The page lands: two older rows above the three that were on screen.
    const older = [row(300), row(301, 'content')];
    rerender(
      <MessageList items={[...older, ...window]} conversationId="s1" hasMore onLoadOlder={onLoadOlder} />,
    );

    // The reader's row moved down by the height of the page, and so did the viewport.
    expect(list.scrollTop).toBe(200 + 2 * ROW_HEIGHT);
    spy.mockRestore();
  });

  it('does not move the view when a row merely arrives at the end', () => {
    const spy = fakeLayout();
    const first = [row(500), row(501, 'content')];
    const { container, rerender } = render(
      <MessageList items={first} conversationId="s1" hasMore onLoadOlder={() => {}} />,
    );
    const list = container.querySelector('.chat__messages');
    scrollable(list, 120);
    // The reader is scrolled up into the history, so the list stops following the newest turn.
    fireEvent.scroll(list);

    // A turn streaming in the middle of a fetch: the view must not be dragged to the bottom.
    rerender(
      <MessageList items={[...first, row(502, 'user')]} conversationId="s1" hasMore onLoadOlder={() => {}} />,
    );

    expect(list.scrollTop).toBe(120);
    spy.mockRestore();
  });
});

describe('the status bar counts the whole conversation, not the window', () => {
  it('adds the messages the snapshot left behind to the rows it holds', () => {
    const session = {
      id: 's1',
      name: 'Long',
      model: null,
      workspaceId: '',
      status: 'online',
      sending: false,
      rows: [row(500), row(501, 'content')],
      rowsBaseSeq: 500,
      rowsHasMore: true,
      // 250 messages in the conversation, 2 of them loaded.
      messagesHidden: 248,
      queue: [],
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      getWorkspaces: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
      setQuestionsEnabled() {}, answerQuestion() {}, cancelQuestion() {},
      refreshSession: () => Promise.resolve(null),
      loadOlder: () => Promise.resolve(null),
    };
    const { container } = render(<ConversationPanel client={client} sessionId="s1" />);
    expect(container.querySelector('.conversation-panel__statusbar').textContent).toContain('250 messages');
  });
});
