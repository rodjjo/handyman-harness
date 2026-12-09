// The **edit** dialog for one queued message.
//
// Editing in place would have meant a text box inside the waiting row, competing with the row's own
// buttons for a couple of lines of width. A modal gives the message the room it deserves — the
// same shape the Skill and MCP editors use: the text, the images it carries (each with a way to drop
// it), Save and Cancel. Escape cancels, like every other dialog here: the safe answer for an edit
// that would otherwise be easy to commit by accident.
//
// It edits a *copy*: nothing reaches the queue until Save, so a cancel is total. The modal is
// remounted per element (see the `key` at the call site), which is what keeps one element's draft
// from leaking into the next.
//
// One element is *not* fully editable: one the server already holds (`sent`) can be rewritten as
// text — that goes to the durable inbox — but its images are already part of the message the server
// stored, so they are shown read-only instead of offering a drop button whose effect would be
// silently discarded.

import { useEffect, useState } from 'react';
import { formatBytes } from './attachments.js';

export default function QueueEditModal({ element, onSave, onCancel }) {
  const locked = Boolean(element?.sent);
  const [text, setText] = useState(element?.text ?? '');
  const [attachments, setAttachments] = useState(element?.attachments ?? []);

  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape') onCancel?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onCancel]);

  if (!element) return null;

  const save = (event) => {
    event.preventDefault();
    onSave?.({ text, attachments });
  };

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Edit queued message">
      <form className="modal modal--queue-edit" onSubmit={save}>
        <header className="modal__header">
          <h2 className="modal__title">{locked ? 'Edit message held by the server' : 'Edit queued message'}</h2>
          <button type="button" className="modal__close" onClick={onCancel} aria-label="Close">×</button>
        </header>

        <div className="modal__body modal__body--queue-edit">
          <label className="modal__label" htmlFor="queue-edit-text">Message</label>
          <textarea
            id="queue-edit-text"
            className="modal__input queue-edit__text"
            value={text}
            rows={6}
            autoFocus
            placeholder="What the agent should do next…"
            onChange={(event) => setText(event.target.value)}
          />

          {attachments.length > 0 && (
            <>
              <span className="modal__label">Attached images</span>
              <ul className="queue-edit__attachments" aria-label="Attached images">
                {attachments.map((attachment, index) => (
                  <li className="queue-edit__attachment" key={`${attachment.name}-${index}`}>
                    <img className="queue-edit__thumb" src={attachment.dataUrl} alt={attachment.name} />
                    <span className="queue-edit__name" title={attachment.name}>{attachment.name}</span>
                    <span className="queue-edit__bytes">{formatBytes(attachment.bytes)}</span>
                    {/* The server stored these bytes with the message; dropping one here would only
                        change this dialog's copy. Show them, don't pretend they can be dropped. */}
                    {!locked && (
                      <button
                        type="button"
                        className="queue-edit__remove"
                        onClick={() => setAttachments((current) => current.filter((_, i) => i !== index))}
                        aria-label={`Remove ${attachment.name}`}
                        title="Remove this image"
                      >
                        ✕
                      </button>
                    )}
                  </li>
                ))}
              </ul>
              {locked && (
                <p className="queue-edit__note">
                  The images are already stored with this message and cannot be changed here.
                </p>
              )}
            </>
          )}
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__cancel" onClick={onCancel}>Cancel</button>
          <button
            type="submit"
            className="modal__create"
            // Neither text nor images would be a message that says nothing. A message the server
            // already holds is text-only here, so empty text is not savable whatever its images are.
            disabled={text.trim() === '' && (locked || attachments.length === 0)}
          >
            Save
          </button>
        </footer>
      </form>
    </div>
  );
}
