// The machine's serial console, as a **terminal** (`specs/qemu-vms-specs.md` §5).
//
// It is `xterm.js` and nothing else: the guest's bytes and the operator's keystrokes are one surface, so
// the console is a tty an operator can actually work in — a login prompt answers, `Ctrl+C` reaches the
// guest, and a program's colours are its own. There is no line box under the output and no *Send*
// button: the split the pane used to have (output above, input below) is what a terminal is *not*.
//
// Two things make coming back to it cheap:
//
// - **The harness keeps the buffer.** Every machine's tty has a bounded scrollback (256 KiB,
//   `harness-qemu`'s console), and this viewer asks from the *beginning* of it when it opens
//   (`cursor: 0`), so closing the dialog, reloading the page or switching to the Screen tab and back
//   shows what the guest printed in the meantime instead of an empty pane.
// - **The terminal keeps the buffer too.** What has been drawn stays in xterm's own scrollback
//   (`SCROLLBACK_LINES`), and the position the relay reports on a **binary** frame means a viewer that
//   has to fall back to the text endpoint asks for what comes next rather than for everything again.
//
// The view is **view-only** until the operator presses *Controls*, exactly the desktop viewer's
// semantics (`§6.2`): the terminal is built with `disableStdin`, so a stray keystroke cannot disturb a
// guest an agent is working in.

import { useCallback, useEffect, useRef, useState } from 'react';
// xterm's own stylesheet: the pane is a terminal, so it looks like one. It is a local asset, bundled
// like everything else — the served app links no CDN.
import '@xterm/xterm/css/xterm.css';

/// How many lines the terminal itself keeps to scroll back through. The server holds what a viewer
/// missed while it was away; this is what the operator can scroll through while the pane stays open.
const SCROLLBACK_LINES = 5000;
/// How often the text endpoint is polled when the websocket relay could not be opened.
const CONSOLE_POLL_MS = 1500;
/// How much of the scrollback one read of the text endpoint asks for.
const CONSOLE_MAX_BYTES = 65536;
/// How many bytes may arrive before the terminal exists (xterm is loaded on demand): the harness's
/// scrollback is 256 KiB, so this holds a whole replay.
const PENDING_LIMIT = 1024 * 1024;

/// The relay's position, from a binary frame: eight bytes, little-endian (`§5`). Anything else — a text
/// frame, a frame of another shape — is not a position and is answered `null`.
function relayCursor(data) {
  if (!data || typeof data === 'string') return null;
  let view = null;
  if (data instanceof ArrayBuffer) view = new DataView(data);
  else if (ArrayBuffer.isView(data)) view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  if (!view || view.byteLength < 8) return null;
  return view.getUint32(4, true) * 2 ** 32 + view.getUint32(0, true);
}

export default function VmConsole({ client, sessionId, vmId, controls = false, onState }) {
  const hostRef = useRef(null);
  const termRef = useRef(null);
  const fitRef = useRef(null);
  const socketRef = useRef(null);
  /// Where the terminal has got to in the guest's stream. A fresh viewer starts at `0`, which the
  /// harness answers with the whole retained scrollback (`§5`); the relay then keeps it current.
  const cursorRef = useRef(0);
  /// Bytes that arrived before xterm finished loading, in order. Nothing may be dropped on the way in:
  /// the first thing a viewer is handed is the boot log.
  const pendingRef = useRef('');
  const [silent, setSilent] = useState(true);
  const silentRef = useRef(true);
  /// The latest props, for handlers that outlive the render they were wired in: the terminal's `onData`
  /// is wired once, and it must send to the machine the pane is showing *now*.
  const liveRef = useRef({});
  useEffect(() => {
    liveRef.current = { client, sessionId, vmId, controls, onState };
  });

  /// Fit the terminal to the room the pane has. A pane with no room yet (a hidden tab, a test
  /// environment) is left alone rather than fitted to nothing.
  const fitNow = useCallback(() => {
    const fit = fitRef.current;
    const host = hostRef.current;
    if (!fit || !host || host.clientWidth <= 0 || host.clientHeight <= 0) return;
    try {
      fit.fit();
    } catch {
      /* a pane that is not laid out yet */
    }
  }, []);

  /// Hand the keyboard to the terminal — only when the operator has handed the guest over to it.
  const focusNow = useCallback(() => {
    if (liveRef.current.controls) termRef.current?.focus();
  }, []);

  /// Write to the guest: a keystroke is the guest's byte, verbatim (`§5`). Every control character
  /// travels unchanged — that is what makes `Ctrl+C` an interrupt rather than a copy of nothing.
  const send = useCallback(async (data) => {
    if (!data) return;
    const { client, sessionId, vmId } = liveRef.current;
    const socket = socketRef.current;
    if (socket) {
      try {
        socket.send(data);
        return;
      } catch {
        /* the relay dropped between the keystroke and the send: the endpoint below still works */
      }
    }
    await (client?.writeVmConsole?.(sessionId, vmId, data, { newline: false })?.catch?.(() => {}) ??
      Promise.resolve(null));
  }, []);

  // The terminal itself, one per machine: created when the pane mounts, disposed when it goes.
  useEffect(() => {
    const host = hostRef.current;
    if (!host || !vmId) return undefined;
    let cancelled = false;
    let observer = null;
    let term = null;
    (async () => {
      // The viewer is a large third-party package and it is only needed by the pane that shows it, so it
      // is loaded on demand — the same reason the screen's viewer is.
      const [{ Terminal }, { FitAddon }] = await Promise.all([
        import('@xterm/xterm'),
        import('@xterm/addon-fit'),
      ]);
      if (cancelled) return;
      term = new Terminal({
        // A serial line, not a local shell: the guest's own tty translates its newlines, and a guest that
        // does not should still read as lines rather than as a staircase.
        convertEol: true,
        cursorBlink: true,
        fontSize: 13,
        fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace',
        scrollback: SCROLLBACK_LINES,
        theme: {
          background: '#000000',
          foreground: '#d8ffe0',
          cursor: '#d8ffe0',
          selectionBackground: 'rgba(88, 166, 255, 0.35)',
        },
        // The gate: with the input disabled the terminal produces no data at all, which is the same
        // promise the screen's view-only gate makes. It is the default here, and *Controls* lifts it.
        disableStdin: !liveRef.current.controls,
      });
      const fit = new FitAddon();
      term.loadAddon(fit);
      term.open(host);
      // xterm calls the element that takes the keyboard "Terminal input"; this pane calls it the
      // console's, which is the word the tab, the output label and the *Controls* button already use.
      try {
        term.textarea?.setAttribute('aria-label', 'Console input');
      } catch {
        /* a build of xterm whose textarea is not reachable: the label stays its own */
      }
      term.onData((data) => {
        send(data);
      });
      termRef.current = term;
      fitRef.current = fit;
      if (pendingRef.current) {
        term.write(pendingRef.current);
        pendingRef.current = '';
      }
      fitNow();
      // The pane is resized by the dialog around it: maximize, the window, the machine list above it.
      if (typeof ResizeObserver === 'function') {
        observer = new ResizeObserver(() => fitNow());
        observer.observe(host);
      }
      if (liveRef.current.controls) term.focus();
    })();
    return () => {
      cancelled = true;
      observer?.disconnect();
      termRef.current = null;
      fitRef.current = null;
      try {
        term?.dispose();
      } catch {
        /* already gone */
      }
      // xterm builds its own DOM inside the host; the next viewer starts from an empty pane.
      try {
        host.replaceChildren?.();
      } catch {
        /* an element that is already gone */
      }
    };
  }, [vmId, send, fitNow]);

  // The gate, applied to a terminal that already exists: taking the controls away stops its input at
  // once, and giving them back hands it the keyboard — no second click on the pane to start typing.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;
    term.options.disableStdin = !controls;
    if (controls) term.focus();
  }, [controls]);

  // The guest's bytes: the websocket relay first, the text endpoint as the fallback.
  useEffect(() => {
    if (!vmId) return undefined;
    let cancelled = false;
    let socket = null;
    let pollTimer = null;
    let pollBusy = false;
    // A fresh terminal starts at the beginning of the retained scrollback (`§5`). This is the whole
    // answer to "close the window and come back": the harness still holds what the guest printed.
    cursorRef.current = 0;
    silentRef.current = true;
    setSilent(true);
    liveRef.current.onState?.('connecting');

    const write = (data) => {
      if (cancelled || !data) return;
      if (silentRef.current) {
        silentRef.current = false;
        setSilent(false);
      }
      const term = termRef.current;
      if (!term) {
        const held = pendingRef.current + data;
        pendingRef.current = held.length > PENDING_LIMIT ? held.slice(held.length - PENDING_LIMIT) : held;
        return;
      }
      term.write(data);
    };

    const startPolling = () => {
      if (cancelled || pollTimer) return;
      liveRef.current.onState?.('polling');
      const tick = async () => {
        if (pollBusy || cancelled) return;
        pollBusy = true;
        const body = await (client
          ?.readVmConsole?.(sessionId, vmId, { maxBytes: CONSOLE_MAX_BYTES, cursor: cursorRef.current })
          ?.catch?.(() => null) ?? Promise.resolve(null));
        pollBusy = false;
        if (cancelled || !body || body.status !== 'ok') return;
        if (typeof body.cursor === 'number') cursorRef.current = body.cursor;
        write(typeof body.data === 'string' ? body.data : '');
        liveRef.current.onState?.('polling');
      };
      tick();
      pollTimer = setInterval(tick, CONSOLE_POLL_MS);
    };

    try {
      socket = client?.openVmSocket?.(sessionId, vmId) ?? null;
    } catch {
      socket = null;
    }

    if (!socket) {
      startPolling();
    } else {
      socketRef.current = socket;
      // The relay's own frames are binary (its cursor); the guest's bytes are text, both ways.
      try {
        socket.binaryType = 'arraybuffer';
      } catch {
        /* a socket that does not take one */
      }
      socket.onopen = () => liveRef.current.onState?.('live');
      socket.onmessage = (event) => {
        if (cancelled) return;
        const data = event?.data;
        if (typeof data === 'string') {
          liveRef.current.onState?.('live');
          write(data);
          return;
        }
        const cursor = relayCursor(data);
        if (cursor !== null) cursorRef.current = cursor;
      };
      // A relay that fails or drops is not a broken console: the text endpoint still holds the
      // scrollback, and the terminal asks from where the relay got to — so it keeps working (a little
      // less live) instead of going blank or showing the same bytes twice.
      socket.onerror = () => startPolling();
      socket.onclose = () => startPolling();
    }

    return () => {
      cancelled = true;
      if (pollTimer) clearInterval(pollTimer);
      try {
        socket?.close?.();
      } catch {
        /* already gone */
      }
      if (socketRef.current === socket) socketRef.current = null;
    };
  }, [client, sessionId, vmId]);

  return (
    <div className={`vm__terminal${controls ? '' : ' vm__terminal--readonly'}`}>
      {/* xterm builds the terminal inside this element: the pane **is** the tty, in both directions. */}
      <div
        ref={hostRef}
        className="vm__terminal-surface"
        aria-label="Console output"
        onMouseDown={focusNow}
      />
      {/* A tty that has printed nothing (a guest whose system was never told `console=ttyS0`) is the
          honest empty state, not a broken viewer — §5 says to say so. */}
      {silent ? (
        <p className="vm__console-empty vm__terminal-note">
          this guest is not writing to its serial console — its own system has to be told to, with{' '}
          <code>console=tty0 console=ttyS0,115200n8</code> on its kernel command line
        </p>
      ) : null}
    </div>
  );
}
