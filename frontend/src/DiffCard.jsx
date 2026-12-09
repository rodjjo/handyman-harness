// The **diff card**: one file mutation, as the lines it changed.
//
// A `write`/`edit` used to be shown as its raw arguments — for `write` that is the entire file, and
// for `edit` the whole replaced text — so a reader had to hunt for what actually changed. The tool
// reports the **applied hunks** with a few lines of context as result metadata (the same shape the
// reference implementation uses), and this draws them: one block per hunk, the removed side then the
// added side, each line prefixed so the sign reads without relying on colour.
//
// Before the result lands — and for a mutation whose metadata was dropped (an oversized rewrite) —
// the card falls back to the change the *arguments* ask for, which is where a reader looks while the
// call is still running.
//
// A conversation row is a summary surface, so a long card collapses its middle; the reader expands
// it in place to see the whole change.

import { useState } from 'react';

/// Body lines the card shows before collapsing the middle.
///
/// The reference implementation caps its *chat* card at 8 and shows the full 16 in its details
/// panel. We have one surface for both, so the full default is the right one: a single-hunk edit
/// (a path header plus three lines of context on each side) is 15 rows, and capping at 8 would hide
/// the very line that changed.
export const DIFF_MAX_LINES = 16;

/// Split one side of a hunk into its content lines: a single trailing newline is a terminator, not
/// an extra empty line, and empty text is no lines at all.
function contentLines(text) {
  if (typeof text !== 'string' || text === '') return [];
  const body = text.endsWith('\n') ? text.slice(0, -1) : text;
  return body.split('\n');
}

/// Flatten hunks into the card's rows. A path header opens each file; a second hunk of the same file
/// opens with a `⋯` gap instead of repeating the path.
export function diffRows(diffs) {
  const rows = [];
  let previousPath;
  for (const hunk of diffs ?? []) {
    const path = hunk?.path ?? '';
    rows.push(path === previousPath ? { kind: 'gap', text: '⋯' } : { kind: 'path', text: path });
    previousPath = path;
    for (const line of contentLines(hunk?.oldText)) rows.push({ kind: 'del', text: line });
    for (const line of contentLines(hunk?.newText)) rows.push({ kind: 'add', text: line });
  }
  return rows;
}

/// The change a mutating call *asks* for, read from its arguments — the card a reader sees before
/// the result (or its metadata) arrives. `null` for every other tool.
///
/// The tool contract names the same thing differently across the family (`file_path`/`path`,
/// `content`/`file_text`, `old_string`/`old_str`), so the aliases a call may arrive with are
/// understood here exactly as the tools understand them.
export function intendedDiffs(call) {
  const name = call?.name;
  let args;
  try {
    args = typeof call?.arguments === 'string' ? JSON.parse(call.arguments || '{}') : call?.arguments;
  } catch {
    return null; // a half-written payload renders as its raw text, as it always did
  }
  if (!args || typeof args !== 'object') return null;
  const path = typeof args.file_path === 'string' ? args.file_path : typeof args.path === 'string' ? args.path : '';
  if (!path.trim()) return null;
  if (name === 'write') {
    const content = typeof args.content === 'string' ? args.content : args.file_text;
    return typeof content === 'string' ? [{ path, oldText: null, newText: content }] : null;
  }
  if (name === 'edit') {
    const oldText = typeof args.old_string === 'string' ? args.old_string : args.old_str;
    const newText = typeof args.new_string === 'string' ? args.new_string : args.new_str;
    if (typeof newText !== 'string') return null;
    return [{ path, oldText: typeof oldText === 'string' && oldText !== '' ? oldText : null, newText }];
  }
  if (name === 'str_replace_editor' && args.command === 'create') {
    const text = typeof args.file_text === 'string' ? args.file_text : args.content;
    return typeof text === 'string' ? [{ path, oldText: null, newText: text }] : null;
  }
  if (name === 'str_replace_editor' && args.command === 'str_replace') {
    const oldText = typeof args.old_str === 'string' ? args.old_str : args.old_string;
    const newText = typeof args.new_str === 'string' ? args.new_str : args.new_string;
    if (typeof newText !== 'string') return null;
    return [{ path, oldText: typeof oldText === 'string' && oldText !== '' ? oldText : null, newText }];
  }
  return null;
}

export default function DiffCard({ diffs, maxLines = DIFF_MAX_LINES }) {
  const [expanded, setExpanded] = useState(false);
  const rows = diffRows(diffs);
  if (rows.length === 0) return null;

  const hidden = rows.length - maxLines;
  const capped = hidden > 0 && !expanded;
  // Collapse the *middle*: the head shows what the change starts with, the tail what it ends with.
  const headLines = Math.ceil(maxLines / 2);
  const tailLines = maxLines - headLines;
  const head = capped ? rows.slice(0, headLines) : rows;
  const tail = capped ? rows.slice(rows.length - tailLines) : [];

  return (
    <div className="diffcard" aria-label="Applied change">
      {head.map((row, index) => (
        <div key={index} className={`diffcard__line diffcard__line--${row.kind}`}>{row.text}</div>
      ))}
      {capped && (
        <button
          type="button"
          className="diffcard__expand"
          onClick={() => setExpanded(true)}
          title="Show the whole change"
        >
          ⋯ {hidden} more line{hidden === 1 ? '' : 's'}
        </button>
      )}
      {tail.map((row, index) => (
        <div key={head.length + 1 + index} className={`diffcard__line diffcard__line--${row.kind}`}>{row.text}</div>
      ))}
    </div>
  );
}
