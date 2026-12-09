// A tiny toggled action menu (the `•••` popup).
//
// It is a controlled component: `open` decides whether it is shown and `onClose`
// is called when the caller wants it hidden. Each `item` is `{ label, onClick,
// danger?, disabled?, title? }` — a `disabled` item is drawn dimmed, says why through
// its `title`, and does nothing when clicked (the menu stays open, so the operator can
// pick something else). It stays deliberately small — session/workspace actions are the
// only things that use it, and keeping it controlled makes it testable.

import { useEffect, useRef } from 'react';

export default function Menu({ open, onClose, items }) {
  const ref = useRef(null);

  // Close when clicking outside the menu.
  useEffect(() => {
    if (!open) return;
    const onDown = (event) => {
      if (ref.current && !ref.current.contains(event.target)) onClose();
    };
    document.addEventListener('mousedown', onDown);
    return () => document.removeEventListener('mousedown', onDown);
  }, [open, onClose]);

  if (!open) return null;

  return (
    <ul className="menu" ref={ref} role="menu" aria-label="Actions">
      {items.map((item, i) => (
        <li
          key={i}
          role="menuitem"
          aria-disabled={item.disabled ? 'true' : undefined}
          title={item.title}
          className={['menu__item', item.danger ? 'menu__item--danger' : undefined, item.disabled ? 'menu__item--disabled' : undefined]
            .filter(Boolean)
            .join(' ')}
          onClick={() => {
            if (item.disabled) return;
            item.onClick();
            onClose();
          }}
        >
          {item.label}
        </li>
      ))}
    </ul>
  );
}
