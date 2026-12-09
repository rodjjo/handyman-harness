import { useLayoutEffect, useRef } from 'react';
import { useFoldRail } from '../FoldRail.jsx';
import Markdown from '../Markdown.jsx';
import { streamTail } from '../streamTail.js';
import { Caret } from './Caret.jsx';
import { TurnActions } from './TurnActions.jsx';

// How close to the bottom of the reasoning box still counts as "following" it. The same slack the
// transcript itself uses (see `BOTTOM_SLACK_PX` in `MessageList`): rounding (fractional zoom,
// sub-pixel line heights) means the distance to the bottom is rarely exactly zero, and a strict test
// would make "back at the bottom" unreachable, so the box would never resume following.
const THINK_BOTTOM_SLACK_PX = 24;

// One expanded reasoning block, keeping up with the stream.
//
// A long reasoning phase is a scroll box (see `.msg__think-body`): the newest text lands at its
// bottom, out of sight unless the box follows it. So while the phase is still being written the box
// stays at the bottom — and the operator still owns the scroll: scrolling up to read something
// earlier stops the following, and coming back to the bottom starts it again. Expanding a phase
// that is still streaming means "show me the newest reasoning", so it opens at the bottom and
// follows from there.
//
// A *finished* phase is never moved: expanding it shows the beginning, which is where reading it
// starts.
function ThinkingBody({ text, active }) {
  const bodyRef = useRef(null);
  // Whether the box follows the newest text. A ref, not state: this changes on every scroll event
  // and must not re-render the row (the box is re-rendered per token as it is).
  const followingRef = useRef(true);

  const toBottom = () => {
    const body = bodyRef.current;
    if (body) body.scrollTop = body.scrollHeight;
  };

  // Before paint, so a token never appears and *then* jumps: the box is already at the bottom when
  // the new text is drawn.
  useLayoutEffect(() => {
    if (active && followingRef.current) toBottom();
  }, [text, active]);

  const onBodyScroll = () => {
    const body = bodyRef.current;
    if (!body) return;
    followingRef.current =
      body.scrollHeight - body.scrollTop - body.clientHeight <= THINK_BOTTOM_SLACK_PX;
  };

  const fold = useFoldRail('Collapse thinking', (event) => {
    if (!event.currentTarget.open || !active) return;
    followingRef.current = true;
    toBottom();
  });

  return (
    <details className="msg__think foldable" onToggle={fold.onToggle}>
      <summary className="msg__summary msg__think-summary">
        <Caret />
        <span className="msg__summary-label">think</span>
        {/* While the turn is still streaming, the collapsed row previews the newest reasoning
            (left-growing, tail-visible once it overflows). Expanding hides it (the full text is
            right there). */}
        {active && (
          // The newest characters of the phase, so a collapsed summary reads "…end of the
          // reasoning." (the same one-line preview the composing and compaction folds use).
          <span className="msg__think-tail fold-tail" aria-label="Current thinking">
            {streamTail(text)}
          </span>
        )}
      </summary>
      {fold.rail}
      <div className="msg__think-body" ref={bodyRef} onScroll={onBodyScroll}>
        <Markdown>{text}</Markdown>
      </div>
    </details>
  );
}

/// The `thinking` row: the reasoning fold, with the copy affordance under it.
function ThinkingRow({ className, text, active }) {
  return (
    <li className={className}>
      <ThinkingBody text={text} active={active} />
      <TurnActions text={text} label="Copy this thinking" />
    </li>
  );
}

export default ThinkingRow;
