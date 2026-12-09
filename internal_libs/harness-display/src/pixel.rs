//! Wire pixel formats and the conversion out of the frame's canonical layout.
//!
//! Our framebuffer is always **canonical X11 TrueColor**: 32 bpp, depth 24, little-endian, with
//! red at shift 16, green at 8 and blue at 0 — the same layout `Xvfb` writes and the same one the
//! X server we build will advertise. Clients may ask for something else, and noVNC does: it
//! negotiates red-shift 0, green-shift 8, blue-shift 16, so every pixel we put on the wire has to
//! be converted (a channel swap, in the common case).

/// A pixel format exactly as RFB defines it (16 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub depth: u8,
    pub big_endian: bool,
    pub true_colour: bool,
    pub red_max: u16,
    pub green_max: u16,
    pub blue_max: u16,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

impl PixelFormat {
    /// What our framebuffer holds, and what we advertise in `ServerInit`.
    pub const CANONICAL: PixelFormat = PixelFormat {
        bits_per_pixel: 32,
        depth: 24,
        big_endian: false,
        true_colour: true,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 16,
        green_shift: 8,
        blue_shift: 0,
    };

    /// Bytes per pixel on the wire (RFB rounds up to whole bytes).
    pub fn bytes_per_pixel(&self) -> usize {
        usize::from(self.bits_per_pixel).div_ceil(8)
    }

    /// Bytes per *CPIXEL* inside ZRLE: three when the client's format is 32 bpp with a depth of at
    /// most 24 (RFC 6143 §7.7.6 — the least significant three bytes of the value), otherwise the
    /// whole pixel. noVNC negotiates exactly the three-byte case.
    pub fn cpixel_bytes(&self) -> usize {
        if self.bits_per_pixel == 32 && self.depth <= 24 {
            3
        } else {
            self.bytes_per_pixel()
        }
    }

    /// Parse the 16-byte `SetPixelFormat` body.
    pub fn parse(bytes: &[u8]) -> PixelFormat {
        let u16_at = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        PixelFormat {
            bits_per_pixel: bytes[0],
            depth: bytes[1],
            big_endian: bytes[2] != 0,
            true_colour: bytes[3] != 0,
            red_max: u16_at(4),
            green_max: u16_at(6),
            blue_max: u16_at(8),
            red_shift: bytes[10],
            green_shift: bytes[11],
            blue_shift: bytes[12],
        }
    }

    /// Write the 16-byte body, as `ServerInit` carries it.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(self.bits_per_pixel);
        out.push(self.depth);
        out.push(u8::from(self.big_endian));
        out.push(u8::from(self.true_colour));
        out.extend_from_slice(&self.red_max.to_be_bytes());
        out.extend_from_slice(&self.green_max.to_be_bytes());
        out.extend_from_slice(&self.blue_max.to_be_bytes());
        out.push(self.red_shift);
        out.push(self.green_shift);
        out.push(self.blue_shift);
        out.extend_from_slice(&[0, 0, 0]);
    }

    /// Whether a client format is one we can encode into. Anything untrue-colour (a colour map)
    /// is refused rather than approximated.
    pub fn is_encodable(&self) -> bool {
        self.true_colour
            && matches!(self.bits_per_pixel, 8 | 16 | 24 | 32)
            && self.bytes_per_pixel() * 8 >= usize::from(self.bits_per_pixel)
    }

    /// Convert one canonical pixel (BGRA8888: R at 16, G at 8, B at 0) into this format's value.
    pub fn convert(&self, bgra: u32) -> u32 {
        let r = ((bgra >> 16) & 0xff) as u32;
        let g = ((bgra >> 8) & 0xff) as u32;
        let b = (bgra & 0xff) as u32;
        (scale(r, self.red_max) << self.red_shift)
            | (scale(g, self.green_max) << self.green_shift)
            | (scale(b, self.blue_max) << self.blue_shift)
    }

    /// Append a converted value in this format's byte order.
    pub fn push(&self, out: &mut Vec<u8>, value: u32) {
        match self.bytes_per_pixel() {
            1 => out.push(value as u8),
            2 => {
                let bytes = (value as u16).to_le_bytes();
                out.extend_from_slice(&if self.big_endian { [bytes[1], bytes[0]] } else { bytes });
            }
            _ => {
                let bytes = value.to_le_bytes();
                if self.big_endian {
                    out.extend_from_slice(&[bytes[3], bytes[2], bytes[1], bytes[0]]);
                } else {
                    out.extend_from_slice(&bytes);
                }
            }
        }
    }

    /// Append a CPIXEL (see [`PixelFormat::cpixel_bytes`]).
    pub fn push_cpixel(&self, out: &mut Vec<u8>, value: u32) {
        if self.cpixel_bytes() == 3 {
            let bytes = value.to_le_bytes();
            if self.big_endian {
                out.extend_from_slice(&[bytes[2], bytes[1], bytes[0]]);
            } else {
                out.extend_from_slice(&[bytes[0], bytes[1], bytes[2]]);
            }
        } else {
            self.push(out, value);
        }
    }
}

/// Scale an 8-bit channel to the client's maximum for that channel.
#[inline]
fn scale(value: u32, max: u16) -> u32 {
    match max {
        255 => value,
        0 => 0,
        max => value * u32::from(max) / 255,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout the front end actually negotiates: wire bytes must come out R, G, B, X.
    #[test]
    fn novnc_format_turns_canonical_bgra_into_rgb_bytes() {
        let novnc = PixelFormat {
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
        // Canonical BGRA: the value carries R at shift 16, G at 8, B at 0.
        let canonical_red = 0x00ff_0000;
        assert_eq!(novnc.convert(canonical_red), 0x0000_00ff);
        let mut bytes = Vec::new();
        novnc.push(&mut bytes, novnc.convert(canonical_red));
        assert_eq!(bytes, vec![0xff, 0x00, 0x00, 0x00], "red first, then green, then blue");

        let canonical_blue = 0x0000_00ff;
        let mut bytes = Vec::new();
        novnc.push(&mut bytes, novnc.convert(canonical_blue));
        assert_eq!(bytes, vec![0x00, 0x00, 0xff, 0x00]);

        // A three-byte CPIXEL is the same order, without the padding byte.
        let mut cpixel = Vec::new();
        novnc.push_cpixel(&mut cpixel, novnc.convert(0x00ff_0000));
        assert_eq!(cpixel, vec![0xff, 0x00, 0x00]);
        assert_eq!(novnc.cpixel_bytes(), 3);
    }

    #[test]
    fn a_hexrgb_client_format_scales_and_places_channels() {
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
        assert_eq!(rgb565.convert(0x00ff_0000), 31 << 11, "full red");
        assert_eq!(rgb565.convert(0x0000_ff00), 63 << 5, "full green");
        assert_eq!(rgb565.convert(0x0000_00ff), 31, "full blue");
        assert_eq!(rgb565.cpixel_bytes(), 2);
    }

    #[test]
    fn a_zero_max_channel_does_not_divide_by_zero() {
        let grey = PixelFormat { red_max: 0, green_max: 0, blue_max: 0, ..PixelFormat::CANONICAL };
        assert_eq!(grey.convert(0x00ff_ffff), 0);
    }

    #[test]
    fn the_wire_round_trips_through_parse_and_write() {
        for format in [PixelFormat::CANONICAL, PixelFormat { bits_per_pixel: 16, depth: 16, ..PixelFormat::CANONICAL }] {
            let mut bytes = Vec::new();
            format.write(&mut bytes);
            assert_eq!(bytes.len(), 16);
            assert_eq!(PixelFormat::parse(&bytes), format);
        }
    }

    #[test]
    fn colour_map_formats_are_refused() {
        let indexed = PixelFormat { true_colour: false, bits_per_pixel: 8, depth: 8, ..PixelFormat::CANONICAL };
        assert!(!indexed.is_encodable());
        assert!(PixelFormat::CANONICAL.is_encodable());
    }
}
