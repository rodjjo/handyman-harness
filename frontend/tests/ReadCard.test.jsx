import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import MessageItem, { TOOL_BODY_MAX_LINES, TOOL_BODY_MAX_CHARS } from '../src/MessageItem.jsx';
import ToolResultRow from '../src/rows/ToolResultRow.jsx';
import { bodyLines, bodyWindow, lineWindow } from '../src/lineWindow.js';

/**
 * A **tool body** in the conversation shows a window of itself and offers the rest.
 *
 * Every tool answers with more than a row should hold — `read` with a whole file, `grep` with
 * hundreds of matches, `bash` with a terminal's output, a `write` call with the whole file in its
 * arguments — and a row that pours any of it in buries the rest of the turn. One component
 * (`ToolBody`) draws them all: the head, the diff card's own "⋯ N more …" button, and the tail, with
 * the whole body one click away. A body that fits, and a body the reader expanded, are untouched.
 */

const numbered = (count) =>
  Array.from({ length: count }, (_, i) => `${String(i + 1).padStart(6, ' ')}│line ${i + 1} of the file`).join('\n') + '\n';

/// One tool batch row whose single call is `name`, with `content` as its folded result.
function toolRow(name, content, args = '{"file_path":"src/main.rs"}') {
  return {
    id: 'r1',
    type: 'tool_calls',
    tool_calls: [{ call_id: 'c1', name, arguments: args }],
  };
}

function renderTool(name, content, args) {
  return render(
    <MessageItem
      item={toolRow(name, content, args)}
      results={new Map([['c1', content]])}
      toolDiffs={new Map()}
      sessionId="s1"
    />,
  );
}

afterEach(() => cleanup());

describe('the window — the lines and characters a card shows', () => {
  it('splits a body into its lines, treating one trailing newline as a terminator', () => {
    expect(bodyLines('a\nb\n')).toEqual(['a', 'b']);
    expect(bodyLines('a\nb')).toEqual(['a', 'b']);
    expect(bodyLines('')).toEqual([]);
    expect(bodyLines('a\n\n')).toEqual(['a', '']);
  });

  it('keeps a body that fits, and windows a longer one head and tail', () => {
    const short = lineWindow('a\nb\nc', 20);
    expect(short).toEqual({ head: ['a', 'b', 'c'], tail: [], hidden: 0 });

    const lines = Array.from({ length: 100 }, (_, i) => `line ${i + 1}`);
    const window = lineWindow(lines.join('\n'), 20);
    expect(window.hidden).toBe(80);
    expect(window.head).toHaveLength(10);
    expect(window.tail).toHaveLength(10);
    expect(window.head[0]).toBe('line 1');
    expect(window.head[9]).toBe('line 10');
    expect(window.tail[0]).toBe('line 91');
    expect(window.tail[9]).toBe('line 100');
  });

  it('does not window a body of exactly the cap', () => {
    const exact = Array.from({ length: 20 }, (_, i) => `line ${i + 1}`).join('\n');
    expect(lineWindow(exact, 20).hidden).toBe(0);
    expect(lineWindow(`${exact}\nline 21`, 20).hidden).toBe(1);
  });

  it('windows a wide body by characters, because a line window cannot shorten one line', () => {
    const wide = 'x'.repeat(TOOL_BODY_MAX_CHARS + 5000);
    const window = bodyWindow(wide);
    expect(window.unit).toBe('characters');
    expect(window.hidden).toBe(5000);
    expect(window.head.length).toBe(TOOL_BODY_MAX_CHARS / 2);
    expect(window.tail.length).toBe(TOOL_BODY_MAX_CHARS / 2);
    // …and a tall body is windowed by lines instead, with the unit named for the button's copy.
    expect(bodyWindow(numbered(200)).unit).toBe('lines');
    expect(bodyWindow('short').hidden).toBe(0);
  });
});

describe('a tool body in a row', () => {
  it('shows the head and the tail of a long file read, and expands to all of it', () => {
    const content = numbered(200);
    const { container } = renderTool('read', content);
    const bodies = () => [...container.querySelectorAll('.filebody__lines')].map((el) => el.textContent);

    // The first and last lines are on screen; the middle is not.
    expect(bodies()).toHaveLength(2);
    expect(bodies()[0]).toContain('line 1 of the file');
    expect(bodies()[0]).toContain(`line ${TOOL_BODY_MAX_LINES / 2} of the file`);
    expect(bodies()[1]).toContain('line 200 of the file');
    expect(container.textContent).not.toContain('line 100 of the file');

    // One button, naming what it hides.
    const more = screen.getByRole('button', { name: /192 more lines/ });
    fireEvent.click(more);

    // Expanded: the whole file is there, in one block, and the button is spent.
    expect(container.querySelectorAll('.filebody')).toHaveLength(0);
    const whole = container.querySelector('.msg__body');
    expect(whole.textContent).toContain('line 1 of the file');
    expect(whole.textContent).toContain('line 100 of the file');
    expect(whole.textContent).toContain('line 200 of the file');
    expect(screen.queryByRole('button', { name: /more line/ })).toBeNull();
  });

  it('windows another tool\'s output the same way, and expands it the same way', () => {
    // The report this closes: only a `read` was windowed, so a grep or a terminal's output poured
    // every line it had into the row.
    const content = Array.from({ length: 120 }, (_, i) => `match ${i + 1}: something`).join('\n');
    const { container } = renderTool('grep', content);
    expect(container.querySelectorAll('.filebody__lines')).toHaveLength(2);
    expect(container.textContent).not.toContain('match 60: something');
    fireEvent.click(screen.getByRole('button', { name: /112 more lines/ }));
    expect(container.querySelector('.msg__body').textContent).toContain('match 60: something');
    expect(container.querySelectorAll('.filebody')).toHaveLength(0);
  });

  it('windows a call\'s arguments too, by characters, since a command can be a whole file', () => {
    // A `write`'s arguments are shown as a diff card (the change, not the JSON), but a call whose
    // arguments are a wall of text — a heredoc, a long command — is only bounded here.
    const args = `{"command":"${'y'.repeat(TOOL_BODY_MAX_CHARS + 2000)}","description":"write a lot"}`;
    const { container } = renderTool('bash', 'ok', args);
    expect(container.querySelectorAll('.msg__args')).toHaveLength(2);
    const button = screen.getByRole('button', { name: /more characters/ });
    fireEvent.click(button);
    const single = container.querySelector('.msg__args');
    expect(single.textContent).toBe(args);
    expect(container.querySelectorAll('.filebody')).toHaveLength(0);
  });

  it('says "line" for a single hidden line', () => {
    renderTool('read', numbered(TOOL_BODY_MAX_LINES + 1));
    expect(screen.getByRole('button', { name: /1 more line$/ })).toBeInTheDocument();
  });

  it('shows a short body whole, with nothing to expand', () => {
    const { container } = renderTool('read', numbered(TOOL_BODY_MAX_LINES));
    expect(container.querySelectorAll('.filebody__lines')).toHaveLength(0);
    const body = container.querySelector('.msg__body');
    expect(body.textContent).toContain('line 1 of the file');
    expect(body.textContent).toContain(`line ${TOOL_BODY_MAX_LINES} of the file`);
    expect(screen.queryByRole('button', { name: /more line/ })).toBeNull();
  });

  it('windows a standalone result row as well (a result whose call row is gone)', () => {
    const content = Array.from({ length: 60 }, (_, i) => `output line ${i + 1}`).join('\n');
    const { container } = render(<ToolResultRow className="msg msg--result" callId="c9" content={content} sessionId="s1" />);
    expect(container.querySelectorAll('.filebody__lines')).toHaveLength(2);
    expect(container.textContent).not.toContain('output line 30');
    fireEvent.click(screen.getByRole('button', { name: /52 more lines/ }));
    expect(container.textContent).toContain('output line 30');
  });
});
