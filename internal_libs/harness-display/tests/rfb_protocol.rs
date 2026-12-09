//! The RFB protocol, end to end over a duplex byte stream.
//!
//! These tests are the contract with noVNC: the handshake, the pixel format it negotiates, the
//! encodings it prefers, one continuous zlib stream per connection, and the request/response
//! discipline it expects (an incremental request with nothing to report is *not* answered, or the
//! browser spins). The ZRLE decoder below is written from noVNC's `core/decoders/zrle.js` and is
//! deliberately independent of the encoder it checks.

use std::time::Duration;

use flate2::{Decompress, FlushDecompress};
use harness_display::frame::{Frame, Rect, Source};
use harness_display::rfb::{serve, InputEvent, RfbOptions};
use harness_display::{synthetic, PixelFormat};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

/// The format noVNC asks for: 32 bpp, depth 24, little-endian, red at 0, green at 8, blue at 16.
fn novnc_format() -> PixelFormat {
    PixelFormat {
        bits_per_pixel: 32,
        depth: 24,
        big_endian: false,
        true_colour: true,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 0,
        green_shift: 8,
        blue_shift: 16,
    }
}

struct Client {
    reader: ReadHalf<DuplexStream>,
    writer: WriteHalf<DuplexStream>,
    /// The format the client asked for; Raw payload sizes depend on it.
    format: PixelFormat,
}

impl Client {
    /// Connect to a running server and complete the handshake as noVNC does.
    async fn connect(stream: DuplexStream, name_expected: &str) -> (Client, u16, u16) {
        let (reader, writer) = tokio::io::split(stream);
        let mut client = Client { reader, writer, format: PixelFormat::CANONICAL };

        let version = client.read_exact(12).await;
        assert_eq!(&version, b"RFB 003.008\n", "the server speaks first, at 3.8");
        client.write(b"RFB 003.008\n").await;

        let types = client.read_exact(2).await;
        assert_eq!(types, vec![1, 1], "exactly one security type, and it is None");
        client.write(&[1]).await;

        let result = client.read_exact(4).await;
        assert_eq!(result, vec![0, 0, 0, 0], "3.8 sends SecurityResult even for None");

        client.write(&[1]).await; // ClientInit: shared

        let size = client.read_exact(4).await;
        let width = u16::from_be_bytes([size[0], size[1]]);
        let height = u16::from_be_bytes([size[2], size[3]]);
        let format = client.read_exact(16).await;
        assert_eq!(PixelFormat::parse(&format), PixelFormat::CANONICAL, "the server's own format");
        let name_length = client.read_u32().await;
        let name = client.read_exact(name_length as usize).await;
        assert_eq!(String::from_utf8_lossy(&name), name_expected);
        (client, width, height)
    }

    async fn read_exact(&mut self, length: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; length];
        self.reader.read_exact(&mut bytes).await.expect("client read");
        bytes
    }

    async fn read_u8(&mut self) -> u8 {
        self.read_exact(1).await[0]
    }

    async fn read_u16(&mut self) -> u16 {
        let bytes = self.read_exact(2).await;
        u16::from_be_bytes([bytes[0], bytes[1]])
    }

    async fn read_u32(&mut self) -> u32 {
        let bytes = self.read_exact(4).await;
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    async fn write(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("client write");
        self.writer.flush().await.expect("client flush");
    }

    async fn set_pixel_format(&mut self, format: PixelFormat) {
        let mut message = vec![0u8, 0, 0, 0];
        format.write(&mut message);
        self.write(&message).await;
        self.format = format;
    }

    async fn set_encodings(&mut self, encodings: &[i32]) {
        let mut message = vec![2u8, 0];
        message.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
        for encoding in encodings {
            message.extend_from_slice(&encoding.to_be_bytes());
        }
        self.write(&message).await;
    }

    async fn request(&mut self, incremental: bool, rect: Rect) {
        let mut message = vec![3u8, u8::from(incremental)];
        for value in [rect.x, rect.y, rect.width, rect.height] {
            message.extend_from_slice(&value.to_be_bytes());
        }
        self.write(&message).await;
    }

    async fn key(&mut self, keysym: u32, down: bool) {
        let mut message = vec![4u8, u8::from(down), 0, 0];
        message.extend_from_slice(&keysym.to_be_bytes());
        self.write(&message).await;
    }

    async fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
        let mut message = vec![5u8, buttons];
        message.extend_from_slice(&x.to_be_bytes());
        message.extend_from_slice(&y.to_be_bytes());
        self.write(&message).await;
    }

    async fn cut_text(&mut self, text: &str) {
        let mut message = vec![6u8, 0, 0, 0];
        message.extend_from_slice(&(text.len() as u32).to_be_bytes());
        message.extend_from_slice(text.as_bytes());
        self.write(&message).await;
    }

    /// Read one FramebufferUpdate.
    async fn update(&mut self) -> Update {
        let message_type = self.read_u8().await;
        assert_eq!(message_type, 0, "expected a FramebufferUpdate");
        let _padding = self.read_u8().await;
        let count = self.read_u16().await;
        let mut rects = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let rect = Rect::new(
                self.read_u16().await,
                self.read_u16().await,
                self.read_u16().await,
                self.read_u16().await,
            );
            let encoding = self.read_u32().await as i32;
            let data = match encoding {
                0 => {
                    let bytes_per_pixel = self.format.bytes_per_pixel();
                    self.read_exact(rect.width as usize * rect.height as usize * bytes_per_pixel).await
                }
                16 => {
                    let length = self.read_u32().await as usize;
                    let mut data = Vec::with_capacity(length + 4);
                    data.extend_from_slice(&(length as u32).to_be_bytes());
                    data.extend_from_slice(&self.read_exact(length).await);
                    data
                }
                other => panic!("unexpected encoding {other}"),
            };
            rects.push(UpdateRect { rect, encoding, data });
        }
        Update { rects }
    }
}

struct Update {
    rects: Vec<UpdateRect>,
}

struct UpdateRect {
    rect: Rect,
    encoding: i32,
    /// Raw bytes for `Raw`, the length-prefixed zlib payload for `ZRLE`.
    data: Vec<u8>,
}

/// An independent ZRLE decoder, written from noVNC's own implementation.
/// Read `count` bytes of the tile stream, naming the overrun when there is one.
fn take<'a>(tiles: &'a [u8], cursor: &mut usize, count: usize) -> &'a [u8] {
    assert!(
        *cursor + count <= tiles.len(),
        "ZRLE stream overran: wanted {count} bytes at {} of {}",
        *cursor,
        tiles.len()
    );
    let slice = &tiles[*cursor..*cursor + count];
    *cursor += count;
    slice
}

struct ZrleDecoder {
    inflate: Decompress,
}

impl ZrleDecoder {
    fn new() -> ZrleDecoder {
        ZrleDecoder { inflate: Decompress::new(true) }
    }

    /// Decode one rect's payload (length prefix included) and paint it into `screen`, a
    /// screen-sized buffer of RGB triples.
    fn decode_rect(&mut self, payload: &[u8], rect: Rect, screen_width: u16, screen: &mut [[u8; 3]]) {
        let length = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        let tiles = self.inflate(&payload[4..4 + length]);
        let mut cursor = 0usize;
        let mut ty = 0usize;
        while ty < rect.height as usize {
            let tile_height = 64.min(rect.height as usize - ty);
            let mut tx = 0usize;
            while tx < rect.width as usize {
                let tile_width = 64.min(rect.width as usize - tx);
                let tile_size = tile_width * tile_height;
                let subencoding = take(&tiles, &mut cursor, 1)[0];
                let mut pixels = vec![[0u8; 3]; tile_size];
                match subencoding {
                    0 => {
                        let bytes = take(&tiles, &mut cursor, tile_size * 3);
                        for (index, pixel) in pixels.iter_mut().enumerate() {
                            *pixel = [bytes[index * 3], bytes[index * 3 + 1], bytes[index * 3 + 2]];
                        }
                    }
                    1 => {
                        let colour = take(&tiles, &mut cursor, 3);
                        let colour = [colour[0], colour[1], colour[2]];
                        for pixel in pixels.iter_mut() {
                            *pixel = colour;
                        }
                    }
                    2..=16 => {
                        let palette_size = subencoding as usize;
                        let bytes = take(&tiles, &mut cursor, palette_size * 3);
                        let palette: Vec<[u8; 3]> = (0..palette_size)
                            .map(|index| [bytes[index * 3], bytes[index * 3 + 1], bytes[index * 3 + 2]])
                            .collect();
                        let bits: u32 = match palette_size {
                            0..=2 => 1,
                            3..=4 => 2,
                            _ => 4,
                        };
                        let mask = (1u8 << bits) - 1;
                        // noVNC reads one byte before the rows, and one more at the end of every
                        // row but the last: that byte is where the next row starts.
                        let mut encoded = take(&tiles, &mut cursor, 1)[0];
                        for row in 0..tile_height {
                            let mut shift = 8 - bits as i32;
                            for column in 0..tile_width {
                                if shift < 0 {
                                    shift = 8 - bits as i32;
                                    encoded = take(&tiles, &mut cursor, 1)[0];
                                }
                                let index = ((encoded >> shift) & mask) as usize;
                                assert!(index < palette_size, "palette index {index} of {palette_size}");
                                pixels[row * tile_width + column] = palette[index];
                                shift -= bits as i32;
                            }
                            if shift < 8 - bits as i32 && row < tile_height - 1 {
                                encoded = take(&tiles, &mut cursor, 1)[0];
                            }
                        }
                    }
                    other => panic!("sub-encoding {other} is not implemented by this decoder"),
                }
                for row in 0..tile_height {
                    for column in 0..tile_width {
                        let x = rect.x as usize + tx + column;
                        let y = rect.y as usize + ty + row;
                        screen[y * screen_width as usize + x] = pixels[row * tile_width + column];
                    }
                }
                tx += tile_width;
            }
            ty += tile_height;
        }
        assert_eq!(cursor, tiles.len(), "the tile stream was not fully consumed");
    }

    /// Feed one rect's compressed bytes through the connection's single zlib stream.
    fn inflate(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() * 8 + 4096);
        let before = self.inflate.total_in();
        let mut input_offset = 0usize;
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            let produced_before = out.len();
            let status = self
                .inflate
                .decompress_vec(&data[input_offset..], &mut out, FlushDecompress::Sync)
                .expect("zlib");
            input_offset = (self.inflate.total_in() - before) as usize;
            // Drain until the input is consumed *and* a further call produces nothing: zlib can
            // hold output back after taking all the input it was given, and once it has nothing
            // left it reports `BufError` rather than `Ok`. No input and no progress is the end.
            let _ = status;
            if input_offset >= data.len() && out.len() == produced_before {
                break;
            }
            out.reserve(8192);
            assert!(rounds < 64, "inflate did not converge ({} of {} bytes)", input_offset, data.len());
        }
        out
    }
}

/// Compare two screens and report the *first* differing pixel: a full diff of a 160×160 screen is
/// unreadable, and the first mismatch is what identifies the bug (a tile boundary, a palette index,
/// a byte order).
fn assert_screen_matches(screen: &[[u8; 3]], expected: &[[u8; 3]], width: u16) {
    assert_eq!(screen.len(), expected.len(), "screen sizes differ");
    for (index, (got, want)) in screen.iter().zip(expected.iter()).enumerate() {
        if got != want {
            let x = index % width as usize;
            let y = index / width as usize;
            panic!("first mismatch at ({x},{y}) of {width}: got {got:?}, want {want:?}");
        }
    }
}

/// The CPIXELs a frame should produce for a client format, row by row.
fn expected_screen(frame: &Frame, format: &PixelFormat) -> Vec<[u8; 3]> {
    let mut screen = Vec::with_capacity(frame.width as usize * frame.height as usize);
    for y in 0..frame.height {
        for x in 0..frame.width {
            let value = format.convert(frame.pixel(x, y));
            let bytes = value.to_le_bytes();
            screen.push([bytes[0], bytes[1], bytes[2]]);
        }
    }
    screen
}

fn start(
    frame: Frame,
    name: &str,
    view_only: bool,
) -> (mpsc::Receiver<InputEvent>, harness_display::SourceHandle, DuplexStream) {
    let (handle, source) = Source::channel(frame);
    let (server, client) = tokio::io::duplex(1 << 20);
    let (input_tx, input_rx) = mpsc::channel(16);
    let mut options = RfbOptions::new(name);
    options.view_only = view_only;
    tokio::spawn(async move {
        let _ = serve(server, source, Some(input_tx), options).await;
    });
    (input_rx, handle, client)
}

#[tokio::test]
async fn the_handshake_reports_the_screen_and_its_name() {
    let screen = synthetic::Synthetic::new(96, 64);
    let frame = screen.frame();
    let (_input, _handle, client) = start(frame, "session test", false);
    let (mut client, width, height) = Client::connect(client, "session test").await;
    assert_eq!((width, height), (96, 64), "ServerInit carries the screen size");
    // The server's own format is canonical; the client immediately asks for its own, as noVNC does.
    client.set_pixel_format(novnc_format()).await;
    client.set_encodings(&[1, 16, 0]).await;
    client.request(false, Rect::new(0, 0, 96, 64)).await;
    let update = client.update().await;
    assert_eq!(update.rects.len(), 1);
    assert_eq!(update.rects[0].rect, Rect::new(0, 0, 96, 64));
    assert_eq!(update.rects[0].encoding, 16, "ZRLE is preferred over Raw");
}

#[tokio::test]
async fn a_full_request_arrives_as_raw_when_zrle_is_not_offered() {
    let frame = Frame::solid(8, 4, 1, 0x00ff_0000); // canonical red
    let (_input, _handle, client) = start(frame.clone(), "raw", false);
    let (mut client, _, _) = Client::connect(client, "raw").await;
    client.set_pixel_format(novnc_format()).await;
    client.set_encodings(&[0]).await;
    client.request(false, frame.bounds()).await;

    let update = client.update().await;
    assert_eq!(update.rects.len(), 1);
    let rect = &update.rects[0];
    assert_eq!(rect.encoding, 0);
    assert_eq!(rect.data.len(), 8 * 4 * 4, "Raw is width * height * bytes-per-pixel");
    assert_eq!(&rect.data[0..4], &[0xff, 0x00, 0x00, 0x00], "noVNC orders the bytes R,G,B,X");
}

#[tokio::test]
async fn zrle_round_trips_through_an_independent_decoder() {
    // A pattern with several tiles, so solid, palette and raw tiles are all exercised.
    let mut pattern = synthetic::Synthetic::new(140, 130);
    for _ in 0..3 {
        pattern.step();
    }
    let frame = pattern.frame();
    let (_input, _handle, client) = start(frame.clone(), "zrle", false);
    let (mut client, _, _) = Client::connect(client, "zrle").await;
    let format = novnc_format();
    client.set_pixel_format(format).await;
    client.set_encodings(&[16, 0]).await;
    client.request(false, frame.bounds()).await;

    let update = client.update().await;
    let mut decoder = ZrleDecoder::new();
    let mut screen = vec![[0u8; 3]; frame.width as usize * frame.height as usize];
    for rect in &update.rects {
        assert_eq!(rect.encoding, 16);
        decoder.decode_rect(&rect.data, rect.rect, frame.width, &mut screen);
    }
    assert_screen_matches(&screen, &expected_screen(&frame, &format), frame.width);
}

#[tokio::test]
async fn an_incremental_request_waits_for_damage_and_then_sends_only_it() {
    let mut pattern = synthetic::Synthetic::new(160, 160);
    let frame = pattern.frame();
    let (_input, handle, client) = start(frame.clone(), "damage", false);
    let (mut client, _, _) = Client::connect(client, "damage").await;
    let format = novnc_format();
    client.set_pixel_format(format).await;
    client.set_encodings(&[16]).await;

    // A first, non-incremental request establishes the client's idea of the screen.
    client.request(false, frame.bounds()).await;
    let first = client.update().await;
    assert_eq!(first.rects.len(), 1);

    // Nothing changed: an incremental request must go unanswered (answering "nothing" would spin
    // the browser as fast as the round trip allows).
    client.request(true, frame.bounds()).await;
    let idle = tokio::time::timeout(Duration::from_millis(120), client.update()).await;
    assert!(idle.is_err(), "an idle screen sends nothing");

    // A small change is reported as a small update, and the same zlib stream keeps working.
    let mut decoder = ZrleDecoder::new();
    let mut screen = vec![[0u8; 3]; frame.width as usize * frame.height as usize];
    decoder.decode_rect(&first.rects[0].data, first.rects[0].rect, frame.width, &mut screen);

    let changed = pattern.step();
    assert!(!changed.damage.is_empty());
    handle.publish(changed.clone());
    let update = client.update().await;
    let total_area: u32 = update.rects.iter().map(|rect| rect.rect.area()).sum();
    assert!(
        total_area < u32::from(frame.width) * u32::from(frame.height),
        "an incremental update is smaller than the screen: {total_area}"
    );
    for rect in &update.rects {
        decoder.decode_rect(&rect.data, rect.rect, frame.width, &mut screen);
    }
    assert_screen_matches(&screen, &expected_screen(&changed, &format), frame.width);
}

#[tokio::test]
async fn the_zlib_stream_is_continuous_across_updates() {
    // Two updates decoded by one inflator: if the server reset the stream per rectangle, the
    // second decode would fail — which is exactly how noVNC would fail against us.
    let mut pattern = synthetic::Synthetic::new(80, 80);
    let frame = pattern.frame();
    let (_input, handle, client) = start(frame.clone(), "stream", false);
    let (mut client, _, _) = Client::connect(client, "stream").await;
    let format = novnc_format();
    client.set_pixel_format(format).await;
    client.set_encodings(&[16]).await;
    client.request(false, frame.bounds()).await;
    let first = client.update().await;

    let mut decoder = ZrleDecoder::new();
    let mut screen = vec![[0u8; 3]; frame.width as usize * frame.height as usize];
    decoder.decode_rect(&first.rects[0].data, first.rects[0].rect, frame.width, &mut screen);

    // The protocol is request-driven: ask for the next change before it happens, as noVNC does.
    client.request(true, frame.bounds()).await;
    let second_frame = pattern.step();
    handle.publish(second_frame.clone());
    let second = client.update().await;
    for rect in &second.rects {
        decoder.decode_rect(&rect.data, rect.rect, frame.width, &mut screen);
    }
    assert_screen_matches(&screen, &expected_screen(&second_frame, &format), frame.width);
}

#[tokio::test]
async fn a_hexrgb_client_format_is_encoded_correctly() {
    let frame = Frame::solid(4, 2, 1, 0x00ff_0000); // red
    let (_input, _handle, client) = start(frame, "rgb565", false);
    let (mut client, _, _) = Client::connect(client, "rgb565").await;
    let rgb565 = PixelFormat {
        bits_per_pixel: 16,
        depth: 16,
        big_endian: false,
        true_colour: true,
        red_max: 31,
        green_max: 63,
        blue_max: 31,
        red_shift: 11,
        green_shift: 5,
        blue_shift: 0,
    };
    client.set_pixel_format(rgb565).await;
    client.set_encodings(&[0]).await;
    client.request(false, Rect::new(0, 0, 4, 2)).await;
    let update = client.update().await;
    let rect = &update.rects[0];
    assert_eq!(rect.data.len(), 4 * 2 * 2, "16 bpp is two bytes per pixel");
    let pixel = u16::from_le_bytes([rect.data[0], rect.data[1]]);
    assert_eq!(pixel, 31 << 11, "full red in RGB565");
}

#[tokio::test]
async fn a_colour_map_format_is_refused_rather_than_approximated() {
    let (_input, _handle, client) = start(Frame::solid(8, 8, 1, 0), "indexed", false);
    let (mut client, _, _) = Client::connect(client, "indexed").await;
    let indexed = PixelFormat { true_colour: false, bits_per_pixel: 8, depth: 8, ..novnc_format() };
    client.set_pixel_format(indexed).await;
    // The server refuses, so the stream closes instead of painting the wrong colours.
    let mut buffer = [0u8; 1];
    let result = tokio::time::timeout(Duration::from_millis(500), client.reader.read_exact(&mut buffer)).await;
    assert!(matches!(result, Ok(Err(_))), "the connection is closed: {result:?}");
}

#[tokio::test]
async fn input_reaches_the_display_and_view_only_drops_it() {
    let frame = Frame::solid(32, 32, 1, 0);
    let (mut input, _handle, client) = start(frame.clone(), "input", false);
    let (mut viewer, _, _) = Client::connect(client, "input").await;
    viewer.key(0x0061, true).await;
    viewer.pointer(4, 5, 1).await;
    viewer.cut_text("hello").await;
    assert_eq!(input.recv().await, Some(InputEvent::Key { down: true, keysym: 0x0061 }));
    assert_eq!(input.recv().await, Some(InputEvent::Pointer { x: 4, y: 5, buttons: 1 }));
    assert_eq!(input.recv().await, Some(InputEvent::CutText("hello".to_string())));

    // The same events, at a viewer the server was told is view-only: nothing arrives.
    let (mut quiet, _handle, client) = start(frame, "input", true);
    let (mut watcher, _, _) = Client::connect(client, "input").await;
    watcher.key(0x0061, true).await;
    watcher.pointer(1, 1, 1).await;
    let dropped = tokio::time::timeout(Duration::from_millis(120), quiet.recv()).await;
    assert!(dropped.is_err(), "a view-only viewer's input is dropped by the server");
}

#[tokio::test]
async fn an_unsupported_client_message_closes_the_connection_with_a_reason() {
    let (_input, _handle, client) = start(Frame::solid(8, 8, 1, 0), "unknown", false);
    let (mut client, _, _) = Client::connect(client, "unknown").await;
    client.write(&[200]).await; // not a client message type
    let mut buffer = [0u8; 1];
    let result = tokio::time::timeout(Duration::from_millis(500), client.reader.read_exact(&mut buffer)).await;
    assert!(matches!(result, Ok(Err(_))), "the stream ends: {result:?}");
}
