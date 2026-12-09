import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup } from '@testing-library/react';
import MessageList from '../src/MessageList.jsx';

/**
 * A change must cost the **row it touches**, not the conversation.
 *
 * `MessageList` hands every row two lookup tables (`results`, `toolDiffs`) that are rebuilt for the
 * whole transcript whenever the row list changes — and a streamed token *is* such a change. With the
 * default shallow comparison a rebuilt table made every row's props "new", so each token re-rendered
 * every row of the conversation, and every prose row parsed its Markdown again: the longer the
 * conversation, the slower each token, which is the reported slowdown for a session left open on
 * screen.
 *
 * The Markdown renderer is the counter: it is the expensive part of a prose row, and a row that does
 * not re-render does not reach it. The counts are asserted rather than the clock — render counts are
 * deterministic, so this cannot flake on a busy machine.
 */

const counts = vi.hoisted(() => ({ markdown: 0 }));
vi.mock('../src/Markdown.jsx', () => ({
  default: ({ children }) => {
    counts.markdown += 1;
    return <span>{children}</span>;
  },
}));

const ROWS = 120;

/// A conversation of prose rows, long enough that re-rendering it per token is measurable.
function prose() {
  const rows = [];
  for (let i = 0; i < ROWS; i += 1) {
    rows.push({ id: `u${i}`, type: 'user', text: `question ${i}` });
    rows.push({ id: `c${i}`, type: 'content', text: `answer ${i}` });
  }
  return rows;
}

/// The calls row of one tool batch (no Markdown of its own).
function toolCalls() {
  return { id: 't1', type: 'tool_calls', tool_calls: [{ call_id: 'call_1', name: 'read', arguments: '{}' }] };
}

/// The result row the client appends when the call returns.
function toolResult(content) {
  return { id: 't2', type: 'tool_result', call_id: 'call_1', content };
}

describe('a streaming conversation', () => {
  afterEach(() => {
    cleanup();
    counts.markdown = 0;
  });

  it('re-renders only the row a token lands in', () => {
    const rows = prose();
    const { rerender } = render(<MessageList items={rows} conversationId="s1" sending />);
    expect(counts.markdown).toBe(ROWS * 2, 'every prose row parsed once to appear');

    // One token at a time: a new row list (so both tables are rebuilt), the last row's text grown.
    let streamed = [...rows];
    for (let token = 0; token < 5; token += 1) {
      counts.markdown = 0;
      const last = streamed[streamed.length - 1];
      streamed = [...streamed.slice(0, -1), { ...last, text: `${last.text} more` }];
      rerender(<MessageList items={streamed} conversationId="s1" sending />);

      // Five tokens over 240 rows: one parse each. Before the fix this was every row per token —
      // 240 parses per token, 1 200 for this stream.
      expect(counts.markdown).toBe(1);
    }
  });

  it('leaves the prose alone when a tool result lands', () => {
    // A tool batch whose result has not come back yet: the calls row says "running".
    const rows = [...prose(), toolCalls()];
    const { rerender } = render(<MessageList items={rows} conversationId="s1" />);
    counts.markdown = 0;

    // The result lands as a new row. Both tables are rebuilt for the whole transcript; the calls
    // row reads its own entry, and the prose reads none of it.
    rerender(<MessageList items={[...rows, toolResult('the file')]} conversationId="s1" />);
    expect(counts.markdown).toBe(0);
  });

  it('re-renders the new row when a thinking phase starts, and nothing else', () => {
    // A tool row ends the conversation, so the band the new division moves has no Markdown to
    // re-parse: whatever is counted is the new row itself.
    const rows = [...prose(), toolCalls(), toolResult('the file')];
    const { rerender } = render(<MessageList items={rows} conversationId="s1" />);
    counts.markdown = 0;

    rerender(<MessageList items={[...rows, { id: 'k1', type: 'thinking', text: 'thinking about it' }]} conversationId="s1" />);
    expect(counts.markdown).toBe(1);
  });

  it('parses an older page\'s prose once, and leaves the rows on screen to their own devices', () => {
    const rows = prose();
    const { rerender } = render(<MessageList items={rows} conversationId="s1" hasMore onLoadOlder={() => {}} />);
    counts.markdown = 0;

    // A page prepends new rows and moves the division bands, so the rows below it are re-rendered —
    // but the *work* that matters is bounded by the page: before the fix the rebuilt tables made
    // the whole conversation re-render and re-parse on top of that.
    const page = [
      { id: 'u-old', type: 'user', text: 'an older question' },
      { id: 'c-old', type: 'content', text: 'an older answer' },
    ];
    rerender(<MessageList items={[...page, ...rows]} conversationId="s1" hasMore onLoadOlder={() => {}} />);
    expect(counts.markdown).toBeGreaterThanOrEqual(2);
    expect(counts.markdown).toBeLessThanOrEqual(rows.length);
  });
});
