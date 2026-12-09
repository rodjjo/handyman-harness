//! The RFB **client**: what the harness uses to look at and drive a VM's screen.
//!
//! QEMU is the server here (`-vnc unix:…`, §6.2); this is the other end. It exists for the two
//! things a browser cannot do for us:
//!
//! * **the agent's screenshot** — one whole framebuffer, in a pixel format we choose, as a [`Frame`];
//! * **the agent's input** — absolute pointer events and keysyms, exactly what a viewer sends, so
//!   the guest cannot tell the agent from the operator.
//!
//! The protocol implemented is small on purpose: RFB 3.8 (and the 3.3/3.7 handshakes, because a
//! client may be old), security type `None` (the socket is inside the machine's private `/tmp`, and
//! the WebSocket route is the access control), **Raw** encoding only (QEMU compresses only if the
//! client asks, and a screenshot is a rare call), and the three client messages that matter
//! (`SetPixelFormat`, `SetEncodings`, `FramebufferUpdateRequest`) plus the three input messages
//! (`KeyEvent`, `PointerEvent`, `ClientCutText`).
//!
//! The pixel format is pinned to **32 bits per pixel, 8 bits per channel, red at shift 16, green at
//! 8, blue at 0, little-endian** — the layout that makes a pixel four bytes in memory as B, G, R, X.
//! QEMU honours a `SetPixelFormat`, so a capture never has to convert from whatever the server would
//! have preferred.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::frame::Frame;
use crate::keys::KeyStroke;

/// `RFB 003.008\n`, the version this client speaks.
const VERSION: &[u8; 12] = b"RFB 003.008\n";

/// The encoding numbers this client understands and asks for.
const ENCODING_RAW: i32 = 0;
/// The `DesktopSize` pseudo-encoding: a rectangle with no pixels that says the screen changed size.
const ENCODING_DESKTOP_SIZE: i32 = -223;

/// Server → client message types.
const SERVER_FRAMEBUFFER_UPDATE: u8 = 0;
const SERVER_SET_COLOUR_MAP: u8 = 1;
const SERVER_BELL: u8 = 2;
const SERVER_CUT_TEXT: u8 = 3;

/// Client → server message types.
const CLIENT_SET_PIXEL_FORMAT: u8 = 0;
const CLIENT_SET_ENCODINGS: u8 = 2;
const CLIENT_FRAMEBUFFER_UPDATE_REQUEST: u8 = 3;
const CLIENT_KEY_EVENT: u8 = 4;
const CLIENT_POINTER_EVENT: u8 = 5;
const CLIENT_CUT_TEXT: u8 = 6;

/// Bytes per pixel in the format this client requests.
const BYTES_PER_PIXEL: usize = 4;

/// A connection to one screen.
pub struct RfbClient<T> {
    stream: T,
    width: u16,
    height: u16,
    name: String,
}

impl<T> RfbClient<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    /// Complete the handshake over an already-connected stream.
    ///
    /// `shared` is always true: the agent's connection must not kick the operator's viewer off the
    /// machine (QEMU is started with `share=force-shared` for the same reason).
    pub async fn connect(mut stream: T) -> io::Result<RfbClient<T>> {
        // --- the server's version, then ours ---
        let mut version = [0u8; 12];
        stream.read_exact(&mut version).await?;
        let minor = parse_version(&version)?;
        stream.write_all(VERSION).await?;
        stream.flush().await?;

        // --- security: exactly one choice, `None` ---
        if minor >= 7 {
            let mut count = [0u8; 1];
            stream.read_exact(&mut count).await?;
            let mut types = vec![0u8; count[0] as usize];
            stream.read_exact(&mut types).await?;
            if !types.contains(&1) {
                return Err(invalid(format!(
                    "the VNC server offers security types {types:?} and this client only speaks None (1)"
                )));
            }
            stream.write_all(&[1]).await?;
            stream.flush().await?;
            let mut result = [0u8; 4];
            stream.read_exact(&mut result).await?;
            if u32::from_be_bytes(result) != 0 {
                return Err(invalid("the VNC server refused the security handshake"));
            }
        } else {
            // 3.3: the server names one security type and there is no result message.
            let mut security = [0u8; 4];
            stream.read_exact(&mut security).await?;
            if u32::from_be_bytes(security) != 1 {
                return Err(invalid(format!(
                    "the VNC server chose security type {} and this client only speaks None (1)",
                    u32::from_be_bytes(security)
                )));
            }
        }

        // --- ClientInit: shared ---
        stream.write_all(&[1]).await?;

        // --- ServerInit: the size, the server's format (which we are about to change) and the name ---
        let mut header = [0u8; 24];
        stream.read_exact(&mut header).await?;
        let width = u16::from_be_bytes([header[0], header[1]]);
        let height = u16::from_be_bytes([header[2], header[3]]);
        let name_length = u32::from_be_bytes([header[20], header[21], header[22], header[23]]) as usize;
        let mut name = vec![0u8; name_length];
        stream.read_exact(&mut name).await?;

        let mut client = RfbClient {
            stream,
            width,
            height,
            name: String::from_utf8_lossy(&name).into_owned(),
        };
        client.set_pixel_format().await?;
        client.set_encodings().await?;
        Ok(client)
    }

    /// The screen size, as the server reported it.
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// The desktop name the server reported (QEMU sends `QEMU`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ask for the whole screen and return it as RGB.
    ///
    /// A non-incremental request, so the answer is the whole screen rather than a diff: a screenshot
    /// that only contained what changed since some earlier moment would be a trap.
    pub async fn capture(&mut self) -> io::Result<Frame> {
        let (width, height) = (self.width, self.height);
        self.request_update(false, 0, 0, width, height).await?;
        let mut frame = Frame::black(width, height);
        loop {
            let mut kind = [0u8; 1];
            self.stream.read_exact(&mut kind).await?;
            match kind[0] {
                SERVER_FRAMEBUFFER_UPDATE => {
                    self.read_update(&mut frame).await?;
                    return Ok(frame);
                }
                SERVER_SET_COLOUR_MAP => {
                    // Colour maps belong to indexed colour, which this client never asks for; the
                    // server may still send an empty one. Skip it by its own length.
                    let mut header = [0u8; 5];
                    self.stream.read_exact(&mut header).await?;
                    let colours = u16::from_be_bytes([header[3], header[4]]) as usize;
                    let mut body = vec![0u8; colours * 6];
                    self.stream.read_exact(&mut body).await?;
                }
                SERVER_BELL => {
                    // Type and one padding byte.
                    let mut padding = [0u8; 1];
                    self.stream.read_exact(&mut padding).await?;
                }
                SERVER_CUT_TEXT => {
                    let mut header = [0u8; 7];
                    self.stream.read_exact(&mut header).await?;
                    let length = u32::from_be_bytes([header[3], header[4], header[5], header[6]]) as usize;
                    let mut text = vec![0u8; length];
                    self.stream.read_exact(&mut text).await?;
                }
                other => return Err(invalid(format!("the VNC server sent unknown message type {other}"))),
            }
        }
    }

    /// Move the pointer and set the button mask (RFB buttons are bits, 1 = left).
    pub async fn pointer(&mut self, x: u16, y: u16, buttons: u8) -> io::Result<()> {
        let mut message = [0u8; 6];
        message[0] = CLIENT_POINTER_EVENT;
        message[1] = buttons;
        message[2..4].copy_from_slice(&x.to_be_bytes());
        message[4..6].copy_from_slice(&y.to_be_bytes());
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// Press or release one keysym.
    pub async fn key(&mut self, keysym: u32, down: bool) -> io::Result<()> {
        let mut message = [0u8; 8];
        message[0] = CLIENT_KEY_EVENT;
        message[1] = u8::from(down);
        message[4..8].copy_from_slice(&keysym.to_be_bytes());
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// Send a whole sequence of key strokes (a combination, or typed text).
    pub async fn strokes(&mut self, strokes: &[KeyStroke]) -> io::Result<()> {
        for stroke in strokes {
            self.key(stroke.keysym, stroke.down).await?;
        }
        Ok(())
    }

    /// Send the clipboard to the guest.
    pub async fn cut_text(&mut self, text: &str) -> io::Result<()> {
        // RFB 3.8 carries Latin-1 here; anything outside it is outside this message's alphabet.
        let bytes: Vec<u8> = text.chars().map(|character| if (character as u32) <= 0xff { character as u8 } else { b'?' }).collect();
        let mut message = Vec::with_capacity(8 + bytes.len());
        message.push(CLIENT_CUT_TEXT);
        message.extend_from_slice(&[0, 0, 0]);
        message.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        message.extend_from_slice(&bytes);
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// The `SetPixelFormat` this client sends: 32bpp, 8 bits per channel, B G R X in memory.
    async fn set_pixel_format(&mut self) -> io::Result<()> {
        let mut message = [0u8; 20];
        message[0] = CLIENT_SET_PIXEL_FORMAT;
        message[4] = 32; // bits per pixel
        message[5] = 24; // depth
        message[6] = 0; // little-endian
        message[7] = 1; // true colour
        message[8..10].copy_from_slice(&255u16.to_be_bytes()); // red maximum
        message[10..12].copy_from_slice(&255u16.to_be_bytes()); // green maximum
        message[12..14].copy_from_slice(&255u16.to_be_bytes()); // blue maximum
        message[14] = 16; // red shift
        message[15] = 8; // green shift
        message[16] = 0; // blue shift
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// The encodings this client accepts: Raw, and the resize pseudo-encoding so a guest that changes
    /// mode is followed rather than confusing the decoder.
    async fn set_encodings(&mut self) -> io::Result<()> {
        let mut message = Vec::with_capacity(4 + 8);
        message.push(CLIENT_SET_ENCODINGS);
        message.push(0);
        message.extend_from_slice(&2u16.to_be_bytes());
        message.extend_from_slice(&ENCODING_RAW.to_be_bytes());
        message.extend_from_slice(&ENCODING_DESKTOP_SIZE.to_be_bytes());
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// `FramebufferUpdateRequest`.
    async fn request_update(&mut self, incremental: bool, x: u16, y: u16, width: u16, height: u16) -> io::Result<()> {
        let mut message = [0u8; 10];
        message[0] = CLIENT_FRAMEBUFFER_UPDATE_REQUEST;
        message[1] = u8::from(incremental);
        message[2..4].copy_from_slice(&x.to_be_bytes());
        message[4..6].copy_from_slice(&y.to_be_bytes());
        message[6..8].copy_from_slice(&width.to_be_bytes());
        message[8..10].copy_from_slice(&height.to_be_bytes());
        self.stream.write_all(&message).await?;
        self.stream.flush().await
    }

    /// Read one `FramebufferUpdate` into `frame`, growing it when the guest changed resolution.
    async fn read_update(&mut self, frame: &mut Frame) -> io::Result<()> {
        let mut header = [0u8; 3];
        self.stream.read_exact(&mut header).await?;
        let rectangles = u16::from_be_bytes([header[1], header[2]]);
        for _ in 0..rectangles {
            let mut rectangle = [0u8; 12];
            self.stream.read_exact(&mut rectangle).await?;
            let x = u16::from_be_bytes([rectangle[0], rectangle[1]]);
            let y = u16::from_be_bytes([rectangle[2], rectangle[3]]);
            let width = u16::from_be_bytes([rectangle[4], rectangle[5]]);
            let height = u16::from_be_bytes([rectangle[6], rectangle[7]]);
            let encoding = i32::from_be_bytes([rectangle[8], rectangle[9], rectangle[10], rectangle[11]]);
            match encoding {
                ENCODING_RAW => self.read_raw_rectangle(frame, x, y, width, height).await?,
                ENCODING_DESKTOP_SIZE => {
                    // No pixels: the screen is now this size. The next update (and the frame the
                    // caller gets) follows the guest rather than the size we started with.
                    self.width = width;
                    self.height = height;
                }
                other => {
                    return Err(invalid(format!(
                        "the VNC server sent rectangle encoding {other} at {x},{y} {width}x{height}, \
                         which this client did not ask for"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Read one Raw rectangle, extending the frame when the update is bigger than it (a mode change).
    async fn read_raw_rectangle(&mut self, frame: &mut Frame, x: u16, y: u16, width: u16, height: u16) -> io::Result<()> {
        let needed_width = (x as u32 + width as u32).min(u16::MAX as u32) as u16;
        let needed_height = (y as u32 + height as u32).min(u16::MAX as u32) as u16;
        if needed_width > frame.width || needed_height > frame.height {
            let mut grown = Frame::black(needed_width.max(frame.width), needed_height.max(frame.height));
            for row in 0..frame.height as usize {
                let source = row * frame.width as usize * 3;
                let target = row * grown.width as usize * 3;
                grown.rgb[target..target + frame.width as usize * 3]
                    .copy_from_slice(&frame.rgb[source..source + frame.width as usize * 3]);
            }
            *frame = grown;
        }
        let mut pixels = vec![0u8; width as usize * height as usize * BYTES_PER_PIXEL];
        self.stream.read_exact(&mut pixels).await?;
        for row in 0..height as usize {
            let source = row * width as usize * BYTES_PER_PIXEL;
            let target_row = (y as usize + row) * frame.width as usize;
            for column in 0..width as usize {
                let pixel = source + column * BYTES_PER_PIXEL;
                let target = (target_row + x as usize + column) * 3;
                // The requested format, in memory: blue, green, red, unused.
                frame.rgb[target] = pixels[pixel + 2];
                frame.rgb[target + 1] = pixels[pixel + 1];
                frame.rgb[target + 2] = pixels[pixel];
            }
        }
        Ok(())
    }
}

/// The minor version of an `RFB 003.00X` banner, or a sentence naming what arrived instead.
fn parse_version(banner: &[u8; 12]) -> io::Result<u8> {
    let text = String::from_utf8_lossy(banner);
    if !text.starts_with("RFB ") || banner[11] != b'\n' {
        return Err(invalid(format!("the VNC server sent {text:?} instead of an RFB banner")));
    }
    text[8..11]
        .parse::<u8>()
        .map_err(|_| invalid(format!("the VNC server's RFB version {text:?} has no minor number")))
}

/// An `InvalidData` error with a sentence for the log and the tool result.
fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A screen to serve: a known pattern, so a decode bug cannot pass by accident.
    fn pattern(width: u16, height: u16) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for row in 0..height {
            for column in 0..width {
                rgb.extend_from_slice(&[(column * 8) as u8, (row * 16) as u8, 0x40]);
            }
        }
        rgb
    }

    /// One scripted RFB server: the 3.8 handshake, then one capture, then whatever input arrives.
    ///
    /// It records the client's `SetPixelFormat`, its encodings and the input messages, so the test can
    /// assert both the decode and the wire format from the same run.
    struct FakeServer {
        format: [u8; 16],
        encodings: Vec<i32>,
        input: Vec<Vec<u8>>,
        requests: u32,
    }

    async fn serve<S>(mut stream: S, width: u16, height: u16, name: &str) -> io::Result<FakeServer>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        stream.write_all(b"RFB 003.008\n").await?;
        let mut version = [0u8; 12];
        stream.read_exact(&mut version).await?;
        assert_eq!(&version, VERSION, "the client answers with the version it speaks");
        stream.write_all(&[1, 1]).await?; // one security type: None
        let mut chosen = [0u8; 1];
        stream.read_exact(&mut chosen).await?;
        assert_eq!(chosen[0], 1);
        stream.write_all(&0u32.to_be_bytes()).await?; // SecurityResult: OK
        let mut shared = [0u8; 1];
        stream.read_exact(&mut shared).await?;
        assert_eq!(shared[0], 1, "the client asks for a shared session");

        // ServerInit: a deliberately *different* server-side format (blue at shift 0, red at 16 is the
        // same, but green/red swapped here) so a client that forgot to set its own would decode wrong.
        let mut init = Vec::new();
        init.extend_from_slice(&width.to_be_bytes());
        init.extend_from_slice(&height.to_be_bytes());
        init.extend_from_slice(&[32, 24, 0, 1]);
        init.extend_from_slice(&255u16.to_be_bytes());
        init.extend_from_slice(&255u16.to_be_bytes());
        init.extend_from_slice(&255u16.to_be_bytes());
        init.extend_from_slice(&[0, 8, 16]); // red shift 0, blue shift 16: not what the client wants
        init.extend_from_slice(&[0, 0, 0]); // the pixel format's three padding bytes
        init.extend_from_slice(&(name.len() as u32).to_be_bytes());
        init.extend_from_slice(name.as_bytes());
        stream.write_all(&init).await?;

        // SetPixelFormat and SetEncodings.
        let mut set_format = [0u8; 20];
        stream.read_exact(&mut set_format).await?;
        assert_eq!(set_format[0], CLIENT_SET_PIXEL_FORMAT);
        let mut format = [0u8; 16];
        format.copy_from_slice(&set_format[4..20]);
        let mut encodings_header = [0u8; 4];
        stream.read_exact(&mut encodings_header).await?;
        assert_eq!(encodings_header[0], CLIENT_SET_ENCODINGS);
        let count = u16::from_be_bytes([encodings_header[2], encodings_header[3]]) as usize;
        let mut encodings = Vec::with_capacity(count);
        for _ in 0..count {
            let mut value = [0u8; 4];
            stream.read_exact(&mut value).await?;
            encodings.push(i32::from_be_bytes(value));
        }

        let mut server = FakeServer { format, encodings, input: Vec::new(), requests: 0 };
        // The capture: answer the first FramebufferUpdateRequest with the pattern, then read input
        // until the client closes.
        let rgb = pattern(width, height);
        loop {
            let mut kind = [0u8; 1];
            match stream.read_exact(&mut kind).await {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err),
            }
            match kind[0] {
                CLIENT_FRAMEBUFFER_UPDATE_REQUEST => {
                    let mut rest = [0u8; 9];
                    stream.read_exact(&mut rest).await?;
                    server.requests += 1;
                    if rest[0] == 0 {
                        // A full update: one Raw rectangle in the client's requested format.
                        let mut update = vec![0u8, 0];
                        update.extend_from_slice(&1u16.to_be_bytes());
                        update.extend_from_slice(&0u16.to_be_bytes());
                        update.extend_from_slice(&0u16.to_be_bytes());
                        update.extend_from_slice(&width.to_be_bytes());
                        update.extend_from_slice(&height.to_be_bytes());
                        update.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                        for pixel in rgb.chunks_exact(3) {
                            update.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0]);
                        }
                        stream.write_all(&update).await?;
                    }
                }
                CLIENT_KEY_EVENT => {
                    let mut rest = [0u8; 7];
                    stream.read_exact(&mut rest).await?;
                    let mut message = vec![kind[0]];
                    message.extend_from_slice(&rest);
                    server.input.push(message);
                }
                CLIENT_POINTER_EVENT => {
                    let mut rest = [0u8; 5];
                    stream.read_exact(&mut rest).await?;
                    let mut message = vec![kind[0]];
                    message.extend_from_slice(&rest);
                    server.input.push(message);
                }
                CLIENT_CUT_TEXT => {
                    let mut rest = [0u8; 7];
                    stream.read_exact(&mut rest).await?;
                    let length = u32::from_be_bytes([rest[3], rest[4], rest[5], rest[6]]) as usize;
                    let mut text = vec![0u8; length];
                    stream.read_exact(&mut text).await?;
                    let mut message = vec![kind[0]];
                    message.extend_from_slice(&rest);
                    message.extend_from_slice(&text);
                    server.input.push(message);
                }
                other => return Err(invalid(format!("the test server got an unexpected client message {other}"))),
            }
        }
        Ok(server)
    }

    async fn client_and_server(width: u16, height: u16, name: &'static str) -> (RfbClient<tokio::io::DuplexStream>, tokio::task::JoinHandle<io::Result<FakeServer>>) {
        let (client_side, server_side) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(serve(server_side, width, height, name));
        (RfbClient::connect(client_side).await.expect("the handshake"), server)
    }

    #[tokio::test]
    async fn the_handshake_asks_for_our_pixel_format_and_raw_only() {
        let (client, server) = client_and_server(64, 32, "QEMU").await;
        assert_eq!(client.size(), (64, 32));
        assert_eq!(client.name(), "QEMU");
        drop(client);
        let server = server.await.expect("the server task").expect("the server finished");
        assert_eq!(
            server.format,
            [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0],
            "32bpp, true colour, red at 16, green at 8, blue at 0: the layout the decoder assumes"
        );
        assert_eq!(server.encodings, vec![ENCODING_RAW, ENCODING_DESKTOP_SIZE]);
    }

    #[tokio::test]
    async fn a_capture_decodes_the_whole_screen_in_our_format() {
        let (mut client, server) = client_and_server(8, 4, "QEMU").await;
        let frame = client.capture().await.expect("a capture");
        assert_eq!((frame.width, frame.height), (8, 4));
        let expected = pattern(8, 4);
        assert_eq!(frame.rgb, expected, "every pixel came back as red, green, blue");
        drop(client);
        let server = server.await.expect("the server task").expect("the server finished");
        assert_eq!(server.requests, 1, "a capture is one non-incremental request");
    }

    #[tokio::test]
    async fn input_events_reach_the_wire_as_rfb_messages() {
        let (mut client, server) = client_and_server(64, 32, "QEMU").await;
        client.pointer(10, 20, 1).await.expect("a pointer event");
        client.key(0xff0d, true).await.expect("a key press");
        client.key(0xff0d, false).await.expect("a key release");
        client
            .strokes(&crate::keys::combination("ctrl+shift+t").expect("a combination"))
            .await
            .expect("a combination");
        client.cut_text("hello").await.expect("the clipboard");
        drop(client);
        let server = server.await.expect("the server task").expect("the server finished");

        assert_eq!(server.input[0], vec![5, 1, 0, 10, 0, 20], "pointer: mask, x, y");
        assert_eq!(server.input[1], vec![4, 1, 0, 0, 0x00, 0x00, 0xff, 0x0d], "key press: down, keysym");
        assert_eq!(server.input[2], vec![4, 0, 0, 0, 0x00, 0x00, 0xff, 0x0d], "key release");
        assert_eq!(server.input[3], vec![4, 1, 0, 0, 0x00, 0x00, 0xff, 0xe3], "Control down");
        assert_eq!(server.input[4], vec![4, 1, 0, 0, 0x00, 0x00, 0xff, 0xe1], "Shift down");
        assert_eq!(server.input[5], vec![4, 1, 0, 0, 0x00, 0x00, 0x00, 0x74], "t down");
        assert_eq!(server.input[6], vec![4, 0, 0, 0, 0x00, 0x00, 0x00, 0x74], "t up");
        assert_eq!(server.input[7], vec![4, 0, 0, 0, 0x00, 0x00, 0xff, 0xe1], "Shift up");
        assert_eq!(server.input[8], vec![4, 0, 0, 0, 0x00, 0x00, 0xff, 0xe3], "Control up");
        assert_eq!(server.input[9][0], 6, "the clipboard message");
        assert_eq!(&server.input[9][4..8], &5u32.to_be_bytes());
        assert_eq!(&server.input[9][8..], b"hello");
    }

    #[tokio::test]
    async fn a_banner_that_is_not_rfb_is_a_sentence_not_a_panic() {
        let (mut client_side, mut server_side) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            server_side.write_all(b"HELLO 003.008\n").await.expect("a banner");
        });
        let error = RfbClient::connect(&mut client_side).await.err().expect("a refusal");
        assert!(error.to_string().contains("RFB banner"), "{error}");
        writer.await.expect("the writer finishes");
    }

    #[tokio::test]
    async fn a_server_that_offers_only_password_auth_is_refused() {
        let (mut client_side, mut server_side) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            server_side.write_all(b"RFB 003.008\n").await.expect("a banner");
            let mut version = [0u8; 12];
            server_side.read_exact(&mut version).await.expect("the client version");
            // Security type 2 is VNC authentication: this client has no password to give, so it
            // hangs up without choosing — which is why this task writes nothing more and ends.
            server_side.write_all(&[1, 2]).await.expect("the security types");
        });
        let error = RfbClient::connect(&mut client_side).await.err().expect("a refusal");
        assert!(error.to_string().contains("only speaks None"), "{error}");
        writer.await.expect("the writer finishes");
    }
}
