// The **composing** view: the tokens the model is writing with nothing to read yet, drawn at the
// bottom of the conversation.
//
// A tool call arrives as argument deltas — the JSON body of a `write`, the command of a `bash`, the
// patch of an `edit` — and while those stream there is otherwise nothing to see: they are not
// conversation rows, so the operator used to wait in silence while thousands of tokens were spent.
// There used to be a **Composing tab** for watching that; it is inline now, in the position the
// next row will land, so nobody has to switch views to see what is happening.
//
// **Compaction is the same kind of wait.** To shrink its own context the harness makes a model
// call: it sends the span it wants to forget and asks for a checkpoint back. On a large context
// that is tens of seconds of generation, so this view shows that call too — the reasoning while the
// summarizer decides what to keep, then the checkpoint itself as it is written.
//
// Each in-flight call gets one panel: its tool name, the characters streamed so far, and the
// argument text **verbatim**, because that is literally every token the server has produced for
// it (possibly still-incomplete JSON — the point is the token stream, not a parsed document).
// The panel auto-scrolls as it grows. When the call runs, its panel disappears: the backend
// clears the same buffer per call, so this view and a reload agree — and with nothing to show it
// renders **nothing at all**, so the composer never moves for an idle session.

import { useEffect, useRef } from 'react';
import { useFoldRail } from './FoldRail.jsx';
import { Caret } from './rows/Caret.jsx';
import { streamTail } from './streamTail.js';
import {
  callCharacters,
  compactionCharacters,
  compactionThinkingCharacters,
  composingName,
  hasCompaction,
} from './composing.js';

/** A streaming text block that keeps its newest characters in view. */
function StreamedText({ text, label, className = 'composing__body' }) {
  const body = useRef(null);

  // Keep the newest characters in view: the tail is the interesting end of a growing payload.
  useEffect(() => {
    const node = body.current;
    if (node) node.scrollTop = node.scrollHeight;
  }, [text]);

  return (
    <pre className={className} ref={body} aria-label={label}>
      {text || ''}
    </pre>
  );
}

/**
 * One tool call being written — **folded**, like every other long thing in the conversation.
 *
 * Folded it is one summary line carrying the tool's name, how much has streamed, and the newest
 * characters of the arguments themselves (the same one-line preview the thinking row shows, see
 * `streamTail` and `.fold-tail`), so the operator watches the call without giving it a box the
 * height of the screen. Opening it shows the argument text verbatim, which is where it started.
 */
function ComposingCall({ call }) {
  const characters = callCharacters(call);
  const fold = useFoldRail('Collapse the call being written');
  return (
    <details className="composing__call foldable" onToggle={fold.onToggle}>
      <summary className="msg__summary composing__summary">
        <Caret />
        <span className="composing__name">{composingName(call)}</span>
        <span className="composing__count">
          {characters.toLocaleString()} character{characters === 1 ? '' : 's'}
        </span>
        {call.arguments ? (
          <span className="composing__tail fold-tail" aria-label="Current arguments">
            {streamTail(call.arguments)}
          </span>
        ) : null}
      </summary>
      {fold.rail}
      <StreamedText text={call.arguments} label={`${composingName(call)} arguments being written`} />
    </details>
  );
}

/**
 * A provider the harness could not reach, and the wait before it tries again.
 *
 * The one wait in this view that spends **no** tokens: the request failed at the transport and the
 * harness is following its retry schedule (5 s, 10 s, 20 s, then a minute each time, for ever). It is
 * drawn with the composing buffer — where the operator looks while a turn produces nothing — because
 * the alternative was a turn that looked frozen for minutes, which is exactly what an unreachable
 * provider used to be.
 */
function RetryWait({ retry }) {
  const seconds = Math.round((retry.delayMs ?? 0) / 1000);
  return (
    <article className="composing__call composing__call--retry">
      <header className="composing__head">
        <span className="composing__name">provider connection</span>
        <span className="composing__count">
          retrying in {seconds}s · attempt {retry.attempt}
        </span>
      </header>
      <p className="composing__note">{retry.error}</p>
    </article>
  );
}

/**
 * The compaction pass the harness is running on its own context.
 *
 * Two phases, in the order the model produces them: the reasoning (which can be long, and is
 * what makes a reasoning model's compaction look frozen) and the checkpoint. Either may be
 * absent — a non-reasoning model writes only the checkpoint, and a pass resolved by Stage-1
 * pruning has neither and only reports what it truncated.
 */
function CompactionCall({ compaction }) {
  const characters = compactionCharacters(compaction);
  const thinking = compactionThinkingCharacters(compaction);
  const pruned = compaction.pruned ?? 0;
  const phase = compaction.active ? (characters > 0 ? 'writing the checkpoint' : 'deciding what to keep') : 'checkpoint committed';
  const fold = useFoldRail('Collapse the context compaction');
  // The tail previews whatever the summarizer is writing *now*: the checkpoint once it has one, and
  // its reasoning before that. A finished pass has nothing to preview — the phase line says what
  // happened, and opening the fold shows the checkpoint itself.
  const writing = characters > 0 ? compaction.text : compaction.thinking;

  return (
    <details
      className={`composing__call composing__call--compaction${compaction.active ? ' composing__call--live' : ''} foldable`}
      onToggle={fold.onToggle}
    >
      <summary className="msg__summary composing__summary">
        <Caret />
        <span className="composing__name">context compaction</span>
        <span className="composing__count">
          {phase}
          {characters > 0 ? ` · ${characters.toLocaleString()} character${characters === 1 ? '' : 's'}` : ''}
          {pruned > 0 ? ` · ${pruned} tool result${pruned === 1 ? '' : 's'} pruned` : ''}
        </span>
        {compaction.active && writing ? (
          <span
            className="composing__tail fold-tail"
            aria-label={characters > 0 ? 'Current checkpoint' : 'Current compaction reasoning'}
          >
            {streamTail(writing)}
          </span>
        ) : null}
      </summary>
      {fold.rail}
      {thinking > 0 && (
        <>
          <p className="composing__note">
            What the summarizer is keeping and dropping — not the checkpoint itself.
          </p>
          <StreamedText
            text={compaction.thinking}
            label="compaction reasoning being written"
            className="composing__body composing__body--thinking"
          />
        </>
      )}
      {characters > 0 && <StreamedText text={compaction.text} label="context checkpoint being written" />}
      {characters === 0 && thinking === 0 && (
        <p className="composing__note">
          {compaction.active
            ? 'The summarizer has not written anything yet — it is reading the span it was asked to compress.'
            : 'No checkpoint text was needed: pruning oversized tool results brought the context back under the limit.'}
        </p>
      )}
    </details>
  );
}

export default function ComposingPanel({ composing = [], sending = false, compaction = null, retry = null }) {
  const calls = composing ?? [];
  const compacting = hasCompaction(compaction);
  // Nothing to watch: no placeholder, no header — the view owns no space at all.
  if (calls.length === 0 && !compacting && !retry) return null;
  return (
    <section className="chat__composing" aria-label="Composing" role="status" aria-live="polite">
      {/* `sending` is not part of the decision to render — it only says whether the panels are
          still growing (the count line's tone), which is the same information the strip carries
          when there is nothing here. */}
      <div className={`composing__calls${sending ? ' composing__calls--live' : ''}`}>
        {retry && <RetryWait retry={retry} />}
        {compacting && <CompactionCall compaction={compaction} />}
        {calls.map((call) => (
          <ComposingCall key={call.index} call={call} />
        ))}
      </div>
    </section>
  );
}
