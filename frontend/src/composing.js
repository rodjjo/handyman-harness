// The **composing** projection: what the model is writing *right now*.
//
// A tool call arrives as a stream of `ToolCall` deltas — a slice of the JSON arguments, and
// sometimes the call's id or name — because the model generates a large `write`/`edit`/`bash`
// payload token by token. Without this projection those tokens are invisible: they are not
// conversation rows (the assembled `ToolCalls` event is what the transcript records), so the
// operator saw nothing at all for the seconds (or minutes) a big file takes to generate.
//
// The session keeps one accumulating entry per call index, which the **composing view** renders
// verbatim and a "deep diving…" strip summarises. Each entry is dropped when its own
// `ToolResult` arrives — the command ran, so its composition is spent — and the backend holds
// the same buffer, so a reload or a session switch mid-composition is not blind.
//
// Pure functions on purpose: the folds below are the whole feature's logic, and they are
// tested directly (see `tests/Composing.test.jsx`).

/** How a call is labelled before its name has streamed in. */
function fallbackName(index) {
  return `tool #${index}`;
}

/** The label for one composing call: its tool name once known, else its index. */
export function composingName(call) {
  return call?.name || fallbackName(call?.index ?? 0);
}

/** The characters streamed for one composing call. */
export function callCharacters(call) {
  return (call?.arguments ?? '').length;
}

/** The characters streamed across every in-flight call (the "tokens spent" the UI shows). */
export function composingCharacters(calls) {
  return (calls ?? []).reduce((total, call) => total + callCharacters(call), 0);
}

/** Whether anything at all is being composed. */
export function isComposing(calls) {
  return (calls ?? []).length > 0;
}

/**
 * Fold one `ToolCall` delta into the list: upsert by index.
 *
 * A delta carries the id and the name only sometimes (typically the first one) and the
 * arguments only sometimes, so each field merges rather than replaces.
 */
export function upsertComposedCall(calls, event) {
  const list = calls ?? [];
  const index = event?.index ?? 0;
  const found = list.findIndex((call) => call.index === index);
  if (found < 0) {
    return [
      ...list,
      {
        index,
        call_id: event?.call_id ?? '',
        name: event?.name ?? null,
        arguments: event?.arguments ?? '',
      },
    ];
  }
  return list.map((call, i) =>
    i === found
      ? {
          ...call,
          call_id: event?.call_id ? event.call_id : call.call_id,
          name: event?.name ? event.name : call.name,
          arguments: (call.arguments ?? '') + (event?.arguments ?? ''),
        }
      : call,
  );
}

/**
 * Bind the authoritative ids/names from the assembled `ToolCalls` event.
 *
 * The argument deltas often carry no id (only the first delta does), and clearing is by
 * `call_id`, so the assembled event — which is authoritative — closes that gap. It also gives
 * every entry its final name even if only a delta knew it.
 */
export function bindComposedCalls(calls, event) {
  const list = calls ?? [];
  const assembled = event?.calls ?? event?.tool_calls ?? [];
  if (assembled.length === 0) return list;
  return list.map((call) => {
    const match = assembled.find((entry) => entry.index === call.index);
    if (!match) return call;
    return {
      ...call,
      call_id: match.call_id || call.call_id,
      name: match.name || call.name,
    };
  });
}

/** Drop the call whose tool just ran (per call, so parallel calls clear independently). */
export function settleComposedCall(calls, callId) {
  const list = calls ?? [];
  if (!callId) return list;
  return list.filter((call) => call.call_id !== callId);
}

/**
 * Whether the "deep diving…" strip should be showing.
 *
 * The rule the operator asked for: say something when the turn is spending tokens with **nothing to
 * read and nothing to watch**. The composing view (the calls being written, the checkpoint being
 * written) is drawn inline at the bottom of the conversation, so its two cases are no longer the
 * strip's business — a strip above a panel that already reads `write · 412 characters` would be the
 * same sentence twice.
 *
 * What is left is *silence*: the stream has produced nothing for `quietAfterMs` while the turn is
 * still open — the wait for the provider's first token, or for the next round while a tool runs.
 * Nothing announces that, which is why the component re-renders on a timer while a turn is in
 * flight.
 */
export function deepDiving({ sending, calls, lastActivity = 0, compaction = null, now = Date.now(), quietAfterMs = 1200 }) {
  // Not sending: never. A call being written or a compaction running: the composing view has it.
  if (!sending || composingCharacters(calls) > 0 || isCompacting(compaction)) {
    return { active: false, quiet: false };
  }
  const quiet = now - Number(lastActivity || 0) >= quietAfterMs;
  return { active: quiet, quiet };
}

// --- compaction: watching the harness compress its own context -------------------
//
// Stage 2 of compaction is a **model call**: the harness sends the span it wants to forget and
// asks for a checkpoint in return. For a large context that is tens of seconds of generation,
// during which the transcript stops moving and the context meter only drops at the very end —
// so the operator could not tell a working harness from a hung one.
//
// The backend streams that call, and these folds are the client half: the same shape as the
// composing buffer (accumulate, then clear when the work stops), except that nothing here is a
// tool call — it is display state for a pass the *harness* is running on itself, and it lives
// exactly as long as the pass does.

/** A fresh, empty compaction view. */
export function emptyCompaction() {
  return { active: false, text: '', thinking: '', pruned: 0 };
}

/** Fold a `CompactionStart`: a pass is running, and its checkpoint starts from nothing. */
export function startCompaction(previous) {
  // The Stage-1 prune events of this same pass arrive *just before* its start (the pruner runs
  // first), so the count carries over rather than being wiped here.
  return { active: true, text: '', thinking: '', pruned: previous?.pruned ?? 0 };
}

/** Fold a `CompactionProgress` fragment into the checkpoint being written. */
export function noteCompactionProgress(previous, text) {
  const base = previous ?? emptyCompaction();
  return { ...base, active: true, text: (base.text ?? '') + (text ?? '') };
}

/** Fold a `CompactionThinking` fragment (the summarizer deciding what to keep). */
export function noteCompactionThinking(previous, text) {
  const base = previous ?? emptyCompaction();
  return { ...base, active: true, thinking: (base.thinking ?? '') + (text ?? '') };
}

/** Fold a `CompactionPrune`: `count` tool results were truncated, so the pass did something. */
export function noteCompactionPruned(previous, count) {
  const base = previous ?? emptyCompaction();
  return { ...base, pruned: (base.pruned ?? 0) + (Number(count) || 0) };
}

/**
 * Fold a `CompactionEnd`: the pass is over, so the live view goes away with it.
 *
 * Keeping the finished checkpoint on screen was the wrong call: the strip above the composer kept
 * saying "compacting context…" (so "deep diving…" never came back), and the composing view kept a
 * panel for a pass that had already been committed. What is being written *now* is what both are
 * for; the committed checkpoint is a context node, not a live view.
 */
export function endCompaction() {
  return null;
}

/** The checkpoint characters written so far. */
export function compactionCharacters(compaction) {
  return (compaction?.text ?? '').length;
}

/** The reasoning characters written so far. */
export function compactionThinkingCharacters(compaction) {
  return (compaction?.thinking ?? '').length;
}

/** Whether the summarizer is currently reasoning rather than writing the checkpoint. */
export function isCompactionThinking(compaction) {
  return compactionThinkingCharacters(compaction) > 0 && compactionCharacters(compaction) === 0;
}

/** Whether a pass is running right now (the tab dot and the strip's headline). */
export function isCompacting(compaction) {
  return Boolean(compaction?.active);
}

/**
 * Whether there is anything at all to show for compaction: a running pass, a checkpoint still on
 * screen, or a Stage-1 prune that resolved the pressure without any model call.
 */
export function hasCompaction(compaction) {
  if (!compaction) return false;
  return Boolean(compaction.active) || compactionCharacters(compaction) > 0 || compactionThinkingCharacters(compaction) > 0 || (compaction.pruned ?? 0) > 0;
}
