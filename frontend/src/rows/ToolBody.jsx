import { useState } from 'react';
import { bodyWindow } from '../lineWindow.js';

/// One **tool body** — a result, or the arguments a call carried — windowed to what a conversation
/// row can show, with one button that expands it in place.
///
/// Every tool body goes through here, because any of them can be enormous: a file read, a grep, a
/// terminal's output, a diff, a fetched page, and the arguments of a `write` (which *are* the file).
/// The window is the diff card's own shape and its own button, so "this row is too long, show me the
/// rest" reads identically wherever it appears, and the whole body is still one click away — no text
/// is ever dropped, only folded.
///
/// `lineClassName` is the class of each body block, so a call's arguments keep looking like
/// arguments and a result like a result.
export default function ToolBody({ content, label = 'Result', lineClassName = 'msg__body' }) {
  const [expanded, setExpanded] = useState(false);
  const window = bodyWindow(content);
  // A body that fits, and a body the reader has expanded, are the same thing: one block.
  if (window.hidden === 0 || expanded) {
    return <pre className={lineClassName}>{content}</pre>;
  }
  const noun = window.unit === 'characters'
    ? (window.hidden === 1 ? 'character' : 'characters')
    : (window.hidden === 1 ? 'line' : 'lines');
  return (
    <div className="filebody" aria-label={label}>
      <pre className={`${lineClassName} filebody__lines`}>{window.head}</pre>
      <button
        type="button"
        className="diffcard__expand filebody__expand"
        onClick={() => setExpanded(true)}
        title="Show it all"
      >
        ⋯ {window.hidden} more {noun}
      </button>
      <pre className={`${lineClassName} filebody__lines`}>{window.tail}</pre>
    </div>
  );
}
