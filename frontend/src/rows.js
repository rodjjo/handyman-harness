// Pure helpers for folding the backend's live event stream into the visible
// conversation rows the browser renders.
//
// This mirrors the backend's own folding in `harness_httpd::Session::apply_event`
// exactly. The backend is the single source of truth for the rows; a reloading
// page (or one opened in another tab) seeds from the `init` snapshot's rows and
// then folds only the *live* events that follow, so no row is applied twice.

let uidCounter = 0;
const uid = () => `${Date.now().toString(36)}-${(uidCounter += 1).toString(36)}`;

// The context engine injects internal **user** nodes into the transcript while it
// prepares a turn: a temporal anchor per step ("Time sampled while preparing turn…")
// and the runtime-telemetry snapshots. They are context *for the model*, not
// conversation, so the chat never renders them — while the API and the persisted rows
// keep them untouched (the harness still sends them to the agent).
const INJECTED_CONTEXT_PATTERNS = [
  /^Time sampled while preparing turn\b/,
  /^## Dynamic Runtime Context \(snapshot\)/,
  /^Current runtime context: none\. Earlier runtime-context snapshots no longer apply\.$/,
];

// The source files named inside a workspace-instruction frame, in the order they
// appear: the baseline lists `Instructions from: X` per file, a delta names one in
// its header (`Additional`/`Updated instructions from: X`, `Instructions removed: X`).
// Used only for the row's summary label.
export function instructionSources(text) {
  const found = [];
  // Case-insensitive: the baseline says "Instructions from:", a delta says
  // "Additional instructions from:" / "Updated instructions from:", and a removal
  // says "Instructions removed:".
  const pattern = /^(?:Additional |Updated )?instructions (?:from|removed): (.+)$/gim;
  let match;
  while ((match = pattern.exec(text ?? '')) !== null) {
    const source = match[1].trim();
    if (source && !found.includes(source)) found.push(source);
  }
  return found;
}

// Whether a row is one of those engine-injected context messages.
export function isInjectedContext(text) {
  const flat = (text ?? '').trimStart();
  return INJECTED_CONTEXT_PATTERNS.some((pattern) => pattern.test(flat));
}

// The rows the conversation shows: the backend's rows minus the injected context.
// Used when seeding from the websocket `init` snapshot, which (after a restore) is
// built from the transcript and therefore carries them.
export function visibleRows(rows) {
  return (rows ?? []).filter((row) => !(row && row.type === 'user' && isInjectedContext(row.text)));
}

// --- the conversation projection ------------------------------------------
//
// The panel renders one **conversation**: turns, replies and one line per side effect. The
// store keeps every row the backend has (including the frames the engine injected for the
// model); these helpers are the pure-data part of turning that list into what a reader sees.

/// The background-job notice the harness injects as a user turn when a job settles
/// (`background job bash-1 (bash: make) finished [status: completed, exit 0]. Read its
/// output with job_output.`), decoded into its job id and status. `null` for an ordinary
/// user message.
///
/// The conversation view renders the notice as one short line instead of a user bubble:
/// the operator never wrote it, and its body is a machine-readable envelope.
export function jobNotice(text) {
  const match = /^background job (\S+) \(([^)]*)\) finished (.+?)\. Read its output with job_output\.?\s*$/.exec((text ?? '').trim());
  return match ? { job_id: match[1], status: match[3] } : null;
}

/// The job id a `bash` tool result reports as scheduled (`started background job bash-1`),
/// or `null` when the command did not start one.
export function scheduledJob(content) {
  const match = /^started background job (\S+)/.exec((content ?? '').trim());
  return match ? match[1] : null;
}

/// Whether a tool result is a failure.
///
/// The harness surfaces tool failures as *content* (so the model can read them and
/// recover), which means the row looks like any other result: the error prefix is the
/// only signal. Both the handler-error envelope and the structural one are recognised,
/// plus a non-zero shell exit and a failed background job.
export function resultFailed(content) {
  const text = (content ?? '').trim();
  return (
    /^Error running tool\b/.test(text) ||
    /^tool error:/.test(text) ||
    /\[exit code: [1-9]/.test(text) ||
    /\[status: failed\b/.test(text)
  );
}

/// The result content of every tool call, keyed by `call_id` (the last one wins).
///
/// The conversation view pairs each call with its result, so a tool row can say
/// `read → ok` and fold the output under it instead of showing two rows.
export function toolResultsById(rows) {
  const results = new Map();
  for (const row of rows ?? []) {
    if (row && row.type === 'tool_result' && row.call_id) results.set(row.call_id, row.content ?? '');
  }
  return results;
}

/// The **applied change** a file-mutating tool reported, keyed by `call_id` (the last one wins).
///
/// It is the tool result's presentation metadata — the hunks a `write`/`edit` applied, with a few
/// lines of context — so the conversation can draw a diff card instead of the whole file. The
/// engine persists it with the result, so a reload draws the same card the live stream did.
export function toolDiffsById(rows) {
  const diffs = new Map();
  for (const row of rows ?? []) {
    if (row && row.type === 'tool_result' && row.call_id) {
      const hunks = row.meta?.diffs;
      if (Array.isArray(hunks) && hunks.length > 0) diffs.set(row.call_id, hunks);
    }
  }
  return diffs;
}

/// One row's contribution to the conversation, as the reader sees it.
///
/// A **tool batch is split**: several calls in one assistant message are several items on screen —
/// each with its own hover region, its own fold and its own copy button — because that is what the
/// reader asks of an item. Reported: *"we have a copy button that is trying to copy the turn. The
/// copy button is not suppose to be per turn, it is suppose to be per item, we also have a mouse
/// over effect on the turn, it is also supposed to be per item."* A batch drawn as one item is the
/// one place the transcript grouped what the operator reads as separate lines, and its copy button
/// wrote every call of the turn (`read {…}\nread {…}\nbash {…}`) where the item says one thing.
///
/// The split rows are **cached per parent row object** (`WeakMap`), not rebuilt per call: a row
/// whose data a change did not touch keeps its object identity, and `MessageItem`'s memo
/// (`areRowPropsEqual`) compares row identity — fresh objects per token would re-render (and
/// re-parse the markdown of) every row of every batch on each streamed delta, which is the
/// expensive thing that memo exists to prevent.
const splitItems = new WeakMap();

function itemsOf(row) {
  if (!row || row.type !== 'tool_calls') return [row];
  const calls = row.tool_calls ?? [];
  if (calls.length <= 1) return [row];
  const cached = splitItems.get(row);
  if (cached && cached.length === calls.length) return cached;
  const split = calls.map((call, index) => ({ ...row, id: `${row.id}#${index}`, tool_calls: [call] }));
  splitItems.set(row, split);
  return split;
}

/// The rows the **conversation** tab renders: the same list, minus the two kinds of row a
/// reader does not need.
///
/// 1. The engine's **injected context frames** — the per-step temporal anchor and the
///    runtime snapshots. They are debugging information for the model, not conversation:
///    the conversation says nothing about them, and the API's row list is where they stay
///    available. (The *workspace instructions* are different: the conversation names the
///    files they were injected from, because the rules are the operator's business, and
///    their text is one **Details** click away.)
/// 2. The standalone `tool_result` rows whose call row is present: their content is folded
///    into the call row's summary (`read → ok`) and its fold.
///
/// A result with no matching call row — history restored from an older shape, or a
/// result whose calls were compacted away — is kept, so nothing silently disappears.
export function conversationRows(rows) {
  const callIds = new Set(
    (rows ?? []).filter((row) => row && row.type === 'tool_calls').flatMap((row) => (row.tool_calls ?? []).map((call) => call.call_id)),
  );
  return (rows ?? []).flatMap((row) => {
    if (!row) return [];
    if (row.type === 'user' && isInjectedContext(row.text)) return [];
    if (row.type === 'tool_result' && callIds.has(row.call_id)) return [];
    return itemsOf(row);
  });
}

// How many *messages* the conversation holds: what the human sent and what the
// agent replied. A row is not a message — a thinking phase, the tool calls and
// their results, and the stopped/error notices are parts of a turn, so counting
// rows reported "3 messages" for one message sent and one reply received. Injected
// context is never a message either, and neither is a background-job notice: the
// harness writes those, the operator did not.
export function conversationMessageCount(rows) {
  return visibleRows(rows).filter(
    (row) => row && (row.type === 'user' || row.type === 'content') && !jobNotice(row.text),
  ).length;
}

// Fold a single live event into the current row list (returning a new list).
//
// Thinking/Content deltas fold into the current row of that type (so a fast
// delta stream never fragments the view into one row per token), and every
// other event appends one row:
//   - UserMessage            -> a `user` row
//   - AttributedGoalMessage  -> a `user` row (the goal continuation the engine injected)
//   - ToolCalls              -> a `tool_calls` row
//   - ToolResult             -> a `tool_result` row
//   - Error                  -> an `error` row  (text comes in as `message`)
//   - Stopped                -> a `stopped` row
// The partial `ToolCall` fragment, the turn boundaries and the metadata events
// (pressure, usage, compaction, goals) add no row.
export function applyEvent(items, event) {
  if (!event || typeof event.type !== 'string') return items;
  switch (event.type) {
    case 'UserMessage':
      // The engine's own context injections arrive as rows like any other user turn — the API's
      // row list keeps them — but the conversation never draws them, and
      // `visibleRows`/`conversationMessageCount` leave them out of the message count because the
      // human never sent them.
      // A user message may carry images (vision input): they ride on the row so the bubble can
      // render them, and so a reload rebuilds the same view from the server's snapshot.
      return [...items, { id: uid(), type: 'user', text: event.text, images: event.images ?? [] }];
    case 'SystemPrompt':
      // The prompt a turn's requests carry, (re)injected because the envelope changed. It is
      // never part of the transcript, so this row is the only trace the conversation has of
      // it: the row says it was injected and how big it is, and its **Details** button opens
      // the text.
      return [...items, { id: uid(), type: 'system_prompt', text: event.text }];
    case 'Instructions':
      // A workspace-instruction frame (`AGENTS.md` and its set/update/remove
      // deltas). It is injected *into the model's context*, so the conversation
      // shows its own row — the user can see when the rules arrived and read them —
      // rather than a user bubble the human never wrote.
      return [...items, { id: uid(), type: 'instructions', text: event.text }];
    case 'AttributedGoalMessage': {
      // The engine injects a goal continuation as a user turn and folds it into a
      // `user` row. A live client must do the same, otherwise the injected turn
      // only shows up after a reload.
      const msg = event.msg ?? event;
      return [...items, { id: uid(), type: 'user', text: msg.text, goal_id: msg.goal_id }];
    }
    case 'Thinking': {
      // Fold `Thinking` deltas into the current *Thinking…* row instead of
      // spawning a fresh row per token (one per token bug).
      const last = items[items.length - 1];
      if (last && last.type === 'thinking') {
        return [...items.slice(0, -1), { ...last, text: last.text + event.text }];
      }
      return [...items, { id: uid(), type: 'thinking', text: event.text }];
    }
    case 'Content': {
      const last = items[items.length - 1];
      if (last && last.type === 'content') {
        return [...items.slice(0, -1), { ...last, text: last.text + event.text }];
      }
      return [...items, { id: uid(), type: 'content', text: event.text }];
    }
    case 'ToolCall':
      return items; // superseded by the authoritative ToolCalls event
    case 'ToolCalls': {
      // The *live* event carries the assembled calls as `calls`; the persisted
      // snapshot row (`MessageRow::ToolCalls`) calls the field `tool_calls`.
      // Accept either, so the live fold renders the same row the refresh shows.
      const calls = event.tool_calls ?? event.calls ?? [];
      return [...items, { id: uid(), type: 'tool_calls', tool_calls: calls }];
    }
    case 'ToolResult':
      // `meta` is the tool's presentation metadata (the applied diff of an `edit`, say): the row
      // keeps it so the conversation draws the card.
      return [...items, { id: uid(), type: 'tool_result', call_id: event.call_id, content: event.content, ...(event.meta ? { meta: event.meta } : {}) }];
    case 'Error':
      // The backend serialises this event as `{ type: "Error", message: … }`, so
      // the payload carries the text under `message`. Reading `message` (not
      // `text`) is what keeps the error bubble populated.
      return [...items, { id: uid(), type: 'error', text: event.message }];
    case 'Stopped':
      // A turn the user stopped: append a row the frontend labels "Stopped".
      return [...items, { id: uid(), type: 'stopped' }];
    case 'TurnComplete':
    default:
      return items;
  }
}

/// Drop the trailing streaming rows of an attempt that is being **retried**.
///
/// A provider whose body stopped mid-answer never finished that reply, so the `content` and
/// `thinking` rows it had streamed so far are not this turn's answer. The backend drops its own
/// copy at the same moment (`SessionEvent::ProviderRetry` with `discard_partial`), so the live view
/// and a reloaded snapshot agree; the next attempt starts with a clean slate.
export function discardPartialAttempt(items) {
  let end = items.length;
  while (end > 0) {
    const type = items[end - 1]?.type;
    if (type !== 'content' && type !== 'thinking') break;
    end -= 1;
  }
  return end === items.length ? items : items.slice(0, end);
}

export { uid };
