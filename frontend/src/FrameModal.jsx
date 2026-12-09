// The **Details** modal: one injected frame, in full.
//
// The workspace instructions and the system prompt keep a one-line row in the conversation (which
// files, how many characters); their text is what the model was actually given, so it opens here
// rather than inline. Inline would push the whole conversation down for something a reader looks at
// once — and a system prompt is routinely thousands of characters — so the row stays one line and
// the frame gets the dialog.
//
// Escape closes it, like every other dialog in the app, and so do the × and the footer button.

import { useEffect } from 'react';

export default function FrameModal({ title, detail, text, onClose }) {
  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape') onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label={title}>
      <div className="modal modal--frame">
        <header className="modal__header">
          <h2 className="modal__title">{title}</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>
        <div className="modal__body modal__body--frame">
          {detail ? <p className="frame-modal__detail">{detail}</p> : null}
          <pre className="frame-modal__text" aria-label={title} tabIndex={0}>
            {text}
          </pre>
        </div>
        <footer className="modal__footer">
          <button type="button" className="confirm__accept" onClick={onClose} autoFocus>
            Close
          </button>
        </footer>
      </div>
    </div>
  );
}
