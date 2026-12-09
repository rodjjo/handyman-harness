// The **deep diving…** strip: feedback for a turn that has gone quiet.
//
// The tokens being spent on a call or on a checkpoint have their own view, inline at the bottom of
// the conversation (`ComposingPanel`), so this strip is down to the one case with nothing to show:
// the turn is open and the provider has sent nothing for a moment — the wait for the first token,
// or for the next round while a tool runs. That is the state that looks like a hung harness, so the
// strip animates here rather than staying silent.
//
// It is deliberately narrow: while prose or reasoning is streaming there is feedback already, and
// while a call is being written the composing view *is* the feedback. `deepDiving` in `composing.js`
// owns the rule; the component re-renders on a timer only while a turn is in flight, because
// silence is not an event.

import { useEffect, useState } from 'react';
import { deepDiving } from './composing.js';

/** How often to re-check the silence while a turn is in flight (ms). */
const TICK_MS = 400;

export default function DeepDiving({ sending = false, composing = [], compaction = null, lastActivity = 0 }) {
  // The strip's second trigger is *silence*, which no event announces — so while a turn is in
  // flight, re-render on a timer to notice it. The interval only exists during a turn.
  const [, setTick] = useState(0);
  useEffect(() => {
    if (!sending) return undefined;
    const id = setInterval(() => setTick((n) => n + 1), TICK_MS);
    return () => clearInterval(id);
  }, [sending]);

  const state = deepDiving({ sending, calls: composing, compaction, lastActivity });
  if (!state.active) return null;

  return (
    <div className="chat__deep-diving" role="status" aria-live="polite">
      <span className="chat__deep-diving-dots" aria-hidden="true">
        <i />
        <i />
        <i />
      </span>
      <span className="chat__deep-diving-label">deep diving…</span>
      <span className="chat__deep-diving-detail">waiting for the model</span>
    </div>
  );
}
