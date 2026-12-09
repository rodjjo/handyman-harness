// The app's **one** confirmation modal.
//
// Every "are you sure?" goes through this: never the browser's own `confirm()` (which
// blocks the JS thread, cannot be styled, and looks nothing like the rest of the UI) and
// never `alert()` for a message. Because the same component renders every prompt, a
// confirmation looks and behaves identically wherever it is opened from, and a caller
// that needs to show *what* it is about to act on can pass it as `detail` (a job's
// command, say) — monospaced and scrollable, so a long value stays readable without
// stretching the dialog.
//
// `useConfirmation()` is the ergonomic half: it hands back a `confirm(options)` that
// resolves to `true`/`false` — a drop-in replacement for `window.confirm` in an async
// handler — plus the `dialog` element to render in the component's tree.
//
//   const { confirm, dialog } = useConfirmation();
//   ...
//   if (await confirm({ title: 'Stop bash-1?', detail: job.command, danger: true })) {
//     client.killJob(sessionId, job.id);
//   }
//   ...
//   return (<section>{dialog}…</section>);

import { useCallback, useEffect, useState } from 'react';

export default function ConfirmDialog({
  open = true,
  title,
  message,
  detail,
  confirmLabel = 'Confirm',
  cancelLabel = 'Cancel',
  danger = false,
  onConfirm,
  onCancel,
}) {
  // Escape cancels — the safe answer for a destructive prompt.
  useEffect(() => {
    if (!open) return undefined;
    const onKey = (event) => {
      if (event.key === 'Escape') onCancel?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onCancel]);

  if (!open) return null;

  return (
    <div className="modal-overlay modal-overlay--confirm" role="dialog" aria-modal="true" aria-label={title}>
      {/* Clicking the scrim cancels: a confirmation must never act by accident. */}
      <div className="confirm__scrim" onClick={onCancel} aria-hidden="true" />
      <div className={`modal modal--confirm${danger ? ' modal--confirm-danger' : ''}`}>
        <header className="modal__header">
          <h2 className="modal__title">{title}</h2>
        </header>
        <div className="modal__body">
          {message ? <p className="confirm__message">{message}</p> : null}
          {detail ? (
            <pre className="confirm__detail" aria-label="Details">
              {detail}
            </pre>
          ) : null}
        </div>
        <footer className="modal__footer">
          <button type="button" className="confirm__cancel" onClick={onCancel}>
            {cancelLabel}
          </button>
          <button
            type="button"
            className={`confirm__accept${danger ? ' confirm__accept--danger' : ''}`}
            onClick={onConfirm}
            autoFocus
          >
            {confirmLabel}
          </button>
        </footer>
      </div>
    </div>
  );
}

/// The promise-shaped driver: `confirm(options) -> Promise<boolean>` plus the dialog to
/// render. One hook instance per component that needs to ask.
export function useConfirmation() {
  const [request, setRequest] = useState(null);

  const confirm = useCallback(
    (options) => new Promise((resolve) => {
      setRequest({ ...options, resolve });
    }),
    [],
  );

  const settle = (answer) => {
    const current = request;
    setRequest(null);
    current?.resolve(answer);
  };

  const dialog = request ? (
    <ConfirmDialog {...request} onConfirm={() => settle(true)} onCancel={() => settle(false)} />
  ) : null;

  return { confirm, dialog };
}
