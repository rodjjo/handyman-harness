// The one-line preview a **folded** streaming block shows next to its label.
//
// Folded, a block is a single summary line — that is what makes a long reasoning phase, a wall of
// tool arguments or a checkpoint being written cost one line of the transcript. But the block that
// is still *being written* is the one thing on screen worth watching, so the newest characters ride
// that line: flattened to a single line and clipped on the left (the CSS does the clipping — see
// `.fold-tail`), which reads "…end of what it is writing". Long enough to recognise the current
// line, short enough never to dominate the row.
//
// Shared by the thinking row, the composing view and the compaction view, so "still writing" looks
// the same wherever it happens.

/// How many trailing characters a folded streaming row previews.
export const STREAM_TAIL_CHARS = 120;

/// The tail of `text`, flattened to one line: the newest characters of a stream.
export function streamTail(text, limit = STREAM_TAIL_CHARS) {
  const flat = (text || '').replace(/\s+/g, ' ').trim();
  return flat.length <= limit ? flat : `…${flat.slice(-limit)}`;
}
