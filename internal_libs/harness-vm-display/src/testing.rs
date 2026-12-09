//! A **scripted VNC server**, for tests and for an embedder that wants to exercise a viewer.
//!
//! It is a real RFB 3.8 server over a real unix socket: the handshake, `ServerInit`, a
//! `FramebufferUpdateRequest` answered with a Raw rectangle in the client's requested format, and every
//! client message after the handshake recorded. That is enough to test the RFB client, the WebSocket
//! relay and the VM display tools without QEMU — and because it is a real socket, the code under test
//! is using the same `tokio::net::UnixStream` path production does.
//!
//! It is deliberately **not** a VNC implementation: no compression, no colour maps, one client format,
//! one frame. A test that needs more should reach for QEMU.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::frame::Frame;

/// A running scripted server: where it listens, what it recorded, and the format it was asked for.
pub struct FakeVnc {
    /// The unix socket the server listens on.
    pub path: PathBuf,
    /// Every client message after the handshake: `SetPixelFormat`, `SetEncodings`, requests and input.
    pub messages: mpsc::UnboundedReceiver<Vec<u8>>,
    /// The pixel format the client asked for (20-byte `SetPixelFormat` messages, minus the type).
    pub format: Arc<Mutex<Option<Vec<u8>>>>,
}

impl FakeVnc {
    /// The next recorded message, or `None` if the client sent nothing within `timeout`.
    pub async fn next_message(&mut self, timeout: std::time::Duration) -> Option<Vec<u8>> {
        tokio::time::timeout(timeout, self.messages.recv()).await.ok().flatten()
    }

    /// The message types recorded so far, draining what has arrived.
    pub fn drain_types(&mut self) -> Vec<u8> {
        let mut kinds = Vec::new();
        while let Ok(message) = self.messages.try_recv() {
            if let Some(kind) = message.first() {
                kinds.push(*kind);
            }
        }
        kinds
    }
}

/// The frame the fake serves: a fixed pattern, so a wrong decode cannot pass by looking plausible.
pub fn pattern(width: u16, height: u16) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for row in 0..height {
        for column in 0..width {
            rgb.extend_from_slice(&[(column * 8) as u8, (row * 16) as u8, 0x40]);
        }
    }
    rgb
}

/// Serve `frame` on `path` until the socket goes away (or the process ends).
///
/// The parent directory is created, so a caller can point it at a machine's real runtime socket path.
pub async fn fake_vnc(path: &Path, frame: Frame) -> std::io::Result<FakeVnc> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let (tx, messages) = mpsc::unbounded_channel();
    let format = Arc::new(Mutex::new(None));
    let recorded_format = Arc::clone(&format);
    let width = frame.width;
    let height = frame.height;
    let rgb = frame.rgb.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let tx = tx.clone();
            let format = Arc::clone(&recorded_format);
            let rgb = rgb.clone();
            tokio::spawn(async move {
                if let Err(err) = serve(stream, width, height, &rgb, tx, format).await {
                    eprintln!("fake vnc connection ended: {err}");
                }
            });
        }
    });
    Ok(FakeVnc { path: path.to_path_buf(), messages, format })
}

/// One client, from the banner to disconnect.
async fn serve(
    mut stream: UnixStream,
    width: u16,
    height: u16,
    rgb: &[u8],
    messages: mpsc::UnboundedSender<Vec<u8>>,
    format: Arc<Mutex<Option<Vec<u8>>>>,
) -> std::io::Result<()> {
    stream.write_all(b"RFB 003.008\n").await?;
    let mut version = [0u8; 12];
    stream.read_exact(&mut version).await?;
    stream.write_all(&[1, 1]).await?; // one security type: None
    let mut chosen = [0u8; 1];
    stream.read_exact(&mut chosen).await?;
    stream.write_all(&0u32.to_be_bytes()).await?;
    let mut shared = [0u8; 1];
    stream.read_exact(&mut shared).await?;

    let mut init = Vec::new();
    init.extend_from_slice(&width.to_be_bytes());
    init.extend_from_slice(&height.to_be_bytes());
    init.extend_from_slice(&[32, 24, 0, 1]);
    init.extend_from_slice(&255u16.to_be_bytes());
    init.extend_from_slice(&255u16.to_be_bytes());
    init.extend_from_slice(&255u16.to_be_bytes());
    init.extend_from_slice(&[16, 8, 0]);
    init.extend_from_slice(&[0, 0, 0]);
    init.extend_from_slice(&(b"fake".len() as u32).to_be_bytes());
    init.extend_from_slice(b"fake");
    stream.write_all(&init).await?;

    loop {
        let mut kind = [0u8; 1];
        match stream.read_exact(&mut kind).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err),
        }
        // Every client message, read by its own length; a type this fake does not know cannot be
        // framed, so the connection ends and the test says which one arrived.
        let mut rest: Vec<u8> = match kind[0] {
            0 => read_exactly(&mut stream, 19).await?, // SetPixelFormat
            3 => read_exactly(&mut stream, 9).await?,  // FramebufferUpdateRequest
            4 => read_exactly(&mut stream, 7).await?,  // KeyEvent
            5 => read_exactly(&mut stream, 5).await?,  // PointerEvent
            2 => {
                // SetEncodings: three fixed bytes, then four per encoding.
                let mut message = read_exactly(&mut stream, 3).await?;
                let count = u16::from_be_bytes([message[1], message[2]]) as usize;
                message.extend_from_slice(&read_exactly(&mut stream, count * 4).await?);
                message
            }
            6 => {
                // ClientCutText: seven fixed bytes, then the text.
                let mut message = read_exactly(&mut stream, 7).await?;
                let length = u32::from_be_bytes([message[3], message[4], message[5], message[6]]) as usize;
                message.extend_from_slice(&read_exactly(&mut stream, length).await?);
                message
            }
            other => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("the fake VNC server got unknown client message {other}"),
                ));
            }
        };
        if kind[0] == 0 {
            if let Ok(mut slot) = format.lock() {
                *slot = Some(rest[3..19].to_vec());
            }
        }
        // A request is answered; everything else is input and is only recorded.
        if kind[0] == 3 && rest[0] == 0 {
            let mut update = vec![0u8, 0];
            update.extend_from_slice(&1u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&width.to_be_bytes());
            update.extend_from_slice(&height.to_be_bytes());
            update.extend_from_slice(&0i32.to_be_bytes());
            for pixel in rgb.chunks_exact(3) {
                update.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0]);
            }
            stream.write_all(&update).await?;
        }
        let mut message = vec![kind[0]];
        message.append(&mut rest);
        let _ = messages.send(message);
    }
    Ok(())
}

/// Exactly `count` bytes from the client (RFB messages are read by length, never by guessing).
async fn read_exactly(stream: &mut UnixStream, count: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; count];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_fake_serves_a_frame_and_records_what_the_client_sent() {
        let directory = std::env::temp_dir().join(format!("fake-vnc-{}", std::process::id()));
        let path = directory.join("vnc.sock");
        let frame = Frame::from_rgb(4, 2, pattern(4, 2)).expect("a frame");
        let mut fake = fake_vnc(&path, frame.clone()).await.expect("the fake starts");

        let stream = UnixStream::connect(&path).await.expect("the client connects");
        let mut client = crate::rfb::RfbClient::connect(stream).await.expect("the handshake");
        assert_eq!(client.size(), (4, 2));
        assert_eq!(client.name(), "fake");
        assert_eq!(client.capture().await.expect("a capture"), frame, "the pattern comes back");
        // The handshake and the request are recorded first; the pointer event is what we are after.
        client.pointer(1, 1, 0).await.expect("a pointer event");
        let mut pointer = None;
        for _ in 0..8 {
            match fake.next_message(std::time::Duration::from_secs(1)).await {
                Some(message) if message.first() == Some(&5) => {
                    pointer = Some(message);
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        assert_eq!(pointer.expect("the pointer event was recorded"), vec![5, 0, 0, 1, 0, 1]);
        let format = fake.format.lock().expect("the format").clone().expect("a pixel format");
        assert_eq!(format[0], 32, "32 bits per pixel");
        assert_eq!(&format[10..13], &[16, 8, 0], "red at 16, green at 8, blue at 0");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
