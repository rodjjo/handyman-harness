import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import DiffCard, { DIFF_MAX_LINES, diffRows, intendedDiffs } from '../src/DiffCard.jsx';
import MessageItem from '../src/MessageItem.jsx';

/**
 * The **diff card**: a `write`/`edit` shown as the lines it changed.
 *
 * The tool reports the applied hunks (with three lines of context each) as result metadata, so the
 * conversation draws the change rather than the whole file. Before the result lands the card falls
 * back to what the arguments ask for; a long card collapses its middle in a conversation row.
 */

const hunk = (oldText, newText, path = 'src/app.ts') => ({ path, oldText, newText });

describe('diffRows — the card body', () => {
  it('draws a path header, the removed side, then the added side', () => {
    const rows = diffRows([hunk('a\nb', 'a\nB')]);
    expect(rows).toEqual([
      { kind: 'path', text: 'src/app.ts' },
      { kind: 'del', text: 'a' },
      { kind: 'del', text: 'b' },
      { kind: 'add', text: 'a' },
      { kind: 'add', text: 'B' },
    ]);
  });

  it('opens a second hunk of the same file with a gap instead of the path again', () => {
    const rows = diffRows([hunk('a', 'A'), hunk('z', 'Z')]);
    expect(rows.filter((row) => row.kind === 'path')).toHaveLength(1);
    expect(rows.filter((row) => row.kind === 'gap')).toHaveLength(1);
  });

  it('draws a create as added lines only (no removed side)', () => {
    const rows = diffRows([hunk(null, 'one\ntwo', 'new.py')]);
    expect(rows.some((row) => row.kind === 'del')).toBe(false);
    expect(rows.filter((row) => row.kind === 'add').map((row) => row.text)).toEqual(['one', 'two']);
  });

  it('treats a single trailing newline as a terminator, not an extra empty line', () => {
    expect(diffRows([hunk('a\n', 'a\nb\n')]).filter((row) => row.kind === 'add').map((row) => row.text))
      .toEqual(['a', 'b']);
  });
});

describe('intendedDiffs — what the arguments ask for, before the result', () => {
  it('reads an edit, an empty old_string, and the alias spellings', () => {
    expect(intendedDiffs({ name: 'edit', arguments: JSON.stringify({ file_path: 'a.txt', old_string: 'one', new_string: 'two' }) }))
      .toEqual([{ path: 'a.txt', oldText: 'one', newText: 'two' }]);
    // An empty old_string is a creation: nothing on the removed side.
    expect(intendedDiffs({ name: 'edit', arguments: JSON.stringify({ file_path: 'a.txt', old_string: '', new_string: 'new' }) }))
      .toEqual([{ path: 'a.txt', oldText: null, newText: 'new' }]);
    // The family names the same things differently; a call from the other schema is understood.
    expect(intendedDiffs({ name: 'edit', arguments: JSON.stringify({ path: 'a.txt', old_str: 'one', new_str: 'two' }) }))
      .toEqual([{ path: 'a.txt', oldText: 'one', newText: 'two' }]);
  });

  it('reads a whole-file write as added lines', () => {
    expect(intendedDiffs({ name: 'write', arguments: JSON.stringify({ file_path: 'a.txt', content: 'body' }) }))
      .toEqual([{ path: 'a.txt', oldText: null, newText: 'body' }]);
  });

  it('is null for anything that is not a file mutation, or a payload it cannot read', () => {
    expect(intendedDiffs({ name: 'bash', arguments: '{"command":"ls"}' })).toBeNull();
    expect(intendedDiffs({ name: 'edit', arguments: '{"file_path":"a.txt","old_string":"one"' })).toBeNull();
    expect(intendedDiffs({ name: 'write', arguments: '{"file_path":"a.txt"}' })).toBeNull();
  });
});

describe('DiffCard', () => {
  afterEach(() => cleanup());

  it('shows a single-hunk edit whole: the change and its context are not capped away', () => {
    // A path header + 3 lines of context on each side = 15 rows, inside the cap.
    const context = (n) => Array.from({ length: n }, (_, i) => `line ${i}`).join('\n');
    const oldText = `${context(4)}\nline 4`;
    const { container } = render(<DiffCard diffs={[hunk(oldText, oldText.replace('line 4', 'line 4 CHANGED'))]} />);
    expect(container.querySelector('.diffcard__expand')).toBeNull();
    expect([...container.querySelectorAll('.diffcard__line--add')].map((line) => line.textContent)).toContain('line 4 CHANGED');
  });

  it('shows every line of a short change, with its signs', () => {
    const { container } = render(<DiffCard diffs={[hunk('one', 'two')]} />);
    const lines = [...container.querySelectorAll('.diffcard__line')];
    expect(lines.map((line) => line.className.split('--')[1])).toEqual(['path', 'del', 'add']);
    expect(lines[1].textContent).toBe('one');
    expect(lines[2].textContent).toBe('two');
  });

  it('collapses the middle of a long change and expands it on demand', () => {
    const many = Array.from({ length: 40 }, (_, i) => `line ${i}`).join('\n');
    const { container } = render(<DiffCard diffs={[hunk(many, `${many}\nCHANGED`)]} />);
    const shown = () => container.querySelectorAll('.diffcard__line').length;
    // The path header is one of the capped body lines (the reference counts it the same way).
    expect(shown()).toBe(DIFF_MAX_LINES);

    fireEvent.click(screen.getByRole('button', { name: /more lines/ }));
    expect(shown()).toBe(82); // 1 path + 41 removed + 41 added, all of it
  });

  it('renders nothing for an empty change', () => {
    const { container } = render(<DiffCard diffs={[]} />);
    expect(container.querySelector('.diffcard')).toBeNull();
  });
});

describe('a tool row', () => {
  afterEach(() => cleanup());

  it('draws the applied change from the result metadata instead of the whole file', () => {
    const calls = [{ index: 0, call_id: 'call-1', name: 'edit', arguments: JSON.stringify({ file_path: 'app.py', old_string: 'line 20', new_string: 'line 20 CHANGED' }) }];
    const toolDiffs = new Map([['call-1', [hunk('line 19\nline 20', 'line 19\nline 20 CHANGED', 'app.py')]]]);
    const { container } = render(
      <MessageItem
        item={{ id: 'c', type: 'tool_calls', tool_calls: calls }}
        results={new Map([['call-1', 'The file app.py has been updated successfully.']])}
        toolDiffs={toolDiffs}
      />,
    );
    expect(container.querySelector('.diffcard')).not.toBeNull();
    expect(container.querySelector('.msg__args')).toBeNull();
    // The tool's own sentence is still there — the card replaces the *arguments*, not the result.
    expect(container.querySelector('.msg__body').textContent).toContain('has been updated successfully');
    expect(container.querySelector('.diffcard').textContent).toContain('line 20 CHANGED');
  });

  it('falls back to the arguments while the call is still running', () => {
    const calls = [{ index: 0, call_id: 'call-2', name: 'write', arguments: JSON.stringify({ file_path: 'new.py', content: 'print(1)' }) }];
    const { container } = render(<MessageItem item={{ id: 'c', type: 'tool_calls', tool_calls: calls }} results={null} />);
    expect(container.querySelector('.diffcard').textContent).toContain('print(1)');
    expect(container.querySelector('.msg__args')).toBeNull();
  });

  it('keeps the raw arguments for a call that changes no file', () => {
    const calls = [{ index: 0, call_id: 'call-3', name: 'bash', arguments: '{"command":"ls -la"}' }];
    const { container } = render(<MessageItem item={{ id: 'c', type: 'tool_calls', tool_calls: calls }} results={null} />);
    expect(container.querySelector('.diffcard')).toBeNull();
    expect(container.querySelector('.msg__args').textContent).toContain('ls -la');
  });
});
