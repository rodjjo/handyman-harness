import { useState } from 'react';
import { attachmentUrl } from '../attachments.js';
import FileModal from '../FileModal.jsx';
import Markdown from '../Markdown.jsx';
import { TurnActions } from './TurnActions.jsx';

/**
 * The images attached to a user message.
 *
 * They are served from the session's attachment store (content-addressed, so the URL is stable and
 * the browser caches it hard); `width`/`height` come from the transcript, so the layout does not
 * jump while the bytes arrive. The caption is the file name the user picked.
 *
 * Clicking one opens it in the **file modal** (`FileModal.jsx`) — the dialog a `read_image` card and
 * the Files tab already use, where it is drawn at the size the browser has and can be expanded to
 * the whole area — instead of a browser tab. The picture is a `<button>` for that reason: it goes
 * nowhere, it opens something over the page.
 */
function AttachmentImages({ sessionId, images, className = 'msg__images' }) {
  const [opened, setOpened] = useState(null);
  if (!images || images.length === 0) return null;
  return (
    <div className={className} aria-label="Attached images">
      {images.map((image, index) => (
        <button
          key={`${image.name}-${index}`}
          type="button"
          className="msg__image-link"
          onClick={() => setOpened(image)}
          title={`${image.name} — ${image.width}×${image.height}`}
        >
          <img
            className="msg__image"
            src={attachmentUrl(sessionId, image.name)}
            alt={image.name}
            width={image.width || undefined}
            height={image.height || undefined}
            loading="lazy"
          />
        </button>
      ))}
      {opened && (
        <FileModal
          sessionId={sessionId}
          path={opened.name}
          kind="image"
          bytes={opened.bytes}
          src={attachmentUrl(sessionId, opened.name)}
          onClose={() => setOpened(null)}
        />
      )}
    </div>
  );
}

/// The `user` row: the operator's message, with any attached images above its text, and the copy
/// affordance under the bubble.
function UserRow({ className, sessionId, text, images }) {
  return (
    <li className={className}>
      <div className="msg__bubble">
        <AttachmentImages sessionId={sessionId} images={images} />
        {/* An image-only message has no caption to render. */}
        {text ? <Markdown>{text}</Markdown> : null}
      </div>
      <TurnActions text={text} label="Copy this message" />
    </li>
  );
}

export default UserRow;
