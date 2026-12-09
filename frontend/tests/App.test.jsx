import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, waitFor, cleanup, act } from '@testing-library/react';
import App from '../src/App.jsx';
import Chat from '../src/Chat.jsx';
import ConversationPanel from '../src/ConversationPanel.jsx';
import Notebook from '../src/Notebook.jsx';
import TodoPanel from '../src/TodoPanel.jsx';
import SessionsPanel from '../src/SessionsPanel.jsx';
import { HarnessClient } from '../src/client.js';
import { applyEvent, conversationMessageCount, instructionSources, isInjectedContext, visibleRows } from '../src/rows.js';
import { copyText } from '../src/clipboard.js';
import { STORAGE_KEY, THEMES, applyTheme, initTheme, readTheme, saveTheme } from '../src/theme.js';

/**
 * Frontend system + unit tests.
 *
 * - The `Chat` component is presentation-only and fully renderable offline, so
 *   its rendering/stop-control behavior is asserted directly (these tests are
 *   unchanged in spirit from the single-session run).
 * - The pure event-fold (`applyEvent`) is the browser's mirror of the
 *   backend's `Session::apply_event`; it now lives in `rows.js`.
 * - The WebSocket stream → rows/`sending` folding lives in `HarnessClient`
 *   (the pub/sub client), so those behaviors are tested against the real
 *   `_onMessage` handler via a drivable fake WebSocket.
 * - The multi-session `App` is rendered with an injected client so it runs
 *   fully offline — no server required.
 */

const SAMPLE_ITEMS = [
  { id: '1', type: 'user', text: 'Read the file' },
  { id: '2', type: 'thinking', text: 'Inspecting path…' },
  { id: '3', type: 'content', text: 'Here you go.' },
  { id: '4', type: 'tool_calls', tool_calls: [{ index: 0, call_id: 'c1', name: 'read_file', arguments: '{"path":"a.txt"}' }] },
  { id: '5', type: 'tool_result', call_id: 'c1', content: 'file contents' },
  { id: '6', type: 'error', text: 'something failed' },
];

// A no-op WebSocket the client can construct without touching the network
// (REST/pub/sub unit tests never open a real socket).
const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

// --- Chat (presentation-only) ----------------------------------------------

describe('Chat', () => {
  it('renders every message kind from a flattened item list', () => {
    render(<Chat items={SAMPLE_ITEMS} sending={false} onSubmit={() => {}} />);
    expect(screen.getByText('Read the file')).toBeInTheDocument();
    expect(screen.getByText('Inspecting path…')).toBeInTheDocument();
    expect(screen.getByText('Here you go.')).toBeInTheDocument();
    // The call name appears twice: in the summary line and inside the fold.
    expect(screen.getAllByText('read_file')).toHaveLength(2);
    expect(screen.getByText('something failed')).toBeInTheDocument();
    // The tool row is one line naming the call *and its outcome*, with the arguments and
    // the output folded underneath (see `ToolActivity`).
    expect(screen.getByText('→ ok')).toBeInTheDocument();
    expect(screen.getByText('file contents')).toBeInTheDocument();
  });

  it('folds a tool call and its result into one collapsed row', () => {
    // The conversation view answers "what did it do, and did it work?" in one line per
    // batch: the result is folded into the call that produced it rather than shown as a
    // rather than a second row.
    const { container } = render(<Chat items={SAMPLE_ITEMS} sending={false} onSubmit={() => {}} />);
    const details = [...container.querySelectorAll('details')];
    // thinking + the tool batch (whose result rides inside it).
    expect(details.length).toBe(2);
    for (const d of details) expect(d.open).toBe(false);
    const label = container.querySelector('.msg--tools .msg__summary-label').textContent;
    expect(label).toContain('read_file');
    expect(label).toContain('ok');
    // The output is the fold's body.
    expect(container.querySelector('.msg--tools .msg__body').textContent).toBe('file contents');
    expect(container.querySelector('.msg--result')).toBeNull();
  });

  it('previews the newest reasoning in the collapsed summary while it is streaming', () => {
    const items = [{ id: 't', type: 'thinking', text: `${'reasoning '.repeat(30)}THE END.` }];
    const { container } = render(<Chat items={items} sending onSubmit={() => {}} />);
    const tail = container.querySelector('.msg__think-tail');
    expect(tail).toBeTruthy();
    // The *end* of the reasoning is what shows, elided at the start.
    expect(tail.textContent.startsWith('…')).toBe(true);
    expect(tail.textContent.endsWith('THE END.')).toBe(true);
    // The block stays collapsed, so the preview is what the reader sees.
    expect(container.querySelector('.msg__think').open).toBe(false);
  });

  it('does not preview an idle (finished) thinking summary', () => {
    const items = [{ id: 't', type: 'thinking', text: 'old reasoning' }];
    const { container } = render(<Chat items={items} sending={false} onSubmit={() => {}} />);
    expect(container.querySelector('.msg__think-tail')).toBeNull();
  });

  it('labels the thinking row "think"', () => {
    const { container } = render(<Chat items={[{ id: 't', type: 'thinking', text: 'reasoning' }]} sending={false} onSubmit={() => {}} />);
    expect(container.querySelector('.msg--thinking .msg__summary-label').textContent).toBe('think');
  });

  it('alternates two shades, one per item, so every boundary is visible', () => {
    // An *item* is one row as the reader sees it: a foldable strip (a thinking phase, a tool-call
    // group) or one non-foldable output (a user message, a reply, a notice) — and it is the item that
    // takes the next shade, not the *kind*, so two strips of the same kind differ too. The tool result
    // is folded into its call, so the conversation has eight rows.
    const items = [
      { id: '1', type: 'user', text: 'one' },
      { id: '2', type: 'content', text: 'a' },
      { id: '3', type: 'user', text: 'two' },
      { id: '4', type: 'thinking', text: 'b' },
      { id: '5', type: 'content', text: 'c' },
      { id: '6', type: 'user', text: 'three' },
      { id: '7', type: 'tool_calls', tool_calls: [{ index: 0, call_id: 'c1', name: 'read', arguments: '{}' }] },
      { id: '8', type: 'tool_result', call_id: 'c1', content: 'ok' },
      { id: '9', type: 'content', text: 'd' },
    ];
    const { container } = render(<Chat items={items} sending={false} onSubmit={() => {}} conversationId="c1" />);
    const rows = [...container.querySelectorAll('.chat__messages > li.msg')];
    const shade = (li) => (li.classList.contains('msg--turn-2') ? 2 : 1);
    const shades = rows.map(shade);
    // Only ever two shades, alternating: 1, 2, 1, 2 …
    expect(shades).toEqual([1, 2, 1, 2, 1, 2, 1, 2]);
    for (let i = 1; i < shades.length; i += 1) {
      expect(shades[i], `row ${i} against ${i - 1}`).not.toBe(shades[i - 1]);
    }
    // Every row carries exactly one of the two, and nothing else is drawn between them.
    for (const row of rows) {
      const band = [...row.classList].filter((name) => name.startsWith('msg--turn-'));
      expect(band).toHaveLength(1);
      expect(['msg--turn-1', 'msg--turn-2']).toContain(band[0]);
    }
    expect(container.querySelectorAll('.msg--turn-3, .msg--turn-start, .msg--turn-end')).toHaveLength(0);

    // Two strips of the same kind are still two items, and a waiting message (the operator's next
    // message, rendered at the end where its turn will land) carries the chain on.
    const same = render(
      <Chat
        items={[
          { id: 'a', type: 'user', text: 'x' },
          { id: 'b', type: 'thinking', text: 'y' },
          { id: 'c', type: 'thinking', text: 'z' },
        ]}
        queue={[{ id: 'q1', text: 'waiting' }]}
        sending
        onSubmit={() => {}}
        conversationId="c1"
      />,
    );
    const sameRows = [...same.container.querySelectorAll('.chat__messages > li.msg')];
    expect(sameRows.map(shade)).toEqual([1, 2, 1, 2]);
    expect(sameRows[3].classList.contains('msg--waiting')).toBe(true);
  });

  it('keeps the shades the reader is looking at when older rows land above', () => {
    // "See more" prepends a page. The chain is positional, so the page's arrival shifts the parity —
    // and the rows already on screen must keep the shade they had, or the whole transcript blinks.
    const items = [
      { id: '1', type: 'user', text: 'one' },
      { id: '2', type: 'content', text: 'a' },
      { id: '3', type: 'user', text: 'two' },
    ];
    const { container, rerender } = render(
      <Chat items={items} sending={false} onSubmit={() => {}} conversationId="c1" />,
    );
    const shade = (li) => (li.classList.contains('msg--turn-2') ? 2 : 1);
    const shades = () => [...container.querySelectorAll('.chat__messages > li.msg')].map(shade);
    const before = shades();
    expect(before).toEqual([1, 2, 1]);

    // An **even** page: two older items land, the chain starts two items later, and the three rows
    // keep their shades (the page itself alternates too).
    rerender(
      <Chat
        items={[{ id: 'p1', type: 'user', text: 'older' }, { id: 'p2', type: 'content', text: 'older reply' }, ...items]}
        sending={false}
        onSubmit={() => {}}
        conversationId="c1"
      />,
    );
    expect(shades()).toEqual([1, 2, ...before]);

    // An **odd** page: the offset moves instead of the rows, so the same three rows are still 1, 2, 1.
    rerender(
      <Chat
        items={[
          { id: 'p0', type: 'user', text: 'oldest' },
          { id: 'p1', type: 'user', text: 'older' },
          { id: 'p2', type: 'content', text: 'older reply' },
          ...items,
        ]}
        sending={false}
        onSubmit={() => {}}
        conversationId="c1"
      />,
    );
    expect(shades()).toEqual([2, 1, 2, ...before]);

    // A different conversation starts the chain again, so its first item is always the first shade.
    rerender(<Chat items={items} sending={false} onSubmit={() => {}} conversationId="c2" />);
    expect(shades()).toEqual([1, 2, 1]);
  });

  it('offers a right-aligned copy button on every division of the chat', async () => {
    const writes = [];
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: async (t) => { writes.push(t); } },
      configurable: true,
    });
    try {
      const { container } = render(<Chat items={SAMPLE_ITEMS} sending={false} onSubmit={() => {}} />);
      // One per row that carries content: the user message, the thinking phase, the
      // reply, the tool batch (calls + their folded results) and the error.
      const actions = [...container.querySelectorAll('.msg__actions .msg__copy')];
      expect(actions).toHaveLength(5);
      expect(actions.map((a) => a.getAttribute('aria-label'))).toEqual([
        'Copy this message',
        'Copy this thinking',
        'Copy this reply',
        'Copy this tool call',
        'Copy this error',
      ]);

      // Each copies its own text — including the tool call (name + arguments, one
      // line per call) and the thinking phase.
      for (const action of actions) fireEvent.click(action);
      await waitFor(() => expect(writes).toHaveLength(5));
      expect(writes).toEqual([
        'Read the file',
        'Inspecting path…',
        'Here you go.',
        'read_file {"path":"a.txt"}',
        'something failed',
      ]);
      // The button acknowledges the copy (and keeps its accessible name).
      await waitFor(() => expect(actions[1]).toHaveTextContent('copied'));
      expect(actions[1]).toHaveAttribute('aria-label', 'Copy this thinking');
    } finally {
      delete navigator.clipboard;
    }
  });

  it('splits a parallel tool batch into one item per call, each copyable on its own', async () => {
    // Reported: *"we have a copy button that is trying to copy the turn. The copy button is not
    // suppose to be per turn, it is suppose to be per item, we also have a mouse over effect on the
    // turn, it is also suppose to be per item."* A message that asks for three tools at once was
    // **one** item: one hover region, one `read → ok, read → ok, bash → ok` summary, and one copy
    // button that wrote all three calls (`read {…}\nread {…}\nbash {…}`). Each call is its own
    // item now — its own shade, its own fold, its own copy button — which is the granularity every
    // other row of the transcript already had.
    const items = [
      { id: 'u', type: 'user', text: 'do three things' },
      {
        id: 'b',
        type: 'tool_calls',
        tool_calls: [
          { index: 0, call_id: 'b1', name: 'read', arguments: '{"file_path":"a.txt"}' },
          { index: 1, call_id: 'b2', name: 'read', arguments: '{"file_path":"b.txt"}' },
          { index: 2, call_id: 'b3', name: 'bash', arguments: '{"command":"ls"}' },
        ],
      },
      // The three results ride in as their own rows, as the engine sends them, and each is folded
      // into its own call: the split must not lose the pairing.
      { id: 'r1', type: 'tool_result', call_id: 'b1', content: 'a.txt contents' },
      { id: 'r2', type: 'tool_result', call_id: 'b2', content: 'b.txt contents' },
      { id: 'r3', type: 'tool_result', call_id: 'b3', content: 'a.txt\nb.txt' },
    ];
    const writes = [];
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: async (text) => { writes.push(text); } },
      configurable: true,
    });
    try {
      const { container } = render(<Chat items={items} sending={false} onSubmit={() => {}} />);
      const rows = [...container.querySelectorAll('.chat__messages > li.msg')];
      // Four items, and the alternating shade carries on *through* the split — the two shades are
      // what mark where one item ends and the next begins (`rowBandClasses`).
      expect(rows).toHaveLength(4);
      const bands = (row) => [...row.classList].find((name) => name.startsWith('msg--turn-'));
      expect(rows.map(bands)).toEqual(['msg--turn-1', 'msg--turn-2', 'msg--turn-1', 'msg--turn-2']);
      // One fold per call, naming that call and its outcome.
      expect([...container.querySelectorAll('.msg--tools .msg__summary-label')].map((n) => n.textContent))
        .toEqual(['read → ok', 'read → ok', 'bash → ok']);
      // Each call's own output is its own fold's body.
      expect([...container.querySelectorAll('.msg--tools .msg__body')].map((n) => n.textContent))
        .toEqual(['a.txt contents', 'b.txt contents', 'a.txt\nb.txt']);
      // No standalone result row is left over: the results were folded into their calls.
      expect(container.querySelector('.msg--result')).toBeNull();

      const copies = [...container.querySelectorAll('.msg__actions .msg__copy')];
      expect(copies.map((button) => button.getAttribute('aria-label'))).toEqual([
        'Copy this message',
        'Copy this tool call',
        'Copy this tool call',
        'Copy this tool call',
      ]);
      for (const copy of copies) fireEvent.click(copy);
      await waitFor(() => expect(writes).toHaveLength(4));
      // Each button writes its own item — one call per line, never the batch.
      expect(writes).toEqual([
        'do three things',
        'read {"file_path":"a.txt"}',
        'read {"file_path":"b.txt"}',
        'bash {"command":"ls"}',
      ]);
    } finally {
      delete navigator.clipboard;
    }
  });

  it('does not show a connection status of its own', () => {
    // The status is shown once, above the tabs, by `ConversationPanel`; the conversation tab used
    // to carry a second copy of it, in different words ("Online" against "Connected").
    const { container } = render(<Chat items={[]} sending={false} onSubmit={() => {}} />);
    expect(container.querySelector('.chat__status')).toBeNull();
    expect(screen.queryByText('Online')).toBeNull();
  });
});

/// jsdom has no layout, so a scroll container's metrics are whatever the test says they
/// are. This installs them on one element so the component's scrolling can be driven and
/// observed: `growsTo` is content arriving (the height changes, the position does not) and
/// `userScrollsTo` is the operator dragging/rolling the viewport, which also fires the
/// `scroll` event a real browser would.
function scrollHarness(el, { content = 1000, viewport = 400 } = {}) {
  let top = 0;
  let height = content;
  Object.defineProperty(el, 'scrollHeight', { configurable: true, get: () => height });
  Object.defineProperty(el, 'clientHeight', { configurable: true, get: () => viewport });
  Object.defineProperty(el, 'scrollTop', {
    configurable: true,
    get: () => top,
    set: (value) => { top = value; },
  });
  return {
    get scrollTop() { return top; },
    growsTo(next) { height = next; },
    userScrollsTo(next) { top = next; fireEvent.scroll(el); },
  };
}

const U1 = { id: 'u1', type: 'user', text: 'hello' };
const A1 = { id: 'a1', type: 'content', text: 'hi there' };

describe('Chat — following the stream', () => {
  it('keeps the newest content in view while the view is at the bottom', () => {
    const { container, rerender } = render(
      <Chat items={[U1]} sending onSubmit={() => {}} conversationId="s1" />,
    );
    const scroll = scrollHarness(container.querySelector('.chat__messages'));

    scroll.growsTo(1000);
    rerender(<Chat items={[U1, A1]} sending onSubmit={() => {}} conversationId="s1" />);
    expect(scroll.scrollTop).toBe(1000);
  });

  it('lets the operator scroll up while content is arriving, and follows again at the bottom', () => {
    const { container, rerender } = render(
      <Chat items={[U1, A1]} sending onSubmit={() => {}} conversationId="s1" />,
    );
    const list = container.querySelector('.chat__messages');
    const scroll = scrollHarness(list);
    scroll.growsTo(1000);
    rerender(<Chat items={[U1, A1]} sending onSubmit={() => {}} conversationId="s1" />);
    expect(scroll.scrollTop).toBe(1000);

    // The operator scrolls up into the history. The stream must stop pulling them down.
    scroll.userScrollsTo(200);
    scroll.growsTo(1100);
    rerender(
      <Chat items={[U1, A1, { id: 'a2', type: 'content', text: 'more' }]} sending onSubmit={() => {}} conversationId="s1" />,
    );
    expect(scroll.scrollTop).toBe(200);

    // …and more content still does not yank them.
    scroll.growsTo(1300);
    rerender(
      <Chat
        items={[U1, A1, { id: 'a2', type: 'content', text: 'more' }, { id: 'a3', type: 'content', text: 'even more' }]}
        sending
        onSubmit={() => {}}
        conversationId="s1"
      />,
    );
    expect(scroll.scrollTop).toBe(200);

    // Scrolling back to the very bottom resumes following. (Within the slack: rounding
    // means the exact end is rarely reachable.)
    scroll.userScrollsTo(880); // 1300 - 880 - 400 = 20
    scroll.growsTo(1500);
    rerender(
      <Chat
        items={[
          U1, A1,
          { id: 'a2', type: 'content', text: 'more' },
          { id: 'a3', type: 'content', text: 'even more' },
          { id: 'a4', type: 'content', text: 'last' },
        ]}
        sending
        onSubmit={() => {}}
        conversationId="s1"
      />,
    );
    expect(scroll.scrollTop).toBe(1500);
  });

  it('opens another conversation at its newest turn', () => {
    // Switching sessions is not "the operator scrolled up": the new conversation must
    // start at its own end, not inherit where the previous one was left.
    const { container, rerender } = render(
      <Chat items={[U1, A1]} sending={false} onSubmit={() => {}} conversationId="s1" />,
    );
    const scroll = scrollHarness(container.querySelector('.chat__messages'));
    scroll.userScrollsTo(100);

    scroll.growsTo(2000);
    rerender(<Chat items={[A1, U1]} sending={false} onSubmit={() => {}} conversationId="s2" />);
    expect(scroll.scrollTop).toBe(2000);
  });

  it('comes back to the bottom when the operator sends a message', () => {
    const onSubmit = vi.fn();
    const { container, rerender } = render(
      <Chat items={[U1]} sending={false} onSubmit={onSubmit} conversationId="s1" />,
    );
    const scroll = scrollHarness(container.querySelector('.chat__messages'));
    scroll.userScrollsTo(50); // reading the history…

    fireEvent.change(screen.getByLabelText('Message input'), { target: { value: 'and another thing' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    // Submission carries the attached images as its second argument; a text-only message passes
    // an empty list.
    expect(onSubmit).toHaveBeenCalledWith('and another thing', []);

    // …sending is an explicit "show me what happens next", so the reply is followed.
    scroll.growsTo(1200);
    rerender(
      <Chat
        items={[U1, { id: 'u2', type: 'user', text: 'and another thing' }, A1]}
        sending
        onSubmit={onSubmit}
        conversationId="s1"
      />,
    );
    expect(scroll.scrollTop).toBe(1200);
  });
});

// --- clipboard helper -------------------------------------------------------

describe('copyText', () => {
  it('uses the async clipboard when it is available', async () => {
    const written = [];
    const ok = await copyText('hello', { nav: { clipboard: { writeText: async (t) => written.push(t) } } });
    expect(ok).toBe(true);
    expect(written).toEqual(['hello']);
  });

  it('falls back to execCommand when the clipboard API is missing or blocked', async () => {
    const calls = [];
    const doc = {
      body: { appendChild() {}, removeChild() {} },
      createElement: () => ({ style: {}, setAttribute() {}, select() {} }),
      execCommand: (cmd) => { calls.push(cmd); return true; },
    };
    // No clipboard API at all.
    expect(await copyText('fallback', { nav: {}, doc })).toBe(true);
    // …and when writeText throws (permissions / insecure context).
    const blocked = { clipboard: { writeText: async () => { throw new Error('blocked'); } } };
    expect(await copyText('fallback', { nav: blocked, doc })).toBe(true);
    expect(calls).toEqual(['copy', 'copy']);
  });

  it('reports failure when neither path works', async () => {
    expect(await copyText('nope', { nav: {}, doc: null })).toBe(false);
  });
});

// --- Markdown rendering -----------------------------------------------------

describe('Markdown rendering', () => {
  it('renders user, assistant and thinking prose as Markdown', () => {
    const items = [
      { id: 'u', type: 'user', text: 'Show me **bold** and a list:\n\n- one\n- two' },
      { id: 't', type: 'thinking', text: 'Use the `read` tool.\n\n1. first\n2. second' },
      { id: 'c', type: 'content', text: '## Result\n\n```js\nconst x = 1;\n```' },
    ];
    const { container } = render(<Chat items={items} sending={false} onSubmit={() => {}} />);

    // Emphasis in each prose surface becomes real markup.
    expect(container.querySelectorAll('strong')).toHaveLength(1);
    expect(screen.getByText('bold')).toBeInTheDocument();
    // Bullet + ordered lists render as list items.
    expect(container.querySelectorAll('li').length).toBeGreaterThanOrEqual(4);
    // Inline code and fenced code blocks render as code.
    expect(screen.getByText('read')).toBeInTheDocument();
    expect(container.querySelector('pre code')).toBeTruthy();
    // Headings render as headings.
    expect(screen.getByRole('heading', { name: 'Result' })).toBeInTheDocument();
  });

  it('leaves tool calls, tool results and errors as plain text', () => {
    const items = [
      {
        id: 'tc',
        type: 'tool_calls',
        tool_calls: [{ index: 0, call_id: 'c1', name: 'edit', arguments: '{"path":"**a**.txt"}' }],
      },
      { id: 'tr', type: 'tool_result', call_id: 'c1', content: '**not bold**\n# not a heading' },
      { id: 'er', type: 'error', text: '**still literal**' },
    ];
    const { container } = render(<Chat items={items} sending={false} onSubmit={() => {}} />);
    const messages = container.querySelector('.chat__messages');

    // No Markdown structure is produced anywhere in these rows (the chat header is
    // outside the message list, so scope the query to it)...
    expect(messages.querySelectorAll('strong')).toHaveLength(0);
    expect(messages.querySelectorAll('h1')).toHaveLength(0);
    expect(messages.querySelectorAll('.msg__md')).toHaveLength(0);
    // ...and the exact characters survive verbatim.
    expect(container.querySelector('.msg__args').textContent).toBe('{"path":"**a**.txt"}');
    expect(container.querySelector('.msg__body').textContent).toBe('**not bold**\n# not a heading');
    expect(screen.getByText('**still literal**')).toBeInTheDocument();
  });
});

describe('stop control', () => {
  it('shows a Stop button (replacing Send) while a turn is streaming', () => {
    const { getByRole, queryByRole } = render(
      <Chat items={[]} sending onSubmit={() => {}} onAbort={() => {}} />,
    );
    expect(getByRole('button', { name: /stop/i })).toBeInTheDocument();
    expect(queryByRole('button', { name: /send/i })).toBeNull();
  });

  it('shows a Send button when the chat is idle', () => {
    const { getByRole } = render(
      <Chat items={[]} sending={false} onSubmit={() => {}} onAbort={() => {}} />,
    );
    expect(getByRole('button', { name: /send/i })).toBeInTheDocument();
  });

  it('calls onAbort (resume on next message) when Stop is clicked', () => {
    const onAbort = vi.fn();
    const { getByRole } = render(
      <Chat items={[]} sending onSubmit={() => {}} onAbort={onAbort} />,
    );
    fireEvent.click(getByRole('button', { name: /stop/i }));
    expect(onAbort).toHaveBeenCalledTimes(1);
  });
});

describe('stopped row', () => {
  it('renders a label for a user-stopped turn', () => {
    render(
      <Chat items={[{ id: 's1', type: 'stopped' }]} sending={false} onSubmit={() => {}} onAbort={() => {}} />,
    );
    expect(screen.getByText(/stopped by you/i)).toBeInTheDocument();
  });

  it('renders a stopped row after a partial reply (keeps it, does not retry)', () => {
    const { container } = render(
      <Chat
        items={[
          { id: '1', type: 'user', text: 'Read the file' },
          { id: '2', type: 'thinking', text: 'Inspecting' },
          { id: '3', type: 'content', text: 'Here ' },
          { id: '4', type: 'stopped' },
        ]}
        sending={false}
        onSubmit={() => {}}
        onAbort={() => {}}
      />,
    );
    // The streamed thinking + partial content are kept as-is...
    expect(screen.getByText('Inspecting')).toBeInTheDocument();
    expect(screen.getByText(/here/i)).toBeInTheDocument();
    // ...and a distinct label marks that the user stopped this part.
    expect(container.querySelectorAll('.msg--stopped')).toHaveLength(1);
    expect(screen.getByText(/stopped by you/i)).toBeInTheDocument();
  });
});

// --- event model (pure helpers) ---------------------------------------------

describe('event model (pure helpers)', () => {
  it('merges streamed content deltas into one row and adds thinking separately', () => {
    let rows = [];
    rows = applyEvent(rows, { type: 'Thinking', text: 'p1' });
    rows = applyEvent(rows, { type: 'Content', text: 'Hel' });
    rows = applyEvent(rows, { type: 'Content', text: 'lo' });
    expect(rows.map((r) => r.type)).toEqual(['thinking', 'content']);
    expect(rows.find((r) => r.type === 'content').text).toEqual('Hello');
  });

  it('merges streamed thinking deltas into one row (one per token bug)', () => {
    // Each reasoning token arrives as its own `Thinking` delta. They must fold
    // into a single thinking row, exactly like content deltas — not spawn a new
    // collapsible per token.
    let rows = [];
    rows = applyEvent(rows, { type: 'Thinking', text: 'p1' });
    rows = applyEvent(rows, { type: 'Thinking', text: 'p2' });
    rows = applyEvent(rows, { type: 'Thinking', text: 'p3' });
    const thinking = rows.filter((r) => r.type === 'thinking');
    expect(thinking).toHaveLength(1);
    expect(thinking[0].text).toEqual('p1p2p3');
  });

  it('ignores partial tool-call fragments and turn completion', () => {
    // The backend emits these but they add no visible row (the partial fragment
    // is superseded by `ToolCalls`, and `TurnComplete` is a no-op fold).
    let rows = [];
    rows = applyEvent(rows, { type: 'ToolCall', index: 0, call_id: 'c1', name: 'read_file', arguments: '{}' });
    rows = applyEvent(rows, { type: 'TurnComplete' });
    expect(rows).toHaveLength(0);
  });

  it('builds the full visible conversation from the event stream', () => {
    let rows = [];
    rows = applyEvent(rows, { type: 'UserMessage', text: 'Read the file' });
    rows = applyEvent(rows, { type: 'Thinking', text: 'Inspecting' });
    rows = applyEvent(rows, { type: 'Content', text: 'Here you go.' });
    rows = applyEvent(rows, { type: 'ToolCalls', calls: [{ index: 0, call_id: 'c1', name: 'read_file', arguments: '{"path":"a.txt"}' }] });
    rows = applyEvent(rows, { type: 'ToolResult', call_id: 'c1', content: 'file contents' });
    expect(rows.map((r) => r.type)).toEqual(['user', 'thinking', 'content', 'tool_calls', 'tool_result']);
  });

  it('maps the live ToolCalls payload onto the row shape the renderer reads', () => {
    // Regression: the live event carries `calls` while the persisted snapshot row
    // carries `tool_calls`. Reading only `tool_calls` produced a row object with
    // no payload, which rendered as an empty (invisible) tool call until a
    // refresh re-seeded the rows from the snapshot.
    const calls = [{ index: 0, call_id: 'c1', name: 'update_goal', arguments: '{"action":"complete"}' }];
    const rows = applyEvent([], { type: 'ToolCalls', calls });
    expect(rows).toHaveLength(1);
    expect(rows[0].type).toBe('tool_calls');
    expect(rows[0].tool_calls).toEqual(calls);

    // The snapshot spelling keeps working too (the fold is tolerant of both).
    const persisted = applyEvent([], { type: 'ToolCalls', tool_calls: calls });
    expect(persisted[0].tool_calls).toEqual(calls);
  });

  it('renders the injected goal continuation as a user row (live)', () => {
    // The engine injects an autonomous goal turn as a user node; a live client that
    // skipped the event left the injected turn invisible until a reload.
    const rows = applyEvent([], {
      type: 'AttributedGoalMessage',
      msg: { goal_id: 'g1', revision: 1, round: 1, text: 'Continue with the goal', turn: 1, step: 1 },
    });
    expect(rows.map((r) => r.type)).toEqual(['user']);
    expect(rows[0].text).toBe('Continue with the goal');
    expect(rows[0].goal_id).toBe('g1');
  });

  it('appends a stopped row for the Stopped event', () => {
    let rows = [];
    rows = applyEvent(rows, { type: 'UserMessage', text: 'hi' });
    rows = applyEvent(rows, { type: 'Stopped' });
    expect(rows.map((r) => r.type)).toEqual(['user', 'stopped']);
  });

  it('keeps the engine-injected context as rows, out of the message count', () => {
    // The context engine appends *user* nodes while preparing a turn (a temporal
    // anchor per step, plus telemetry snapshots). They are context for the model, not
    // conversation: the conversation never renders them, and the message count leaves
    // them out.
    const temporal = 'Time sampled while preparing turn 2, step 2: 2026-09-11 23:16:59 UTC\n'
      + 'Elapsed since the preceding step context: 1s.';
    const snapshot = '## Dynamic Runtime Context (snapshot)\ncontainers: none';
    const cleared = 'Current runtime context: none. Earlier runtime-context snapshots no longer apply.';

    let rows = [];
    rows = applyEvent(rows, { type: 'UserMessage', text: 'first' });
    rows = applyEvent(rows, { type: 'UserMessage', text: temporal });
    rows = applyEvent(rows, { type: 'Content', text: 'hi' });
    rows = applyEvent(rows, { type: 'UserMessage', text: snapshot });
    rows = applyEvent(rows, { type: 'UserMessage', text: cleared });
    rows = applyEvent(rows, { type: 'UserMessage', text: 'second' });
    expect(rows.map((r) => r.text)).toEqual(['first', temporal, 'hi', snapshot, cleared, 'second']);
    for (const text of [temporal, snapshot, cleared]) expect(isInjectedContext(text)).toBe(true);

    // The count is what the status bar shows: the human's two messages and the reply.
    expect(conversationMessageCount(rows)).toBe(3);

    // A real user message that merely mentions time is neither injected nor filtered.
    const question = { id: 'r7', type: 'user', text: 'What time is it?' };
    expect(isInjectedContext(question.text)).toBe(false);
    expect(conversationMessageCount([question])).toBe(1);
    expect(visibleRows([question])).toHaveLength(1);
  });

  it('shows a workspace-instruction frame as its own visible row', () => {
    // The `AGENTS.md` family is injected into the model's context; the user asked to
    // *see* when that happened, so it folds its own `instructions` row (never a user
    // bubble the human did not write, and never hidden like the temporal anchor).
    const frames = [
      '<system-reminder>\nWorkspace instructions baseline (identity: 1a2b)\nThe following workspace instructions may be relevant to your work.\n\nInstructions from: AGENTS.md\n\n# Repo rules\n</system-reminder>',
      '<system-reminder>\nAdditional instructions from: packages/server/AGENTS.md\n\nRun cargo check first.\n</system-reminder>',
      '<system-reminder>\nUpdated instructions from: AGENTS.md\n\n# updated\n</system-reminder>',
      '<system-reminder>\nInstructions removed: packages/server/AGENTS.md\n</system-reminder>',
    ];
    for (const text of frames) {
      // It is not one of the hidden per-step injections...
      expect(isInjectedContext(text)).toBe(false);
      // ...the live fold gives it an instructions row...
      const folded = applyEvent([{ id: 'u', type: 'user', text: 'hello' }], { type: 'Instructions', text });
      expect(folded).toHaveLength(2);
      expect(folded[1]).toMatchObject({ type: 'instructions', text });
      // ...and a restored snapshot keeps it visible too (the backend folds the same
      // row from the durable user node).
      expect(visibleRows([{ id: 'x', type: 'instructions', text }])).toHaveLength(1);
    }
    // A user message that merely quotes the markup stays ordinary conversation.
    expect(isInjectedContext('look at this <system-reminder> tag')).toBe(false);
    // The frame is a row: the conversation names the files it came from, and its
    // **Details** button prints it (see `ConversationTabs.test.jsx`).
  });

  it('mentions the injected instruction frame without repeating it', () => {
    // The row says *that* the workspace rules were injected, and from which file: the text
    // itself is behind the **Details** button, so the conversation is not flooded by every
    // baseline and delta.
    const frame = '<system-reminder>\nWorkspace instructions baseline (identity: 1a2b)\nThe following workspace instructions may be relevant to your work.\n\nInstructions from: AGENTS.md\n\n# Repo rules\n</system-reminder>';
    const rows = applyEvent([], { type: 'Instructions', text: frame });
    const { container } = render(<Chat items={rows} sending={false} onSubmit={() => {}} />);

    const row = container.querySelector('.msg--instructions');
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('workspace instructions injected');
    expect(row.textContent).toContain('AGENTS.md');
    // The text is not on screen until asked for: the **Details** button opens it in a dialog.
    expect(container.querySelector('.msg__body')).toBeNull();
    expect(screen.queryByText('# Repo rules')).toBeNull();
    const toggle = row.querySelector('.msg__details-toggle');
    expect(toggle).not.toBeNull();
    fireEvent.click(toggle);
    expect(screen.getByRole('dialog', { name: 'Workspace instructions' }).textContent).toContain('# Repo rules');
    // The row also carries the copy affordance, so the text is reachable from here.
    expect(container.querySelector('.msg__copy')).not.toBeNull();
  });

  it('names the source files of an instruction frame in order', () => {
    expect(instructionSources('<system-reminder>\nInstructions from: ~/.config/AGENTS.md\n\n# a\n\nInstructions from: AGENTS.md\n\n# b\n</system-reminder>'))
      .toEqual(['~/.config/AGENTS.md', 'AGENTS.md']);
    expect(instructionSources('<system-reminder>\nAdditional instructions from: packages/server/AGENTS.md\n</system-reminder>'))
      .toEqual(['packages/server/AGENTS.md']);
    expect(instructionSources('<system-reminder>\nInstructions removed: packages/CLAUDE.md\n</system-reminder>'))
      .toEqual(['packages/CLAUDE.md']);
    expect(instructionSources('nothing here')).toEqual([]);
  });

  it('conversationMessageCount counts the two sides of the conversation only', () => {
    expect(conversationMessageCount([
      { id: '1', type: 'user', text: 'what is 2+2?' },
      { id: '2', type: 'thinking', text: 'reasoning…' },
      { id: '3', type: 'tool_calls', tool_calls: [] },
      { id: '4', type: 'tool_result', call_id: 'c', content: 'ok' },
      { id: '5', type: 'content', text: '4' },
      { id: '6', type: 'instructions', text: '<system-reminder>\nbaseline\n</system-reminder>' },
      { id: '7', type: 'error', text: 'boom' },
      { id: '8', type: 'stopped', text: '' },
    ])).toBe(2);
    expect(conversationMessageCount([])).toBe(0);
    expect(conversationMessageCount(undefined)).toBe(0);
  });
});

describe('simulated thinking stream', () => {
  it('collapses a streamed reasoning phase into one thinking block', () => {
    const stream = [
      { type: 'Thinking', text: 'The' },
      { type: 'Thinking', text: ' user' },
      { type: 'Thinking', text: ' sent' },
      { type: 'Thinking', text: ' a' },
      { type: 'Thinking', text: ' message' },
      { type: 'Content', text: 'hello' },
    ];

    // Fold each event in order — identical to the client handling every WS
    // message, then render through the real `Chat` component.
    const rows = stream.reduce((acc, event) => applyEvent(acc, event), []);

    const thinking = rows.filter((r) => r.type === 'thinking');
    expect(thinking).toHaveLength(1);
    expect(thinking[0].text).toEqual('The user sent a message');

    const { container } = render(
      <Chat items={rows} sending={false} onSubmit={() => {}} />,
    );
    const thinkBodies = container.querySelectorAll('.msg__think-body');
    expect(thinkBodies).toHaveLength(1);
    expect(thinkBodies[0].textContent).toEqual('The user sent a message');
    expect(screen.getByText('hello')).toBeInTheDocument();
  });
});

// --- HarnessClient (REST + pub/sub) -----------------------------------------

describe('HarnessClient (REST + pub/sub)', () => {
  it('notifies subscribers when the store changes', async () => {
    const client = new HarnessClient({ fetchImpl: async () => ({ ok: true, json: async () => ({}) }), WebSocketImpl: noopWebSocket });
    const seen = [];
    const unsub = client.subscribe(() => seen.push(client.getWorkspaces().length));
    client._putWorkspace({ id: 'wp1', name: 'W', visibility: 'listing', created: '', path: '/w' });
    client.notify();
    expect(seen).toContain(1);
    unsub();
  });

  it('creates a workspace and records it', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({ status: 'ok', workspace: { id: 'wp1', name: 'W', visibility: 'listing', created: '2024-01-01', path: '/w' } }) }),
      WebSocketImpl: noopWebSocket,
    });
    const unsub = client.subscribe(() => {});
    await client.createWorkspace('W', '/w');
    expect(client.getWorkspaces().map((w) => w.id)).toEqual(['wp1']);
    unsub();
  });

  it('asks the host once for an architecture\'s machine types, and remembers the answer', async () => {
    // The recipe dialog's Machine type combo (`GET /api/vm-machine-types`): the list is the host's QEMU
    // binary answering `-machine help`, so it is cached **here**, beside the other host facts — the
    // dialog opening twice, or the architecture picker moving back and forth, is not a request each time.
    // A failed request is not cached: "no boards" and "I could not ask" are different answers.
    const urls = [];
    let answer = { status: 'ok', arch: 'x86_64', machines: ['microvm', 'pc', 'q35'], error: null };
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        urls.push(url);
        return { ok: true, json: async () => answer };
      },
      WebSocketImpl: noopWebSocket,
    });

    const first = await client.loadVmMachineTypes('sess-1', 'x86_64');
    expect(first.machines).toEqual(['microvm', 'pc', 'q35']);
    // A second ask — another dialog, another session — is the same answer without a request.
    answer = { status: 'ok', arch: 'x86_64', machines: [], error: 'changed' };
    const second = await client.loadVmMachineTypes('sess-2', 'x86_64');
    expect(second).toBe(first, 'the cached answer is handed back');
    expect(urls.filter((url) => url.includes('arch=x86_64')).length).toBe(1);
    expect(urls[0]).toContain('/api/vm-machine-types');

    // A different architecture is its own ask (each QEMU binary has its own boards).
    answer = { status: 'ok', arch: 'aarch64', machines: ['raspi3b', 'virt'], error: null };
    expect((await client.loadVmMachineTypes('sess-1', 'aarch64')).machines).toEqual(['raspi3b', 'virt']);
    expect(urls.length).toBe(2);

    // And a request that fails is retried rather than remembered as "this host has none".
    const broken = new HarnessClient({
      fetchImpl: async () => {
        throw new Error('offline');
      },
      WebSocketImpl: noopWebSocket,
    });
    expect(await broken.loadVmMachineTypes('sess-1', 'x86_64')).toBeNull();
    expect(broken._machineTypes.size).toBe(0, 'a failure is not an answer');
  });

  it('marks the working sessions from the deployment, without rebuilding the rows it holds', async () => {
    // The sidebar's running marks. The panel holds a websocket for the selected session alone, so it
    // asks the deployment which sessions have a turn open — and the answer must update **one bit**
    // per session: re-listing (as `listSessions` does) would replace the conversation behind every
    // row, which a poll must never do. The session whose socket *is* open keeps the websocket's word,
    // which is the more immediate of the two.
    const urls = [];
    let working = ['s1', 's3'];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        urls.push(url);
        return { ok: true, json: async () => ({ status: 'ok', sessions: working }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    for (const id of ['s1', 's2', 's3']) {
      client._putSession({ workspace: 'wp1', id, name: id, visibility: 'listing', created: '' });
    }
    // `s2` is the one this browser is watching: it is connected, so its own stream is authoritative.
    client.connect(client.getSession('s2'));
    client.getSession('s2').sending = true;
    const rows = client.getSession('s1').rows;
    let notified = 0;
    const unsub = client.subscribe(() => { notified += 1; });

    const marked = await client.refreshWorking();
    unsub();

    expect(urls.some((u) => u.endsWith('/api/sessions/working'))).toBe(true);
    expect([...marked].sort()).toEqual(['s1', 's3']);
    expect(client.getSession('s1').sending).toBe(true);
    expect(client.getSession('s3').sending).toBe(true);
    expect(client.getSession('s2').sending).toBe(true, 'the socketed session is left to its stream');
    expect(notified).toBeGreaterThan(0);

    // A session the deployment stops reporting is un-marked — and the rows the client holds are the
    // same array, not a fresh list: the poll touched the flag and nothing else.
    working = ['s3'];
    await client.refreshWorking();
    expect(client.getSession('s1').sending).toBe(false);
    expect(client.getSession('s1').rows).toBe(rows);
  });

  it('forks a session via POST /api/sessions/{id}/fork', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok', session: { workspace: 'wp1', id: 's2', name: 'copy', visibility: 'listing', created: '2024-01-01' } }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 'orig', visibility: 'listing', created: '2024-01-01' });
    const res = await client.forkSession('s1', 'copy');
    expect(res.status).toBe('ok');
    const forkCall = calls.find((c) => c.url.endsWith('/api/sessions/s1/fork'));
    expect(forkCall).toBeTruthy();
    expect(forkCall.opts.method).toBe('POST');
    expect(JSON.parse(forkCall.opts.body)).toEqual({ name: 'copy' });
    expect(client.getSessions('wp1').map((s) => s.id)).toContain('s2');
  });

  it('sends a message with the right body and stops a session', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 's', visibility: 'listing', created: '' });
    await client.sendMessage('s1', 'hello', 'local', 'gpt-x');
    const chat = calls.find((c) => c.url.endsWith('/api/chat'));
    expect(chat.opts.method).toBe('POST');
    const body = JSON.parse(chat.opts.body);
    expect(body.session_id).toBe('s1');
    expect(body.message).toBe('hello');
    expect(body.provider).toBe('local');
    expect(body.model).toBe('gpt-x');

    await client.stopSession('s1');
    const stop = calls.find((c) => c.url.endsWith('/api/stop'));
    expect(stop.opts.method).toBe('POST');
    expect(JSON.parse(stop.opts.body)).toEqual({ session_id: 's1' });
  });

  it('leaves "a turn is running" to the server when Stop is pressed', async () => {
    // Regression: `stopSession` cleared `sending` locally, so a stop the server had not
    // honoured looked finished — the composer showed Send, the next message queued behind
    // the still-running turn, and coming back to the session showed Stop again. Only the
    // server's own terminal event (or a fresh snapshot) ends the turn.
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({ status: 'stopping' }) }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 's', visibility: 'listing', created: '' });
    client.getSession('s1').sending = true;
    client.connect(client.getSession('s1'));

    await client.stopSession('s1');
    expect(client.getSession('s1').sending).toBe(true);

    // …and the server's `Stopped` event is what ends it.
    act(() => client._sockets.get('s1').onmessage({ data: JSON.stringify({ type: 'event', event: { type: 'Stopped' } }) }));
    expect(client.getSession('s1').sending).toBe(false);
  });

  it('omits a blank half of the route (and never clobbers the session with one)', async () => {
    // Regression: the composer's untouched route is two empty strings, which were sent as
    // `model: ""`; the backend forwarded the blank name and strict providers rejected the whole
    // turn with a 400. A blank half is omitted and leaves the session's own route alone.
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 's', model: null, visibility: 'listing', created: '' });

    await client.sendMessage('s1', 'hello', '', '');
    const body = JSON.parse(calls.find((c) => c.url.endsWith('/api/chat')).opts.body);
    expect(body).toEqual({ session_id: 's1', message: 'hello' });
    expect('model' in body).toBe(false);
    expect('provider' in body).toBe(false);
    // And the blank values must not clobber the session's displayed route.
    expect(client.getSession('s1').model).toBeNull();
    expect(client.getSession('s1').provider).toBeNull();

    // Whitespace is "no override" too; a real route still rides along.
    await client.sendMessage('s1', 'again', '   ', '   ');
    expect('model' in JSON.parse(calls.filter((c) => c.url.endsWith('/api/chat')).at(-1).opts.body)).toBe(false);
    await client.sendMessage('s1', 'third', 'local', 'gpt-x');
    const last = JSON.parse(calls.filter((c) => c.url.endsWith('/api/chat')).at(-1).opts.body);
    expect(last.provider).toBe('local');
    expect(last.model).toBe('gpt-x');
    expect(client.getSession('s1').provider).toBe('local');
    expect(client.getSession('s1').model).toBe('gpt-x');
  });
});

// --- HarnessClient (WebSocket stream → rows/sending) ------------------------

describe('HarnessClient (WebSocket stream)', () => {
  // A stand-in for the browser WebSocket we drive by calling `receive` with an
  // `init`/`event` payload — exactly what the real /ws stream sends. This
  // exercises the client's real `_onMessage` handler, so it catches regressions
  // in how the "sending" state is derived from the event stream.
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

  afterEach(() => { cleanup(); FakeWS.instances = []; });

  function session(id = 's1') {
    return { id, workspaceId: 'wp1', name: 'New', visibility: 'listing', created: '', rows: [], status: 'idle', sending: false };
  }

  it('folds init rows and tracks sending from the event stream', () => {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);

    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];
    expect(client.getSession('s1').status).toBe('connecting');

    // `init` seeds from the authoritative server rows.
    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [{ id: 'x', type: 'user', text: 'seed' }], name: 'New', model: null, visibility: 'listing' } })));
    expect(client.getSession('s1').rows.map((r) => r.type)).toEqual(['user']);
    expect(client.getSession('s1').status).toBe('online');
    expect(client.getSession('s1').sending).toBe(false);

    // `UserMessage` flips sending on and appends the user row.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'UserMessage', text: 'hi' } })));
    expect(client.getSession('s1').sending).toBe(true);
    expect(client.getSession('s1').rows.map((r) => r.type)).toContain('user');

    // TurnComplete flips sending off (turn ends).
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'TurnComplete' } })));
    expect(client.getSession('s1').sending).toBe(false);

    // Error adds a row and keeps sending off.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'Error', message: 'boom' } })));
    expect(client.getSession('s1').rows.map((r) => r.type)).toContain('error');
    expect(client.getSession('s1').sending).toBe(false);
  });

  it('turns "sending" on at TurnStart, so a turn this browser did not start offers Stop', () => {
    // Regression: a resumed goal opens its turn with `TurnStart` (the engine emits the
    // attributed goal message only after it) and never sends a `UserMessage`, so keying the
    // flag on `UserMessage` alone left the composer showing a disabled Send — and no Stop —
    // for an autonomous round the operator could not interrupt.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing', sending: false } })));
    expect(client.getSession('s1').sending).toBe(false);

    // The goal's turn opens on the server: `TurnStart` first, and no user message at all.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'TurnStart', turn: 0 } })));
    expect(client.getSession('s1').sending).toBe(true);

    // `TurnEnd` is the server's own "the turn is no longer open" boundary.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'TurnEnd', turn: 0, reason: 'completed' } })));
    expect(client.getSession('s1').sending).toBe(false);
  });

  it('takes "a turn is running" from the snapshot, not from the local default', () => {
    // Regression: the `init` handshake used to force `sending: false`, so a browser
    // that reconnected mid-turn (a session switch closes and reopens the socket, and so
    // does a reload) offered Send for a turn that was still streaming. Whether the turn
    // is running is server state, and the snapshot is where the server reports it.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing', sending: true } })));
    expect(client.getSession('s1').sending).toBe(true);

    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing', sending: false } })));
    expect(client.getSession('s1').sending).toBe(false);

    // An older backend that sends no flag at all still reads as idle.
    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing' } })));
    expect(client.getSession('s1').sending).toBe(false);
  });

  it('ignores a replaced socket\'s late close, so a live stream never shows "Reconnecting…"', () => {
    // Regression: closing a socket (session switch, remount, quick re-select) let
    // its asynchronous `onclose` overwrite the *new* connection's status, so the
    // header claimed it was not connected while rows streamed in normally.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);

    client.connect(client.getSession('s1'));
    const first = FakeWS.instances[0];
    client.disconnect('s1');
    client.connect(client.getSession('s1'));
    const second = FakeWS.instances[1];

    act(() => second.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing' } })));
    expect(client.getSession('s1').status).toBe('online');

    // The dead socket's close lands *after* the new one is online.
    act(() => { first.onclose(); });
    expect(client.getSession('s1').status).toBe('online');
    expect(client._sockets.get('s1')).toBe(second);

    // …and its late messages must not be folded into the live conversation.
    act(() => first.receive(JSON.stringify({ type: 'event', event: { type: 'UserMessage', text: 'stale' } })));
    expect(client.getSession('s1').rows).toHaveLength(0);

    // An intentional disconnect reads "Not connected", not "Reconnecting…".
    client.disconnect('s1');
    expect(client.getSession('s1').status).toBe('idle');
  });

  it('retries a socket that dropped on its own, and re-seeds the goals it missed', () => {
    // A dropped socket must not leave the page stale: the state it last received is all it would
    // ever show, and only a manual reload would catch up. The retry is what brings the goals the
    // server created while this page was disconnected (the report: "not showing the server created
    // goals until I refresh the page").
    vi.useFakeTimers();
    try {
      const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
      client._sessions.set('s1', session());
      client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
      client.connect(client.getSession('s1'));
      const first = FakeWS.instances[0];
      act(() => first.receive(JSON.stringify({ type: 'init', session: { id: 's1', rows: [], goals: [] } })));
      act(() => first.onopen());
      expect(client.getSession('s1').status).toBe('online');

      // The socket drops (the harness restarted). The page says "Connecting…" and retries by itself.
      act(() => { first.onclose(); });
      expect(client.getSession('s1').status).toBe('connecting');
      expect(FakeWS.instances).toHaveLength(1);
      act(() => { vi.advanceTimersByTime(1000); });
      expect(FakeWS.instances).toHaveLength(2);

      // The reconnected handshake carries the goals created while the page was away.
      const second = FakeWS.instances[1];
      act(() => second.receive(JSON.stringify({
        type: 'init',
        session: { id: 's1', rows: [], goals: [{ goal_id: 'g9', revision: 1, objective: 'Created while away', phase: 'active' }] },
      })));
      expect(client.getSession('s1').goals.map((g) => g.objective)).toEqual(['Created while away']);
      expect(client.getSession('s1').status).toBe('online');
      // A healthy connection is not retried again.
      act(() => { vi.advanceTimersByTime(60000); });
      expect(FakeWS.instances).toHaveLength(2);

      // …and a deliberate disconnect stops the retries for good.
      client.disconnect('s1');
      expect(client.getSession('s1').status).toBe('idle');
      act(() => { vi.advanceTimersByTime(60000); });
      expect(FakeWS.instances).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('folds the agent\'s task list from the snapshot and the live Todos event', () => {
    // The todo list is metadata: it seeds from `init`, follows the `Todos` event, and
    // never becomes a conversation row.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({
      type: 'init',
      session: {
        rows: [], name: 'New', model: null, visibility: 'listing',
        todos: [{ content: 'first', status: 'in_progress' }],
      },
    })));
    expect(client.getSession('s1').todos).toEqual([{ content: 'first', status: 'in_progress' }]);
    expect(client.getSession('s1').rows).toHaveLength(0);

    act(() => ws.receive(JSON.stringify({
      type: 'event',
      event: { type: 'Todos', todos: [
        { content: 'first', status: 'completed' },
        { content: 'second', status: 'pending' },
      ] },
    })));
    expect(client.getSession('s1').todos).toHaveLength(2);
    expect(client.getSession('s1').todos[0].status).toBe('completed');
    expect(client.getSession('s1').rows).toHaveLength(0, 'a task list is never a conversation row');

    // The backend clears the list when a new turn starts.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'Todos', todos: [] } })));
    expect(client.getSession('s1').todos).toEqual([]);
  });

  it('keeps injected context from the init snapshot, out of the message count', () => {
    // A restored session's snapshot is rebuilt from the transcript, so it carries the
    // engine's temporal anchors / telemetry snapshots. The store keeps them — the API's
    // row list is authoritative, and the *view* decides what to render — while the message
    // count leaves them out.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({
      type: 'init',
      session: {
        name: 'New', model: null, visibility: 'listing',
        rows: [
          { id: 'r1', type: 'user', text: 'first' },
          { id: 'r2', type: 'user', text: 'Time sampled while preparing turn 2, step 2: 2026-09-11 23:16:59 UTC\nElapsed since the preceding step context: 1s.' },
          { id: 'r3', type: 'content', text: 'hi' },
        ],
      },
    })));
    // Every row is kept (the conversation projection drops the injections at render time); the
    // count ignores them.
    expect(client.getSession('s1').rows.map((r) => r.text)).toEqual([
      'first',
      'Time sampled while preparing turn 2, step 2: 2026-09-11 23:16:59 UTC\nElapsed since the preceding step context: 1s.',
      'hi',
    ]);
    expect(conversationMessageCount(client.getSession('s1').rows)).toBe(2);
  });

  it('folds a live Usage event into the session meter (no reload needed)', () => {    // Regression: the status bar's numerator/denominator only ever arrived in the
    // `init` snapshot, so it stayed stale as a turn ran. The backend now commits
    // its usage and pushes a `Usage` event; the client must fold it.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({
      type: 'init',
      session: {
        rows: [], name: 'New', model: null, visibility: 'listing',
        usage: { used: 10, uncached_input: 10, output: 0, cache_read: 0, cache_write: 0 },
        context_length: 4096,
      },
    })));
    expect(client.getSession('s1').usage.used).toBe(10);
    expect(client.getSession('s1').contextLength).toBe(4096);

    act(() => ws.receive(JSON.stringify({
      type: 'event',
      event: {
        type: 'Usage',
        usage: { used: 130, uncached_input: 60, output: 30, cache_read: 30, cache_write: 10 },
        context_length: 4096,
      },
    })));
    expect(client.getSession('s1').usage.used).toBe(130);
    expect(client.getSession('s1').usage.output).toBe(30);
    expect(client.getSession('s1').contextLength).toBe(4096);
    // A usage event is metadata: it never adds a conversation row.
    expect(client.getSession('s1').rows).toHaveLength(0);
  });

  it('folds the context occupancy from the snapshot and the live pressure event', () => {
    // The status bar's numerator is the context occupancy (what the prompt holds
    // now), not the cumulative billed usage: it arrives with the `init` snapshot and
    // moves with `ContextPressure` as a step appends context or compaction shrinks it.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];

    act(() => ws.receive(JSON.stringify({
      type: 'init',
      session: { rows: [], name: 'New', model: null, visibility: 'listing', pressure_tokens: 1234, context_length: 4096 },
    })));
    expect(client.getSession('s1').pressureTokens).toBe(1234);
    expect(client.getSession('s1').contextLength).toBe(4096);

    act(() => ws.receive(JSON.stringify({
      type: 'event',
      event: { type: 'ContextPressure', current_tokens: 2048, context_window: 4096, pressure_ratio: 0.5, projected_tokens: 2048 },
    })));
    expect(client.getSession('s1').pressureTokens).toBe(2048);
    expect(client.getSession('s1').contextLength).toBe(4096);
    // Occupancy is metadata: it never adds a conversation row.
    expect(client.getSession('s1').rows).toHaveLength(0);
  });

  it('folds a live goal round into the same rows a refresh would show', () => {
    // Regression: the live `ToolCalls` payload (`calls`) and the injected goal
    // turn (`AttributedGoalMessage`) were dropped, so a tool call rendered as an
    // empty row and the goal continuation only appeared after a reload.
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', session());
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    const ws = FakeWS.instances[0];
    act(() => ws.receive(JSON.stringify({ type: 'init', session: { rows: [], name: 'New', model: null, visibility: 'listing' } })));

    const calls = [{ index: 0, call_id: 'call_goal', name: 'update_goal', arguments: '{"action":"complete"}' }];
    act(() => ws.receive(JSON.stringify({
      type: 'event',
      event: { type: 'AttributedGoalMessage', msg: { goal_id: 'g1', revision: 1, round: 1, text: 'Continue the goal', turn: 1, step: 1 } },
    })));
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'ToolCalls', calls } })));
    act(() => ws.receive(JSON.stringify({
      type: 'event',
      event: { type: 'ToolResult', call_id: 'call_goal', content: 'Goal g1 is now Complete.' },
    })));

    const rows = client.getSession('s1').rows;
    expect(rows.map((r) => r.type)).toEqual(['user', 'tool_calls', 'tool_result']);
    expect(rows[0].text).toBe('Continue the goal');
    expect(rows[1].tool_calls).toEqual(calls); // must not be undefined
    expect(rows[2].call_id).toBe('call_goal');
  });
});

// --- App (multi-session layout wiring) --------------------------------------

describe('App (multi-session wiring)', () => {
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

  afterEach(() => { cleanup(); FakeWS.instances = []; });

  it('renders the three-panel layout and the heading', () => {
    const client = new HarnessClient({ fetchImpl: async () => ({ ok: true, json: async () => ([]) }), WebSocketImpl: () => new FakeWS() });
    render(<App client={client} />);
    // The brand belongs to the sessions (navigation) panel, and it is the only h1:
    // the conversation panel is titled by the active session, never by the app name.
    const brand = screen.getByRole('heading', { level: 1 });
    expect(brand).toHaveTextContent('Handyman Harness');
    expect(brand.className).toContain('sessions-panel__brand');
    expect(document.querySelector('.sessions-panel .sessions-panel__brand')).not.toBeNull();
    expect(document.querySelector('.conversation-panel .sessions-panel__brand')).toBeNull();
    expect(document.querySelectorAll('h1')).toHaveLength(1);
    // The notebook opens on its first tab (Files — the selected session's workspace), then the
    // workspace's virtual machines and the skill library. The MCP bridge is deployment-wide
    // configuration, so it lives in the settings modal (see `Mcp.test.jsx`) rather than here, and the
    // session's desktop is a button in the conversation header (see `Desktop.test.jsx`).
    expect(screen.getByRole('tab', { name: 'Files' }).getAttribute('aria-selected')).toBe('true');
    expect(screen.getByRole('tab', { name: 'Virtual machines' })).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: /Skills/ })).toBeInTheDocument();
    expect(screen.queryByRole('tab', { name: 'Tool box' })).toBeNull();
    expect(screen.queryByRole('tab', { name: 'MCP' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Notebook' })).toBeNull();
    expect(screen.getByLabelText('Search sessions')).toBeInTheDocument();
  });

  it('draws no machines tab, no containers tab and no Desktop button for a full-access workspace', async () => {
    // The whole front end of the mode, end to end (`specs/full-access-specs.md` §5.2, §8): the record
    // the sidebar holds is the only input, and what it changes is what is *drawn* — the two tabs the
    // sandbox owned disappear, the Desktop button becomes the danger label, and Files and Skills stay.
    const workspaces = [
      { id: 'wp1', name: 'danger', visibility: 'listing', created: '2024-01-01', path: '/w', full_access: 'enabled' },
    ];
    const sessions = [{ workspace: 'wp1', id: 's1', name: 'Danger session', visibility: 'listing', created: '2024-01-01' }];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        const isGet = !opts.method || opts.method.toUpperCase() === 'GET';
        if (isGet && url.includes('/api/sessions')) return { ok: true, json: async () => sessions };
        if (isGet) return { ok: true, json: async () => workspaces };
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: () => new FakeWS(),
    });
    render(<App client={client} />);

    // The workspace row carries the chip while the workspace is full access…
    expect(await screen.findByText('Full access')).toBeInTheDocument();
    fireEvent.click(screen.getByLabelText('Expand'));
    fireEvent.click((await screen.findByText('Danger session')).closest('.session'));
    await waitFor(() => expect(FakeWS.instances).toHaveLength(1));

    // …the notebook keeps the two tabs that are the session's own work…
    expect(screen.getByRole('tab', { name: 'Files' })).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: /Skills/ })).toBeInTheDocument();
    // …and draws neither of the sandbox's.
    expect(screen.queryByRole('tab', { name: 'Virtual machines' })).toBeNull();
    expect(screen.queryByRole('tab', { name: /Containers/ })).toBeNull();
    // The header has no Desktop button, and says what it is instead.
    expect(screen.queryByRole('button', { name: /Desktop/ })).toBeNull();
    const label = screen.getByText('Danger - full access mode');
    expect(label.tagName).toBe('SPAN');
  });

  it('keeps the app brand out of the conversation panel (empty or active)', () => {
    const client = new HarnessClient({ fetchImpl: async () => ({ ok: true, json: async () => ([]) }), WebSocketImpl: () => new FakeWS() });
    const { container } = render(<App client={client} />);
    // Empty/disabled state: a neutral heading, not the brand.
    const emptyTitle = container.querySelector('.conversation-panel__empty-title');
    expect(emptyTitle.textContent).toBe('No session selected');
    expect(container.querySelector('.conversation-panel__title')).toBeNull();
    expect(container.querySelector('.chat__title')).toBeNull();
  });

  it('selects a session and mirrors the turn stream (Stop while streaming)', async () => {
    const workspaces = [{ id: 'wp1', name: 'W', visibility: 'listing', created: '2024-01-01', path: '/w' }];
    const sessions = [{ workspace: 'wp1', id: 's1', name: 'New session', visibility: 'listing', created: '2024-01-01' }];
    const client = new HarnessClient({
      // A GET has no `method` field in the fetch options, so treat its absence
      // as GET.
      fetchImpl: async (url, opts) => {
        const isGet = !opts.method || opts.method.toUpperCase() === 'GET';
        if (isGet && url.includes('/api/sessions')) return { ok: true, json: async () => sessions };
        if (isGet) return { ok: true, json: async () => workspaces };
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: () => new FakeWS(),
    });
    render(<App client={client} />);

    // Nothing is auto-selected, so the user picks the session row first: expand
    // the workspace, then click the session.
    fireEvent.click(await screen.findByLabelText('Expand'));
    fireEvent.click((await screen.findByText('New session')).closest('.session'));

    // Selecting the session is what makes the conversation panel connect its
    // WebSocket.
    await waitFor(() => expect(FakeWS.instances).toHaveLength(1));
    const ws = FakeWS.instances[0];
    expect(screen.getByLabelText(/message input/i)).toBeInTheDocument();

    // Idle: Send is shown.
    expect(screen.getByRole('button', { name: /send/i })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /stop/i })).toBeNull();

    // Server accepts the turn: the UserMessage event flips sending on — the
    // Stop button must appear, and the user message is rendered from the stream.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'UserMessage', text: 'hello' } })));
    await waitFor(() => expect(screen.getByRole('button', { name: /stop/i })).toBeInTheDocument());
    expect(screen.getByText('hello')).toBeInTheDocument();

    // Turn completes: Stop vanishes, Send returns.
    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'TurnComplete' } })));
    await waitFor(() => expect(screen.getByRole('button', { name: /send/i })).toBeInTheDocument());
    expect(screen.queryByRole('button', { name: /stop/i })).toBeNull();
  });

  it('keeps the running turn\'s Stop after a detour through an idle session', async () => {
    // Regression: selecting another session closes this one's socket, so coming back
    // reopens it and re-runs the `init` handshake. The composer must still offer Stop —
    // the turn never stopped, the browser just looked away.
    const workspaces = [{ id: 'wp1', name: 'W', visibility: 'listing', created: '2024-01-01', path: '/w' }];
    const sessions = [
      { workspace: 'wp1', id: 's1', name: 'Working', visibility: 'listing', created: '2024-01-01' },
      { workspace: 'wp1', id: 's2', name: 'Idle', visibility: 'listing', created: '2024-01-01' },
    ];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        const isGet = !opts.method || opts.method.toUpperCase() === 'GET';
        if (isGet && url.includes('/api/sessions')) return { ok: true, json: async () => sessions };
        if (isGet) return { ok: true, json: async () => workspaces };
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: () => new FakeWS(),
    });
    render(<App client={client} />);

    fireEvent.click(await screen.findByLabelText('Expand'));
    fireEvent.click((await screen.findByText('Working')).closest('.session'));
    await waitFor(() => expect(FakeWS.instances).toHaveLength(1));
    // The server says this session's turn is in flight.
    act(() => FakeWS.instances[0].receive(JSON.stringify({
      type: 'init',
      session: { rows: [], name: 'Working', model: null, visibility: 'listing', sending: true },
    })));
    await waitFor(() => expect(screen.getByRole('button', { name: /stop/i })).toBeInTheDocument());

    // Over to the idle session: its own snapshot says so, and Send is the control.
    fireEvent.click(screen.getByText('Idle').closest('.session'));
    await waitFor(() => expect(FakeWS.instances).toHaveLength(2));
    act(() => FakeWS.instances[1].receive(JSON.stringify({
      type: 'init',
      session: { rows: [], name: 'Idle', model: null, visibility: 'listing', sending: false },
    })));
    await waitFor(() => expect(screen.getByRole('button', { name: /send/i })).toBeInTheDocument());

    // …and back. The fresh snapshot still reports the running turn: Stop, not Send.
    fireEvent.click(screen.getByText('Working').closest('.session'));
    await waitFor(() => expect(FakeWS.instances).toHaveLength(3));
    act(() => FakeWS.instances[2].receive(JSON.stringify({
      type: 'init',
      session: { rows: [], name: 'Working', model: null, visibility: 'listing', sending: true },
    })));
    await waitFor(() => expect(screen.getByRole('button', { name: /stop/i })).toBeInTheDocument());
    expect(screen.queryByRole('button', { name: /send/i })).toBeNull();
  });
});

// --- App (click-to-select + delete reconciliation) --------------------------

describe('App (session selection & deletion)', () => {
  class FakeWS {
    onopen = null;
    onclose = null;
    onerror = null;
    onmessage = () => {};
    constructor(url) { FakeWS.instances.push(this); this.url = url; }
    send() {}
    receive(data) { this.onmessage({ data }); }
    close() {}
  }
  FakeWS.instances = [];

  afterEach(() => { cleanup(); FakeWS.instances = []; });

  function makeClient(extraSessions = []) {
    const workspaces = [{ id: 'wp1', name: 'W', visibility: 'listing', created: '2024-01-01', path: '/w' }];
    const sessions = [
      { workspace: 'wp1', id: 's1', name: 'First', visibility: 'listing', created: '2024-01-01' },
      { workspace: 'wp1', id: 's2', name: 'Second', visibility: 'listing', created: '2024-01-01' },
      ...extraSessions,
    ];
    return new HarnessClient({
      fetchImpl: async (url, opts) => {
        const isGet = !opts.method || opts.method.toUpperCase() === 'GET';
        if (isGet && url.includes('/api/sessions')) return { ok: true, json: async () => sessions };
        if (isGet) return { ok: true, json: async () => workspaces };
        // Creating a session replies with the created record, so the panel can
        // select it (which is what enables the conversation).
        if (url.endsWith('/api/sessions')) {
          const body = JSON.parse(opts.body);
          return {
            ok: true,
            json: async () => ({
              status: 'ok',
              session: { workspace: 'wp1', id: 's3', name: body.name, visibility: 'listing', created: '2024-01-01' },
            }),
          };
        }
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: (url) => new FakeWS(url),
    });
  }

  it('does not auto-select a session on first load (the panel starts disabled)', async () => {
    const client = makeClient();
    render(<App client={client} />);

    // The workspace list lands, but nothing is selected: no session stream is
    // opened, so a freshly opened page never shows a conversation.
    await waitFor(() => expect(client.getWorkspaces()).toHaveLength(1));
    expect(FakeWS.instances).toHaveLength(0);

    // The conversation panel is still there — empty, and explicitly disabled.
    const panel = document.querySelector('.conversation-panel--disabled');
    expect(panel).not.toBeNull();
    expect(panel.getAttribute('aria-disabled')).toBe('true');
    expect(screen.getByText(/select or create a session/i)).toBeInTheDocument();
    expect(screen.getByText('Disabled')).toBeInTheDocument();
  });

  it('selects a session when its row is clicked and enables the panel', async () => {
    const client = makeClient();
    render(<App client={client} />);
    await waitFor(() => expect(client.getWorkspaces()).toHaveLength(1));

    // Workspaces are collapsed by default, so expand the one to see its rows.
    fireEvent.click(await screen.findByLabelText('Expand'));
    await waitFor(() => expect(screen.getByText('First')).toBeInTheDocument());

    // Clicking a row opens that session's stream without a page reload. This is
    // the regression 15.2.2 fixed (rows were not clickable).
    fireEvent.click(screen.getByText('First').closest('.session'));

    await waitFor(() =>
      expect(FakeWS.instances.some((w) => w.url.includes('session_id=s1'))).toBe(true),
    );
    // Selection is what enables the panel.
    await waitFor(() => expect(document.querySelector('.conversation-panel--disabled')).toBeNull());
  });

  it('creating a session selects it and enables the conversation panel', async () => {
    const client = makeClient();
    render(<App client={client} />);
    await waitFor(() => expect(client.getWorkspaces()).toHaveLength(1));

    fireEvent.click(await screen.findByLabelText('Expand'));
    fireEvent.click(await screen.findByText('+ New session'));
    const draft = screen.getByPlaceholderText('Session name');
    fireEvent.change(draft, { target: { value: 'Fresh' } });
    fireEvent.keyDown(draft, { key: 'Enter' });

    // The new session is selected automatically, so its stream opens and the
    // panel leaves the disabled state.
    await waitFor(() => expect(client.getSession('s3')).not.toBeNull());
    await waitFor(() =>
      expect(FakeWS.instances.some((w) => w.url.includes('session_id=s3'))).toBe(true),
    );
    expect(document.querySelector('.conversation-panel--disabled')).toBeNull();
    expect(screen.getAllByText('Fresh').length).toBeGreaterThan(0);
  });

  it('clears the selection when the active session is deleted', async () => {
    const client = makeClient();
    render(<App client={client} />);
    await waitFor(() => expect(client.getWorkspaces()).toHaveLength(1));

    // Select a session explicitly (nothing is auto-selected), then delete the
    // workspace and confirm the center panel recovers (selection cleared).
    fireEvent.click(await screen.findByLabelText('Expand'));
    fireEvent.click((await screen.findByText('First')).closest('.session'));
    await waitFor(() => expect(FakeWS.instances).toHaveLength(1));

    await client.deleteWorkspace('wp1');
    await waitFor(() => expect(client.getSession('s1')).toBeNull());

    // The empty state returns the conversation panel to its "select a session"
    // state instead of staying stuck on the deleted session.
    await waitFor(() =>
      expect(screen.getByText(/select or create a session/i)).toBeInTheDocument(),
    );
  });
});

// --- HarnessClient (guard + deletion invariants) ----------------------------

describe('HarnessClient (session guards & deletion)', () => {
  it('does not create an unnamed (whitespace) session', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok', session: { workspace: 'wp1', id: 's1', name: 'x', visibility: 'listing', created: '' } }) };
      },
      WebSocketImpl: noopWebSocket,
    });

    const res = await client.createSession('wp1', '   ');
    expect(res).toBeNull();
    const post = calls.find((c) => c.url.endsWith('/api/sessions') && c.opts.method === 'POST');
    expect(post).toBeUndefined();
  });

  it('trims the name before creating a session', async () => {
    let body;
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        body = JSON.parse(opts.body);
        return { ok: true, json: async () => ({ status: 'ok', session: { workspace: 'wp1', id: 's1', name: body.name, visibility: 'listing', created: '' } }) };
      },
      WebSocketImpl: noopWebSocket,
    });

    await client.createSession('wp1', '  fix  ');
    expect(body.name).toBe('fix');
  });

  it('deleteWorkspace drops only its own sessions and keeps the rest', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putWorkspace({ id: 'wp1', name: 'A', visibility: 'listing', created: '', path: '/a' });
    client._putWorkspace({ id: 'wp2', name: 'B', visibility: 'listing', created: '', path: '/b' });
    client._putSession({ workspace: 'wp1', id: 's1', name: 'one', visibility: 'listing', created: '' });
    client._putSession({ workspace: 'wp2', id: 's2', name: 'two', visibility: 'listing', created: '' });

    await client.deleteWorkspace('wp1');

    // The remaining workspace and its session survive.
    expect(client.getWorkspaces().map((w) => w.id)).toEqual(['wp2']);
    expect(client.getSessions('wp2').map((s) => s.id)).toEqual(['s2']);
    // The deleted workspace's session is gone from every view.
    expect(client.getSession('s1')).toBeNull();
    expect(client.getSessions('wp1')).toEqual([]);

    // notify fired and the DELETE reached the API.
    expect(calls.find((c) => c.url.endsWith('/api/workspaces/wp1') && c.opts.method === 'DELETE')).toBeTruthy();
  });

  it('deleteSession deletes one session and leaves its neighbours alone', async () => {
    // The session menu deletes (it no longer archives): the request is a DELETE, and the store
    // forgets the session everywhere the panel could still find it.
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok', session_id: 's1' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession({ workspace: 'wp1', id: 's1', name: 'doomed', visibility: 'listing', created: '' });
    client._putSession({ workspace: 'wp1', id: 's2', name: 'kept', visibility: 'listing', created: '' });

    const res = await client.deleteSession('s1');

    expect(res).toEqual({ status: 'ok', session_id: 's1' });
    const call = calls.find((c) => c.url.endsWith('/api/sessions/s1'));
    expect(call.opts.method).toBe('DELETE');
    expect(client.getSession('s1')).toBeNull();
    expect(client.getSession('s2')).not.toBeNull();
    expect(client.getSessions('wp1').map((s) => s.id)).toEqual(['s2']);
  });
});

// --- ConversationPanel (status bar context occupancy) ------------------------

describe('ConversationPanel (status bar occupancy)', () => {
  afterEach(() => { cleanup(); });

  function makeClient(session) {
    return {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null, // fall back to the session snapshot's contextLength
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
  }

  it('shows the context occupancy when the snapshot carries it', () => {
    const session = {
      id: 's1', name: 'Chat', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [{ type: 'user', text: 'hi' }, { type: 'content', text: 'yo' }],
      status: 'online', sending: false,
      // The occupancy is what the prompt-side context holds *now* (system prompt +
      // tool schemas + transcript) — not the cumulative billed usage, which would be
      // larger and would climb past the window as the session re-sends its prompt.
      pressureTokens: 12340,
      usage: { used: 999999, uncached_input: 0, output: 0, cache_read: 0, cache_write: 0 },
      contextLength: 262144,
    };
    render(<ConversationPanel client={makeClient(session)} sessionId="s1" />);
    // 12,340 used · 262,144 context · 5% — the occupancy, never the billed 999,999.
    expect(screen.getByText(/12,340 used/i)).toBeInTheDocument();
    expect(screen.getByText(/262,144 context/i)).toBeInTheDocument();
    expect(screen.getByText(/5%/i)).toBeInTheDocument();
    expect(screen.queryByText(/999,999/)).toBeNull();
    // 12,340 / 262,144 ≈ 5% — under the compaction threshold, so not flagged.
    expect(screen.getByRole('contentinfo').classList.contains('conversation-panel__statusbar--over')).toBe(false);
  });

  it('flags the status bar when the context is over the 0.80 compaction threshold', () => {
    const session = {
      id: 's2', name: 'Long', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [], status: 'online', sending: false,
      pressureTokens: 220000,
      contextLength: 262144,
    };
    render(<ConversationPanel client={makeClient(session)} sessionId="s2" />);
    // 220,000 / 262,144 ≈ 84% — over threshold.
    expect(screen.getByText(/84%/i)).toBeInTheDocument();
    expect(screen.getByRole('contentinfo').classList.contains('conversation-panel__statusbar--over')).toBe(true);
  });

  it('uses the window the backend resolved on the session snapshot', () => {
    // The backend resolves the window (forced → saved setting → provider-advertised →
    // default) and re-broadcasts it, so the snapshot is authoritative — it is the only
    // source that knows about `--force-ctx-size`. The per-model map is a fallback for
    // a backend that does not resolve it.
    const session = {
      id: 's3', name: 'M', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [], status: 'online', sending: false,
      pressureTokens: 64000,
      contextLength: 200000, // what the backend resolved for this session
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => 131072, // a stale per-model value: not used
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    render(<ConversationPanel client={client} sessionId="s3" />);
    // 64,000 / 200,000 = 32% (the snapshot's window, not the map's 131,072).
    expect(screen.getByText(/32%/i)).toBeInTheDocument();
    expect(screen.getByText(/200,000 context/i)).toBeInTheDocument();
  });

  it('falls back to the per-model context length when the snapshot has none', () => {
    const session = {
      id: 's3b', name: 'M', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [], status: 'online', sending: false,
      pressureTokens: 64000,
      contextLength: 0, // an older backend that does not resolve the window
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => 131072,
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    render(<ConversationPanel client={client} sessionId="s3b" />);
    // 64,000 / 131,072 ≈ 49%.
    expect(screen.getByText(/49%/i)).toBeInTheDocument();
  });

  it('counts messages, not rows (one sent + one reply is 2, never 3)', () => {
    // A reasoning model yields a `thinking` row between the user's message and the
    // reply; the tool rows do the same. Counting rows reported "3 messages" for one
    // message sent and one response received.
    const session = {
      id: 's4a', name: 'Counting', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [
        { id: 'r1', type: 'user', text: 'hello there' },
        { id: 'r2', type: 'thinking', text: 'Thinking about it…' },
        { id: 'r3', type: 'tool_calls', tool_calls: [] },
        { id: 'r4', type: 'tool_result', call_id: 'call_1', content: 'ok' },
        { id: 'r5', type: 'content', text: 'hi' },
      ],
      status: 'online', sending: false, usage: null, contextLength: 0,
    };
    render(<ConversationPanel client={makeClient(session)} sessionId="s4a" />);
    expect(screen.getByText(/^2 messages/i)).toBeInTheDocument();
    expect(screen.queryByText(/3 messages/i)).toBeNull();
  });

  it('never counts an injected context frame as a message', () => {
    const session = {
      id: 's4c', name: 'Instructions', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [
        { id: 'r1', type: 'instructions', text: '<system-reminder>\nWorkspace instructions baseline…\n</system-reminder>' },
        { id: 'r2', type: 'user', text: 'hello' },
        { id: 'r3', type: 'content', text: 'hi' },
      ],
      status: 'online', sending: false, usage: null, contextLength: 0,
    };
    render(<ConversationPanel client={makeClient(session)} sessionId="s4c" />);
    expect(screen.getByText(/^2 messages/i)).toBeInTheDocument();
  });

  it('stays unchanged when the window is unknown (older backend)', () => {
    const session = {
      id: 's4', name: 'Legacy', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [{ type: 'user', text: 'hi' }], status: 'online', sending: false,
      usage: null, contextLength: 0,
    };
    render(<ConversationPanel client={makeClient(session)} sessionId="s4" />);
    // Only the message count — no token fields, no flag.
    expect(screen.getByText(/1 message/i)).toBeInTheDocument();
    expect(screen.queryByText(/used/i)).toBeNull();
    expect(screen.queryByText(/context/i)).toBeNull();
    expect(screen.getByRole('contentinfo').classList.contains('conversation-panel__statusbar--over')).toBe(false);
  });

  it('re-renders the status bar when the occupancy moves (live update)', () => {
    // The store notifies on every live event (including the `ContextPressure` fold
    // that a step's injections and compaction emit), so the already-open
    // conversation must show the new occupancy without a reload.
    let session = {
      id: 's5', name: 'Live', model: 'gpt-4', visibility: 'listing', created: '',
      rows: [], status: 'online', sending: true,
      pressureTokens: 1000,
      contextLength: 128000,
    };
    const subscribers = new Set();
    const client = {
      subscribe(fn) { subscribers.add(fn); return () => subscribers.delete(fn); },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    render(<ConversationPanel client={client} sessionId="s5" />);
    expect(screen.getByText(/1,000 used/i)).toBeInTheDocument();

    act(() => {
      session = { ...session, pressureTokens: 64000 };
      subscribers.forEach((fn) => fn());
    });
    expect(screen.getByText(/64,000 used/i)).toBeInTheDocument();
    expect(screen.getByText(/50%/i)).toBeInTheDocument();
    expect(screen.queryByText(/1,000 used/i)).toBeNull();
  });
});

// --- HarnessClient (model registry) -----------------------------------------

describe('HarnessClient (loadProviders)', () => {
  it("merges each provider's registry with the saved settings, keyed by provider and model", async () => {
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        if (url.includes('/api/providers')) {
          return {
            ok: true,
            json: async () => ({
              status: 'ok',
              providers: [
                {
                  id: 'local', name: 'Local', label: 'Local', base_url: 'http://127.0.0.1:1234/v1',
                  api_key: null, has_api_key: false,
                  models: [{ id: 'm1', context_length: 32768 }, { id: 'shared', context_length: 8192 }],
                },
                {
                  id: 'remote', name: '', label: 'remote', base_url: 'https://api.example/v1',
                  api_key: '${PROVIDER_KEY}', has_api_key: true,
                  models: [{ id: 'shared', context_length: 262144 }],
                },
              ],
              saved: [{ provider: 'local', id: 'm1', context_length: 4096, vision: true }],
            }),
          };
        }
        return { ok: true, json: async () => ({}) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.loadProviders();

    // A saved size replaces the provider's for the same route…
    expect(client.getContextLength('local', 'm1')).toBe(4096);
    expect(client.getModelVision('local', 'm1')).toBe(true);
    // …and the same model id on another provider keeps its own settings.
    expect(client.getContextLength('remote', 'shared')).toBe(262144);
    expect(client.getContextLength('local', 'shared')).toBe(8192);
    expect(client.getContextLength('local', 'unknown')).toBeNull();
    expect(client.getModelVision('remote', 'shared')).toBeNull();

    // The picker's tree: one group per provider, each carrying its merged models.
    const groups = client.getProviders();
    expect(groups.map((g) => g.id)).toEqual(['local', 'remote']);
    expect(groups[0].label).toBe('Local');
    expect(groups[0].models.map((m) => m.id).sort()).toEqual(['m1', 'shared']);
    expect(groups[0].models.find((m) => m.id === 'm1'))
      .toMatchObject({ contextLength: 4096, vision: true, saved: true, advertised: true });
    expect(groups[0].models.find((m) => m.id === 'shared'))
      .toMatchObject({ contextLength: 8192, saved: false, advertised: true });
    expect(groups[1].hasApiKey).toBe(true);
  });

  it('saves and deletes a model setting through the provider-scoped endpoints', async () => {
    const calls = [];
    let saved = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, method: (opts && opts.method) || 'GET', body: opts && opts.body });
        if (url.endsWith('/api/models') && opts && opts.method === 'POST') {
          saved = [JSON.parse(opts.body)];
          return { ok: true, json: async () => ({ status: 'ok', saved }) };
        }
        if (opts && opts.method === 'DELETE') {
          saved = [];
          return { ok: true, json: async () => ({ status: 'ok', saved }) };
        }
        return { ok: true, json: async () => ({ status: 'ok', saved, providers: [] }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.saveModelSetting({ provider: 'local', id: 'm1', contextLength: 4096, vision: true });
    expect(calls[0].method).toBe('POST');
    expect(JSON.parse(calls[0].body)).toEqual({ provider: 'local', id: 'm1', context_length: 4096, vision: true });
    expect(client.getContextLength('local', 'm1')).toBe(4096);

    await client.deleteModelSetting('local', 'm1');
    const del = calls.find((c) => c.method === 'DELETE');
    expect(del.url).toContain('/api/models/local/m1');
  });

  it('declares and removes providers through /api/providers', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, method: (opts && opts.method) || 'GET', body: opts && opts.body });
        return { ok: true, json: async () => ({ status: 'ok', providers: [], saved: [] }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.saveProvider({ id: 'local', name: 'Local', baseUrl: 'http://127.0.0.1:1234/v1', apiKey: '${PROVIDER_KEY}' });
    expect(JSON.parse(calls[0].body)).toEqual({
      id: 'local', name: 'Local', base_url: 'http://127.0.0.1:1234/v1', api_key: '${PROVIDER_KEY}',
    });
    await client.deleteProvider('local');
    expect(calls.find((c) => c.method === 'DELETE').url).toContain('/api/providers/local');
  });

  it('returns null (best-effort) when /api/providers is unreachable', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => { throw new Error('network down'); },
      WebSocketImpl: noopWebSocket,
    });
    expect(await client.loadProviders()).toBeNull();
    expect(client.getContextLength('local', 'm1')).toBeNull();
  });
});

// --- ConversationPanel (two-panel layout split) -----------------------------

describe('ConversationPanel (layout split)', () => {
  afterEach(() => { cleanup(); });

  function makeClient(session) {
    return {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null, // fall back to the session snapshot's contextLength
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
  }

  const session = {
    id: 's1', name: 'Chat', model: 'gpt-4', visibility: 'listing', created: '',
    rows: [{ type: 'user', text: 'hi' }], status: 'online', sending: false,
    usage: null, contextLength: 0,
  };

  // The conversation column is split into two stacked regions: the message body
  // on top and the input + status band at the very bottom. `querySelectorAll`
  // returns matches in document (tree) order, so their relative order locks the
  // split — this is the regression guard for the input no longer being pinned to
  // the bottom when the conversation is short/empty.
  it('keeps the message body above the input, and the input above the status band', () => {
    const { container } = render(<ConversationPanel client={makeClient(session)} sessionId="s1" />);
    const ordered = [...container.querySelectorAll('.conversation-panel__body, .conversation-panel__statusbar, [aria-label="Message input"]')];
    const idx = (sel) => ordered.findIndex((el) => el.matches(sel));
    expect(idx('.conversation-panel__body')).toBeGreaterThanOrEqual(0);
    expect(idx('.conversation-panel__body')).toBeLessThan(idx('[aria-label="Message input"]'));
    expect(idx('[aria-label="Message input"]')).toBeLessThan(idx('.conversation-panel__statusbar'));
    // The message area actually renders the row.
    expect(container.querySelector('.conversation-panel__body .msg')).toBeTruthy();
  });

  it('keeps the input and status band present even for an empty conversation', () => {
    const empty = { ...session, rows: [] };
    const { container } = render(<ConversationPanel client={makeClient(empty)} sessionId="s1" />);
    expect(container.querySelector('[aria-label="Message input"]')).toBeTruthy();
    expect(container.querySelector('footer.conversation-panel__statusbar')).toBeTruthy();
  });

  it('shows the session name and the workspace directory in the header', () => {
    const withWorkspace = {
      ...session,
      // The client's session state carries the workspace id as `workspaceId`.
      workspaceId: 'wp1',
      name: 'My chat',
    };
    const client = {
      ...makeClient(withWorkspace),
      getWorkspaces: () => [{ id: 'wp1', name: 'W', path: '/home/me/project' }],
    };
    const { container } = render(<ConversationPanel client={client} sessionId="s1" />);
    expect(container.querySelector('.conversation-panel__title').textContent).toBe('My chat| /home/me/project');
    expect(container.querySelector('.conversation-panel__title').getAttribute('title')).toBe('My chat| /home/me/project');
    expect(container.querySelector('.conversation-panel__name').textContent).toBe('My chat');
    expect(container.querySelector('.conversation-panel__path').textContent).toBe('| /home/me/project');
  });

  it('falls back to the bare session name before the workspace list loads', () => {
    const bare = { ...session, workspaceId: 'wp1' };
    const { container } = render(<ConversationPanel client={makeClient(bare)} sessionId="s1" />);
    expect(container.querySelector('.conversation-panel__title').textContent).toBe('Chat');
    expect(container.querySelector('.conversation-panel__path')).toBeNull();
  });
});

// --- the agent's task list (todo_write) --------------------------------------

describe('TodoPanel', () => {
  afterEach(() => { cleanup(); });

  const TODOS = [
    { content: 'Inspect the codebase', status: 'completed' },
    { content: 'Implement the tool', status: 'in_progress' },
    { content: 'Write the tests', status: 'pending' },
  ];

  function makeClient(todos) {
    const session = { id: 's1', todos, goals: [] };
    return {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
  }

  it('lists the tasks read-only with their status', () => {
    const { container } = render(<TodoPanel client={makeClient(TODOS)} sessionId="s1" />);
    const panel = container.querySelector('.todopanel');
    expect(panel).toBeTruthy();
    expect(panel.querySelectorAll('.todopanel__item')).toHaveLength(3);
    expect(panel.textContent).toContain('Inspect the codebase');
    expect(panel.textContent).toContain('Implement the tool');
    // Progress summary + the live task.
    expect(panel.querySelector('.todopanel__progress').textContent).toBe('1/3');
    expect(panel.querySelector('.todopanel__active').textContent).toBe('1 in progress');
    // Statuses are carried on the row (so CSS can style them).
    expect(panel.querySelectorAll('.todopanel__item--completed')).toHaveLength(1);
    expect(panel.querySelectorAll('.todopanel__item--in_progress')).toHaveLength(1);
    expect(panel.querySelectorAll('.todopanel__item--pending')).toHaveLength(1);
    // **Read-only**: no way for the user to change the agent's list.
    expect(panel.querySelectorAll('input, textarea, select, button')).toHaveLength(0);
  });

  it('is folded and unfolded from its summary', () => {
    const { container } = render(<TodoPanel client={makeClient(TODOS)} sessionId="s1" />);
    const panel = container.querySelector('.todopanel');
    // Open by default (the user watches progress), foldable like the other rows.
    expect(panel.open).toBe(true);
    fireEvent.click(panel.querySelector('summary'));
    expect(panel.open).toBe(false);
    fireEvent.click(panel.querySelector('summary'));
    expect(panel.open).toBe(true);
  });

  it('renders nothing when the agent has no list', () => {
    const { container } = render(<TodoPanel client={makeClient([])} sessionId="s1" />);
    expect(container.querySelector('.todopanel')).toBeNull();
  });

  it('updates when the list changes, and disappears when a new turn clears it', () => {
    const session = { id: 's1', todos: TODOS, goals: [] };
    const subscribers = new Set();
    const client = {
      subscribe(fn) { subscribers.add(fn); return () => subscribers.delete(fn); },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    const { container } = render(<TodoPanel client={client} sessionId="s1" />);
    expect(container.querySelector('.todopanel__progress').textContent).toBe('1/3');

    act(() => {
      session.todos = [
        { content: 'Inspect the codebase', status: 'completed' },
        { content: 'Implement the tool', status: 'completed' },
        { content: 'Write the tests', status: 'completed' },
      ];
      subscribers.forEach((fn) => fn());
    });
    expect(container.querySelector('.todopanel__progress').textContent).toBe('3/3');
    expect(container.querySelector('.todopanel__active')).toBeNull();

    // The turn after a cleanly finished one retires the backend projection: the panel
    // goes away (the server sends no empty list when the turn was interrupted).
    act(() => {
      session.todos = [];
      subscribers.forEach((fn) => fn());
    });
    expect(container.querySelector('.todopanel')).toBeNull();
  });
});

// --- ModelSelect (backend-provided models) ----------------------------------

describe('composer (one packed input component)', () => {
  afterEach(() => { cleanup(); });

  function renderPanel() {
    const session = {
      id: 's-c', name: 'C', model: '', visibility: 'listing', created: '',
      rows: [{ id: 'r1', type: 'user', text: 'hi' }],
      goals: [], status: 'online', sending: false, usage: null, contextLength: 0,
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [{ id: 'local', label: 'Local', models: [{ id: 'gpt-4' }] }],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    return render(<ConversationPanel client={client} sessionId="s-c" />);
  }

  it('packs the goal strip, input, model selector and send button into one box', () => {
    const { container } = renderPanel();
    const composer = container.querySelector('.chat__composer');
    expect(composer).toBeTruthy();
    // The goal strip and the form are the box's two direct children: the strip is
    // its header band, the form holds the editor + toolbar.
    const [band, form] = [...composer.children];
    expect(band.classList.contains('goalbar')).toBe(true);
    expect(form.classList.contains('chat__form')).toBe(true);
    expect(form.querySelector('.chat__input')).toBeTruthy();
    const toolbar = form.querySelector('.chat__toolbar');
    // The model selector sits at the toolbar's left, send at its right.
    expect(toolbar.querySelector('.chat__toolbar-slot .model-select')).toBeTruthy();
    expect(toolbar.querySelector('.chat__send')).toBeTruthy();
    // The pieces are packed: no separate label row and no model row of their own.
    expect(container.querySelector('.chat__label')).toBeNull();
    expect(container.querySelector('.conversation-panel__modelrow')).toBeNull();
    // The goal modal is a sibling of the form, so its own <form> is never nested.
    expect(form.querySelector('.goals-modal')).toBeNull();
  });

  it('swaps send for stop inside the same toolbar while streaming', () => {
    const session = {
      id: 's-c', name: 'C', model: '', visibility: 'listing', created: '',
      rows: [], goals: [], status: 'online', sending: true, usage: null, contextLength: 0,
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => [],
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    const { container } = render(<ConversationPanel client={client} sessionId="s-c" />);
    const toolbar = container.querySelector('.chat__toolbar');
    expect(toolbar.querySelector('.chat__stop')).toBeTruthy();
    expect(toolbar.querySelector('.chat__send')).toBeNull();
  });
});

// --- ModelSelect (backend-provided models) ----------------------------------

describe('ModelSelect', () => {
  afterEach(() => { cleanup(); });

  function renderWith(providers, route = { provider: '', model: '' }) {
    const session = {
      id: 's-model', name: 'M', provider: route.provider, model: route.model,
      visibility: 'listing', created: '', rows: [], status: 'online', sending: false, usage: null, contextLength: 0,
    };
    const client = {
      subscribe() { return () => {}; },
      getSession: () => session,
      getContextLength: () => null,
      getProviders: () => providers,
      connect() {}, disconnect() {}, sendMessage() {}, stopSession() {},
    };
    render(<ConversationPanel client={client} sessionId="s-model" />);
    return screen.getByLabelText('Model');
  }

  it('offers one group per provider, with no Default and no hardcoded list', () => {
    const select = renderWith([
      { id: 'local', label: 'Local', models: [{ id: 'llama-3' }] },
      { id: 'remote', label: 'Remote', models: [{ id: 'gpt-4o' }] },
    ]);
    // The empty option is a prompt, not a selectable default model.
    expect(select.options[0].value).toBe('');
    expect(select.options[0].textContent).toContain('Pick a model');
    expect([...select.querySelectorAll('optgroup')].map((g) => g.label)).toEqual(['Local', 'Remote']);
    const values = [...select.querySelectorAll('optgroup option')].map((o) => o.value);
    expect(values).toEqual(['local\u0000llama-3', 'remote\u0000gpt-4o']);
    expect(values).not.toContain('gpt-5-mini');
  });

  it('keeps the session route selectable even when no provider lists it', () => {
    const select = renderWith(
      [{ id: 'local', label: 'Local', models: [{ id: 'llama-3' }] }],
      { provider: 'gone', model: 'legacy-model' },
    );
    expect(select.value).toBe('gone\u0000legacy-model');
    expect([...select.options].map((o) => o.value)).toContain('gone\u0000legacy-model');
    expect([...select.querySelectorAll('optgroup')].map((g) => g.label)).toContain('gone (not listed)');
  });

  it('shows only the prompt when nothing is declared', () => {
    const select = renderWith([]);
    expect([...select.options].map((o) => o.value)).toEqual(['']);
  });

  it('disables Send until a provider and a model are both chosen', () => {
    // The harness keeps no default model, so a turn without a route is refused server-side. The
    // composer says so before the operator writes anything they cannot send.
    const client = {
      subscribe() { return () => {}; },
      getSession: () => ({
        id: 's-route', name: 'M', provider: null, model: null, visibility: 'listing', created: '',
        rows: [], status: 'online', sending: false, usage: null, contextLength: 0,
      }),
      getContextLength: () => null,
      getProviders: () => [{ id: 'local', label: 'Local', models: [{ id: 'llama-3' }] }],
      connect() {}, disconnect() {}, sendMessage: vi.fn(), stopSession() {},
    };
    render(<ConversationPanel client={client} sessionId="s-route" />);
    fireEvent.change(screen.getByLabelText('Message input'), { target: { value: 'hello' } });

    const send = screen.getByRole('button', { name: 'Send' });
    expect(send.disabled).toBe(true);
    expect(send.title).toContain('Pick a provider and a model');
    fireEvent.click(send);
    expect(client.sendMessage).not.toHaveBeenCalled();
  });
});

// --- SessionsPanel (model settings modal) -----------------------------------

describe('SessionsPanel (provider and model settings)', () => {
  afterEach(() => { cleanup(); });

  const PROVIDERS = [
    {
      id: 'local', name: 'Local llama.cpp', label: 'Local llama.cpp',
      baseUrl: 'http://127.0.0.1:1234/v1', apiKey: null, hasApiKey: false,
      models: [
        { id: 'llama-3', contextLength: null, vision: null, advertised: true, saved: false },
        { id: 'm1', contextLength: 4096, vision: true, advertised: true, saved: true },
      ],
    },
    {
      id: 'remote', name: '', label: 'remote',
      baseUrl: 'https://api.example/v1', apiKey: '${PROVIDER_KEY}', hasApiKey: true,
      models: [{ id: 'gpt-4o', contextLength: 128000, vision: null, advertised: true, saved: false }],
    },
  ];

  function stubClient() {
    return {
      subscribe() { return () => {}; },
      getWorkspaces: () => [],
      getSessions: () => [],
      loadProviders: vi.fn(async () => PROVIDERS),
      getProviders: () => PROVIDERS,
      getModelSetting: (provider, id) =>
        provider === 'local' && id === 'm1' ? { provider: 'local', id: 'm1', context_length: 4096, vision: true } : null,
      saveModelSetting: vi.fn(async () => ({ status: 'ok' })),
      deleteModelSetting: vi.fn(async () => ({ status: 'ok' })),
      saveProvider: vi.fn(async () => ({ status: 'ok' })),
      deleteProvider: vi.fn(async () => ({ status: 'ok' })),
    };
  }

  it('opens on the Providers tab, declares one, and lists what is declared', async () => {
    const client = stubClient();
    render(<SessionsPanel client={client} />);
    expect(screen.queryByRole('dialog', { name: 'Settings' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    await screen.findByRole('dialog', { name: 'Settings' });

    // The modal opens on Providers: the prerequisite for everything else.
    expect(screen.getByLabelText('Provider id')).toBeTruthy();
    expect(screen.getByLabelText('Base URL')).toBeTruthy();
    expect(screen.getByText('Local llama.cpp')).toBeTruthy();

    // Picking a declared provider prefills the form, and Save posts the declaration.
    fireEvent.change(screen.getByLabelText('Provider id'), { target: { value: 'remote' } });
    expect(screen.getByLabelText('Base URL').value).toBe('https://api.example/v1');
    expect(screen.getByLabelText('API key reference').value).toBe('${PROVIDER_KEY}');
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Remote API' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(client.saveProvider).toHaveBeenCalledWith({
      id: 'remote', name: 'Remote API', baseUrl: 'https://api.example/v1', apiKey: '${PROVIDER_KEY}',
    }));

    // Delete removes it (and its models, server-side).
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(client.deleteProvider).toHaveBeenCalledWith('remote'));
  });

  it('saves a model setting against the provider that serves the model', async () => {
    const client = stubClient();
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    await screen.findByRole('dialog', { name: 'Settings' });

    // The Models tab is provider-scoped.
    fireEvent.click(screen.getByRole('tab', { name: 'Models' }));
    expect(screen.getByLabelText('Context size (tokens)')).toBeTruthy();
    fireEvent.change(screen.getByLabelText('Provider'), { target: { value: 'local' } });
    fireEvent.change(screen.getByLabelText('Model'), { target: { value: 'm1' } });
    expect(screen.getByLabelText('Context size (tokens)').value).toBe('4096');
    fireEvent.change(screen.getByLabelText('Context size (tokens)'), { target: { value: '8192' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(client.saveModelSetting).toHaveBeenCalledWith({
      provider: 'local', id: 'm1', contextLength: 8192, vision: true,
    }));
  });

  it('rejects a non-positive context size without calling the client', async () => {
    const client = stubClient();
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    await screen.findByRole('dialog', { name: 'Settings' });

    fireEvent.click(screen.getByRole('tab', { name: 'Models' }));
    fireEvent.change(screen.getByLabelText('Provider'), { target: { value: 'local' } });
    fireEvent.change(screen.getByLabelText('Model'), { target: { value: 'm1' } });
    fireEvent.change(screen.getByLabelText('Context size (tokens)'), { target: { value: '0' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('positive number');
    expect(client.saveModelSetting).not.toHaveBeenCalled();
  });
});

// --- SessionsPanel (workspace actions) --------------------------------------

describe('SessionsPanel (workspace info)', () => {
  afterEach(() => { cleanup(); });

  function clientWithWorkspace() {
    return {
      subscribe() { return () => {}; },
      getWorkspaces: () => [{
        id: 'ws1', name: 'Project', path: '/home/me/project', visibility: 'listing', created: '2026-01-02',
      }],
      getSessions: () => [{ id: 's1', name: 'One' }],
      loadProviders: async () => [],
      getProviders: () => [],
      getModelSetting: () => null,
    };
  }

  it("shows the workspace's path (and metadata) from its ••• menu", async () => {
    render(<SessionsPanel client={clientWithWorkspace()} />);

    // The Info entry lives in the workspace's action menu.
    fireEvent.click(screen.getByRole('button', { name: 'Workspace actions for Project' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Info' }));

    const dialog = await screen.findByRole('dialog', { name: 'Workspace info' });
    expect(dialog).toHaveTextContent('Project');
    expect(dialog).toHaveTextContent('/home/me/project');
    expect(dialog).toHaveTextContent('2026-01-02');
    expect(dialog).toHaveTextContent('ws1');
  });
});

describe('SessionsPanel (workspace delete confirmation)', () => {
  afterEach(() => { cleanup(); });

  function clientWithWorkspace() {
    return {
      subscribe() { return () => {}; },
      getWorkspaces: () => [{ id: 'ws1', name: 'Project', path: '/home/me/project', visibility: 'listing', created: '2026-01-02' }],
      getSessions: () => [],
      deleteWorkspace: vi.fn(async () => ({ status: 'ok' })),
      loadProviders: async () => [],
      getProviders: () => [],
      getModelSetting: () => null,
    };
  }

  it('asks through the app modal before deleting a session', async () => {
    // A session menu deletes now (it used to archive, which left everything on disk behind a
    // hidden row) — and a delete asks through the app's own modal, never the browser's `confirm()`.
    const client = {
      subscribe() { return () => {}; },
      getWorkspaces: () => [{ id: 'ws1', name: 'Project', path: '/home/me/project', visibility: 'listing', created: '2026-01-02' }],
      getSessions: () => [{ id: 's1', name: 'First chat' }],
      deleteSession: vi.fn(async () => ({ status: 'ok' })),
      loadProviders: async () => [],
      getProviders: () => [],
      getModelSetting: () => null,
    };
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByLabelText('Expand'));

    // No Archive entry is offered any more.
    fireEvent.click(await screen.findByRole('button', { name: 'Session actions for First chat' }));
    expect(screen.queryByRole('menuitem', { name: 'Archive' })).toBeNull();
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Delete' }));

    const dialog = await screen.findByRole('dialog', { name: 'Delete session' });
    expect(dialog).toHaveTextContent('Delete this session and its conversation?');
    expect(dialog.querySelector('.confirm__detail').textContent).toBe('First chat');
    expect(client.deleteSession).not.toHaveBeenCalled();

    // Cancelling keeps it…
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Delete session' })).toBeNull());
    expect(client.deleteSession).not.toHaveBeenCalled();

    // …and confirming deletes it.
    fireEvent.click(screen.getByRole('button', { name: 'Session actions for First chat' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Delete' }));
    await screen.findByRole('dialog', { name: 'Delete session' });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    });
    await waitFor(() => expect(client.deleteSession).toHaveBeenCalledWith('s1'));
  });

  it('asks through the app modal before deleting a workspace', async () => {
    // The browser's own `confirm()` is never used: the app renders one confirmation
    // modal, so a delete looks and behaves the same as every other prompt.
    const client = clientWithWorkspace();
    render(<SessionsPanel client={client} />);

    fireEvent.click(screen.getByRole('button', { name: 'Workspace actions for Project' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Delete' }));

    const dialog = await screen.findByRole('dialog', { name: 'Delete workspace' });
    expect(dialog).toHaveTextContent('Delete this workspace and all its sessions?');
    expect(dialog.querySelector('.confirm__detail').textContent).toBe('Project');
    expect(client.deleteWorkspace).not.toHaveBeenCalled();

    // Cancelling keeps the workspace…
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Delete workspace' })).toBeNull());
    expect(client.deleteWorkspace).not.toHaveBeenCalled();

    // …and confirming deletes it.
    fireEvent.click(screen.getByRole('button', { name: 'Workspace actions for Project' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Delete' }));
    await screen.findByRole('dialog', { name: 'Delete workspace' });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    });
    await waitFor(() => expect(client.deleteWorkspace).toHaveBeenCalledWith('ws1'));
  });
});

// --- SessionsPanel (rename) -------------------------------------------------

describe('SessionsPanel (rename)', () => {
  afterEach(() => { cleanup(); });

  function clientWithRows() {
    return {
      subscribe() { return () => {}; },
      getWorkspaces: () => [{ id: 'ws1', name: 'Project', path: '/home/me/project', visibility: 'listing', created: '2026-01-02' }],
      getSessions: () => [{ id: 's1', name: 'First chat' }],
      renameWorkspace: vi.fn(async () => ({ status: 'ok' })),
      renameSession: vi.fn(async () => ({ status: 'ok' })),
      loadProviders: async () => [],
      getProviders: () => [],
      getModelSetting: () => null,
    };
  }

  it('renames a session from its ••• menu', async () => {
    // Regression: the menu item set the edit state but the row never rendered the
    // field, so Rename silently did nothing.
    const client = clientWithRows();
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByLabelText('Expand'));

    fireEvent.click(await screen.findByRole('button', { name: 'Session actions for First chat' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Rename' }));

    const field = screen.getByDisplayValue('First chat');
    fireEvent.change(field, { target: { value: 'Renamed chat' } });
    fireEvent.keyDown(field, { key: 'Enter' });
    await waitFor(() => expect(client.renameSession).toHaveBeenCalledWith('s1', 'Renamed chat'));
    // Committing once: the field is gone and no second rename follows.
    await waitFor(() => expect(screen.queryByDisplayValue('Renamed chat')).toBeNull());
    expect(client.renameSession).toHaveBeenCalledTimes(1);
  });

  it('cancels a session rename on Escape (no request)', async () => {
    const client = clientWithRows();
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByLabelText('Expand'));
    fireEvent.click(await screen.findByRole('button', { name: 'Session actions for First chat' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Rename' }));
    const field = screen.getByDisplayValue('First chat');
    fireEvent.change(field, { target: { value: 'Discarded' } });
    fireEvent.keyDown(field, { key: 'Escape' });
    expect(screen.queryByDisplayValue('Discarded')).toBeNull();
    expect(client.renameSession).not.toHaveBeenCalled();
  });

  it('renames a workspace and sets its desktop from the settings dialog', async () => {
    // The workspace's `•••` menu opens a **dialog** now, because a workspace has more to configure
    // than its name: whether any of its sessions may have a desktop.
    const client = clientWithRows();
    client.configureWorkspace = vi.fn(async () => ({ status: 'ok', workspace_id: 'ws1', name: 'Project v2', desktop: true }));
    render(<SessionsPanel client={client} />);
    fireEvent.click(screen.getByRole('button', { name: 'Workspace actions for Project' }));
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Settings' }));

    const dialog = await screen.findByRole('dialog', { name: 'Workspace settings' });
    expect(dialog).toBeTruthy();
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Project v2' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /desktop/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(client.configureWorkspace).toHaveBeenCalledWith('ws1', { name: 'Project v2', desktop: true }));
    expect(client.configureWorkspace).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workspace settings' })).toBeNull());
  });
});

// --- theme (dark / light, remembered in localStorage) -----------------------

describe('theme preference', () => {
  afterEach(() => {
    cleanup();
    localStorage.clear();
    delete document.documentElement.dataset.theme;
  });

  it('defaults to dark when nothing is stored', () => {
    expect(readTheme()).toBe('dark');
  });

  it('reads the saved choice and ignores an unknown one', () => {
    localStorage.setItem(STORAGE_KEY, 'light');
    expect(readTheme()).toBe('light');
    localStorage.setItem(STORAGE_KEY, 'nord');
    expect(readTheme()).toBe('nord');
    localStorage.setItem(STORAGE_KEY, 'neon');
    expect(readTheme()).toBe('dark');
  });

  it('applies the stored theme to the document root at startup', () => {
    localStorage.setItem(STORAGE_KEY, 'light');
    expect(initTheme()).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');
  });

  it('the notebook footer combobox switches the theme and remembers the choice', () => {
    localStorage.setItem(STORAGE_KEY, 'dark');
    render(<Notebook />);

    const select = screen.getByLabelText('Theme');
    expect(select.value).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');
    // The control sits at the very bottom of the notebook panel.
    expect(document.querySelector('.notebook__footer .theme-select')).not.toBeNull();

    // Every theme the app ships is offered, by label, in the order `theme.js` names them.
    expect([...select.options].map((option) => option.value)).toEqual(
      THEMES.map((theme) => theme.id),
    );
    expect([...select.options].map((option) => option.textContent)).toEqual(
      THEMES.map((theme) => theme.label),
    );

    fireEvent.change(select, { target: { value: 'light' } });
    expect(select.value).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(localStorage.getItem(STORAGE_KEY)).toBe('light');

    // One of the newer themes switches the same way, and persists the same way.
    fireEvent.change(select, { target: { value: 'gruvbox' } });
    expect(document.documentElement.dataset.theme).toBe('gruvbox');
    expect(localStorage.getItem(STORAGE_KEY)).toBe('gruvbox');

    // The next page load starts from the stored value.
    delete document.documentElement.dataset.theme;
    expect(initTheme()).toBe('gruvbox');
    expect(document.documentElement.dataset.theme).toBe('gruvbox');
  });

  it('still applies the theme when the browser blocks storage', () => {
    const blocked = {
      getItem() { throw new Error('blocked'); },
      setItem() { throw new Error('blocked'); },
    };
    expect(readTheme(blocked)).toBe('dark');
    // The choice applies for this page even if it cannot be persisted.
    expect(saveTheme('light', blocked)).toBe('light');
    expect(applyTheme('nonsense')).toBe('dark'); // unknown ids fall back
    expect(document.documentElement.dataset.theme).toBe('dark');
  });
});

