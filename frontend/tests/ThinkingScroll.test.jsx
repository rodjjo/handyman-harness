import { describe, it, expect, afterEach } from 'vitest';
import { render, fireEvent, cleanup } from '@testing-library/react';
import MessageItem from '../src/MessageItem.jsx';

/**
 * The expanded **thinking** block keeps up with the stream.
 *
 * Reasoning is a scroll box (`max-height` in the CSS), and while the model is still writing, its
 * newest text lands at the bottom of that box — out of sight unless the box follows it. An operator
 * who expands the block to watch the reasoning arrive should therefore keep seeing the newest
 * lines, not have to scroll after every token.
 *
 * The operator still owns the scroll: scrolling up to read something earlier stops the following,
 * and coming back to the bottom resumes it. A *finished* phase is never moved at all — expanding it
 * shows the beginning, which is where reading it starts.
 *
 * The box's geometry is stubbed (no layout engine here): the assertions are about the scroll the
 * component performs, not about how a browser measures a box.
 */

/// A scrollable reasoning box with fixed geometry: `scrollHeight` of content in a 100px viewport.
function stubGeometry(body, { scrollHeight = 400, clientHeight = 100 } = {}) {
  let scrollTop = 0;
  Object.defineProperty(body, 'scrollHeight', { get: () => scrollHeight, configurable: true });
  Object.defineProperty(body, 'clientHeight', { get: () => clientHeight, configurable: true });
  Object.defineProperty(body, 'scrollTop', {
    get: () => scrollTop,
    set: (value) => { scrollTop = value; },
    configurable: true,
  });
  return {
    get scrollTop() { return scrollTop; },
    set scrollTop(value) { scrollTop = value; },
  };
}

/// The reasoning row: `text` grows between renders the way a streaming phase grows.
function thinking(text, { active = true } = {}) {
  return <MessageItem item={{ id: 't1', type: 'thinking', text }} active={active} />;
}

const body = (container) => container.querySelector('.msg__think-body');
const details = (container) => container.querySelector('.msg__think');

describe('the expanded reasoning follows the stream', () => {
  afterEach(() => cleanup());

  it('keeps the newest reasoning in view as more text arrives', () => {
    const { container, rerender } = render(thinking('first line'));
    const box = body(container);
    const geometry = stubGeometry(box);
    fireEvent.click(details(container).querySelector('summary'));

    // Every token re-renders the row; the box is at the bottom each time.
    for (const text of ['first line and more', 'first line and more, and more', 'first line and more, and more again']) {
      rerender(thinking(text));
      expect(geometry.scrollTop).toBe(400);
    }
  });

  it('leaves the operator alone once they scroll up, and follows again at the bottom', () => {
    const { container, rerender } = render(thinking('a long reasoning'));
    const box = body(container);
    const geometry = stubGeometry(box);

    // Scrolled up into the history: new text must not pull the view back down.
    geometry.scrollTop = 40;
    fireEvent.scroll(box);
    rerender(thinking('a long reasoning, still being written'));
    expect(geometry.scrollTop).toBe(40);

    // Back at the bottom (within the slack): following resumes.
    geometry.scrollTop = 290; // 400 - 290 - 100 = 10 ≤ 24
    fireEvent.scroll(box);
    rerender(thinking('a long reasoning, still being written, nearly done'));
    expect(geometry.scrollTop).toBe(400);
  });

  it('opens a still-streaming phase at the bottom', () => {
    const { container } = render(thinking('a long reasoning already under way'));
    const box = body(container);
    const geometry = stubGeometry(box);
    const node = details(container);

    node.open = true;
    fireEvent(node, new Event('toggle'));
    expect(geometry.scrollTop).toBe(400);
  });

  it('never moves a finished phase', () => {
    const { container, rerender } = render(thinking('what the model concluded', { active: false }));
    const box = body(container);
    const geometry = stubGeometry(box);
    const node = details(container);

    // Expanding a finished phase shows the beginning…
    node.open = true;
    fireEvent(node, new Event('toggle'));
    expect(geometry.scrollTop).toBe(0);

    // …and nothing scrolls it later: the text is not arriving any more.
    rerender(thinking('what the model concluded, unchanged', { active: false }));
    expect(geometry.scrollTop).toBe(0);
  });
});
