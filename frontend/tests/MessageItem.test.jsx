import { describe, it, expect, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/react';
import MessageItem, { areRowPropsEqual } from '../src/MessageItem.jsx';

/**
 * What one row depends on.
 *
 * `MessageList` hands every row two lookup tables rebuilt for the whole transcript whenever the row
 * list changes, so their identity churns on every streamed token. The memo comparator must look at
 * what this row actually reads — *its own* calls' entries — or every row re-renders per token (see
 * `StreamingPerf.test.jsx` for the counts).
 */

const item = { id: 'r1', type: 'tool_calls', tool_calls: [{ call_id: 'c1', name: 'read', arguments: '{}' }] };
const base = { item, active: false, sessionId: 's1', rowClass: 'msg--turn-1', results: new Map(), toolDiffs: new Map() };

describe('areRowPropsEqual — what one row depends on', () => {
  it('ignores a rebuilt table when this row\'s own entries are the same', () => {
    const results = new Map([['c1', 'output']]);
    const toolDiffs = new Map([['c1', [{ added: 1 }]]]);
    // The same content in fresh maps: the tables' identity churned, the row's data did not.
    expect(areRowPropsEqual(
      { ...base, results, toolDiffs },
      { ...base, results: new Map(results), toolDiffs: new Map(toolDiffs) },
    )).toBe(true);
  });

  it('does not read the tables at all for a row with no calls', () => {
    const content = { id: 'r2', type: 'content', text: 'hi' };
    expect(areRowPropsEqual(
      { ...base, item: content },
      { ...base, item: content, results: new Map([['x', 'y']]) },
    )).toBe(true);
  });

  it('re-renders when this row\'s own data changes', () => {
    const results = new Map([['c1', 'output']]);
    expect(areRowPropsEqual({ ...base, results }, { ...base, results: new Map([['c1', 'other']]) })).toBe(false);
    const diffs = new Map([['c1', [{ added: 1 }]]]);
    expect(areRowPropsEqual(
      { ...base, toolDiffs: diffs },
      { ...base, toolDiffs: new Map([['c1', [{ added: 2 }]]]) },
    )).toBe(false);
    // A result that lands where there was none.
    expect(areRowPropsEqual(base, { ...base, results: new Map([['c1', 'output']]) })).toBe(false);
  });

  it('re-renders when the row itself, the stream flag, the session or the band changes', () => {
    expect(areRowPropsEqual(base, { ...base, item: { ...item } })).toBe(false);
    expect(areRowPropsEqual(base, { ...base, active: true })).toBe(false);
    expect(areRowPropsEqual(base, { ...base, sessionId: 's2' })).toBe(false);
    expect(areRowPropsEqual(base, { ...base, rowClass: 'msg--turn-2' })).toBe(false);
  });
});

describe('MessageItem — the row contract', () => {
  afterEach(() => cleanup());

  it('renders a tool call and the result folded into it from the tables it is handed', () => {
    const calls = { id: 'r1', type: 'tool_calls', tool_calls: [{ call_id: 'c1', name: 'read', arguments: '{"file_path":"a"}' }] };
    const { container } = render(
      <MessageItem item={calls} results={new Map([['c1', 'the file']])} toolDiffs={new Map()} sessionId="s1" />,
    );
    expect(container.textContent).toContain('read');
    expect(container.textContent).toContain('ok');
    expect(container.textContent).toContain('the file');
  });

  it('shows a call with no result yet as running', () => {
    const calls = { id: 'r1', type: 'tool_calls', tool_calls: [{ call_id: 'c1', name: 'read', arguments: '{}' }] };
    const { container } = render(<MessageItem item={calls} results={new Map()} toolDiffs={new Map()} sessionId="s1" />);
    expect(container.textContent).toContain('running');
  });
});
