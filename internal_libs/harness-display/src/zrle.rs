//! The ZRLE encoder.
//!
//! ZRLE splits a rectangle into 64×64 tiles, encodes each tile compactly, and compresses the whole
//! tile stream with zlib. noVNC's decoder (`core/decoders/zrle.js`) is the reference for what we
//! must emit:
//!
//! * tile sub-encodings `0` (raw pixels), `1` (one colour), `2..=16` (a packed palette),
//!   `128` (plain RLE) and `130..=255` (palette RLE);
//! * palette indices are packed 1, 2 or 4 bits per pixel and **each row starts on a byte
//!   boundary**;
//! * `CPIXEL`s are three bytes for the format noVNC negotiates (see [`PixelFormat::cpixel_bytes`]);
//! * the zlib stream is **one per connection** — the client never resets its inflator — and is
//!   flushed with `Z_SYNC_FLUSH` at the end of every rectangle.
//!
//! We emit raw, solid and packed-palette tiles. The two RLE sub-encodings are deliberately left
//! out: the tile stream is zlib-compressed anyway, so a repetitive tile costs almost nothing as
//! raw or palette data, and omitting them keeps the encoder auditable. (If a profile ever shows a
//! workload where they matter, they are additive.)

use flate2::{Compress, Compression, FlushCompress, Status};

use crate::frame::{Frame, Rect};
use crate::pixel::PixelFormat;

/// ZRLE's tile size, from the protocol.
const TILE: usize = 64;
/// The largest palette a packed-palette tile may use.
const MAX_PALETTE: usize = 16;
/// A guard against a compressor that never finishes flushing.
const MAX_FLUSH_ROUNDS: usize = 16;

/// One connection's ZRLE state: the zlib stream and the buffers reused for every rectangle.
pub struct ZrleEncoder {
    zlib: Compress,
    /// The uncompressed tile stream for the rectangle being encoded.
    tiles: Vec<u8>,
    /// The compressed bytes for the rectangle being encoded.
    compressed: Vec<u8>,
    /// Converted pixel values of the tile being encoded (`TILE * TILE` at most).
    values: Vec<u32>,
    /// The tile's palette.
    palette: Vec<u32>,
}

impl ZrleEncoder {
    pub fn new() -> ZrleEncoder {
        ZrleEncoder {
            // `zlib_header = true`: RFC 6143 requires a zlib stream, not raw deflate.
            zlib: Compress::new(Compression::fast(), true),
            tiles: Vec::new(),
            compressed: Vec::new(),
            values: Vec::with_capacity(TILE * TILE),
            palette: Vec::with_capacity(MAX_PALETTE),
        }
    }

    /// Append one ZRLE-encoded rectangle (including its `u32` length prefix) to `out`.
    pub fn encode_rect(&mut self, out: &mut Vec<u8>, frame: &Frame, format: &PixelFormat, rect: Rect) {
        self.tiles.clear();
        if !rect.is_empty() {
            let mut ty = rect.y;
            while ty < rect.y + rect.height {
                let height = TILE.min(usize::from(rect.y + rect.height - ty));
                let mut tx = rect.x;
                while tx < rect.x + rect.width {
                    let width = TILE.min(usize::from(rect.x + rect.width - tx));
                    self.encode_tile(frame, format, tx, ty, width, height);
                    tx += width as u16;
                }
                ty += height as u16;
            }
        }
        self.flush(out);
    }

    /// Encode one tile: gather its pixels, then pick the cheapest sub-encoding we support.
    fn encode_tile(&mut self, frame: &Frame, format: &PixelFormat, x: u16, y: u16, width: usize, height: usize) {
        self.values.clear();
        self.palette.clear();
        let mut colour_uniform = true;
        let first = format.convert(frame.pixel(x, y));
        let mut palette_full = false;
        for row in 0..height {
            for column in 0..width {
                let value = format.convert(frame.pixel(x + column as u16, y + row as u16));
                if value != first {
                    colour_uniform = false;
                }
                self.values.push(value);
                if !palette_full && !self.palette.contains(&value) {
                    if self.palette.len() == MAX_PALETTE {
                        palette_full = true;
                    } else {
                        self.palette.push(value);
                    }
                }
            }
        }

        if colour_uniform {
            self.tiles.push(1);
            format.push_cpixel(&mut self.tiles, first);
        } else if !palette_full && self.palette.len() <= MAX_PALETTE {
            self.tiles.push(self.palette.len() as u8);
            for value in &self.palette {
                format.push_cpixel(&mut self.tiles, *value);
            }
            let bits = bits_per_index(self.palette.len());
            for row in 0..height {
                let mut byte = 0u8;
                let mut used = 0u8;
                for column in 0..width {
                    let value = self.values[row * width + column];
                    let index = self.palette.iter().position(|entry| *entry == value).unwrap_or(0) as u8;
                    byte |= index << (8 - used - bits);
                    used += bits;
                    if used == 8 {
                        self.tiles.push(byte);
                        byte = 0;
                        used = 0;
                    }
                }
                if used > 0 {
                    self.tiles.push(byte);
                }
            }
        } else {
            self.tiles.push(0);
            for value in &self.values {
                format.push_cpixel(&mut self.tiles, *value);
            }
        }
    }

    /// Compress the tile stream with a sync flush and append `u32 length` + bytes.
    fn flush(&mut self, out: &mut Vec<u8>) {
        self.compressed.clear();
        // `compress_vec` writes into the vector's spare capacity, so the buffer has to have room
        // before the first call (an empty `Vec` has none and would report `BufError` forever).
        // A tile stream that just got compressed gives a good estimate for the next one.
        self.compressed.reserve(self.tiles.len() / 2 + 128);
        // `total_in` counts the whole connection: what matters here is how much of *this*
        // rectangle's tile stream has been consumed.
        let before = self.zlib.total_in();
        let mut offset = 0usize;
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            let status = self
                .zlib
                .compress_vec(&self.tiles[offset..], &mut self.compressed, FlushCompress::Sync)
                .expect("zlib compression cannot fail");
            offset = (self.zlib.total_in() - before) as usize;
            if offset >= self.tiles.len() && status != Status::BufError {
                break;
            }
            // No room (or a `BufError` for another reason): give it more and try again.
            self.compressed.reserve(4096);
            assert!(rounds < MAX_FLUSH_ROUNDS, "zlib sync flush did not converge");
        }
        out.extend_from_slice(&(self.compressed.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.compressed);
    }
}

impl Default for ZrleEncoder {
    fn default() -> Self {
        ZrleEncoder::new()
    }
}

/// Bits per palette index, exactly as noVNC's decoder reads them.
fn bits_per_index(palette_len: usize) -> u8 {
    match palette_len {
        0..=2 => 1,
        3..=4 => 2,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::FlushDecompress;
    use crate::frame::Frame;

    /// The three-byte little-endian CPIXEL noVNC negotiates.
    const NOVNC: PixelFormat = PixelFormat {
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
    };

    #[test]
    fn palette_index_widths_match_the_decoder() {
        assert_eq!(bits_per_index(1), 1);
        assert_eq!(bits_per_index(2), 1);
        assert_eq!(bits_per_index(3), 2);
        assert_eq!(bits_per_index(4), 2);
        assert_eq!(bits_per_index(5), 4);
        assert_eq!(bits_per_index(16), 4);
    }

    #[test]
    fn a_uniform_rectangle_is_one_solid_tile() {
        let frame = Frame::solid(8, 8, 1, 0x00ff_0000); // canonical red
        let mut encoder = ZrleEncoder::new();
        let mut out = Vec::new();
        encoder.encode_rect(&mut out, &frame, &NOVNC, frame.bounds());
        // The length prefix is present and the payload is a real zlib stream.
        let length = u32::from_be_bytes([out[0], out[1], out[2], out[3]]) as usize;
        assert_eq!(length, out.len() - 4);
        assert_eq!(out[4] & 0x0f, 8, "zlib CMF: deflate, 32K window");
        let mut inflate = flate2::Decompress::new(true);
        let mut decoded = Vec::with_capacity(4096);
        inflate
            .decompress_vec(&out[4..], &mut decoded, FlushDecompress::Sync)
            .expect("valid zlib stream");
        assert_eq!(decoded[0], 1, "sub-encoding 1: one colour");
        assert_eq!(&decoded[1..4], &[0xff, 0x00, 0x00], "red as R,G,B");
    }

    #[test]
    fn a_two_colour_tile_uses_a_packed_palette() {
        // A 2x2 checkerboard: two colours, so sub-encoding 2 (a one-bit palette).
        let mut pixels = Vec::new();
        for row in 0..2u32 {
            for column in 0..2u32 {
                let value: u32 = if (row + column) % 2 == 0 { 0x00ff_0000 } else { 0x0000_ff00 };
                pixels.extend_from_slice(&value.to_le_bytes());
            }
        }
        let frame = Frame::new(2, 2, 1, pixels, Vec::new());
        let mut encoder = ZrleEncoder::new();
        let mut out = Vec::new();
        encoder.encode_rect(&mut out, &frame, &NOVNC, frame.bounds());
        let mut inflate = flate2::Decompress::new(true);
        let mut decoded = Vec::with_capacity(4096);
        inflate
            .decompress_vec(&out[4..], &mut decoded, FlushDecompress::Sync)
            .expect("valid zlib stream");
        assert_eq!(decoded[0], 2, "sub-encoding 2: a two-entry palette");
        // Two CPIXELs, then one packed byte per row (2 pixels × 1 bit).
        assert_eq!(decoded.len(), 1 + 6 + 2);
    }
}
