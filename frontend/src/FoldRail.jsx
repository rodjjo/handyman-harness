// A thin bar down the left edge of an **open** foldable row: click anywhere on it to fold.
//
// Folded, a row is one summary line, so folding it is one click. Expanded it can be far taller than
// the viewport — a long thinking phase, a wall of tool arguments, a whole file's worth of result —
// and the summary that would fold it is off screen, so the reader has to scroll all the way back to
// it. While the row is open this bar runs down its whole left edge instead: wherever the reader is
// within the row, the way back is right there.
//
// The bar goes away with the content (see `useFoldRail`: it is not rendered at all once the row is
// closed), and the row's own summary is then the way to open it again.
//
// `useFoldRail` wires a `<details>` up: put `{rail}` right after the `<summary>` and pass
// `onToggle` to the element. It composes any `onToggle` the fold already had.

import { useState } from 'react';

/// The bar itself: a full-height button pinned to the left edge of the open `<details>`.
export function FoldRail({ label }) {
  return (
    <button
      type="button"
      className="fold-rail"
      aria-label={label}
      title={label}
      onClick={(event) => {
        const details = event.currentTarget.closest('details');
        if (!details) return;
        const summary = details.querySelector('summary');
        details.open = false;
        // The bar is unmounted with the fold, so leave the keyboard on the row it folded rather
        // than on a button that is no longer there.
        summary?.focus();
      }}
    />
  );
}

/// The rail and the toggle handler for one foldable `<details>`.
///
/// `onToggle` is composed with the caller's own handler (the thinking row, for one, follows its
/// stream on open). The rail is rendered only while the fold is open, so a folded row shows neither
/// its content nor its bar — no CSS needed to hide it, and nothing to reach with the keyboard.
export function useFoldRail(label, onToggle) {
  const [open, setOpen] = useState(false);
  return {
    rail: open ? <FoldRail label={label} /> : null,
    onToggle: (event) => {
      setOpen(event.currentTarget.open);
      onToggle?.(event);
    },
  };
}
