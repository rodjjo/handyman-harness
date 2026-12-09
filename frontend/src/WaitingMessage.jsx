// A **waiting message**: something the operator wrote while the session was busy.
//
// It renders as a user row at the bottom of the conversation — where its own turn will land —
// because that is where a reader looks for "what have I sent that has not happened yet". Two states
// share the row:
//
//   * **still yours** (`sent` false) — nothing has been handed over yet. It carries the same three
//     actions the composer queue had: **Send now** (hand it over immediately, ahead of what is still
//     waiting), **Edit** (in a modal) and delete.
//   * **with the server** (`sent` true) — the harness accepted it and it is holding it durably in
//     its inbox until the turn that will run it. The server owns the text now, so the row edits and
//     deletes *through the server* (the actions stay, they just address the stored item instead of a
//     local draft) and it can additionally be **steered**: handed to the turn that is running right
//     now, so the model sees it at its next step instead of waiting for the next turn. Steering only
//     makes sense while a request is actually in flight — `sending` is the session's own state for
//     that — so the action is offered only then.
//
// One more state sits on top of those: a **hold**. A stop keeps the queue but stops it, and the hold
// is the server's (durable, shared by every browser), so a held row says it is held rather than
// looking like it is next in line. The row's own actions still work — editing, deleting, or steering
// it (which is the operator asking for work, and releases the hold).
//
// The row is *not* part of the transcript: it is a placeholder for a message the transcript does not
// contain yet. The client drops it the moment the server echoes the message back as a real user row,
// which is also what lets a delivered photo or long text keep its exact place in the conversation.

import { formatBytes } from './attachments.js';

/// A one-line preview is enough: the full text is in the edit modal, and a waiting row must not push
/// the conversation around while the operator is reading it.
function preview(element) {
  const text = (element.text ?? '').replace(/\s+/g, ' ').trim();
  return text || '(image only)';
}

/// What the row says about its own state.
///
/// The order matters. A **hold** comes first: a stop means no turn is running, so "steering the turn
/// that is running" would be a lie — the message is waiting, and saying so is the whole point of the
/// hold. Then *steering*, which is only true while a turn is actually in flight (`sending`): a
/// message steered as the turn ended is a pending prompt again, and a stop pushes those back onto
/// the queue (the server does that too, so the row stops claiming a running turn even in another
/// browser). A local draft has not been handed over; the rest simply wait their turn.
function stateLabel({ sent, steered, held, sending, failed }) {
  if (held) {
    return sent
      ? 'held by a stop — it goes when you send something new'
      : 'not sent yet — a stop is holding the queue';
  }
  if (steered && sending) return 'steering the turn that is running';
  // A delivery that failed from here does **not** go by itself — the drain leaves it for the
  // operator (retry or delete) rather than repeating a message the server may already have. Saying
  // "it goes when the session is idle" would promise a send that never comes.
  if (failed) return 'not sent — hand it over again, or delete it';
  return sent ? 'waiting for its turn on the server' : 'not sent yet — it goes when the session is idle';
}

export default function WaitingMessage({ element, onSendNow, onEdit, onDelete, onSteer, sending, held = false, rowClass = '' }) {
  const sent = Boolean(element.sent);
  const steered = Boolean(element.steered) || element.placement === 'steering';
  const attachments = element.attachments ?? [];
  return (
    // `rowClass` is the alternating shade (`MessageList`): a waiting message is the next item of the
    // transcript, so the chain carries on into it rather than it standing unshaded at the bottom.
    <li className={`msg msg--user msg--waiting${sent ? ' msg--waiting-sent' : ''}${steered ? ' msg--waiting-steered' : ''}${rowClass ? ` ${rowClass}` : ''}`}>
      <div className="msg__bubble">
        {attachments.length > 0 && (
          <div className="msg__waiting-images" aria-label="Attached images">
            {attachments.map((attachment, index) => (
              <img
                key={`${attachment.name}-${index}`}
                className="msg__waiting-image"
                src={attachment.dataUrl}
                alt={attachment.name}
                title={`${attachment.name} — ${formatBytes(attachment.bytes)}`}
              />
            ))}
          </div>
        )}
        <span className="msg__waiting-text" title={element.text}>{preview(element)}</span>
        <div className="msg__waiting-meta">
          <span className="msg__waiting-state">{stateLabel({ sent, steered, held, sending, failed: Boolean(element.error) })}</span>
          {element.error && (
            <span className="msg__waiting-error" role="alert" title={element.error}>
              {sent ? 'not steered' : 'not sent'}: {element.error}
            </span>
          )}
        </div>
      </div>

      {!sent && (
        <div className="msg__waiting-actions">
          <button
            type="button"
            className="msg__waiting-action"
            onClick={() => onSendNow?.(element)}
            title="Hand this to the server now — it runs when the current turn finishes, without stopping it"
          >
            Send now
          </button>
          <button
            type="button"
            className="msg__waiting-action"
            onClick={() => onEdit?.(element)}
            title="Edit this message before it is sent"
          >
            Edit
          </button>
          <button
            type="button"
            className="msg__waiting-action msg__waiting-action--danger"
            onClick={() => onDelete?.(element)}
            aria-label="Delete this waiting message"
            title="Delete this message"
          >
            ✕
          </button>
        </div>
      )}

      {/* The message is the server's now, but the operator can still act on the stored item: steer it
          into the running turn, rewrite it before that turn is built, or drop it. */}
      {sent && (
        <div className="msg__waiting-actions">
          {sending && !steered && (
            <button
              type="button"
              className="msg__waiting-action"
              onClick={() => onSteer?.(element)}
              title="Give this to the turn that is running now — the model reads it at its next step, without stopping the request in flight"
            >
              Steer
            </button>
          )}
          <button
            type="button"
            className="msg__waiting-action"
            onClick={() => onEdit?.(element)}
            title="Rewrite this message on the server before its turn is built"
          >
            Edit
          </button>
          <button
            type="button"
            className="msg__waiting-action msg__waiting-action--danger"
            onClick={() => onDelete?.(element)}
            aria-label="Delete this waiting message"
            title="Drop this message from the server's queue"
          >
            ✕
          </button>
        </div>
      )}
    </li>
  );
}
