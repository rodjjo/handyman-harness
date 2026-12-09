import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import MessageItem from '../src/MessageItem.jsx';
import FetchCard from '../src/FetchCard.jsx';

/**
 * The **fold rail**: the thin bar down the left edge of an *open* foldable row.
 *
 * Expanded, a row can be far taller than the viewport and the summary that would fold it is off
 * screen, so the bar is the way back wherever the reader is. It exists only while the row is open —
 * a folded row shows neither its content nor its bar — and clicking it folds the row and leaves the
 * keyboard on the summary (the bar is gone by then).
 */

/// Open a `<details>` the way a reader does, and return it.
function open(container, selector) {
  const details = container.querySelector(selector);
  // happy-dom does not toggle `<details>` from a summary click on its own, so set the state and let
  // the row hear about it — exactly what the browser does when the reader expands the row.
  details.open = true;
  fireEvent(details, new Event('toggle'));
  return details;
}

function thinking() {
  const { container } = render(<MessageItem item={{ id: 't1', type: 'thinking', text: 'reasoning so far' }} />);
  return container;
}

describe('the fold rail', () => {
  afterEach(() => cleanup());

  it('is absent while the row is folded, and appears when it opens', () => {
    const container = thinking();
    expect(container.querySelector('.msg__think').open).toBe(false);
    expect(container.querySelector('.fold-rail')).toBeNull();

    open(container, '.msg__think');
    expect(screen.getByRole('button', { name: 'Collapse thinking' })).toBeTruthy();
  });

  it('folds the thinking row when the bar is clicked', () => {
    const container = thinking();
    const details = open(container, '.msg__think');

    fireEvent.click(screen.getByRole('button', { name: 'Collapse thinking' }));

    expect(details.open).toBe(false);
    // The bar goes with the content, so the row is back to its one-line summary.
    expect(container.querySelector('.fold-rail')).toBeNull();
    // …and the keyboard is left on the row it folded, not on a button that no longer exists.
    expect(document.activeElement).toBe(details.querySelector('summary'));
  });

  it('folds a tool batch', () => {
    const { container } = render(
      <MessageItem
        item={{
          id: 'c1',
          type: 'tool_calls',
          tool_calls: [{ index: 0, call_id: 'call-1', name: 'read_file', arguments: '{"file_path":"a.txt"}' }],
        }}
        results={new Map([['call-1', 'file contents']])}
      />,
    );
    const details = open(container, '.msg--tools');
    fireEvent.click(screen.getByRole('button', { name: 'Collapse tool calls' }));
    expect(details.open).toBe(false);
    expect(container.querySelector('.fold-rail')).toBeNull();
  });

  it('folds a tool result row', () => {
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_result', call_id: 'call-1', content: 'output' }} />);
    const details = open(container, '.msg--result');
    fireEvent.click(screen.getByRole('button', { name: 'Collapse tool result' }));
    expect(details.open).toBe(false);
  });

  it('folds the fetched markdown in the fetch card', () => {
    const content = 'Fetched https://example.com/docs (HTTP 200)\n\nUNTRUSTED WEB CONTENT\n\n# Docs\n\nHello.';
    const { container } = render(
      <FetchCard call={{ index: 0, call_id: 'c1', name: 'web_fetch', arguments: '{"url":"https://example.com/docs"}' }} content={content} />,
    );
    const details = open(container, '.fetch-card__body');
    fireEvent.click(screen.getByRole('button', { name: 'Collapse the fetched markdown' }));
    expect(details.open).toBe(false);
    expect(container.querySelector('.fold-rail')).toBeNull();
  });
});
