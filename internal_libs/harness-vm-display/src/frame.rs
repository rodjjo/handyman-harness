//! One captured screen: RGB pixels, the clip/scale a capture asks for, and the PNG it becomes.
//!
//! A VM's frame arrives from QEMU as a framebuffer update in the pixel format this crate requests
//! (32 bits per pixel, 8 bits each of red, green and blue, no padding worth keeping), and leaves as a
//! PNG in the agent's workspace or an HTTP body for the operator. Nothing in between needs to know
//! about RFB, which is why this type is the crate's boundary.

use std::io::Cursor;

/// A rectangle of screen: the region a capture wants, in frame coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// Left edge.
    pub x: u16,
    /// Top edge.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

/// One screen, as RGB8: `rgb.len() == width * height * 3`, row-major from the top left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// The pixels: three bytes per pixel, red first.
    pub rgb: Vec<u8>,
}

impl Frame {
    /// A black frame of this size (the state a display starts in).
    pub fn black(width: u16, height: u16) -> Frame {
        Frame { width, height, rgb: vec![0; width as usize * height as usize * 3] }
    }

    /// A frame from RGB bytes, or `None` when the length does not match the size.
    pub fn from_rgb(width: u16, height: u16, rgb: Vec<u8>) -> Option<Frame> {
        if rgb.len() == width as usize * height as usize * 3 {
            Some(Frame { width, height, rgb })
        } else {
            None
        }
    }

    /// Whether every pixel is the same colour (a blank screen, a guest that never set a mode).
    ///
    /// A capture tool says so rather than letting the caller guess whether the picture is an empty
    /// screen or a broken capture — the same honesty the desktop's `screen_capture` reports.
    pub fn is_uniform(&self) -> bool {
        let Some(first) = self.rgb.get(..3) else { return true };
        self.rgb.chunks_exact(3).all(|pixel| pixel == first)
    }

    /// The pixels of one rectangle, clipped to the frame. A rectangle that misses the frame entirely
    /// is an empty frame rather than an error: a capture of "nothing there" is a capture of nothing.
    pub fn clip(&self, region: Region) -> Frame {
        let x0 = (region.x as usize).min(self.width as usize);
        let y0 = (region.y as usize).min(self.height as usize);
        let x1 = (region.x as usize + region.width as usize).min(self.width as usize);
        let y1 = (region.y as usize + region.height as usize).min(self.height as usize);
        let width = x1.saturating_sub(x0) as u16;
        let height = y1.saturating_sub(y0) as u16;
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for row in y0..y1 {
            let start = (row * self.width as usize + x0) * 3;
            let end = start + width as usize * 3;
            rgb.extend_from_slice(&self.rgb[start..end]);
        }
        Frame { width, height, rgb }
    }

    /// The frame scaled by `scale` (`0 < scale <= 1`), nearest-neighbour.
    ///
    /// Nearest-neighbour is deliberate: a capture is read to see what a screen says, and a blurrier
    /// picture of small text is worse than a smaller one. A 1-pixel row or column never disappears
    /// (`round` up), because "scaled to nothing" would be a lie about the screen.
    pub fn resample(&self, scale: f64) -> Frame {
        if !(scale > 0.0 && scale <= 1.0) || (scale - 1.0).abs() < f64::EPSILON {
            return self.clone();
        }
        let width = ((self.width as f64 * scale).round() as usize).clamp(1, self.width as usize);
        let height = ((self.height as f64 * scale).round() as usize).clamp(1, self.height as usize);
        let mut rgb = Vec::with_capacity(width * height * 3);
        for row in 0..height {
            let source_row = (row * self.height as usize / height).min(self.height as usize - 1);
            for column in 0..width {
                let source_column = (column * self.width as usize / width).min(self.width as usize - 1);
                let start = (source_row * self.width as usize + source_column) * 3;
                rgb.extend_from_slice(&self.rgb[start..start + 3]);
            }
        }
        Frame { width: width as u16, height: height as u16, rgb }
    }

    /// The frame as a PNG.
    pub fn to_png(&self) -> std::io::Result<Vec<u8>> {
        use image::ImageEncoder as _;
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&self.rgb, self.width as u32, self.height as u32, image::ExtendedColorType::Rgb8)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
        Ok(out)
    }

    /// A frame decoded from a PNG (what a test round-trips through, and what a future palette/tight
    /// path can be compared against).
    pub fn from_png(bytes: &[u8]) -> std::io::Result<Frame> {
        let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
            .into_rgb8();
        Ok(Frame { width: image.width() as u16, height: image.height() as u16, rgb: image.into_raw() })
    }

    /// The PNG's bytes read back through [`Frame::from_png`], for a test that wants one call.
    pub fn png_round_trip(&self) -> std::io::Result<Frame> {
        Frame::from_png(&self.to_png()?)
    }
}

/// A `Cursor` over a PNG, for a caller that wants an `AsyncRead`/`Read` of the image.
pub fn png_reader(frame: &Frame) -> std::io::Result<Cursor<Vec<u8>>> {
    Ok(Cursor::new(frame.to_png()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        // 4x2: red, green, blue, white / black, grey, cyan, yellow — every corner distinguishable.
        let pixels: [[u8; 3]; 8] = [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 255, 255],
            [0, 0, 0],
            [128, 128, 128],
            [0, 255, 255],
            [255, 255, 0],
        ];
        Frame::from_rgb(4, 2, pixels.concat()).expect("a whole frame")
    }

    #[test]
    fn a_frame_survives_a_png_round_trip() {
        let frame = frame();
        let decoded = frame.png_round_trip().expect("the PNG decodes");
        assert_eq!(decoded, frame, "the pixels and the size come back unchanged");
    }

    #[test]
    fn a_frame_is_only_whole_when_the_bytes_match_its_size() {
        assert!(Frame::from_rgb(2, 2, vec![0; 12]).is_some());
        assert!(Frame::from_rgb(2, 2, vec![0; 11]).is_none(), "a short buffer is refused, not padded");
    }

    #[test]
    fn clipping_keeps_the_rectangle_and_never_reads_outside() {
        let frame = frame();
        let left = frame.clip(Region { x: 0, y: 0, width: 2, height: 1 });
        assert_eq!((left.width, left.height), (2, 1));
        assert_eq!(left.rgb, vec![255, 0, 0, 0, 255, 0], "the first two pixels of the first row");

        // A rectangle that runs past the edge is clipped to it, and one that starts past it is empty.
        let over = frame.clip(Region { x: 3, y: 1, width: 9, height: 9 });
        assert_eq!((over.width, over.height), (1, 1));
        assert_eq!(over.rgb, vec![255, 255, 0]);
        let nowhere = frame.clip(Region { x: 99, y: 99, width: 4, height: 4 });
        assert_eq!((nowhere.width, nowhere.height), (0, 0));
        assert!(nowhere.rgb.is_empty());
    }

    #[test]
    fn resampling_never_loses_a_row_or_a_column() {
        let frame = frame();
        let half = frame.resample(0.5);
        assert_eq!((half.width, half.height), (2, 1), "half of 4x2, rounded up where it matters");
        assert_eq!(half.rgb.len(), 2 * 1 * 3);

        // A scale that would round to zero keeps one pixel of each axis.
        let tiny = frame.resample(0.1);
        assert_eq!((tiny.width, tiny.height), (1, 1), "a picture of a screen is never empty");
        let same = frame.resample(1.0);
        assert_eq!(same, frame, "scale 1 is the frame itself");
    }

    #[test]
    fn a_uniform_frame_is_reported_as_blank() {
        assert!(Frame::black(3, 3).is_uniform(), "a black screen is blank");
        assert!(!frame().is_uniform(), "and a screen with pixels is not");
        assert!(Frame::from_rgb(4, 2, vec![7; 24]).expect("a frame").is_uniform(), "one colour, any colour");
    }
}
