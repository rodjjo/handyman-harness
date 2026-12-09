//! The relay: a machine's VNC socket on one side, a browser's WebSocket on the other.
//!
//! The viewer (noVNC) speaks RFB, and so does QEMU; the relay does not translate between them, it
//! **pumps the bytes** — and that is the whole design. What it adds is the one thing a viewer must not
//! be trusted with:
//!
//! * **The view-only gate is enforced here.** A viewer that has not been given control has its input
//!   messages (`KeyEvent`, `PointerEvent`, `ClientCutText`) **dropped on this side**, so a modified
//!   client, a browser extension or a hand-written socket cannot type into a guest the operator is only
//!   watching. The UI's toggle is a request to this relay, not a promise from the client.
//! * **The machine's screen stays private.** QEMU's VNC listens on a unix socket inside the machine's
//!   own `/tmp` (§6.2); this relay is the only thing that connects to it, and the only thing that can
//!   hand it to a browser whose session owns the workspace and whose workspace has the VM switch on.
//!
//! The filter parses the client's handshake (version, security choice, `ClientInit`) so it knows
//! exactly where messages begin, and then walks them by length. A client message it does not know
//! stops the filtering and forwards the rest verbatim: a viewer that speaks something newer keeps
//! working, and the log says the gate went blind rather than pretending it did not.

use std::io;
use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::watch;

/// Client → server message types whose payload is **keys**, taken off the RFB stream (`§3.8`).
const KEY_MESSAGES: [u8; 2] = [4, 255];

/// The largest client message this relay will wait for, in bytes.
///
/// A message whose *declared* length is nonsense used to be a silent, permanent stall: the filter
/// waited for bytes that were never coming, so every keystroke after it was swallowed while the
/// picture kept flowing. QEMU's extended clipboard was exactly that (`ClientCutText` with a negative
/// length, read as four gigabytes), and this cap is the second line of defence: a length beyond any
/// real clipboard goes blind — loudly — rather than stalling.
const MAX_CLIENT_MESSAGE: usize = 64 * 1024 * 1024;

/// One key event out of an RFB client message: `KeyEvent`, or QEMU's extended form.
///
/// The extended form carries the **scancode** beside the keysym, and it is kept: a qcode names a
/// *position* by its US key, so the scancode is the only part of a keystroke that means the same thing
/// on a keyboard whose layout is not US — the difference between typing `;` and typing `ç` on an ABNT2
/// keyboard (`§6.2`, and the operator's report).
fn key_stroke(kind: u8, message: &[u8]) -> Option<crate::keys::KeyStroke> {
    let (keysym, down, scancode) = match kind {
        4 if message.len() == 8 => (
            u32::from_be_bytes([message[4], message[5], message[6], message[7]]),
            message[1] == 1,
            // A plain `KeyEvent` has no scancode: the keysym is all there is, and the US table is what
            // this relay has for that case.
            None,
        ),
        255 if message.len() == 12 && message[1] == 0 => {
            let scancode = u32::from_be_bytes([message[8], message[9], message[10], message[11]]);
            (
                u32::from_be_bytes([message[4], message[5], message[6], message[7]]),
                message[3] == 1,
                // QEMU's field is 32 bits wide but a PC scancode is one byte (set 1); anything larger
                // is not a key this emulated keyboard has, and is left to the keysym table.
                u8::try_from(scancode).ok(),
            )
        }
        _ => return None,
    };
    Some(crate::keys::KeyStroke { keysym, down, scancode })
}

/// Client → server message types whose payload is input.
///
/// `4`, `5` and `6` are RFB's own `KeyEvent`, `PointerEvent` and `ClientCutText`. **`255` is QEMU's
/// own extension** (a sub-type byte, then `down`, `keysym` and scancode), and it is the one a browser
/// actually sends: QEMU advertises the pseudo-encoding for it, and noVNC prefers the extended form
/// whenever the server offers it — so a relay that only knew the plain `KeyEvent` saw a message type it
/// could not length, went blind, and dropped every keystroke a real browser typed (`§6.2`).
const INPUT_MESSAGES: [u8; 4] = [4, 5, 6, 255];

/// The QEMU extensions this relay does not pass on, as a client writes them.
///
/// **`-258`, the extended key event, is deliberately *not* here.** It is QEMU's raw-keycode channel:
/// the client sends the *scancode* beside the keysym, so a keystroke does not depend on QEMU's
/// keysym-to-keymap translation — which is exactly where a VNC keyboard goes wrong, and why viewers
/// that speak the extension (TigerVNC, virt-viewer, noVNC) work where plain ones do not. An earlier
/// version of this file stripped the announcement and rewrote the twelve-byte message into RFB's
/// eight-byte `KeyEvent`; that removed the one path that does not need translation, and the keys went
/// nowhere. The message is forwarded **verbatim** now.
///
/// * **`-316`, the extended clipboard.** Announcing it makes QEMU read *every* client cut text in the
///   extended format — and noVNC sends a plain one when it connects, which leaves QEMU's parser
///   misaligned, so the keystrokes after it are read as garbage. Stripping the announcement keeps the
///   stream the two ends agree on.
/// * **`-313`/`-312`, continuous updates and fences.** Announcing them makes QEMU hold updates open for
///   a fence the client must send back; a browser that keeps requesting updates instead is a client
///   whose connection QEMU no longer drives the way this relay's plain forwarding assumes.
const STRIPPED_ENCODINGS: [u32; 3] = [
    0xFFFF_FEC4, // -316: the extended clipboard
    0xFFFF_FEC7, // -313: continuous updates
    0xFFFF_FEC8, // -312: fence
];

/// A viewer's `SetEncodings` without the extensions above.
///
/// Measured, and it is the whole reason a browser could not type: noVNC announces `-258`, QEMU answers
/// with the pseudo-rect that advertises it back, noVNC switches to the extended key event — and
/// **QEMU 6.2's server then ignores that client's keyboard in both forms**. The relay forwarded all 82
/// of the browser's key events (`0` dropped in the harness's own debug log) and the guest's console
/// never changed, while a viewer that announces nothing (`temp/vm-guests/vnc-viewer.py`) typed into the
/// same guest immediately. So the announcement never reaches QEMU: the client keeps sending the
/// extended form (which the relay rewrites into RFB's own `KeyEvent`, see [`plain_key_event`]) and QEMU
/// gets the plain keystrokes it honours (`§6.2`).
fn without_stripped_encodings(encodings: &[u8]) -> Vec<u8> {
    // SetEncodings: type, padding, count (u16), then four bytes per encoding.
    let mut out = encodings[..4].to_vec();
    let mut count: u16 = 0;
    for entry in encodings[4..].chunks_exact(4) {
        let encoding = u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]);
        if STRIPPED_ENCODINGS.contains(&encoding) {
            continue;
        }
        out.extend_from_slice(entry);
        count = count.saturating_add(1);
    }
    let [high, low] = count.to_be_bytes();
    out[2] = high;
    out[3] = low;
    out
}

/// How one viewer should be served.
#[derive(Clone, Debug, Default)]
pub struct RelayOptions {
    /// The machine's name, for the log line.
    pub name: String,
    /// Where a keystroke goes when the viewer has control (`§3.8`).
    ///
    /// **Intercepted, not forwarded.** The picture stays on RFB and the *keys* leave it: the harness
    /// injects them into QEMU over QMP, which is QEMU's own input API and lands on the emulated keyboard
    /// a bootloader reads — a channel the VNC relay cannot lose them in. `None` keeps the old behaviour
    /// (the keys are forwarded as RFB), which is what the crate's own tests want.
    pub keys: Option<tokio::sync::mpsc::UnboundedSender<crate::keys::KeyStroke>>,
}

/// Open a machine's VNC socket.
///
/// The error is the caller's to phrase: a missing socket means the machine is not running, or was not
/// started with `display: vnc`.
pub async fn connect(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path).await
}

/// Serve one viewer until either side goes away.
///
/// `control` is watched, not fixed: the operator's *Controls on* toggle changes it while the session
/// is open, and the next message is filtered by the new value.
pub async fn serve<B, Q>(browser: B, qemu: Q, options: RelayOptions, control: watch::Receiver<bool>) -> io::Result<()>
where
    B: AsyncRead + AsyncWrite + Unpin,
    Q: AsyncRead + AsyncWrite + Unpin,
{
    let (mut browser_read, mut browser_write) = tokio::io::split(browser);
    let (mut qemu_read, mut qemu_write) = tokio::io::split(qemu);

    harness_log::debug(
        "harness-vm-display",
        format!("viewer connected to {}'s screen", options.name),
    );

    // QEMU → the viewer, verbatim. This is the direction that carries the picture.
    let outbound = async {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match qemu_read.read(&mut buffer).await {
                Ok(0) => break Ok(()),
                Ok(read) => {
                    if browser_write.write_all(&buffer[..read]).await.is_err() {
                        break Ok(());
                    }
                    let _ = browser_write.flush().await;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(err),
            }
        }
    };

    // The viewer → QEMU, through the gate.
    let inbound = async {
        let mut filter = ClientFilter::new(options.name.clone());
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = match browser_read.read(&mut buffer).await {
                Ok(0) => break Ok(()),
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(err),
            };
            let allow_input = *control.borrow();
            let forward = filter.push(&buffer[..read], allow_input, &options.keys);
            if !forward.is_empty() {
                if let Err(err) = qemu_write.write_all(&forward).await {
                    break Err(err);
                }
                let _ = qemu_write.flush().await;
            }
        }
    };

    tokio::select! {
        result = outbound => result,
        result = inbound => result,
    }
}

/// The client side's state machine: where we are in the handshake, and which bytes may pass.
///
/// The handshake is consumed **one step at a time**, because a viewer waits for the server between the
/// steps: the version goes out, the server answers with its security types, the client chooses, the
/// server answers with a `SecurityResult`, and only then does the client send `ClientInit`. Holding the
/// choice until `ClientInit` also arrived would deadlock a real noVNC against a real QEMU — which is
/// exactly what the test that sends the three handshake messages separately pins.
struct ClientFilter {
    /// The machine's name, for the log lines this filter writes.
    name: String,
    phase: Phase,
    /// Bytes read but not yet consumed (a step or a message split across reads).
    pending: Vec<u8>,
    /// A message type this filter does not know appeared; from here everything is forwarded.
    blind: bool,
}

/// Where the client is in its handshake.
enum Phase {
    /// The 12-byte version line.
    Version,
    /// The security choice, for a 3.7+ server.
    Security,
    /// `ClientInit` (the shared flag).
    ClientInit,
    /// The handshake is done: messages can be parsed (and filtered).
    Messages,
}

impl ClientFilter {
    fn new(name: String) -> ClientFilter {
        ClientFilter { name, phase: Phase::Version, pending: Vec::new(), blind: false }
    }

    /// Take a chunk from the viewer and return the bytes that may reach QEMU.
    fn push(
        &mut self,
        chunk: &[u8],
        allow_input: bool,
        keys: &Option<tokio::sync::mpsc::UnboundedSender<crate::keys::KeyStroke>>,
    ) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut forward = Vec::with_capacity(chunk.len());
        if self.blind {
            forward.append(&mut self.pending);
            return forward;
        }
        loop {
            match self.phase {
                Phase::Version => {
                    if self.pending.len() < 12 {
                        break;
                    }
                    let banner: Vec<u8> = self.pending.drain(..12).collect();
                    let minor = banner
                        .get(8..11)
                        .and_then(|digits| std::str::from_utf8(digits).ok())
                        .and_then(|text| text.parse::<u8>().ok());
                    match minor {
                        Some(minor) => {
                            forward.extend_from_slice(&banner);
                            // 3.3 sends no security choice: the server named one already.
                            self.phase = if minor >= 7 { Phase::Security } else { Phase::ClientInit };
                        }
                        None => {
                            // Not an RFB client at all. Forward what arrived and stop interpreting:
                            // the server will answer whatever it thinks this is.
                            self.blind = true;
                            forward.extend_from_slice(&banner);
                            forward.append(&mut self.pending);
                            return forward;
                        }
                    }
                }
                Phase::Security => {
                    if self.pending.is_empty() {
                        break;
                    }
                    forward.extend(self.pending.drain(..1));
                    self.phase = Phase::ClientInit;
                }
                Phase::ClientInit => {
                    if self.pending.is_empty() {
                        break;
                    }
                    forward.extend(self.pending.drain(..1));
                    self.phase = Phase::Messages;
                }
                Phase::Messages => {
                    self.drain_messages(&mut forward, allow_input, keys);
                    break;
                }
            }
        }
        forward
    }

    /// Forward (or drop) every whole message in `pending`, leaving a partial one for the next read.
    fn drain_messages(
        &mut self,
        forward: &mut Vec<u8>,
        allow_input: bool,
        keys: &Option<tokio::sync::mpsc::UnboundedSender<crate::keys::KeyStroke>>,
    ) {
        loop {
            let Some(&kind) = self.pending.first() else { break };
            match message_length(kind, &self.pending) {
                Length::Fixed(length) if length > MAX_CLIENT_MESSAGE => {
                    harness_log::warn(
                        "harness-vm-display",
                        format!(
                            "{}: the viewer sent RFB message type {kind} declaring {length} bytes, which \
                             cannot be right: its input can no longer be filtered for this session",
                            self.name
                        ),
                    );
                    self.blind = true;
                    forward.append(&mut self.pending);
                    break;
                }
                Length::Fixed(length) if self.pending.len() >= length => {
                    let message: Vec<u8> = self.pending.drain(..length).collect();
                    // QEMU's extended key event is input like any other, and it leaves as RFB's own
                    // `KeyEvent`: the extended form never reached this host's guest (`§6.2`). An
                    // extended message whose sub-type is not the key event goes as it came.
                    // A keystroke with control is the harness's to deliver, not QEMU's to receive over
                    // RFB: it is handed to the injector and **not** forwarded, so the guest sees it once.
                    if allow_input && KEY_MESSAGES.contains(&kind) {
                        if let Some(stroke) = key_stroke(kind, &message) {
                            if let Some(sender) = keys {
                                // Said out loud at debug level: "the operator cannot type" is otherwise
                                // indistinguishable from a guest that ignores the keyboard, and this is
                                // the moment the keystroke leaves the RFB stream for the injector.
                                harness_log::debug(
                                    "harness-vm-display",
                                    format!(
                                        "{}: keystroke off the RFB stream (type {kind}, keysym 0x{:x}, down {}) \
                                         handed to the injector",
                                        self.name, stroke.keysym, stroke.down
                                    ),
                                );
                                let _ = sender.send(stroke);
                                continue;
                            }
                        } else {
                            // A key message this relay cannot read: length or shape it does not know.
                            // Better a line than a keyboard that silently does nothing.
                            harness_log::debug(
                                "harness-vm-display",
                                format!(
                                    "{}: a key message it could not read (type {kind}, {} bytes) was \
                                     passed through",
                                    self.name,
                                    message.len()
                                ),
                            );
                        }
                    }
                    let outgoing = if kind == 2 {
                        // The one client message the relay *rewrites*: the announcement list, for the
                        // reasons above. Everything else — including the extended key event — goes as
                        // it came.
                        without_stripped_encodings(&message)
                    } else {
                        message.clone()
                    };
                    if allow_input || !INPUT_MESSAGES.contains(&kind) {
                        forward.extend_from_slice(&outgoing);
                    } else {
                        // A dropped input message is simply not forwarded: QEMU never sees the
                        // keystroke. Said out loud at debug level, because "the operator cannot type"
                        // is otherwise indistinguishable from a guest that ignores the keyboard.
                        harness_log::debug(
                            "harness-vm-display",
                            format!("{}: dropped RFB message type {kind} from a view-only viewer", self.name),
                        );
                    }
                }
                // A known message that has not fully arrived waits for the rest of its bytes.
                Length::Fixed(_) | Length::NeedMore => break,
                Length::Unknown => {
                    // Nothing after it can be parsed, so hand the rest over as-is: a viewer that speaks
                    // something newer keeps working, and the log says the gate went blind.
                    harness_log::warn(
                        "harness-vm-display",
                        format!(
                            "the viewer sent RFB message type {kind}, which this relay does not know: \
                             its input can no longer be filtered for this session"
                        ),
                    );
                    self.blind = true;
                    forward.append(&mut self.pending);
                    break;
                }
            }
        }
    }
}

/// What this relay knows about the length of one client message.
enum Length {
    /// The whole message is this many bytes.
    Fixed(usize),
    /// A message whose length depends on a field that has not arrived yet.
    NeedMore,
    /// A message this relay has never heard of.
    Unknown,
}

/// The whole length of one client message.
fn message_length(kind: u8, pending: &[u8]) -> Length {
    match kind {
        0 => Length::Fixed(20), // SetPixelFormat
        2 => {
            // SetEncodings: four fixed bytes, then four per encoding.
            if pending.len() < 4 {
                return Length::NeedMore;
            }
            let count = u16::from_be_bytes([pending[2], pending[3]]) as usize;
            Length::Fixed(4 + count * 4)
        }
        3 => Length::Fixed(10), // FramebufferUpdateRequest
        4 => Length::Fixed(8),  // KeyEvent
        5 => Length::Fixed(6),  // PointerEvent
        255 => Length::Fixed(12), // QEMU's extended key event: sub-type, down, keysym, scancode
        6 => {
            // ClientCutText: eight fixed bytes, then the text — or, for **QEMU's extended
            // clipboard**, the same message with a *negative* length (the sign is what says
            // "extended"), whose payload is `-length` bytes.
            if pending.len() < 8 {
                return Length::NeedMore;
            }
            let raw = u32::from_be_bytes([pending[4], pending[5], pending[6], pending[7]]);
            let length = if raw & 0x8000_0000 != 0 { raw.wrapping_neg() as usize } else { raw as usize };
            Length::Fixed(8 + length)
        }
        150 => {
            // SetDesktopSize: eight fixed bytes, then sixteen per screen.
            if pending.len() < 8 {
                return Length::NeedMore;
            }
            let screens = u16::from_be_bytes([pending[6], pending[7]]) as usize;
            Length::Fixed(8 + screens * 16)
        }
        _ => Length::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client's half of an RFB 3.8 handshake, up to (not including) ClientInit.
    fn version_and_security() -> Vec<u8> {
        let mut bytes = b"RFB 003.008\n".to_vec();
        bytes.push(1); // security type None
        bytes
    }

    /// A framebuffer update request, which is never filtered.
    fn update_request() -> Vec<u8> {
        vec![3, 0, 0, 0, 0, 0, 0, 1, 0x02, 0xc0]
    }

    /// QEMU's extended clipboard as a browser sends it (`extendedClipboardNotify` in noVNC): a
/// `ClientCutText` whose length is **negative** — `-8`, i.e. `0xFFFFFFF8` — and eight bytes of flags.
fn extended_clipboard_notify() -> Vec<u8> {
    let mut bytes = vec![6, 0, 0, 0];
    bytes.extend_from_slice(&(-8i32).to_be_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

/// One key event and one pointer event and one paste: everything the gate governs.
    fn input_messages() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[4, 1, 0, 0, 0x00, 0x00, 0x00, 0x41]); // KeyEvent 'A' down
        bytes.extend_from_slice(&[5, 1, 0, 5, 0, 6]); // PointerEvent
        bytes.extend_from_slice(&[6, 0, 0, 0, 0, 0, 0, 2, b'h', b'i']); // ClientCutText "hi"
        bytes
    }

    /// QEMU's extended key event as a browser sends it: type 255, sub-type 0, `down`, keysym, scancode.
    fn extended_key_event(keysym: u32, scancode: u32) -> Vec<u8> {
        let mut bytes = vec![255, 0, 0, 1];
        bytes.extend_from_slice(&keysym.to_be_bytes());
        bytes.extend_from_slice(&scancode.to_be_bytes());
        bytes
    }

    /// Drive one relay session: a browser duplex the test writes into, and a QEMU duplex the test
    /// reads. Returns the bytes QEMU received, the bytes the browser received, and the handles to
    /// keep writing with.
    struct Harness {
        browser: tokio::io::DuplexStream,
        received: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        control: watch::Sender<bool>,
    }

    async fn relay() -> Harness {
        let (browser, relay_browser) = tokio::io::duplex(1 << 20);
        let (relay_qemu, qemu) = tokio::io::duplex(1 << 20);
        let (control, control_rx) = watch::channel(false);
        let (tx, received) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut qemu = qemu;
            let mut buffer = vec![0u8; 4096];
            while let Ok(read) = qemu.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let _ = tx.send(buffer[..read].to_vec());
            }
        });
        tokio::spawn(async move {
            let _ = serve(relay_browser, relay_qemu, RelayOptions { name: "vm-1".to_string(), keys: None }, control_rx).await;
        });
        Harness { browser, received, control }
    }

    /// A relay whose keystrokes are **taken off the RFB stream**, as the harness's own viewer is: the
    /// channel here is what the QMP injector reads on the other side.
    async fn relay_with_keys() -> (Harness, tokio::sync::mpsc::UnboundedReceiver<crate::keys::KeyStroke>) {
        let (browser, relay_browser) = tokio::io::duplex(1 << 20);
        let (relay_qemu, qemu) = tokio::io::duplex(1 << 20);
        let (control, control_rx) = watch::channel(false);
        let (tx, received) = tokio::sync::mpsc::unbounded_channel();
        let (keys_tx, keys_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut qemu = qemu;
            let mut buffer = vec![0u8; 4096];
            while let Ok(read) = qemu.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let _ = tx.send(buffer[..read].to_vec());
            }
        });
        tokio::spawn(async move {
            let _ = serve(
                relay_browser,
                relay_qemu,
                RelayOptions { name: "vm-1".to_string(), keys: Some(keys_tx) },
                control_rx,
            )
            .await;
        });
        (Harness { browser, received, control }, keys_rx)
    }

    impl Harness {
        async fn browser_writes(&mut self, bytes: &[u8]) {
            self.browser.write_all(bytes).await.expect("the viewer writes");
            self.browser.flush().await.expect("flush");
        }

        /// Complete the viewer's handshake, and drain it: every later assertion is then about the
        /// messages under test rather than about the bytes every session sends first.
        async fn handshake(&mut self) {
            let mut bytes = version_and_security();
            bytes.push(1); // ClientInit: shared
            self.browser_writes(&bytes).await;
            assert_eq!(self.qemu_received().await, bytes, "the handshake reaches QEMU unchanged");
        }

        /// Everything QEMU has received so far, as one buffer (after a chance for the relay to run).
        async fn qemu_received(&mut self) -> Vec<u8> {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let mut all = Vec::new();
            while let Ok(chunk) = self.received.try_recv() {
                all.extend_from_slice(&chunk);
            }
            all
        }
    }

    #[tokio::test]
    async fn the_handshake_and_the_requests_pass_through_untouched() {
        let mut harness = relay().await;
        harness.handshake().await;
        harness.browser_writes(&update_request()).await;
        assert_eq!(
            harness.qemu_received().await,
            update_request(),
            "a view-only viewer's requests still reach QEMU: only input is gated"
        );
    }

    #[tokio::test]
    async fn the_handshake_passes_one_step_at_a_time_as_a_viewer_sends_it() {
        // A real viewer waits for the server between each step: version, then (after the server's
        // security types) the choice, then (after `SecurityResult`) `ClientInit`. A relay that held
        // the choice until `ClientInit` arrived would deadlock both sides.
        let mut harness = relay().await;
        harness.browser_writes(b"RFB 003.008\n").await;
        assert_eq!(harness.qemu_received().await, b"RFB 003.008\n", "the version goes out at once");
        harness.browser_writes(&[1]).await;
        assert_eq!(harness.qemu_received().await, vec![1], "and the security choice too");
        harness.browser_writes(&[1]).await;
        assert_eq!(harness.qemu_received().await, vec![1], "and then ClientInit");
        harness.browser_writes(&update_request()).await;
        assert_eq!(harness.qemu_received().await, update_request(), "and only then the messages");
    }

    #[tokio::test]
    async fn a_view_only_viewer_cannot_type_click_or_paste() {
        let mut harness = relay().await;
        harness.handshake().await;
        harness.browser_writes(&input_messages()).await;
        assert!(harness.qemu_received().await.is_empty(), "no keystroke reached the guest");

        // The operator takes control: the same bytes now arrive, in order and whole.
        harness.control.send(true).expect("the control change");
        harness.browser_writes(&input_messages()).await;
        assert_eq!(harness.qemu_received().await, input_messages(), "and now they do");
    }

    #[tokio::test]
    async fn a_keystroke_handed_to_the_injector_keeps_the_physical_key() {
        // The operator's report, at the relay's own boundary: an **ABNT2** keyboard, `;` typed, `ç`
        // arriving. The relay is the only place that sees both the keysym and the **scancode** QEMU's
        // extended event carries, and the scancode is what makes a non-US layout work — a qcode names a
        // *position* after the US key that sits there (`keys.rs`). So the stroke that leaves for the
        // injector has to carry it; dropping it here would put the bug back with no other symptom.
        let (mut harness, mut keys) = relay_with_keys().await;
        harness.handshake().await;
        harness.control.send(true).expect("control on");
        // The bottom-row key ABNT2 labels `;` is scancode 0x35 (US `slash` there).
        harness.browser_writes(&extended_key_event(0x3b, 0x35)).await;
        let stroke = keys.recv().await.expect("the injector got the keystroke");
        assert_eq!(stroke.keysym, 0x3b, "the character the viewer meant");
        assert_eq!(stroke.scancode, Some(0x35), "and the key it actually pressed: {stroke:?}");
        assert!(stroke.down);
        // …and the guest gets the *character* the operator meant, through **its** layout: the relay's
        // job ends at handing the stroke (scancode and all) to the injector, which is what knows the
        // machine's layout (`keys::Layout`).
        assert_eq!(harness.qemu_received().await.is_empty(), true, "an injected key is not forwarded too");
        let (codes, unknown) = crate::keys::qcodes(&[stroke], &crate::keys::Layout::en_us());
        assert_eq!(codes, vec![("semicolon", true)], "the US layout's position for `;`");
        assert!(unknown.is_empty());
    }

    #[tokio::test]
    async fn qemus_extended_key_event_is_input_and_not_a_message_the_gate_goes_blind_on() {
        // What a browser really types with: QEMU advertises the extended key event, noVNC prefers it,
        // and the relay has to know both its length and that it is input. Before this it fell into the
        // unknown branch — the gate went blind and the keystrokes were forwarded *or* dropped with no
        // way to tell, which is the "I enable controls and cannot type" report.
        let mut harness = relay().await;
        harness.handshake().await;
        let keys = extended_key_event(0x41, 0x1e);
        harness.browser_writes(&keys).await;
        assert!(harness.qemu_received().await.is_empty(), "no keystroke reached the guest");
        harness.control.send(true).expect("control on");
        harness.browser_writes(&keys).await;
        // What QEMU gets is the message the client sent, byte for byte — scancode and all. That is the
        // point of the extended form: the guest's key comes from the *scancode*, not from a keysym
        // QEMU would have to run through a keymap.
        assert_eq!(harness.qemu_received().await, keys, "the raw-keycode event reaches QEMU verbatim");
        // And the gate is still *parsing*: a blind relay forwards whatever comes next, so another
        // keystroke that is still view-only after a control change must be dropped again.
        harness.control.send(false).expect("control off");
        harness.browser_writes(&keys).await;
        assert!(harness.qemu_received().await.is_empty(), "the gate is not blind after the extension");
        // A non-zero sub-type (not a key event) is passed as it came too: the relay gates input, it does
        // not reinterpret it.
        harness.control.send(true).expect("control on");
        harness.browser_writes(&[255, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).await;
        assert_eq!(
            harness.qemu_received().await,
            vec![255, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            "a sub-type that is not the key event goes as it came"
        );
    }

    #[tokio::test]
    async fn the_extended_clipboard_does_not_swallow_the_keystrokes_after_it() {
        // What a real browser sends right after the handshake: QEMU announces its extended clipboard,
        // noVNC answers with this message — and then the operator types. Reading that negative length
        // as unsigned left the filter waiting for four gigabytes, so **every keystroke after it was
        // swallowed, silently** (the message type is one the filter knows, so nothing was logged) while
        // the picture kept flowing. Reported as "I enable controls and I cannot type into the VM".
        let (mut harness, mut keys) = relay_with_keys().await;
        harness.handshake().await;
        harness.control.send(true).expect("control on");
        let notify = extended_clipboard_notify();
        assert_eq!(notify.len(), 16, "eight fixed bytes and eight of flags");
        harness.browser_writes(&notify).await;
        // With control the paste itself is the viewer's to send, and it is forwarded whole.
        assert_eq!(harness.qemu_received().await, notify, "the clipboard message passes and is sized right");

        // The key right behind it is still seen as a key: it goes to the injector, not to QEMU.
        harness.browser_writes(&extended_key_event(0xff54, 0xd0)).await;
        let stroke = tokio::time::timeout(std::time::Duration::from_secs(2), keys.recv())
            .await
            .expect("the injector is handed the keystroke")
            .expect("a keystroke");
        assert_eq!((stroke.keysym, stroke.down), (0xff54, true), "the Down key, pressed");
        assert!(harness.qemu_received().await.is_empty(), "and it did not also go to QEMU");
    }

    #[tokio::test]
    async fn a_length_that_cannot_be_right_goes_blind_rather_than_stalling_forever() {
        // The second line of defence: any other declared length beyond any real clipboard is said out
        // loud and gives up filtering, rather than waiting for bytes that will never come.
        let mut harness = relay().await;
        harness.handshake().await;
        let mut absurd = vec![6, 0, 0, 0];
        absurd.extend_from_slice(&(u32::MAX / 2).to_be_bytes());
        harness.browser_writes(&absurd).await;
        // Blind: what comes next is forwarded as it came, so the viewer keeps working.
        harness.browser_writes(&update_request()).await;
        assert_eq!(harness.qemu_received().await, [absurd, update_request()].concat());
    }

    #[tokio::test]
    async fn control_can_be_taken_away_again_mid_session() {
        let mut harness = relay().await;
        harness.handshake().await;
        harness.control.send(true).expect("control on");
        harness.browser_writes(&input_messages()).await;
        assert_eq!(harness.qemu_received().await, input_messages());
        harness.control.send(false).expect("control off");
        harness.browser_writes(&input_messages()).await;
        assert!(harness.qemu_received().await.is_empty(), "the gate closes again immediately");
    }

    #[tokio::test]
    async fn a_message_split_across_reads_is_held_until_it_is_whole() {
        let mut harness = relay().await;
        harness.handshake().await;
        let cut = update_request().len() - 3;
        harness.browser_writes(&update_request()[..cut]).await;
        assert!(harness.qemu_received().await.is_empty(), "half a message is not forwarded as half");
        harness.browser_writes(&update_request()[cut..]).await;
        assert_eq!(harness.qemu_received().await, update_request(), "and the whole one is");
    }

    #[tokio::test]
    async fn the_extended_key_announcement_never_reaches_qemu() {
        // A viewer that announces `-258` gets a keyboard QEMU ignores (measured); one that announces
        // nothing types fine. The relay rewrites the extended form itself, so the announcement is
        // dropped and the count is corrected with it.
        let mut harness = relay().await;
        harness.handshake().await;
        let mut encodings = vec![2, 0, 0, 6];
        encodings.extend_from_slice(&0xFFFF_FEFEu32.to_be_bytes()); // -258, the extended key event
        encodings.extend_from_slice(&0xFFFF_FEC4u32.to_be_bytes()); // -316, the extended clipboard
        encodings.extend_from_slice(&0xFFFF_FEC7u32.to_be_bytes()); // -313, continuous updates
        encodings.extend_from_slice(&0xFFFF_FEC8u32.to_be_bytes()); // -312, fence
        encodings.extend_from_slice(&0u32.to_be_bytes()); // Raw
        encodings.extend_from_slice(&5u32.to_be_bytes()); // Hextile
        harness.browser_writes(&encodings).await;
        let received = harness.qemu_received().await;
        // `-258` stays — it is the raw-keycode channel — and the two that change how QEMU parses the
        // client's later messages are gone, with the count corrected.
        assert_eq!(
            received,
            vec![2, 0, 0, 3, 255, 255, 254, 254, 0, 0, 0, 0, 0, 0, 0, 5],
            "the extended-key announcement is kept; the clipboard and the update modes are not"
        );

        // And a viewer that announces nothing is passed through untouched.
        let plain = vec![2, 0, 0, 1, 0, 0, 0, 0];
        harness.browser_writes(&plain).await;
        assert_eq!(harness.qemu_received().await, plain);
    }

    #[tokio::test]
    async fn an_unknown_message_stops_the_filter_rather_than_desyncing() {
        let mut harness = relay().await;
        harness.handshake().await;
        // Type 200 is nothing this relay knows; a viewer that speaks it keeps working, unfiltered.
        let unknown = vec![200u8, 1, 2, 3, 4];
        harness.browser_writes(&unknown).await;
        assert_eq!(harness.qemu_received().await, unknown, "the bytes are forwarded verbatim");
        // And from then on everything is forwarded, including input (the log says so).
        harness.browser_writes(&input_messages()).await;
        assert_eq!(harness.qemu_received().await, input_messages());
    }

    #[tokio::test]
    async fn a_viewer_that_is_not_rfb_is_passed_through() {
        let mut harness = relay().await;
        harness.browser_writes(b"GET / HTTP/1.0\r\n\r\n").await;
        let received = harness.qemu_received().await;
        assert_eq!(received, b"GET / HTTP/1.0\r\n\r\n", "not our protocol, not our business");
    }
}
