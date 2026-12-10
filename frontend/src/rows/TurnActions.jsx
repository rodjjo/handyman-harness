import { useEffect, useRef, useState } from 'react';
import { copyText } from '../clipboard.js';

// How long the button acknowledges a copy before reverting to its label.
const COPIED_MS = 1200;

// The copy affordance under a prose turn. It is right-aligned below the bubble and
// only visible while the row is hovered/focused (see App.css), so it does not clutter
// the conversation; hovering the row reveals it together with the bubble's fill.
export function TurnActions({ text, label = 'Copy this message' }) {
  const [copied, setCopied] = useState(false);
  const mounted = useRef(true);
  const copiedTimer = useRef(null);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      if (copiedTimer.current) clearTimeout(copiedTimer.current);
    };
  }, []);

  const copy = async () => {
    const ok = await copyText(text);
    if (!ok || !mounted.current) return;
    setCopied(true);
    if (copiedTimer.current) clearTimeout(copiedTimer.current);
    copiedTimer.current = setTimeout(() => {
      copiedTimer.current = null;
      setCopied(false);
    }, COPIED_MS);
  };

  return (
    <div className="msg__actions">
      <button
        type="button"
        className={`msg__copy${copied ? ' msg__copy--done' : ''}`}
        onClick={copy}
        title={label}
        aria-label={label}
      >
        {copied ? 'copied' : 'copy'}
      </button>
    </div>
  );
}
