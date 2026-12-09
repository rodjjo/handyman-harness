import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act } from '@testing-library/react';
import VmConsole from '../src/VmConsole.jsx';

/**
 * The serial console as a **terminal** (`specs/qemu-vms-specs.md` §5).
 *
 * These tests drive the real `xterm.js` — it renders under happy-dom — so what they pin is the pane an
 * operator actually gets: one surface for output and input, the guest's control characters passed
 * through untouched (`Ctrl+C` is an interrupt, not a copy of nothing), the program's own colours, and
 * the retained scrollback replayed when the pane opens.
 */

const SESSION = 'sess-1';
const VM = 'vm-1';

function fakeSocket() {
  return {
    sent: [],
    closed: false,
    send(text) {
      this.sent.push(text);
    },
    close() {
      this.closed = true;
    },
  };
}

function fakeClient(overrides = {}) {
  const socket = overrides.socket ?? fakeSocket();
  return {
    openVmSocket: vi.fn(() => socket),
    readVmConsole: vi.fn(async () => ({ status: 'ok', cursor: 0, data: '', truncated: false })),
    writeVmConsole: vi.fn(async () => ({ status: 'ok', written: 1 })),
    ...overrides,
    socket,
  };
}

/// The terminal parses and renders on its own schedule: let it.
const settle = async () => {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 30));
  });
};

/// The pane's drawn text, which is what the operator reads.
const drawn = () => document.querySelector('.vm__terminal-surface')?.textContent ?? '';

/// Eight bytes little-endian, exactly what the relay sends as its position (`§5`).
function cursorFrame(cursor) {
  const bytes = new Uint8Array(8);
  new DataView(bytes.buffer).setUint32(0, cursor % 2 ** 32, true);
  new DataView(bytes.buffer).setUint32(4, Math.floor(cursor / 2 ** 32), true);
  return bytes.buffer;
}

/// Press a key the way a browser does, on xterm's own input surface.
async function press(key, options = {}) {
  const input = await screen.findByLabelText('Console input');
  fireEvent.keyDown(input, { key, keyCode: options.keyCode ?? 0, ...options });
}

afterEach(cleanup);

describe('the console is a terminal', () => {
  it('is one surface for output and input — no line box, no Send button', async () => {
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');

    // xterm's own DOM: the pane is the terminal, and the keyboard belongs to it.
    expect(document.querySelector('.vm__terminal-surface .xterm')).toBeTruthy();
    expect(document.querySelector('.vm__terminal-surface .xterm-helper-textarea')).toBeTruthy();
    expect(screen.getByLabelText('Console output')).toBeTruthy();
    // The split the pane used to have is gone: no input field, no send button to press.
    expect(screen.queryByRole('button', { name: 'Send' })).toBeNull();
    expect(document.querySelector('.vm__terminal input')).toBeNull();
  });

  it('passes the operator’s keys through as the guest’s own bytes', async () => {
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} controls />);
    await screen.findByLabelText('Console input');

    // A letter, `Ctrl+C`, Enter and an arrow: a terminal's four canonical keys, each of which has to
    // reach the guest as the byte its tty expects — `\x03` is the interrupt, `\r` is the return, and
    // the arrow is the escape sequence readline and every other line editor understands.
    await press('l', { keyCode: 76 });
    await press('c', { keyCode: 67, ctrlKey: true });
    await press('Enter', { keyCode: 13 });
    await press('ArrowUp', { keyCode: 38 });
    await settle();

    expect(client.socket.sent).toEqual(['l', '\u0003', '\r', '\u001b[A']);
  });

  it('is view-only until the controls are handed over', async () => {
    const client = fakeClient();
    const { rerender } = render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');
    expect(document.querySelector('.vm__terminal').className).toContain('vm__terminal--readonly');

    // The gate is the terminal's own: with its input disabled it produces no data at all, so a stray
    // keystroke cannot reach a guest an agent is working in.
    await press('l', { keyCode: 76 });
    await press('c', { keyCode: 67, ctrlKey: true });
    await settle();
    expect(client.socket.sent).toEqual([]);

    rerender(<VmConsole client={client} sessionId={SESSION} vmId={VM} controls />);
    expect(document.querySelector('.vm__terminal').className).not.toContain('vm__terminal--readonly');
    await press('c', { keyCode: 67, ctrlKey: true });
    await settle();
    expect(client.socket.sent).toEqual(['\u0003'], 'the same key now interrupts');
  });

  it('draws the guest’s colours as colours', async () => {
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');

    await act(async () => {
      client.socket.onmessage({ data: 'boot: \u001b[31mred\u001b[0m\r\n' });
    });
    await settle();

    const rows = document.querySelector('.vm__terminal-surface .xterm-rows');
    expect(rows.textContent).toContain('boot: red');
    // The red is the program's own choice, carried through rather than flattened to plain text.
    expect(rows.querySelector('.xterm-fg-1')).toBeTruthy();
  });

  it('is cleared and told when the machine starts a new console session', async () => {
    // `specs/vm-console-specs.md` §5.4: a console session is one boot. The relay sends `ESC c` (RIS)
    // — which clears xterm's screen *and* its scrollback — followed by the sentence that says why, so
    // a pane left open across a reboot never shows the new boot under the old one.
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');

    await act(async () => {
      client.socket.onmessage({ data: 'the boot of the old session\r\n' });
    });
    await settle();
    expect(drawn()).toContain('the boot of the old session');

    await act(async () => {
      client.socket.onmessage({ data: '\u001bc[console cleared: this machine started a new session]\r\n' });
    });
    await settle();

    expect(drawn()).not.toContain('the boot of the old session');
    expect(drawn()).toContain('console cleared: this machine started a new session');
  });

  it('replays the scrollback the harness kept, from the beginning of the stream', async () => {
    // The whole answer to "close the window and come back": the pane asks from `0` and is handed what
    // the guest printed while it was away — the boot log, not an empty rectangle.
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        throw new Error('no websocket here');
      }),
      readVmConsole: vi.fn(async () => ({ status: 'ok', cursor: 14, data: 'debian login: ', truncated: false })),
    });
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} onState={vi.fn()} />);
    await screen.findByLabelText('Console input');

    await waitFor(() => expect(drawn()).toContain('debian login:'));
    expect(client.readVmConsole).toHaveBeenCalledWith(SESSION, VM, { maxBytes: 65536, cursor: 0 });
    // And it carries on from the cursor it was answered with rather than asking for it all again.
    await waitFor(() => expect(client.readVmConsole.mock.calls.length).toBeGreaterThan(1), { timeout: 3000 });
    expect(client.readVmConsole.mock.calls.at(-1)[2]).toEqual({ maxBytes: 65536, cursor: 14 });
  });

  it('keeps the relay’s position so a fall back to polling shows nothing twice', async () => {
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');

    await act(async () => {
      client.socket.onmessage({ data: 'debian login: ' });
    });
    // The relay reports where it has got to on a **binary** frame: eight bytes, little-endian.
    await act(async () => {
      client.socket.onmessage({ data: cursorFrame(14) });
      client.socket.onclose();
    });
    await settle();

    expect(client.readVmConsole).toHaveBeenCalled();
    expect(client.readVmConsole.mock.calls[0][2]).toEqual({
      maxBytes: 65536,
      cursor: 14,
    });
  });

  it('posts the operator’s bytes verbatim when there is no relay', async () => {
    const client = fakeClient({
      openVmSocket: vi.fn(() => {
        throw new Error('no websocket here');
      }),
    });
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} controls />);
    await screen.findByLabelText('Console input');

    await press('l', { keyCode: 76 });
    await settle();
    await waitFor(() => expect(client.writeVmConsole).toHaveBeenCalledWith(SESSION, VM, 'l', { newline: false }));
  });

  it('says when the guest is not writing to its serial console', async () => {
    const client = fakeClient();
    render(<VmConsole client={client} sessionId={SESSION} vmId={VM} />);
    await screen.findByLabelText('Console input');

    expect(screen.getByText(/not writing to its serial console/)).toBeTruthy();
    expect(screen.getByText(/console=tty0 console=ttyS0,115200n8/)).toBeTruthy();

    // …and the sentence goes the moment anything arrives: it was about silence, not about a viewer.
    await act(async () => {
      client.socket.onmessage({ data: 'login: ' });
    });
    await settle();
    expect(screen.queryByText(/not writing to its serial console/)).toBeNull();
  });
});
