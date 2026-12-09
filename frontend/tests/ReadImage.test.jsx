import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, within } from '@testing-library/react';
import Chat from '../src/Chat.jsx';
import MessageItem from '../src/MessageItem.jsx';
import {
  parseReadImage,
  readImagePath,
  readImagePathFromArguments,
  sessionFileUrl,
} from '../src/readImage.js';

/**
 * The **read_image** card.
 *
 * `read_image` returns the spec's structured attachment block — a JSON envelope naming the file, not
 * the bytes — so the conversation used to show a reader that JSON and nothing else. The card turns
 * it back into the picture: the path is the caption, the bytes come from the session's own file
 * endpoint, and the envelope itself is not repeated on screen. A result the parser does not
 * recognise (an older backend, a different tool) keeps its raw text rather than vanishing.
 */

const BLOCK = JSON.stringify({
  type: 'image',
  source: { type: 'file_path', file_path: 'shots/screen.png' },
  format: 'png',
});

const CALL = { index: 0, call_id: 'c1', name: 'read_image', arguments: '{"file_path":"shots/screen.png"}' };
const ERROR = "Error running tool 'read_image': No such file 'shots/screen.png'";

/// Open a `<details>` the way a reader does. happy-dom does not toggle one from a summary click on
/// its own, so set the state and let the row hear about it — exactly what the browser does.
function open(container, selector) {
  const details = container.querySelector(selector);
  details.open = true;
  fireEvent(details, new Event('toggle'));
  return details;
}

afterEach(() => cleanup());

describe('readImage.js — the projection', () => {
  it('reads the structured attachment block', () => {
    expect(parseReadImage(BLOCK)).toEqual({ state: 'result', path: 'shots/screen.png', format: 'png' });
    expect(readImagePath(BLOCK)).toBe('shots/screen.png');
  });

  it('reads the tool\'s own failure envelope', () => {
    expect(parseReadImage(ERROR)).toEqual({ state: 'error', message: "No such file 'shots/screen.png'" });
  });

  it('stays out of the way of anything it does not understand', () => {
    // Ordinary tool output, a different JSON shape, a JSON block whose path is empty, and text that
    // merely starts with a brace: all `null`, so the caller shows the raw row instead.
    expect(parseReadImage('Read \'a.txt\': 1│hello')).toBeNull();
    expect(parseReadImage('{"type":"text","source":{}}')).toBeNull();
    expect(parseReadImage('{"type":"image","source":{"file_path":"  "}}')).toBeNull();
    expect(parseReadImage('{ not json')).toBeNull();
    expect(parseReadImage('')).toBeNull();
    expect(parseReadImage(undefined)).toBeNull();
    // An unparsable format is still an image: the path is what the card needs.
    expect(parseReadImage('{"type":"image","source":{"file_path":"a.png"}}')?.path).toBe('a.png');
  });

  it('finds the path a pending call named, under either argument name', () => {
    expect(readImagePathFromArguments('{"file_path":"a/b.png"}')).toBe('a/b.png');
    // The tools accept the `path` alias, so a call that used it still shows its target.
    expect(readImagePathFromArguments('{"path":"c.png"}')).toBe('c.png');
    expect(readImagePathFromArguments('{"file_path":"  "}')).toBeNull();
    expect(readImagePathFromArguments('{ not json')).toBeNull();
    expect(readImagePathFromArguments('')).toBeNull();
  });

  it('builds the session-scoped URL the bytes come from', () => {
    expect(sessionFileUrl('s1', 'shots/screen.png')).toBe('/api/sessions/s1/file?path=shots%2Fscreen.png');
    // A path with a space or a `?` is escaped: it is a query parameter, not a path segment.
    expect(sessionFileUrl('s1', 'my shots/a b.png?x')).toBe('/api/sessions/s1/file?path=my%20shots%2Fa%20b.png%3Fx');
    expect(sessionFileUrl('', '')).toBe('/api/sessions//file?path=');
  });

  it('appends a salt the server ignores, so one path can be fetched more than once', () => {
    // The salt is what makes a second look at the same path a different URL — and so a request the
    // browser cannot answer out of its cache. No salt keeps the file's own URL.
    expect(sessionFileUrl('s1', 'a.png', 'v1')).toBe('/api/sessions/s1/file?path=a.png&v=v1');
    expect(sessionFileUrl('s1', 'a.png', '')).toBe('/api/sessions/s1/file?path=a.png');
    expect(sessionFileUrl('s1', 'a.png')).toBe('/api/sessions/s1/file?path=a.png');
  });
});

describe('MessageItem — one read_image call', () => {
  it("keeps the call's name, arguments and result, and adds the picture under them", () => {
    // The row is what it always was — `read_image`, its arguments, the structured block the tool
    // returned — with the picture the block named drawn beneath: the preview is an addition, not a
    // replacement.
    const results = new Map([['c1', BLOCK]]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={results} sessionId="s1" />);

    const batch = container.querySelector('.msg--tools');
    expect(batch.querySelector('.msg__summary-label').textContent).toContain('read_image');
    expect(batch.querySelector('.msg__summary-label').textContent).toContain('ok');
    expect(batch.querySelector('.msg__tool').textContent).toBe('read_image');
    expect(batch.querySelector('.msg__args').textContent).toBe('{"file_path":"shots/screen.png"}');
    expect(batch.querySelector('.msg__body').textContent).toBe(BLOCK);

    const preview = batch.querySelector('.image-preview');
    expect(preview).not.toBeNull();
    const image = preview.querySelector('.image-preview__image');
    // The path, plus a salt: the browser keys a picture by its URL, so the salt is what lets a second
    // read of the same file reach the server instead of the browser's copy of the first.
    expect(image.getAttribute('src')).toMatch(/^\/api\/sessions\/s1\/file\?path=shots%2Fscreen\.png&v=[a-z0-9]+$/);
    expect(image.getAttribute('alt')).toBe('PNG image');
    expect(preview.querySelector('.image-preview__path').textContent).toBe('shots/screen.png');
  });

  it('opens the picture in the dialog — not a browser tab — and expands like a source file', async () => {
    const results = new Map([['c1', BLOCK]]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={results} sessionId="s1" />);

    // The card is a button, and there is no anchor anywhere in it: nothing here leaves the app.
    const card = container.querySelector('.image-preview__link');
    expect(card.tagName).toBe('BUTTON');
    expect(container.querySelector('.image-preview a')).toBeNull();

    fireEvent.click(card);
    const dialog = await screen.findByRole('dialog', { name: 'View shots/screen.png' });
    // The dialog draws the very bytes the card drew — the same URL, salt and all.
    expect(dialog.querySelector('.file-modal__image').getAttribute('src'))
      .toBe(container.querySelector('.image-preview__image').getAttribute('src'));
    expect(dialog.querySelector('.file-modal__body--image')).not.toBeNull();

    // Expand fills the browser area; Restore, in the same top-right corner, puts it back.
    const modal = dialog.querySelector('.file-modal');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Expand' }));
    expect(modal.classList.contains('file-modal--full')).toBe(true);
    expect(dialog.classList.contains('file-modal__overlay--full')).toBe(true);
    fireEvent.click(within(dialog).getByRole('button', { name: 'Restore' }));
    expect(modal.classList.contains('file-modal--full')).toBe(false);

    // Escape closes the dialog and leaves the card where it was.
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: /^View / })).toBeNull());
    expect(container.querySelector('.image-preview__image')).not.toBeNull();
  });

  it('gives a second read of the same path its own URL, so stale bytes cannot be re-shown', () => {
    // The bug this guards: the server side rewrites a file while its path stays the same, the agent
    // reads it again, and the card still shows the first picture because the `src` never changed. The
    // two cards name the same file and must not share a URL.
    const results = new Map([['c1', BLOCK], ['c2', BLOCK]]);
    const calls = [CALL, { ...CALL, index: 1, call_id: 'c2' }];
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: calls }} results={results} sessionId="s1" />);
    const srcs = [...container.querySelectorAll('.image-preview__image')].map((img) => img.getAttribute('src'));
    expect(srcs).toHaveLength(2);
    expect(srcs[0]).toContain('path=shots%2Fscreen.png&v=');
    expect(srcs[1]).toContain('path=shots%2Fscreen.png&v=');
    expect(srcs[0]).not.toBe(srcs[1]);
  });

  it("is inside the tool row's own fold, so a tall picture is put away with the batch", () => {
    // The fold is the tool row itself (closed by default, like every other bulky row): the picture
    // appears when the reader opens the row, and folding it away takes the picture with it.
    const results = new Map([['c1', BLOCK]]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={results} sessionId="s1" />);
    const batch = container.querySelector('details.msg--tools');
    expect(batch.open).toBe(false);
    // The preview is in the row's body (after the summary), not beside it.
    expect(batch.querySelector('summary .image-preview')).toBeNull();
    expect(batch.querySelector('.msg__list .image-preview')).not.toBeNull();
  });

  it('draws nothing extra while the read is still in flight', () => {
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={new Map()} sessionId="s1" />);
    expect(container.querySelector('.msg__summary-label').textContent).toContain('running');
    expect(container.querySelector('.image-preview')).toBeNull();
    // The arguments are still there, so the path is in the row from the start.
    expect(container.querySelector('.msg__args').textContent).toContain('shots/screen.png');
  });

  it("draws no picture when the read failed (the row's own words are the story)", () => {
    const results = new Map([['c1', ERROR]]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={results} sessionId="s1" />);
    expect(container.querySelector('.msg__summary-label').textContent).toContain('error');
    expect(container.querySelector('.image-preview')).toBeNull();
    expect(container.querySelector('.msg__body').textContent).toBe(ERROR);
  });

  it('leaves a result it cannot read as plain text', () => {
    const results = new Map([['c1', 'something else entirely']]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: [CALL] }} results={results} sessionId="s1" />);
    expect(container.querySelector('.image-preview')).toBeNull();
    expect(container.querySelector('.msg__body').textContent).toBe('something else entirely');
  });

  it('keeps a mixed batch together: the picture under its own call', () => {
    const calls = [CALL, { index: 1, call_id: 'c2', name: 'bash', arguments: '{"command":"ls"}' }];
    const results = new Map([['c1', BLOCK], ['c2', 'a.txt']]);
    const { container } = render(<MessageItem item={{ id: 'r1', type: 'tool_calls', tool_calls: calls }} results={results} sessionId="s1" />);
    expect(container.querySelectorAll('.msg--tools')).toHaveLength(1);
    expect(container.querySelectorAll('.image-preview')).toHaveLength(1);
    const items = container.querySelectorAll('.msg__list > li');
    expect(items).toHaveLength(2);
    expect(items[0].querySelector('.image-preview')).not.toBeNull();
    expect(items[0].querySelector('.msg__tool').textContent).toBe('read_image');
    expect(items[1].querySelector('.image-preview')).toBeNull();
    expect(items[1].querySelector('.msg__tool').textContent).toBe('bash');
  });

  it('draws the picture inside a stand-alone result row too', () => {
    // A result whose call row is gone (compacted away, restored from an older shape) keeps its fold
    // — and gains the same preview inside it.
    const { container } = render(
      <MessageItem item={{ id: 'r9', type: 'tool_result', call_id: 'c1', content: BLOCK }} sessionId="s1" />,
    );
    const result = container.querySelector('details.msg--result');
    expect(result.querySelector('.msg__body').textContent).toBe(BLOCK);
    expect(result.querySelector('.image-preview__image')).not.toBeNull();
    // Any other standalone result is untouched.
    cleanup();
    const plain = render(<MessageItem item={{ id: 'r9', type: 'tool_result', call_id: 'c1', content: 'output' }} sessionId="s1" />);
    expect(plain.container.querySelector('.image-preview')).toBeNull();
    expect(plain.container.querySelector('.msg--result')).not.toBeNull();
  });

  it('reaches the preview from the conversation, with the session the bytes are served from', () => {
    const rows = [
      { id: 'r1', type: 'tool_calls', tool_calls: [CALL] },
      { id: 'r2', type: 'tool_result', call_id: 'c1', content: BLOCK },
      { id: 'r3', type: 'content', text: 'the screen looks right' },
    ];
    const { container } = render(<Chat items={rows} sending={false} conversationId="sess-7" onSubmit={() => {}} />);
    const image = container.querySelector('.image-preview__image');
    expect(image.getAttribute('src')).toMatch(/^\/api\/sessions\/sess-7\/file\?path=shots%2Fscreen\.png&v=[a-z0-9]+$/);
    expect(screen.getByText('the screen looks right')).toBeInTheDocument();
  });
});
