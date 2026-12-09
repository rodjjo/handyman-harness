// The **file modal**: one picture or one text file, shown big.
//
// The Files tab's viewer is a pane in a narrow column, which is fine for a glance and wrong for a
// screenshot or a source file — so a picture and a text file each get a **View** button that opens
// it here, where it is drawn at the size the browser can give it. A picture *also* opens here when
// it is clicked, from the viewer's pane and from a `read_image` card in the conversation
// (`ReadImagePreview.jsx`), so no image ever leaves the app for a browser tab. A sound and a film do
// not need this: their own players already are everything there is to see, which is why a film gets
// a **Full screen** button in the pane instead (see `FilesPanel.jsx`).
//
// **Expand** fills the whole browser area and **Restore** puts the dialog back, both from the
// header's top-right (where the operator is already looking, and where the close button lives).
// Escape and the × close it, like every other dialog in the app.
//
// A picture is fetched from the session's file endpoint under the `salt` the caller viewed it with,
// so the dialog draws the very bytes its card drew (`readImage.js`) — unless the caller hands the
// URL over itself (`src`), which is what a message's **attached image** does: those bytes live in
// the session's attachment store, not in the workspace.
//
// A text file **wraps** here. The dialog is the "read it properly" viewer, and a long line that ran
// past the right edge would put a horizontal scrollbar across the bottom of the window — which is
// what the operator asked this not to do. The pane keeps the other behaviour (see `CodeView.jsx`),
// because a narrow column that re-flowed source code would be harder to read than one that is
// pushed sideways.

import { useEffect, useState } from 'react';
import CodeView from './CodeView.jsx';
import { formatBytes } from './attachments.js';
import { languageOf } from './fileLanguage.js';
import { sessionFileUrl } from './readImage.js';

export default function FileModal({ sessionId, path, kind, bytes, content = '', truncated = false, salt = '', src: givenSrc, onClose }) {
  const [expanded, setExpanded] = useState(false);

  useEffect(() => {
    const onKey = (event) => {
      if (event.key === 'Escape') onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const src = givenSrc ?? sessionFileUrl(sessionId, path, salt);

  return (
    <div
      className={`modal-overlay file-modal__overlay${expanded ? ' file-modal__overlay--full' : ''}`}
      role="dialog"
      aria-modal="true"
      aria-label={`View ${path}`}
    >
      <div className={`modal file-modal${expanded ? ' file-modal--full' : ''}`}>
        <header className="modal__header file-modal__head">
          <span className="file-modal__path" title={path}>{path}</span>
          {typeof bytes === 'number' && <span className="file-modal__size">{formatBytes(bytes)}</span>}
          <button
            type="button"
            className="file-modal__expand"
            aria-pressed={expanded}
            onClick={() => setExpanded((value) => !value)}
            title={expanded ? 'Restore the dialog' : 'Expand to the whole browser area'}
          >
            {expanded ? 'Restore' : 'Expand'}
          </button>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>
        <div className={`modal__body file-modal__body file-modal__body--${kind}`}>
          {kind === 'image' ? (
            <img className="file-modal__image" src={src} alt={path} />
          ) : (
            <>
              {/* The pane truncates a long file, and the dialog holds the same truncated text — so
                  it says the same thing rather than pretending it is the whole file. */}
              {truncated && (
                <p className="file-modal__note" role="status">
                  Showing the first {formatBytes(content.length)} of {formatBytes(bytes)}.
                </p>
              )}
              <CodeView text={content} language={languageOf(path)} wrap />
            </>
          )}
        </div>
      </div>
    </div>
  );
}
