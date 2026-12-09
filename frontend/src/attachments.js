// Attaching images to a message — the browser half of vision input.
//
// The composer lets the operator pick image files; each one is read here into the shape both the
// **preview** and the **API** need. Reading the file gives a `data:` URL directly, which is what
// the request body sends (the backend decodes it, bounds it to 1080×1080 *pixels in total*, stores the
// result and hands the model an OpenAI `image_url` part). Using one representation for preview and
// upload means the operator sees exactly the bytes that were picked, with no server round-trip to
// show them.
//
// The limits here *mirror* the backend's (`harness_images::MAX_UPLOAD_BYTES`,
// `MAX_IMAGES_PER_MESSAGE`). They exist so an obviously impossible attachment is refused in the
// composer, with a sentence, rather than after a multi-megabyte upload — the backend stays the
// authority either way.

/** How many images one message may carry (mirrors `MAX_IMAGES_PER_MESSAGE`). */
export const MAX_ATTACHMENTS = 4;

/** The largest upload the backend will decode (mirrors `harness_images::MAX_UPLOAD_BYTES`). */
export const MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;

/** The URL a stored attachment is served from. */
export function attachmentUrl(sessionId, name) {
  return `/api/attachments/${encodeURIComponent(sessionId ?? '')}/${encodeURIComponent(name ?? '')}`;
}

/** A short human size, for the attachment chips. */
export function formatBytes(bytes) {
  const value = Number(bytes) || 0;
  if (value < 1024) return `${value} B`;
  if (value < 1024 * 1024) return `${Math.round(value / 1024)} KB`;
  return `${(value / (1024 * 1024)).toFixed(1)} MB`;
}

/**
 * Read one picked file into an attachment.
 *
 * Resolves to `{ name, mediaType, dataUrl, bytes }`. Rejects with a sentence fit for the composer
 * when the file is not an image or is larger than the backend will accept.
 */
export function readAttachment(file) {
  return new Promise((resolve, reject) => {
    if (!file) {
      reject(new Error('no file was picked'));
      return;
    }
    const mediaType = file.type || '';
    if (!mediaType.startsWith('image/')) {
      reject(new Error(`"${file.name}" is not an image`));
      return;
    }
    if (file.size > MAX_ATTACHMENT_BYTES) {
      reject(new Error(`"${file.name}" is ${formatBytes(file.size)}; the limit is ${formatBytes(MAX_ATTACHMENT_BYTES)}`));
      return;
    }
    const reader = new FileReader();
    reader.onerror = () => reject(new Error(`"${file.name}" could not be read`));
    reader.onload = () => {
      const dataUrl = typeof reader.result === 'string' ? reader.result : '';
      if (!dataUrl.startsWith('data:')) {
        reject(new Error(`"${file.name}" could not be read`));
        return;
      }
      resolve({ name: file.name || 'image', mediaType: mediaType || 'image/*', dataUrl, bytes: file.size });
    };
    reader.readAsDataURL(file);
  });
}

/** The request body's view of one attachment (`{ data, media_type }`). */
export function attachmentPayload(attachment) {
  return { data: attachment.dataUrl, media_type: attachment.mediaType };
}
