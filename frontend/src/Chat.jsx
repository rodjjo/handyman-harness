import { useState, useRef, useCallback } from 'react';
import MessageList, { bandOffset, rowBandClasses } from './MessageList.jsx';
import QuestionComposer from './QuestionComposer.jsx';
import ComposingPanel from './ComposingPanel.jsx';
import DeepDiving from './DeepDiving.jsx';
import { MAX_ATTACHMENTS, formatBytes, readAttachment } from './attachments.js';
import { MAX_QUEUED_MESSAGES } from './client.js';
import QueueEditModal from './QueueEditModal.jsx';
import HoldToRecordButton from './HoldToRecordButton.jsx';
import './App.css';

// The conversation view of the panel: the message list, the live composing view and the composer.
//
// It is presentation-only — state (the flattened `items` list, the connection
// `status`) lives in `App` and is passed down. This keeps the UI easy to render
// in tests without any websocket or network. The list itself (and the scrolling it
// owns) lives in `MessageList`.
//
// The bottom of the view is where the *invisible* work is shown, in the position the next
// conversation row will land: the tokens the model is writing for a call it has not finished (and
// the checkpoint a compaction pass is writing) come first, then — only when there is nothing to
// watch and the stream has gone quiet — the "deep diving…" strip.
//
// `rowBandClasses`/`bandOffset` are re-exported from here: they belong to the list, but this is
// where the row banding has always been imported from.

export { bandOffset, rowBandClasses };

export default function Chat({
  items,
  sending,
  onSubmit,
  routeReady = true,
  onAbort,
  composerTodos,
  composerTop,
  composerTools,
  pendingQuestion,
  onAnswerQuestion,
  onCancelQuestion,
  questionsEnabled = true,
  onToggleQuestions,
  conversationId,
  composing = [],
  compaction = null,
  retry = null,
  lastActivity = 0,
  // A long conversation arrives one window at a time: `hasMore` says the server holds older rows
  // (the "See more" button at the top of the transcript), `loadingOlder` that a page is in flight,
  // and `onLoadOlder` asks for it.
  hasMore = false,
  loadingOlder = false,
  onLoadOlder,
  // `null` means "the operator has not declared this model's vision capability": attaching stays
  // available and the backend decides. `false` is an explicit declaration that the route cannot
  // take an image, so the control is disabled rather than letting the upload be dropped.
  modelVision = null,
  // Queued instructions (they live in the client, per session) and what can be done with one.
  queue = [],
  // Whether a stop is holding that queue: the rows say so, and nothing goes until the operator asks
  // for work again. The hold is the server's (durable), mirrored here.
  held = false,
  onQueue,
  onEditQueued,
  onDeleteQueued,
  onSendQueuedNow = () => {},
  // Hand a message that is already the server's to the turn that is running right now (see
  // `WaitingMessage`): the model reads it at its next step, and the request in flight is not stopped.
  onSteerQueued,
  // The composer's text and attachments can live **above** this component (`ConversationPanel`
  // keeps them per session): a tab switch unmounts the conversation view — and the composer with
  // it — so state held here alone would be lost the moment the operator peeks at Details and comes
  // back. A host that passes neither setter (a test rendering the composer on its own, or any
  // future host) gets ordinary local state instead, so this component never becomes unusable
  // without one.
  draft,
  onDraftChange,
  attachments,
  onAttachmentsChange,
  // The audio-transcriber feature is deployment-wide and off when the settings modal says so.
  // `onTranscribe(blob)` sends one held recording through the harness and resolves to
  // `{ status, text }`; the returned text is appended to the composer, never sent automatically.
  transcriberEnabled = false,
  onTranscribe,
}) {
  const [ownDraft, setOwnDraft] = useState('');
  const [ownAttachments, setOwnAttachments] = useState([]);
  const [attachError, setAttachError] = useState('');
  const [transcribeError, setTranscribeError] = useState('');
  // The queued element whose editor modal is open, if any.
  const [editing, setEditing] = useState(null);
  const draftValue = draft !== undefined ? draft : ownDraft;
  const attachmentList = attachments !== undefined ? attachments : ownAttachments;
  const writeDraft = onDraftChange ?? setOwnDraft;
  const writeAttachments = onAttachmentsChange ?? setOwnAttachments;
  // The transcription response can land after the operator has typed more; append to what is in
  // the box now, not to the draft that existed when the button was pressed.
  const draftRef = useRef(draftValue);
  draftRef.current = draftValue;
  const fileInput = useRef(null);
  const [sendingLocal, setSendingLocal] = useState(sending);
  // Bumped on send, so the list re-pins to the bottom (see `MessageList`).
  const [pinToken, setPinToken] = useState(0);
  const isComposing = useRef(false);

  // Keep the visible "sending" state in sync with the parent's view of things.
  if (sendingLocal !== sending) setSendingLocal(sending);

  // Where a message goes when it is submitted: straight to the server, or onto the queue.
  //
  // * the session is busy — sending would stop the turn the operator is watching, so it queues;
  // * the session is **idle** — Send is Send, even with messages already waiting: pressing it hands
  //   those over first, in the order they were written, and this message goes last (the client owns
  //   that ordering, see `sendWithPending`). The button used to read "Queue" whenever the queue was
  //   non-empty, which made an idle conversation look busy and hid what Send was about to do.
  //
  // Whitespace is stripped before deciding: a draft of spaces is not a message, so the button stays
  // Stop (busy) or Send-disabled (idle) rather than offering to queue nothing.
  const text = draftValue.trim();
  const hasContent = text !== '' || attachmentList.length > 0;
  const queueInsteadOfSend = hasContent && sendingLocal;
  // A full queue cannot take another instruction. The draft is *kept* (nothing is silently lost)
  // and the button says why it will not take it.
  const queueFull = queue.length >= MAX_QUEUED_MESSAGES;

  const submit = useCallback(() => {
    // A message may be an image alone: the API accepts empty text when there is an attachment
    // (the model still sees the picture and whatever the caption says).
    if (!hasContent) return;
    // No route, no turn: the harness keeps no default model, so a send without a provider and a
    // model would be refused by the server. The picker says "Pick a model…" and the button says why.
    if (!routeReady) return;
    // Nothing is dropped on the floor: a full queue refuses the message and keeps the draft, so the
    // operator can send it, or make room, and try again.
    if (queueInsteadOfSend && queueFull) return;
    setAttachError('');
    if (queueInsteadOfSend) {
      // Queuing is *not* sending: the session is left exactly as busy (or as idle) as it was, so
      // the stop button and the composer keep telling the truth.
      onQueue?.(text, attachmentList);
    } else {
      // The optimistic busy state covers the gap before the server's own `sending` arrives; only
      // a real send earns it.
      setSendingLocal(true);
      setPinToken((value) => value + 1);
      onSubmit(text, attachmentList);
    }
    // Either way the draft is spent: it is in the transcript now, or it is on the queue.
    writeDraft('');
    writeAttachments([]);
  }, [hasContent, routeReady, queueInsteadOfSend, queueFull, text, attachmentList, onSubmit, onQueue, writeDraft, writeAttachments]);

  // Fold the picked files in, one at a time, reporting the first refusal. Reading is async, so the
  // chips appear as each file lands (a big photograph takes a moment to read).
  const addFiles = useCallback(async (files) => {
    const picked = Array.from(files ?? []);
    if (picked.length === 0) return;
    setAttachError('');
    const room = MAX_ATTACHMENTS - attachmentList.length;
    if (room <= 0) {
      setAttachError(`at most ${MAX_ATTACHMENTS} images per message`);
      return;
    }
    const accepted = [];
    let refusal = '';
    for (const file of picked.slice(0, room)) {
      try {
        accepted.push(await readAttachment(file));
      } catch (err) {
        refusal = err.message;
        break;
      }
    }
    if (picked.length > room) refusal = refusal || `at most ${MAX_ATTACHMENTS} images per message`;
    if (accepted.length > 0) writeAttachments([...attachmentList, ...accepted]);
    if (refusal) setAttachError(refusal);
  }, [attachmentList, writeAttachments]);

  const onKeyDown = (event) => {
    // Enter submits; Shift+Enter inserts a newline (multiline input).
    if (event.key === 'Enter' && !event.shiftKey && !isComposing.current) {
      event.preventDefault();
      submit();
    }
  };

  const handleAudio = useCallback(async (blob) => {
    if (!onTranscribe) throw new Error('Audio transcription is not configured.');
    const res = await onTranscribe(blob);
    if (!res || res.status !== 'ok') throw new Error(res?.error || 'Could not transcribe the recording.');
    const text = String(res.text ?? '').trim();
    if (!text) throw new Error('No speech was recognized.');
    const previous = draftRef.current ?? '';
    writeDraft(previous.trim() ? `${previous.replace(/\s+$/, '')} ${text}` : text);
  }, [onTranscribe, writeDraft]);

  return (
    <section className="chat">
      {/* No header here on purpose: the connection status is shown once, above the tabs, by
          `ConversationPanel` — a second copy inside the conversation tab was saying the same
          thing in different words ("Online" against "Connected"). The app brand lives in the
          sessions panel, and the session's name in the panel header. */}
      <MessageList
        items={items}
        sending={sending}
        conversationId={conversationId}
        pinToken={pinToken}
        // The waiting messages are rows of the conversation itself (at its end, where their turns
        // will land) rather than a strip of their own above the composer.
        waiting={queue}
        waitingHeld={held}
        onSendWaitingNow={(element) => onSendQueuedNow?.(element.id)}
        onEditWaiting={(element) => setEditing(element)}
        onDeleteWaiting={(element) => onDeleteQueued?.(element.id)}
        onSteerWaiting={(element) => onSteerQueued?.(element.id)}
        // Older rows live on the server (the snapshot is a tail window): the list draws the button
        // that fetches the next one, and keeps the reader's place while it lands.
        hasMore={hasMore}
        loadingOlder={loadingOlder}
        onLoadOlder={onLoadOlder}
      />

      {/* Tokens being spent with nothing to read yet, where the next row will land: the arguments
          of a call the model has not finished writing, and the checkpoint a compaction pass is
          writing. It is live-only — the view renders nothing once the work stops, and the call
          disappears from it when its result arrives (the transcript has the call by then). While
          the turn is suspended on a question it stays away: the harness is waiting on the *user*
          then, and the question card is the feedback. */}
      {!pendingQuestion && (
        <>
          <ComposingPanel composing={composing} compaction={compaction} retry={retry} sending={sending} />
          <DeepDiving
            sending={sending}
            composing={composing}
            compaction={compaction}
            lastActivity={lastActivity}
          />
        </>
      )}

      {/* The composer is ONE rounded box: the agent's task list and the active-goal
          strip are its header bands (the list sits directly above the goal), the
          textarea its body, and the model selector + send/stop its footer toolbar. The
          pieces carry no margins or borders of their own, so the whole thing reads as a
          single text-editor-like component, and because the box is pinned to the bottom
          a growing task list grows upward. The strips are siblings of the form (not
          inside it) so the goals modal keeps its own form un-nested. A pending
          `ask_user_question` swaps the form for the question card *inside the same
          box*, so the box (and its header bands) stays put. */}
      <div className="chat__composer">
        {composerTodos}
        {composerTop}

        {/* Attached images: the reader sees what the model will see, and can drop one before
            sending. The preview *is* the picked bytes (`FileReader` gives a data URL), so nothing
            is uploaded until the message is sent. */}
        {attachmentList.length > 0 && !pendingQuestion && (
          <div className="chat__attachments" aria-label="Attached images">
            {attachmentList.map((attachment, index) => (
              <figure className="chat__attachment" key={`${attachment.name}-${index}`}>
                <img src={attachment.dataUrl} alt={attachment.name} className="chat__attachment-image" />
                <figcaption className="chat__attachment-meta">
                  <span className="chat__attachment-name" title={attachment.name}>{attachment.name}</span>
                  <span className="chat__attachment-size">{formatBytes(attachment.bytes)}</span>
                </figcaption>
                <button
                  type="button"
                  className="chat__attachment-remove"
                  onClick={() => writeAttachments(attachmentList.filter((_, i) => i !== index))}
                  aria-label={`Remove ${attachment.name}`}
                  title="Remove this image"
                >
                  ✕
                </button>
              </figure>
            ))}
          </div>
        )}
        {/* A refusal is a sentence, not a silent no-op: the operator needs to know *why* their
            file did not attach (not an image, too large, too many). */}
        {attachError && (
          <p className="chat__attach-error" role="alert">{attachError}</p>
        )}
        {transcribeError && (
          <p className="chat__transcribe-error" role="alert">{transcribeError}</p>
        )}

        {/* A pending `ask_user_question` REPLACES the message input: while the turn
            is suspended on the user, there is nothing sensible to type into the
            conversation — and the question is the only thing that can release the
            turn. The `key` is the pending question's correlation id, so answering
            one question and being asked another starts from clean drafts. */}
        {pendingQuestion ? (
          <QuestionComposer
            key={pendingQuestion.question_id}
            questions={pendingQuestion.questions ?? []}
            onSubmit={onAnswerQuestion}
            onCancel={onCancelQuestion}
            onAbort={onAbort}
          />
        ) : (
          <form
            className="chat__form"
            onSubmit={(event) => event.preventDefault()}
            aria-label="Message form"
          >
            <textarea
              id="chat-input"
              className="chat__input"
              placeholder="Type a message to the agent…"
              value={draftValue}
              rows={3}
              onChange={(event) => writeDraft(event.target.value)}
              onKeyDown={onKeyDown}
              onPaste={(event) => {
                // A screenshot is usually pasted, not picked: take any image off the clipboard.
                const files = Array.from(event.clipboardData?.files ?? []).filter((file) => file.type.startsWith('image/'));
                if (files.length > 0) {
                  event.preventDefault();
                  addFiles(files);
                }
              }}
              onCompositionStart={() => { isComposing.current = true; }}
              onCompositionEnd={() => { isComposing.current = false; }}
              aria-label="Message input"
            />
            <div className="chat__toolbar">
              {/* The model combobox sits at the toolbar's left, beside the toggle that
                  stops the model from asking questions at all… */}
              <div className="chat__toolbar-slot">
                {/* One hidden input, opened by the button: the platform file picker is what the
                    operator already knows, and it brings its own filtering (`accept`). */}
                <input
                  ref={fileInput}
                  type="file"
                  accept="image/*"
                  multiple
                  className="chat__attach-input"
                  onChange={(event) => {
                    addFiles(event.target.files);
                    // Clear it, so picking the same file twice in a row still fires a change.
                    event.target.value = '';
                  }}
                />
                <button
                  type="button"
                  className="chat__attach"
                  onClick={() => fileInput.current?.click()}
                  disabled={sendingLocal || modelVision === false}
                  aria-label="Attach an image"
                  title={
                    modelVision === false
                      ? 'This model is not declared vision-capable: images cannot be sent to it.'
                      : `Attach an image (up to ${MAX_ATTACHMENTS}; scaled to at most 1080×1080 pixels in total)`
                  }
                >
                  🖼 Attach
                </button>
                {composerTools}
                <button
                  type="button"
                  className={`chat__questions${questionsEnabled ? '' : ' chat__questions--off'}`}
                  aria-pressed={!questionsEnabled}
                  onClick={onToggleQuestions}
                  title={
                    questionsEnabled
                      ? 'The agent may ask you questions. Click to refuse them while you are away.'
                      : 'The agent will not ask questions. Click to allow them again.'
                  }
                >
                  {questionsEnabled ? 'Questions on' : 'Questions off'}
                </button>
              </div>
              {/* …and the send/queue/stop control at its right.
                  With something written, the button sends it — onto the queue when the session is
                  busy (or when a queue is already waiting), straight to the server when it is idle
                  and nothing is queued. With the input empty, Stop takes the button only while a
                  turn is actually running; an idle composer offers a *disabled Send* instead, so
                  the control about to become usable is the one on screen. A written instruction is
                  never thrown away to make room for stopping. */}
              <div className="chat__send-group">
                {transcriberEnabled && onTranscribe && (
                  <HoldToRecordButton onAudio={handleAudio} onError={setTranscribeError} />
                )}
                {hasContent ? (
                <button
                  type="submit"
                  className={`chat__send${queueInsteadOfSend ? ' chat__send--queue' : ''}`}
                  onClick={submit}
                  disabled={!routeReady || (queueInsteadOfSend && queueFull)}
                  title={
                    !routeReady
                      ? 'Pick a provider and a model first: the harness has no default model'
                      : queueInsteadOfSend
                        ? queueFull
                          ? `The queue is full (${MAX_QUEUED_MESSAGES}): send, edit or delete one first`
                          : 'Queue this message: it is sent when the conversation goes idle'
                        : queue.length > 0
                          ? 'Send now: the messages already waiting go first, in order'
                          : 'Send this message now'
                  }
                >
                  {queueInsteadOfSend ? 'Queue' : 'Send'}
                </button>
              ) : sendingLocal ? (
                <button
                  type="button"
                  className="chat__stop"
                  onClick={onAbort}
                  aria-label="Stop response"
                  title="Stop the turn that is running"
                >
                  Stop
                </button>
              ) : (
                <button type="submit" className="chat__send" disabled title="Write a message first">
                  Send
                </button>
              )}
              </div>
            </div>
          </form>
        )}
      </div>

      {/* Keyed by element id: opening another element's editor starts from *its* text, never from
          the previous one's edits. */}
      {editing && (
        <QueueEditModal
          key={editing.id}
          element={editing}
          onCancel={() => setEditing(null)}
          onSave={({ text: edited, attachments }) => {
            onEditQueued?.(editing.id, { text: edited, attachments });
            setEditing(null);
          }}
        />
      )}
    </section>
  );
}
