//! The RFB (VNC) server: one connection, one byte stream, no sockets of our own.
//!
//! The transport is whatever `AsyncRead + AsyncWrite` the caller hands over — the harness's
//! WebSocket in production, a `tokio::io::duplex` pair in the tests. That is what lets the same
//! code serve a synthetic pattern now and our own X server later.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::frame::{accumulate_damage, Frame, Rect, Source};
use crate::pixel::PixelFormat;
use crate::zrle::ZrleEncoder;
use crate::VERSION_STRING;

/// Client → server message types.
const MSG_SET_PIXEL_FORMAT: u8 = 0;
const MSG_SET_ENCODINGS: u8 = 2;
const MSG_FRAMEBUFFER_UPDATE_REQUEST: u8 = 3;
const MSG_KEY_EVENT: u8 = 4;
const MSG_POINTER_EVENT: u8 = 5;
const MSG_CLIENT_CUT_TEXT: u8 = 6;

/// Server → client message types.
const MSG_FRAMEBUFFER_UPDATE: u8 = 0;

/// Encoding numbers we understand.
const ENCODING_RAW: i32 = 0;
const ENCODING_ZRLE: i32 = 16;

/// Security type `None`: the WebSocket route (same origin, session credentials, a per-session
/// token) is the access control, exactly as the `0600` unix socket was for `x11vnc`.
const SECURITY_NONE: u8 = 1;

/// What a viewer sends us, decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// A key press or release; the payload is an X keysym, which is what noVNC sends.
    Key { down: bool, keysym: u32 },
    /// Pointer motion and/or button state (`buttons` is the RFB button mask).
    Pointer { x: u16, y: u16, buttons: u8 },
    /// The viewer's clipboard.
    CutText(String),
}

/// How one viewer should be served.
#[derive(Clone, Debug)]
pub struct RfbOptions {
    /// The desktop name the client shows (the session's screen).
    pub name: String,
    /// Drop this viewer's input: the operator is watching, not driving. Today this is a noVNC
    /// client flag; here it is enforced by the server.
    pub view_only: bool,
}

impl RfbOptions {
    pub fn new(name: impl Into<String>) -> RfbOptions {
        RfbOptions { name: name.into(), view_only: false }
    }
}

/// Serve one client connection until it goes away.
///
/// * `source` publishes the screen; the encoder only ever reads snapshots.
/// * `input` receives the viewer's events, unless `opts.view_only`.
pub async fn serve<S>(
    stream: S,
    mut source: Source,
    input: Option<mpsc::Sender<InputEvent>>,
    opts: RfbOptions,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    // --- the handshake: server first, then the client's version ---
    writer.write_all(VERSION_STRING).await?;
    writer.flush().await?;
    let mut version = [0u8; 12];
    reader.read_exact(&mut version).await?;
    let minor = parse_version(&version)?;

    // --- security: exactly one choice, `None` ---
    writer.write_all(&[1, SECURITY_NONE]).await?;
    writer.flush().await?;
    let mut chosen = [0u8; 1];
    reader.read_exact(&mut chosen).await?;
    if chosen[0] != SECURITY_NONE {
        return Err(invalid(format!(
            "the client chose security type {} but only None is offered",
            chosen[0]
        )));
    }
    if minor >= 7 {
        // 3.7 and later send a SecurityResult even when no authentication happened.
        writer.write_all(&0u32.to_be_bytes()).await?;
        writer.flush().await?;
    }

    // --- ClientInit / ServerInit ---
    let mut shared = [0u8; 1];
    reader.read_exact(&mut shared).await?;
    let first = source.latest();
    write_server_init(&mut writer, &first, &opts.name).await?;

    harness_log::debug(
        "harness-display",
        format!(
            "viewer connected: {}x{} screen, name {:?}{}",
            first.width,
            first.height,
            opts.name,
            if opts.view_only { ", view-only" } else { "" }
        ),
    );

    // The read half lives in its own task so a partial message can never be cancelled by the
    // frame notification in `select!` — a torn read would desynchronise the protocol.
    let (tx, mut rx) = mpsc::channel::<io::Result<ClientMessage>>(8);
    let reader_task = tokio::spawn(async move { read_client_messages(reader, tx).await });

    let mut session = Session::new(first, opts.view_only);
    let result = loop {
        tokio::select! {
            message = rx.recv() => match message {
                Some(Ok(message)) => {
                    if let Err(err) = session.handle(message, &input, &mut writer).await {
                        break Err(err);
                    }
                }
                Some(Err(err)) => break Err(err),
                None => break Ok(()), // the client closed the connection
            },
            changed = source.changed() => {
                if !changed {
                    break Ok(()); // the producer is gone; the screen no longer exists
                }
                session.on_frame(source.latest());
                // Damage that arrives after a request is what the viewer is waiting for: without
                // this, an incremental request would sit unanswered until the client sent
                // something else — a deadlock the protocol tests caught.
                if let Err(err) = session.try_send(&mut writer).await {
                    break Err(err);
                }
            }
        }
    };
    reader_task.abort();
    harness_log::debug("harness-display", "viewer disconnected");
    result
}

/// One viewer's protocol state.
struct Session {
    format: PixelFormat,
    /// The client's encoding list, in its own preference order.
    encodings: Vec<i32>,
    /// The latest snapshot we know about.
    frame: std::sync::Arc<Frame>,
    /// Damage accumulated since the last update we sent.
    damage: Vec<Rect>,
    /// The request we are waiting to satisfy: `(incremental, rect)`.
    pending: Option<(bool, Rect)>,
    /// One zlib stream per connection: the client's inflator is never reset.
    zrle: ZrleEncoder,
    view_only: bool,
    dropped_input: bool,
}

impl Session {
    fn new(frame: std::sync::Arc<Frame>, view_only: bool) -> Session {
        Session {
            format: PixelFormat::CANONICAL,
            encodings: Vec::new(),
            frame,
            damage: Vec::new(),
            pending: None,
            zrle: ZrleEncoder::new(),
            view_only,
            dropped_input: false,
        }
    }

    /// A new snapshot arrived: remember it and its damage.
    fn on_frame(&mut self, frame: std::sync::Arc<Frame>) {
        if frame.seq == self.frame.seq {
            return;
        }
        let full = frame.bounds();
        if frame.damage.is_empty() {
            // A publisher that does not track damage means "everything may have changed".
            accumulate_damage(&mut self.damage, full);
        } else {
            for rect in &frame.damage {
                if let Some(rect) = frame.clip(*rect) {
                    accumulate_damage(&mut self.damage, rect);
                }
            }
        }
        self.frame = frame;
    }

    async fn handle<W: AsyncWrite + Unpin>(
        &mut self,
        message: ClientMessage,
        input: &Option<mpsc::Sender<InputEvent>>,
        writer: &mut W,
    ) -> io::Result<()> {
        match message {
            ClientMessage::SetPixelFormat(format) => {
                if !format.is_encodable() {
                    return Err(invalid(format!(
                        "the client asked for a {} bpp / depth {} format we cannot encode",
                        format.bits_per_pixel, format.depth
                    )));
                }
                self.format = format;
            }
            ClientMessage::SetEncodings(encodings) => self.encodings = encodings,
            ClientMessage::FramebufferUpdateRequest { incremental, rect } => {
                self.pending = Some((incremental, rect));
                self.try_send(writer).await?;
            }
            ClientMessage::Input(event) => {
                if self.view_only {
                    if !self.dropped_input {
                        self.dropped_input = true;
                        harness_log::debug(
                            "harness-display",
                            "dropping viewer input: this viewer is view-only",
                        );
                    }
                } else if let Some(input) = input {
                    // A closed channel means the display is gone; the viewer will be told by the
                    // disconnect that follows.
                    let _ = input.send(event).await;
                }
            }
        }
        Ok(())
    }

    /// Answer the pending request, if there is anything to answer with.
    ///
    /// An incremental request with no damage is deliberately *not* answered: noVNC re-requests as
    /// soon as it gets an update, so answering "nothing changed" immediately would spin the
    /// browser as fast as the round trip allows. Real servers wait for damage; so do we.
    async fn try_send<W: AsyncWrite + Unpin>(&mut self, writer: &mut W) -> io::Result<()> {
        let Some((incremental, requested)) = self.pending else {
            return Ok(());
        };
        let Some(requested) = self.frame.clip(requested) else {
            self.pending = None;
            return Ok(());
        };
        let rects: Vec<Rect> = if incremental {
            let damage: Vec<Rect> = self
                .damage
                .iter()
                .filter_map(|rect| rect.intersect(&requested))
                .collect();
            if damage.is_empty() {
                return Ok(());
            }
            damage
        } else {
            vec![requested]
        };

        let zrle = self.encodings.contains(&ENCODING_ZRLE);
        let mut out = Vec::with_capacity(1024);
        out.push(MSG_FRAMEBUFFER_UPDATE);
        out.push(0);
        out.extend_from_slice(&(rects.len() as u16).to_be_bytes());
        for rect in &rects {
            out.extend_from_slice(&rect.x.to_be_bytes());
            out.extend_from_slice(&rect.y.to_be_bytes());
            out.extend_from_slice(&rect.width.to_be_bytes());
            out.extend_from_slice(&rect.height.to_be_bytes());
            if zrle {
                out.extend_from_slice(&ENCODING_ZRLE.to_be_bytes());
                self.zrle.encode_rect(&mut out, &self.frame, &self.format, *rect);
            } else {
                out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                encode_raw(&mut out, &self.frame, &self.format, *rect);
            }
        }
        writer.write_all(&out).await?;
        writer.flush().await?;
        self.pending = None;
        self.damage.clear();
        Ok(())
    }
}

/// Raw encoding: one row of converted pixels after another, with no padding between rows.
fn encode_raw(out: &mut Vec<u8>, frame: &Frame, format: &PixelFormat, rect: Rect) {
    let bytes_per_pixel = format.bytes_per_pixel();
    out.reserve(usize::from(rect.width) * usize::from(rect.height) * bytes_per_pixel);
    for row in 0..rect.height {
        for column in 0..rect.width {
            let value = format.convert(frame.pixel(rect.x + column, rect.y + row));
            format.push(out, value);
        }
    }
}

async fn write_server_init<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame, name: &str) -> io::Result<()> {
    let mut out = Vec::with_capacity(32 + name.len());
    out.extend_from_slice(&frame.width.to_be_bytes());
    out.extend_from_slice(&frame.height.to_be_bytes());
    PixelFormat::CANONICAL.write(&mut out);
    out.extend_from_slice(&(name.len() as u32).to_be_bytes());
    out.extend_from_slice(name.as_bytes());
    writer.write_all(&out).await?;
    writer.flush().await
}

/// A decoded client message.
#[derive(Debug)]
enum ClientMessage {
    SetPixelFormat(PixelFormat),
    SetEncodings(Vec<i32>),
    FramebufferUpdateRequest { incremental: bool, rect: Rect },
    Input(InputEvent),
}

async fn read_client_messages<R: AsyncRead + Unpin>(mut reader: R, tx: mpsc::Sender<io::Result<ClientMessage>>) {
    loop {
        let message = read_client_message(&mut reader).await;
        let failed = message.is_err();
        if tx.send(message).await.is_err() || failed {
            break;
        }
    }
}

async fn read_client_message<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<ClientMessage> {
    let message_type = reader.read_u8().await?;
    match message_type {
        MSG_SET_PIXEL_FORMAT => {
            let mut body = [0u8; 19];
            reader.read_exact(&mut body).await?;
            Ok(ClientMessage::SetPixelFormat(PixelFormat::parse(&body[3..])))
        }
        MSG_SET_ENCODINGS => {
            let _padding = reader.read_u8().await?;
            let count = reader.read_u16().await?;
            let mut encodings = Vec::with_capacity(usize::from(count));
            for _ in 0..count {
                encodings.push(reader.read_i32().await?);
            }
            Ok(ClientMessage::SetEncodings(encodings))
        }
        MSG_FRAMEBUFFER_UPDATE_REQUEST => {
            let incremental = reader.read_u8().await? != 0;
            let rect = read_rect(reader).await?;
            Ok(ClientMessage::FramebufferUpdateRequest { incremental, rect })
        }
        MSG_KEY_EVENT => {
            let down = reader.read_u8().await? != 0;
            let mut padding = [0u8; 2];
            reader.read_exact(&mut padding).await?;
            let keysym = reader.read_u32().await?;
            Ok(ClientMessage::Input(InputEvent::Key { down, keysym }))
        }
        MSG_POINTER_EVENT => {
            let buttons = reader.read_u8().await?;
            let x = reader.read_u16().await?;
            let y = reader.read_u16().await?;
            Ok(ClientMessage::Input(InputEvent::Pointer { x, y, buttons }))
        }
        MSG_CLIENT_CUT_TEXT => {
            let mut padding = [0u8; 3];
            reader.read_exact(&mut padding).await?;
            let length = reader.read_u32().await?;
            if length > 1024 * 1024 {
                return Err(invalid(format!("client cut text of {length} bytes is too large")));
            }
            let mut text = vec![0u8; length as usize];
            reader.read_exact(&mut text).await?;
            Ok(ClientMessage::Input(InputEvent::CutText(
                String::from_utf8_lossy(&text).into_owned(),
            )))
        }
        other => Err(invalid(format!(
            "unsupported client message type {other}; the protocol has no framing to skip it"
        ))),
    }
}

async fn read_rect<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Rect> {
    let x = reader.read_u16().await?;
    let y = reader.read_u16().await?;
    let width = reader.read_u16().await?;
    let height = reader.read_u16().await?;
    Ok(Rect::new(x, y, width, height))
}

/// Parse `RFB 003.008\n` and return the minor version.
fn parse_version(version: &[u8; 12]) -> io::Result<u32> {
    if &version[0..4] != b"RFB " {
        return Err(invalid(format!(
            "the client did not send an RFB version: {:?}",
            String::from_utf8_lossy(&version[..4.min(version.len())])
        )));
    }
    let minor = std::str::from_utf8(&version[8..11])
        .ok()
        .and_then(|digits| digits.parse::<u32>().ok())
        .ok_or_else(|| invalid("unparseable RFB version string".to_string()))?;
    if minor < 3 {
        return Err(invalid(format!("RFB 3.{minor} is too old (3.3 is the floor)")));
    }
    Ok(minor)
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_string_is_parsed_and_an_old_one_is_refused() {
        assert_eq!(parse_version(b"RFB 003.008\n").unwrap(), 8);
        assert_eq!(parse_version(b"RFB 003.003\n").unwrap(), 3);
        assert!(parse_version(b"RFB 003.002\n").is_err(), "3.2 predates the protocol we speak");
        assert!(parse_version(b"XXXX 003.008").is_err());
        assert!(parse_version(b"RFB 003.0xx\n").is_err());
    }
}
