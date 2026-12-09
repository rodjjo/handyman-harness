import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import Chat from '../src/Chat.jsx';
import MessageItem from '../src/MessageItem.jsx';
import {
  MAX_ATTACHMENTS,
  MAX_ATTACHMENT_BYTES,
  attachmentPayload,
  attachmentUrl,
  formatBytes,
  readAttachment,
} from '../src/attachments.js';

/**
 * **Vision input, the browser half**: attaching images to a message.
 *
 * The composer reads each picked file into a `data:` URL (which previews *and* uploads — one
 * representation, no server round-trip before sending), the request carries them, and the backend
 * bounds them to 1080×1080 before the model sees them. The conversation renders the stored
 * attachment back, from the session's attachment store.
 *
 * These tests cover the browser's side of that contract: reading a file, refusing one that cannot
 * work, sending, and rendering.
 */

/** A `File` of `size` bytes (without allocating them) with the given media type. */
function fakeFile(name = 'shot.png', type = 'image/png', size = 1024) {
  const file = new File(['x'], name, { type });
  Object.defineProperty(file, 'size', { value: size });
  return file;
}

describe('attachments — reading a picked file', () => {
  it('reads an image into the data URL the API accepts', async () => {
    const attachment = await readAttachment(fakeFile('screenshot.png', 'image/png'));
    expect(attachment.name).toBe('screenshot.png');
    expect(attachment.mediaType).toBe('image/png');
    expect(attachment.dataUrl.startsWith('data:image/png;base64,')).toBe(true);
    // The request body's view of it: the data URL and the declared type, which is what the
    // backend strips and re-detects from the bytes.
    expect(attachmentPayload(attachment)).toEqual({ data: attachment.dataUrl, media_type: 'image/png' });
  });

  it('refuses what the backend would refuse, with a sentence', async () => {
    await expect(readAttachment(fakeFile('notes.txt', 'text/plain'))).rejects.toThrow(/is not an image/);
    await expect(readAttachment(fakeFile('huge.png', 'image/png', MAX_ATTACHMENT_BYTES + 1))).rejects.toThrow(/limit is/);
    await expect(readAttachment(null)).rejects.toThrow(/no file/);
  });

  it('builds the URL the stored attachment is served from', () => {
    expect(attachmentUrl('s1', 'abc.png')).toBe('/api/attachments/s1/abc.png');
    // A name or id with a slash cannot escape the session's directory (and the server refuses it).
    expect(attachmentUrl('s 1', 'a/b.png')).toBe('/api/attachments/s%201/a%2Fb.png');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(2048)).toBe('2 KB');
    expect(formatBytes(3 * 1024 * 1024)).toBe('3.0 MB');
  });
});

describe('Chat — attaching images', () => {
  afterEach(() => cleanup());

  const props = (extra = {}) => ({
    items: [{ id: 'u1', type: 'user', text: 'hi' }],
    status: 'online',
    sending: false,
    onSubmit: () => {},
    conversationId: 's1',
    ...extra,
  });

  it('shows a chip for a picked image and sends it with the message', async () => {
    const onSubmit = vi.fn();
    const { container } = render(<Chat {...props({ onSubmit })} />);
    const input = container.querySelector('.chat__attach-input');

    fireEvent.change(input, { target: { files: [fakeFile('diagram.png')] } });
    // The chip appears with the file name (the preview is the picked bytes).
    await waitFor(() => expect(screen.getByText('diagram.png')).toBeTruthy());
    const preview = container.querySelector('.chat__attachment-image');
    expect(preview.getAttribute('src').startsWith('data:image/png;base64,')).toBe(true);

    fireEvent.change(screen.getByLabelText('Message input'), { target: { value: 'what is this?' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(onSubmit).toHaveBeenCalledTimes(1);
    const [text, attachments] = onSubmit.mock.calls[0];
    expect(text).toBe('what is this?');
    expect(attachments).toHaveLength(1);
    expect(attachments[0].name).toBe('diagram.png');

    // The composer is ready for the next message: the chips are consumed by the send.
    await waitFor(() => expect(container.querySelector('.chat__attachment-image')).toBeNull());
  });

  it('lets the operator drop a chip before sending, and refuses what cannot work', async () => {
    const onSubmit = vi.fn();
    const { container } = render(<Chat {...props({ onSubmit })} />);
    const input = container.querySelector('.chat__attach-input');

    fireEvent.change(input, { target: { files: [fakeFile('keep.png'), fakeFile('drop.png')] } });
    await waitFor(() => expect(screen.getByText('drop.png')).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Remove drop.png' }));
    expect(screen.queryByText('drop.png')).toBeNull();
    expect(screen.getByText('keep.png')).toBeTruthy();

    // A file that is not an image is refused in the composer, with the reason on screen.
    fireEvent.change(input, { target: { files: [fakeFile('notes.txt', 'text/plain')] } });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/is not an image/));

    // Only the one surviving image is sent.
    fireEvent.change(screen.getByLabelText('Message input'), { target: { value: 'look' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(onSubmit.mock.calls[0][1]).toHaveLength(1);
    expect(onSubmit.mock.calls[0][1][0].name).toBe('keep.png');
  });

  it('caps how many images one message may carry', async () => {
    const { container } = render(<Chat {...props()} />);
    const input = container.querySelector('.chat__attach-input');
    const tooMany = Array.from({ length: MAX_ATTACHMENTS + 1 }, (_, i) => fakeFile(`p${i}.png`));
    fireEvent.change(input, { target: { files: tooMany } });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(new RegExp(`at most ${MAX_ATTACHMENTS}`)));
    expect(container.querySelectorAll('.chat__attachment-image')).toHaveLength(MAX_ATTACHMENTS);
  });

  it('accepts an image-only message, and disables attaching when the model cannot see', async () => {
    const onSubmit = vi.fn();
    const { container } = render(<Chat {...props({ onSubmit })} />);
    fireEvent.change(container.querySelector('.chat__attach-input'), { target: { files: [fakeFile('only.png')] } });
    await waitFor(() => expect(screen.getByText('only.png')).toBeTruthy());
    // No text at all: the picture is the message.
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(onSubmit.mock.calls[0][0]).toBe('');
    expect(onSubmit.mock.calls[0][1]).toHaveLength(1);

    // The operator declared this model vision-less: the control says why instead of uploading
    // something the route cannot take.
    cleanup();
    const { container: blind } = render(<Chat {...props({ modelVision: false })} />);
    const button = blind.querySelector('.chat__attach');
    expect(button.disabled).toBe(true);
    expect(button.getAttribute('title')).toMatch(/not declared vision-capable/);
  });
});

describe('MessageItem — rendering an attached image', () => {
  afterEach(() => cleanup());

  const item = {
    id: 'u1',
    type: 'user',
    text: 'what is in this?',
    images: [{ name: 'shot.png', media_type: 'image/png', width: 1080, height: 540, path: '/db/attachments/s1/shot.png' }],
  };

  it('shows the image from the session attachment store, above the caption', () => {
    const { container } = render(<MessageItem item={item} sessionId="s1" />);
    const image = container.querySelector('.msg__image');
    expect(image.getAttribute('src')).toBe('/api/attachments/s1/shot.png');
    expect(image.getAttribute('alt')).toBe('shot.png');
    // The declared size is used, so the layout does not jump while the bytes arrive.
    expect(image.getAttribute('width')).toBe('1080');
    expect(image.getAttribute('height')).toBe('540');
    expect(screen.getByText('what is in this?')).toBeTruthy();
  });

  it('opens the picture in the file modal instead of a browser tab', async () => {
    // The same dialog a `read_image` card and the Files tab use: the picture large, Expand, and
    // Escape/× to close. Nothing navigates away from the conversation.
    const { container } = render(<MessageItem item={item} sessionId="s1" />);
    const link = container.querySelector('.msg__image-link');
    expect(link.tagName).toBe('BUTTON');
    expect(link.getAttribute('href')).toBeNull();
    expect(screen.queryByRole('dialog')).toBeNull();

    fireEvent.click(link);

    const dialog = await screen.findByRole('dialog');
    expect(dialog.getAttribute('aria-label')).toBe('View shot.png');
    expect(dialog.querySelector('.file-modal__image').getAttribute('src')).toBe('/api/attachments/s1/shot.png');
    expect(screen.getByTitle('shot.png')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Expand' })).toBeTruthy();

    // Escape closes it, leaving the conversation as it was.
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());

    // …and the × does too, on a second look.
    fireEvent.click(link);
    fireEvent.click((await screen.findByRole('dialog')).querySelector('.modal__close'));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('renders an image-only message, and leaves an image-less one alone', () => {
    const { container } = render(<MessageItem item={{ ...item, text: '' }} sessionId="s1" />);
    expect(container.querySelector('.msg__image')).toBeTruthy();
    cleanup();
    const { container: plain } = render(<MessageItem item={{ id: 'u2', type: 'user', text: 'no picture' }} sessionId="s1" />);
    expect(plain.querySelector('.msg__image')).toBeNull();
    expect(screen.getByText('no picture')).toBeTruthy();
  });
});
