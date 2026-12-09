// The **read_image** projection: what an image read means to the browser.
//
// `read_image` returns the spec's structured visual-attachment block as its tool result — never the
// bytes:
//
//     {"type":"image","source":{"type":"file_path","file_path":"shots/screen.png"},"format":"png"}
//
// That JSON is the contract (the Rust side has its own tests for producing it), so the browser can
// turn a result into a picture without the backend carrying a second, parallel description of the
// same read. The path is what the reader needs; the bytes come from the session's own file endpoint
// (`sessionFileUrl`), which resolves them through the session's workspace root and the same path
// policy the tool itself read through — so "what the agent could read, the operator watching it can
// see" and nothing more.
//
// Pure functions, tested directly in `tests/ReadImage.test.jsx`.

/** The harness's tool-error prefix for this tool (mirrors `harness_tools::ToolError::as_content`). */
export const READ_IMAGE_ERROR_PREFIX = "Error running tool 'read_image': ";

/** The tool name whose calls and results render as pictures. */
export const READ_IMAGE_TOOL_NAME = 'read_image';

/**
 * The path a `read_image` call was made with, from its raw JSON arguments.
 *
 * The schema names `file_path`; the tools also accept the `path` alias, so a call written either way
 * still finds its target while the result is in flight.
 */
export function readImagePathFromArguments(argumentsText) {
  if (typeof argumentsText !== 'string' || argumentsText.trim() === '') return null;
  try {
    const parsed = JSON.parse(argumentsText);
    const path = parsed?.file_path ?? parsed?.path;
    return typeof path === 'string' && path.trim() !== '' ? path.trim() : null;
  } catch {
    return null;
  }
}

/**
 * Read one `read_image` result.
 *
 * Returns `{ state: 'result', path, format }` for the structured attachment block, `{ state: 'error',
 * message }` for the tool's own failure envelope, and `null` for anything else — an older backend, a
 * different tool, a shape we do not understand — so the caller can show the raw text instead of
 * pretending to understand it.
 */
export function parseReadImage(content) {
  if (typeof content !== 'string' || content === '') return null;
  if (content.startsWith(READ_IMAGE_ERROR_PREFIX)) {
    return { state: 'error', message: content.slice(READ_IMAGE_ERROR_PREFIX.length).trim() };
  }
  if (!content.trimStart().startsWith('{')) return null;
  let parsed;
  try {
    parsed = JSON.parse(content);
  } catch {
    return null;
  }
  if (parsed?.type !== 'image') return null;
  const path = parsed?.source?.file_path;
  if (typeof path !== 'string' || path.trim() === '') return null;
  return {
    state: 'result',
    path: path.trim(),
    format: typeof parsed.format === 'string' ? parsed.format : '',
  };
}

/// The path of a successful `read_image` result, or `null` when the text is not one.
export function readImagePath(content) {
  return parseReadImage(content)?.path ?? null;
}

/**
 * A short, fresh token for one viewing of a file.
 *
 * The browser keys a picture by its URL, and a `src` that does not change is never asked for again —
 * so a file that was rewritten under the same path would keep showing the bytes of the first look.
 * (The endpoint answers `no-cache`, which makes a *request* revalidate; it cannot make one happen.)
 * The token is appended to the URL and ignored by the server: it exists only so looking twice is two
 * URLs, and so two sets of bytes.
 */
export function cacheSalt() {
  return Math.random().toString(36).slice(2, 10);
}

/**
 * The URL one of the session's workspace files is served from.
 *
 * A GET, same-origin, and relative like `attachmentUrl`: the served page and the API share an
 * origin, so an `<img>` can point straight at it. The optional `salt` (see `cacheSalt`) is a
 * parameter the server does not read; passing a fresh one is how a viewer asks for the file *again*
 * rather than for the copy the browser already has. Without one the URL is the file's own, which is
 * what a stable reference — and the tests below — want.
 */
export function sessionFileUrl(sessionId, path, salt = '') {
  const url = `/api/sessions/${encodeURIComponent(sessionId ?? '')}/file?path=${encodeURIComponent(path ?? '')}`;
  return salt ? `${url}&v=${encodeURIComponent(salt)}` : url;
}
