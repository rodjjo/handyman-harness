// Renders a single, already-flattened message row.
//
// The server (harness-core) drives the agent and pushes `SessionEvent`s over the
// websocket, which the app flattens into these rows so the view layer only ever
// deals with one shape. Each kind carries a `type` discriminant the renderer
// switches on — thinking vs. content is distinguished by `type`, exactly as the
// architecture requires (thinking is flagged separately).
//
// One row is one line of the conversation: the human's messages and the agent's reply and
// reasoning are prose, and everything mechanical is short. The injected context frames the
// engine writes for the model (the per-step temporal anchors, the runtime snapshots) are
// not shown at all — they are not conversation. The frames that *are* the operator's
// business (the workspace instructions and the system prompt) keep a one-line row with the
// numbers, and a **Details** button that opens the text the model was given. A tool call is
// one `read → ok` line with the arguments and the output folded underneath (the standalone
// result rows are folded in — and a parallel batch split into one item per call — by
// `conversationRows`, which is why `results` is handed in).
//
// The **prose** rows (user, assistant content, thinking) render as Markdown via
// `Markdown.jsx`, so a model's headings, lists, code blocks and tables are readable.
// The **tool** rows stay plain (`<pre>`), because their bodies are JSON arguments and
// command output where Markdown would mangle the exact characters that matter; and
// **every** tool body — a result or the arguments a call carried — goes through
// `ToolBody`, which shows a window of it with one button for the rest, because any of
// them can be a whole file, a whole grep or a whole page.
//
// Prose bubbles have **no fill until the pointer is over the row** (see App.css):
// the text is always readable, and the bubble chrome is a hover affordance, so a long
// conversation reads as plain prose.
//
// Thinking, tool calls and tool results are all **collapsible** (`<details>`, closed by
// default), so the bulky, mostly-mechanical parts of a turn can be hidden. While a
// thinking phase is still streaming, its collapsed row previews the newest characters
// of the reasoning: short text sits at the left of the free space and, once it no
// longer fits, the line is clipped from the left so the tail (newest text) stays
// visible.
//
// This module is the **dispatcher**: it maps a row's `type` (and the two special cases
// decoded from a user row, the job notice and the injected context) to the renderer that
// draws it. Each kind's renderer lives in `./rows/`, together with the pieces they share
// (the caret, the copy affordance, the note bodies). The row-class helper and the memo
// comparator stay here, because both are the list's contract with a row, not a kind's
// business.
//
// Dispatch hands each renderer only primitives (the resolved `className`, the row's text,
// the stream flag) and references the row already owns (`images`, `tool_calls`, the two
// lookup tables) — never a freshly built object or function. The memo below compares the
// row's own props, and the renderers are not memoized on anything the dispatcher builds, so
// the split adds no prop identity that would re-render a row per streamed delta.

import { memo } from 'react';
import { isInjectedContext, jobNotice } from './rows.js';
import ContentRow from './rows/ContentRow.jsx';
import ErrorRow from './rows/ErrorRow.jsx';
import InstructionsRow from './rows/InstructionsRow.jsx';
import JobNoticeRow from './rows/JobNoticeRow.jsx';
import StoppedRow from './rows/StoppedRow.jsx';
import SystemPromptRow from './rows/SystemPromptRow.jsx';
import ThinkingRow from './rows/ThinkingRow.jsx';
import ToolCallsRow from './rows/ToolCallsRow.jsx';
import ToolResultRow from './rows/ToolResultRow.jsx';
import UserRow from './rows/UserRow.jsx';

// The named exports this module published before the split stay published: the renderers own the
// code now, but `MessageItem.jsx` is still the module callers import.
export { TurnActions } from './rows/TurnActions.jsx';
export { toolCallsText } from './rows/ToolCallsRow.jsx';
export { TOOL_BODY_MAX_LINES, TOOL_BODY_MAX_CHARS } from './lineWindow.js';

function MessageItem({ item, active = false, rowClass = '', results = null, toolDiffs = null, sessionId = '' }) {
  // `rowClass` carries the alternate-turn styling `MessageList` computes for the row.
  const cls = (kind) => `msg ${kind}${rowClass ? ` ${rowClass}` : ''}`;
  const notice = item.type === 'user' ? jobNotice(item.text) : null;
  const injected = item.type === 'user' && !notice && isInjectedContext(item.text);

  if (notice) {
    return <JobNoticeRow className={cls('msg--job')} notice={notice} text={item.text} />;
  }

  if (injected) {
    // The engine's own context frames (the per-step temporal anchor, the runtime snapshots) are
    // debugging information for the model, not conversation: they get no row at all.
    // `conversationRows` drops them before this runs; returning `null` here is the backstop for a
    // caller that bypasses the projection.
    return null;
  }

  switch (item.type) {
    case 'instructions':
      return <InstructionsRow className={cls('msg--instructions')} text={item.text} />;
    case 'system_prompt':
      return <SystemPromptRow className={cls('msg--system-prompt')} text={item.text} />;
    case 'user':
      return <UserRow className={cls('msg--user')} sessionId={sessionId} text={item.text} images={item.images} />;
    case 'thinking':
      return <ThinkingRow className={cls('msg--thinking')} text={item.text} active={active} />;
    case 'content':
      return <ContentRow className={cls('msg--assistant')} text={item.text} />;
    case 'tool_calls':
      return (
        <ToolCallsRow
          className={cls('msg--assistant-row')}
          toolCalls={item.tool_calls}
          results={results}
          toolDiffs={toolDiffs}
          sessionId={sessionId}
        />
      );
    case 'tool_result':
      return <ToolResultRow className={cls('msg--assistant-row')} callId={item.call_id} content={item.content} sessionId={sessionId} />;
    case 'stopped':
      return <StoppedRow className={cls('msg--stopped')} />;
    case 'error':
      return <ErrorRow className={cls('msg--error')} text={item.text} />;
    default:
      return null;
  }
}

/// Whether two renders of one row would produce the same output.
///
/// The row object itself is stable for every row a change does not touch (a streamed delta folds
/// the *last* row; an older page prepends *new* rows beside the existing ones), and the primitives
/// are primitives.
///
/// The two lookup tables are the trap. `MessageList` rebuilds them for the whole transcript
/// whenever the row list changes — every streamed token — so comparing their identity would
/// re-render **every row of the conversation per token**, each parsing its markdown again: a long
/// conversation got slower the longer it was, which is exactly the report. What a row actually
/// reads is its *own* calls' entries, so that is what is compared: a row whose call has no result
/// yet stays untouched when some other call's result lands, and a row without calls ignores the
/// tables entirely.
export function areRowPropsEqual(prev, next) {
  if (
    prev.item !== next.item
    || prev.active !== next.active
    || prev.sessionId !== next.sessionId
    || prev.rowClass !== next.rowClass
  ) {
    return false;
  }
  const calls = next.item?.tool_calls;
  if (!Array.isArray(calls) || calls.length === 0) return true;
  return calls.every((call) => (
    prev.results?.get(call.call_id) === next.results?.get(call.call_id)
    && prev.toolDiffs?.get(call.call_id) === next.toolDiffs?.get(call.call_id)
  ));
}

// Memoized on the row's *own* data (see `areRowPropsEqual`): while a reply streams, only the last
// row changes; while the composer re-renders, and while an older page lands, none of the rows on
// screen change at all.
export default memo(MessageItem, areRowPropsEqual);
