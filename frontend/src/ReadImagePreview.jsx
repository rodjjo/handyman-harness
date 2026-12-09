// The **image preview**: the picture a `read_image` call loaded, drawn inside the tool row that
// made the call.
//
// It is an *addition* to the row, not a replacement for it: the row keeps everything it always had —
// the tool's name, its arguments, the result the model read (the spec's structured attachment block)
// — and this puts the picture beside them, which is the one thing the block could only name. The
// path comes from that block (or, while the call is in flight, from its arguments) and the bytes
// from the session's own file endpoint: the same workspace root and the same path policy the tool
// read through.
//
// A result the parser does not recognise (an older backend, a failure, a different tool) draws
// nothing: its text is already in the row, and the row is the authority on what happened.
//
// Clicking the picture opens it in the **file modal** (`FileModal.jsx`) — the same dialog a source
// file gets, so it can be read at the size the browser has and expanded to the whole area — rather
// than a browser tab. The URL carries a fresh salt per card, because the file behind the path can be
// rewritten while the path stays the same, and a `src` that never changes is a `src` the browser
// never asks for again.

import { useState } from 'react';
import FileModal from './FileModal.jsx';
import { cacheSalt, parseReadImage, readImagePathFromArguments, sessionFileUrl } from './readImage.js';

/// The `alt` text for a detected container, so a reader without the picture still knows its kind.
const FORMAT_LABEL = {
  png: 'PNG image',
  jpeg: 'JPEG image',
  jpg: 'JPEG image',
  gif: 'GIF image',
  webp: 'WebP image',
};

export default function ReadImagePreview({ call, content, sessionId = '' }) {
  const [open, setOpen] = useState(false);
  // One salt for this card's whole life: stable across re-renders (no repeated downloads), fresh for
  // every read (a new call is a new card), so a second look at the same path is a second URL.
  const [salt] = useState(cacheSalt);
  const parsed = parseReadImage(content);
  if (parsed?.state !== 'result') return null;
  // The path the result reports; the call's own arguments are the fallback while it is in flight.
  const path = parsed.path || readImagePathFromArguments(call?.arguments) || '';
  const url = sessionFileUrl(sessionId, path, salt);

  return (
    <>
      <figure className="image-preview">
        <button
          type="button"
          className="image-preview__link"
          onClick={() => setOpen(true)}
          title={`Open ${path} full size`}
        >
          <img
            className="image-preview__image"
            src={url}
            alt={FORMAT_LABEL[parsed.format] ?? 'Read image'}
            loading="lazy"
          />
        </button>
        <figcaption className="image-preview__path" title={path}>{path}</figcaption>
      </figure>
      {open && (
        <FileModal
          sessionId={sessionId}
          path={path}
          kind="image"
          salt={salt}
          onClose={() => setOpen(false)}
        />
      )}
    </>
  );
}
