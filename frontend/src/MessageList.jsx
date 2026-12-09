// The message list: the scrolling transcript of the conversation tab.
//
// It is the reader's view: turns, replies, and one short line per side effect, with the
// composer underneath.
//
// The list owns the scrolling: it follows the newest content while the operator is at the
// bottom, and leaves them alone the moment they scroll up (see the pinning notes below).

import { memo, useEffect, useMemo, useRef } from 'react';
import MessageItem from './MessageItem.jsx';
import WaitingMessage from './WaitingMessage.jsx';
import { conversationRows, toolDiffsById, toolResultsById } from './rows.js';

/// How close to the bottom still counts as "at the bottom".
///
/// Rounding (fractional zoom, sub-pixel line heights) means `scrollHeight - scrollTop -
/// clientHeight` is rarely exactly 0, and a strict test would make "back at the bottom"
/// unreachable — the stream would never resume following.
const BOTTOM_SLACK_PX = 24;

/// Where an element sits inside the list's scrollable content, in pixels from its top.
///
/// `offsetTop` would be measured against whichever ancestor happens to be positioned; the rects are
/// measured against the scroll container itself, which is what the scroll maths needs.
function contentTop(list, element) {
  return element.getBoundingClientRect().top - list.getBoundingClientRect().top + list.scrollTop;
}

// The two shades the conversation alternates between.
//
// An **item** is one row as the reader sees it: a foldable strip (a thinking phase, a
// tool-call group with its result folded into it, a diff card) or one non-foldable
// output (a user message, a reply, an error or job notice, the system-prompt frame).
// Consecutive items **never** share a shade — even two strips of the same kind — and
// that change of shade is the whole mark: it is where one item ends and the next
// begins, so a turn boundary is visible without anything being drawn between them.
// The two shades are deliberately near-identical (`--bg-turn-1`/`--bg-turn-2`, about
// two percent apart in every theme), which is what keeps this a boundary rather than
// decoration.
//
// The chain is positional — item *i* takes `(offset + i) % 2` — because that is what
// makes every adjacent pair differ. `offset` has exactly one job: a page of older turns
// lands **above** the rows on screen (the "See more" button), and `bandOffset` shifts
// the chain so the rows the reader is already looking at keep the shade they had,
// instead of the whole transcript flipping under them.
export function rowBandClasses(items, offset = 0) {
  return items.map((_, index) => `msg--turn-${((offset + index) % 2) + 1}`);
}

/// Where the chain starts, given the new row list and where the previous one started.
///
/// The row that was first is still in the list when older rows land above it, now at
/// index `k`; the chain has to start `k` items later for that row to keep its shade, so
/// the offset moves by `-k` (mod 2 — only the parity matters). `previous` is `null` (or
/// names a row this list does not have) when the previous first row is gone: a fresh
/// snapshot, a different conversation, a reload. Then the chain simply starts at the
/// first shade, which is what makes the first item of a conversation deterministic.
export function bandOffset(previous, items) {
  const offset = previous?.offset ?? 0;
  if (!previous?.firstId) return 0;
  const index = items.findIndex((item) => item.id === previous.firstId);
  if (index <= 0) return index === 0 ? offset : 0;
  return (((offset - index) % 2) + 2) % 2;
}

function MessageList({
  items,
  sending = false,
  conversationId,
  activeRow = true,
  pinToken = 0,
  // A long conversation arrives one **window** at a time (the snapshot ships its newest turns), so
  // `hasMore` says the server holds older rows, `loadingOlder` that a page is already in flight, and
  // `onLoadOlder` asks for the next one. Only the explicit button asks: history never loads behind
  // the reader's back.
  hasMore = false,
  loadingOlder = false,
  onLoadOlder,
  // Messages the operator wrote while the session was busy and that the conversation does not
  // contain yet: they render as rows of their own at the end, where their turn will land (see
  // `WaitingMessage`).
  waiting = [],
  // Whether a stop is holding them: they are still the server's, and they say so instead of looking
  // like they are about to run.
  waitingHeld = false,
  onSendWaitingNow,
  onEditWaiting,
  onDeleteWaiting,
  onSteerWaiting,
}) {
  const listRef = useRef(null);
  // Whether the view follows the newest content. It starts pinned — opening a conversation
  // shows its latest turn — and is then driven by the operator's own scrolling: scroll up
  // and the stream stops pulling the view down, scroll back to the bottom and it follows
  // again. A ref, not state: this changes on every scroll and must not re-render.
  const pinnedRef = useRef(true);

  // Watch the conversation's own scrolling to decide whether we are still following. The
  // list is the scroll container (the marker `<li>` at its end only anchors the content).
  useEffect(() => {
    const list = listRef.current;
    if (!list) return undefined;
    const onScroll = () => {
      pinnedRef.current = list.scrollHeight - list.scrollTop - list.clientHeight <= BOTTOM_SLACK_PX;
    };
    list.addEventListener('scroll', onScroll, { passive: true });
    return () => list.removeEventListener('scroll', onScroll);
  }, []);

  // A different conversation is a different place to be: open it at its newest turn,
  // whatever the operator had scrolled to in the previous one. The tab switching away and
  // back remounts the list, which re-pins it the same way.
  useEffect(() => {
    pinnedRef.current = true;
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [conversationId]);

  // Follow the stream — but only while the operator has not scrolled away from the bottom. A
  // waiting row is part of that: writing a message while the session is busy must show it at the
  // bottom, not below the fold.
  useEffect(() => {
    const list = listRef.current;
    if (list && pinnedRef.current) list.scrollTop = list.scrollHeight;
  }, [items, waiting]);

  // Sending is an explicit "show me what happens next": the composer bumps this token, and
  // the view comes back to the bottom even if the operator had scrolled up into the
  // history (the list itself has no way to know a message was just sent).
  useEffect(() => {
    pinnedRef.current = true;
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [pinToken]);

  // Where the reader's place is while an older page lands: the row at the top of the transcript and
  // the offset it sat at, captured *before* the prepend. A prepend pushes every row down by the
  // height of the new content, so putting this row back where it was is what keeps the reader
  // looking at what they were reading. The element itself is stable across the render (the rows are
  // keyed by the server's own row ids), so a reference is enough — no attributes, no index maths.
  //
  // It is applied on every transcript change while the page is in flight and cleared when the page
  // settles: the correction is a no-op unless content was actually inserted above the anchor, so a
  // live row landing mid-fetch neither disturbs it nor cancels it.
  const anchorRef = useRef(null);

  const loadOlder = () => {
    const list = listRef.current;
    if (!list || loadingOlder) return;
    // The reader is looking at history now, not at the newest turn: the stream must not pull the
    // view back to the bottom while the page lands.
    pinnedRef.current = false;
    const element = Array.from(list.children).find(
      (child) => !child.hasAttribute('aria-hidden') && !child.classList.contains('chat__more'),
    );
    anchorRef.current = element ? { element, top: contentTop(list, element) } : null;
    onLoadOlder?.();
  };

  useEffect(() => {
    const list = listRef.current;
    const anchor = anchorRef.current;
    if (!list || !anchor) return;
    if (!anchor.element.isConnected) {
      anchorRef.current = null;
      return;
    }
    list.scrollTop += contentTop(list, anchor.element) - anchor.top;
  }, [items, loadingOlder]);

  // The page has landed (or failed): the anchor has done its job either way.
  useEffect(() => {
    if (!loadingOlder) anchorRef.current = null;
  }, [loadingOlder]);

  // The projections fold each tool result into the call that produced it and drop the engine's
  // injected frames. All of them walk every row, so they are memoized on the row list itself: a
  // render that does not change the transcript (a keystroke in the composer, a status change) must
  // not walk it again — and `results` also has to keep its identity, or the memoized rows below
  // would re-render on every parent render anyway.
  const rows = useMemo(() => conversationRows(items), [items]);
  const results = useMemo(() => toolResultsById(items), [items]);
  // The applied change each mutating call reported (the diff card), keyed by call id.
  const toolDiffs = useMemo(() => toolDiffsById(items), [items]);
  // Which shade the chain starts on, and the class for each row. The bookkeeping lives in a ref: it
  // is a fact about how the list grew (a page landing above), not something a render should trigger.
  // Recomputing it twice for one render is harmless — the second pass finds the first row still at
  // index 0 and leaves the offset alone.
  const bandsRef = useRef(null);
  const bands = useMemo(() => {
    const previous = bandsRef.current?.conversationId === conversationId ? bandsRef.current : null;
    const offset = bandOffset(previous, rows);
    bandsRef.current = { conversationId, firstId: rows[0]?.id ?? null, offset };
    return { offset, classes: rowBandClasses(rows, offset) };
  }, [rows, conversationId]);
  // The pending rows sit **after** the transcript, where their turn will land, so the chain carries on
  // into them: a message the operator just wrote is the next item, not an unshaded exception.
  const waitingClasses = useMemo(
    () => rowBandClasses(waiting, bands.offset + rows.length),
    [waiting, bands.offset, rows.length],
  );

  return (
    <ol className="chat__messages" aria-label="Conversation" ref={listRef}>
      {/* The reader's way back into a long conversation: the snapshot shipped its newest turns, and
          this asks for the turn before them. It sits at the top of the transcript, where the rows it
          will bring in belong, and it says so while the page is coming. */}
      {hasMore && (
        <li className="chat__more">
          <button
            type="button"
            className="chat__more-button"
            onClick={loadOlder}
            disabled={loadingOlder}
            title="Load the previous turns of this conversation"
          >
            {loadingOlder ? 'Loading older…' : 'See more'}
          </button>
        </li>
      )}
      {rows.map((item, i) => (
        <MessageItem
          key={item.id}
          item={item}
          // The row still being streamed is the last one; a thinking row in that position
          // previews its newest text in the collapsed summary.
          active={activeRow && sending && i === rows.length - 1}
          results={results}
          toolDiffs={toolDiffs}
          // The session id is what an attachment URL is built from.
          sessionId={conversationId}
          // The alternating shades (see `rowBandClasses`).
          rowClass={bands.classes[i]}
        />
      ))}
      {waiting.map((element, i) => (
        <WaitingMessage
          key={element.id}
          element={element}
          rowClass={waitingClasses[i]}
          sending={sending}
          held={waitingHeld}
          onSendNow={onSendWaitingNow}
          onEdit={onEditWaiting}
          onDelete={onDeleteWaiting}
          onSteer={onSteerWaiting}
        />
      ))}
      <li aria-hidden="true" />
    </ol>
  );
}

// A keystroke in the composer re-renders the panel (the draft lives there, so it must), and this
// list is the expensive thing it could drag along: hundreds of rows, each parsing its markdown.
// Its props are all stable while typing — the row array, the flags — so the memo
// stops the transcript from doing the composer's work.
export default memo(MessageList);
