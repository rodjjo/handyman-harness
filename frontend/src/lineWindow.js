// The **line window**: the beginning and the end of a long body, and how much of it is hidden.
//
// A conversation row is a summary surface. A tool answers with a whole file — hundreds or thousands
// of numbered lines — or a whole grep, or a whole diff, and pouring all of it into the card buries
// the rest of the turn (and re-parses/re-lays out all of it while the reader scrolls past). So the
// card shows a few lines from the top and a few from the bottom, with a button that expands the body
// in place, exactly as the diff card does for a long change (`DiffCard.jsx`).
//
// A *diff* can collapse its middle because the interesting lines are the changed ones; a file read
// has no such anchor, so the head and the tail are what a reader wants to see: what the file starts
// with, and how it ends.

/// How many lines of **any** tool body a conversation row shows before collapsing the middle.
///
/// A row is a summary surface inside the message flow, which has to stay scannable across many
/// calls: half the diff card's own budget, and the same number for a file read, a grep, a terminal's
/// output and a call's arguments — one shape for "this row is long".
export const TOOL_BODY_MAX_LINES = 8;

/// How many characters of a body that is **wide** rather than tall the row shows.
///
/// A line window cannot shorten a single line, and a tool body is often exactly that: a call's
/// arguments (one JSON line, and a `write`'s arguments are the file), a minified result, a long
/// single-line diagnostic. Past this many characters the middle is dropped by characters instead.
export const TOOL_BODY_MAX_CHARS = 4000;

/// Split a body into its lines: a single trailing newline is a terminator, not an extra empty line,
/// and empty text is no lines at all (the same rule `DiffCard` uses for a hunk's sides).
export function bodyLines(text) {
  if (typeof text !== 'string' || text === '') return [];
  const body = text.endsWith('\n') ? text.slice(0, -1) : text;
  return body.split('\n');
}

/// The head and tail of `text`, at most `maxLines` lines between them.
///
/// Returns `{ head, tail, hidden }`: `hidden` is `0` when the whole body fits (and `tail` is then
/// empty, with everything in `head`), so a caller can render the plain body without asking whether
/// it was truncated.
export function lineWindow(text, maxLines) {
  const lines = bodyLines(text);
  const hidden = lines.length - maxLines;
  if (hidden <= 0) return { head: lines, tail: [], hidden: 0 };
  // The head gets the odd line: a file's opening line (a `package`, a `use`, a shebang) says more
  // about what it is than its last one does.
  const headLines = Math.ceil(maxLines / 2);
  const tailLines = maxLines - headLines;
  return {
    head: lines.slice(0, headLines),
    tail: lines.slice(lines.length - tailLines),
    hidden,
  };
}

/// The head and tail of any tool body, and what is hidden between them.
///
/// The **one** window every card uses (`ToolBody`): by lines when the body is tall, by characters
/// when it is wide (a line window would not shorten it at all). Returns strings — `head`, `tail` and
/// `hidden` with the `unit` the count is in — and `hidden: 0` when the whole body fits, so a caller
/// renders it unchanged without asking.
export function bodyWindow(text, { maxLines = TOOL_BODY_MAX_LINES, maxChars = TOOL_BODY_MAX_CHARS } = {}) {
  const lines = bodyLines(text);
  if (lines.length > maxLines) {
    const { head, tail, hidden } = lineWindow(text, maxLines);
    return { head: head.join('\n'), tail: tail.join('\n'), hidden, unit: 'lines' };
  }
  // Counted in code points, so a slice never splits a character in half.
  const characters = Array.from(text ?? '');
  if (characters.length > maxChars) {
    const half = Math.floor(maxChars / 2);
    return {
      head: characters.slice(0, half).join(''),
      tail: characters.slice(characters.length - half).join(''),
      hidden: characters.length - maxChars,
      unit: 'characters',
    };
  }
  return { head: text ?? '', tail: '', hidden: 0, unit: 'lines' };
}
