//! Offscreen drawables: the buffers a client draws into, and the pixel conversions `PutImage`,
//! `GetImage` and `CopyPlane` need.
//!
//! Windows are not stored here: a window's pixels live on the session's [`Screen`], which is what
//! "no compositor" means in our server (spec §4.3 — one framebuffer, drawn in place). A **pixmap**
//! is the case that needs storage of its own, and toolkits lean on it heavily: cairo draws a widget
//! into a pixmap and `CopyArea`s it to the window, so without pixmaps a GTK application connects,
//! asks, and leaves the screen black.
//!
//! The layout matches [`Screen`](crate::xserver::frame::Screen): canonical BGRA8888 bytes, top-left
//! first, `width * 4` per row (`0x00RRGGBB`, R at shift 16 — see [`crate::PixelFormat::CANONICAL`]).
//!
//! Depths are honoured where X keeps them: a 1-bit drawable stores only bit 0 of whatever is drawn
//! into it, and its `PutImage`/`GetImage` wire form is a bitmap (rows padded to 32 bits, LSBFirst,
//! which is the image byte order our setup advertises). Depth 8 pixels are a colour-map index on a
//! real server; we keep the index in the low byte, which is enough for the shapes that use depth 8
//! without a colour map and is honest about not having one.

use crate::frame::Rect;

/// The scanline pad an image request uses in its bit-per-plane form.
const BITMAP_ROW_PAD: usize = 32;

/// One offscreen drawable's pixels.
pub struct Canvas {
    pub width: u16,
    pub height: u16,
    pub depth: u8,
    pixels: Vec<u8>,
    /// Where the clip of the GC in force allows drawing, in this drawable's own coordinates, or
    /// `None` for the whole drawable.
    ///
    /// A clip belongs to the *request*, not to the drawable: a client that sets one is asking for a
    /// part of a picture to change, and everything it draws afterwards means only inside that part.
    /// Ignoring it is not a cosmetic difference — a video player clips a frame update to the
    /// rectangle that changed, a toolkit clips a widget to its own edges, and a compositor that
    /// paints outside those rectangles puts pixels on the screen that the client never asked for.
    /// The client then paints over them on its next frame, and the region alternates between two
    /// pictures for as long as both keep drawing.
    ///
    /// Only writing is confined by it: `GetImage` and the source of a copy read the whole drawable,
    /// which is why this is kept apart from the drawable's own bounds.
    clip: Option<Vec<Rect>>,
}

impl Canvas {
    /// A zeroed canvas (X's pixmap contents are undefined; zero is as good as anything and is not
    /// garbage a client can mistake for content).
    pub fn new(width: u16, height: u16, depth: u8) -> Canvas {
        Canvas {
            width,
            height,
            depth,
            pixels: vec![0; usize::from(width) * usize::from(height) * 4],
            clip: None,
        }
    }

    /// Bytes per row.
    pub fn stride(&self) -> usize {
        usize::from(self.width) * 4
    }

    /// The raw buffer, canonical BGRA8888.
    pub fn bytes(&self) -> &[u8] {
        &self.pixels
    }

    /// One pixel as a canonical value.
    pub fn pixel(&self, x: u16, y: u16) -> u32 {
        let offset = usize::from(y) * self.stride() + usize::from(x) * 4;
        u32::from_le_bytes([
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        ])
    }

    /// Confine drawing to these rectangles, or to the whole drawable with `None`.
    pub fn set_clip(&mut self, clip: Option<Vec<Rect>>) {
        self.clip = clip;
    }

    /// Whether a point is inside the clip.
    fn allowed(&self, x: u16, y: u16) -> bool {
        match &self.clip {
            None => true,
            Some(clip) => clip.iter().any(|rect| {
                x >= rect.x
                    && y >= rect.y
                    && u32::from(x) < rect.right()
                    && u32::from(y) < rect.bottom()
            }),
        }
    }

    /// The parts of a requested rectangle that drawing may touch: the rectangle clipped to this
    /// drawable and to the clip. An empty answer is "none of this may be drawn".
    fn parts(&self, x: i16, y: i16, width: u16, height: u16) -> Vec<Rect> {
        let Some(rect) = self.clip(x, y, width, height) else {
            return Vec::new();
        };
        match &self.clip {
            None => vec![rect],
            Some(clip) => clip.iter().filter_map(|allowed| rect.intersect(allowed)).collect(),
        }
    }

    /// Write one pixel, keeping only what this drawable's depth can hold.
    pub fn set(&mut self, x: u16, y: u16, value: u32) {
        if x >= self.width || y >= self.height || !self.allowed(x, y) {
            return;
        }
        let value = self.mask(value);
        let offset = usize::from(y) * self.stride() + usize::from(x) * 4;
        self.pixels[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// What survives a write at this depth.
    fn mask(&self, value: u32) -> u32 {
        match self.depth {
            1 => value & 1,
            8 => value & 0xff,
            _ => value & 0x00ff_ffff,
        }
    }

    /// A rectangle clipped to this canvas.
    pub fn clip(&self, x: i16, y: i16, width: u16, height: u16) -> Option<Rect> {
        if width == 0 || height == 0 {
            return None;
        }
        let left = i32::from(x).max(0);
        let top = i32::from(y).max(0);
        let right = (i32::from(x) + i32::from(width)).min(i32::from(self.width));
        let bottom = (i32::from(y) + i32::from(height)).min(i32::from(self.height));
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rect::new(left as u16, top as u16, (right - left) as u16, (bottom - top) as u16))
    }

    /// Fill a rectangle (clipped), as `FillRectangle`/`ClearArea` do. Returns the rectangle that
    /// changed, if any.
    pub fn fill(&mut self, x: i16, y: i16, width: u16, height: u16, value: u32) -> Option<Rect> {
        let pixel = self.mask(value).to_le_bytes();
        let stride = self.stride();
        let mut changed: Option<Rect> = None;
        for rect in self.parts(x, y, width, height) {
            for row in rect.y..rect.y + rect.height {
                let start = usize::from(row) * stride + usize::from(rect.x) * 4;
                for column in 0..usize::from(rect.width) {
                    let offset = start + column * 4;
                    self.pixels[offset..offset + 4].copy_from_slice(&pixel);
                }
            }
            changed = Some(match changed {
                Some(so_far) => so_far.union(&rect),
                None => rect,
            });
        }
        changed
    }

    /// Copy a rectangle from `src` into this canvas.
    ///
    /// The destination is clipped to `self` and the source to `src`, which is what X does when
    /// either is partly outside: the visible part is copied and the rest is dropped.
    pub fn copy(&mut self, src: &Canvas, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16) -> Option<Rect> {
        let mut changed: Option<Rect> = None;
        for rect in self.parts(dst_x, dst_y, width, height) {
            // The source moves with the destination when the destination is clipped…
            let moved_x = rect.x as i32 - i32::from(dst_x);
            let moved_y = rect.y as i32 - i32::from(dst_y);
            let (taken, skip_x, skip_y, width, height) = match src.take_region(
                (i32::from(src_x) + moved_x) as i16,
                (i32::from(src_y) + moved_y) as i16,
                rect.width,
                rect.height,
            ) {
                Some(taken) => taken,
                None => continue,
            };
            // …and whatever the source could not supply (off its own edge) leaves the destination be.
            self.write_rows(rect.x + skip_x, rect.y + skip_y, width, height, &taken);
            let landed = Rect::new(rect.x + skip_x, rect.y + skip_y, width, height);
            changed = Some(match changed {
                Some(so_far) => so_far.union(&landed),
                None => landed,
            });
        }
        changed
    }

    /// [`Canvas::copy`] from this canvas into itself (the regions may overlap).
    pub fn copy_self(&mut self, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16) -> Option<Rect> {
        let mut changed: Option<Rect> = None;
        for rect in self.parts(dst_x, dst_y, width, height) {
            let moved_x = rect.x as i32 - i32::from(dst_x);
            let moved_y = rect.y as i32 - i32::from(dst_y);
            let (taken, skip_x, skip_y, width, height) = match self.take_region(
                (i32::from(src_x) + moved_x) as i16,
                (i32::from(src_y) + moved_y) as i16,
                rect.width,
                rect.height,
            ) {
                Some(taken) => taken,
                None => continue,
            };
            self.write_rows(rect.x + skip_x, rect.y + skip_y, width, height, &taken);
            let landed = Rect::new(rect.x + skip_x, rect.y + skip_y, width, height);
            changed = Some(match changed {
                Some(so_far) => so_far.union(&landed),
                None => landed,
            });
        }
        changed
    }

    /// Take the source rows a copy will write, clipped to this canvas: the rows themselves and how
    /// far the requested region had to be clipped at its left/top edge. Taking them **before**
    /// writing is what makes an overlapping copy correct.
    #[allow(clippy::type_complexity)]
    pub fn take_region(&self, x: i16, y: i16, width: u16, height: u16) -> Option<(Vec<u8>, u16, u16, u16, u16)> {
        let rect = self.clip(x, y, width, height)?;
        let skip_x = (i32::from(rect.x) - i32::from(x)) as u16;
        let skip_y = (i32::from(rect.y) - i32::from(y)) as u16;
        let row_bytes = usize::from(rect.width) * 4;
        let stride = self.stride();
        let mut taken = Vec::with_capacity(row_bytes * usize::from(rect.height));
        for row in 0..rect.height {
            let start = usize::from(rect.y + row) * stride + usize::from(rect.x) * 4;
            taken.extend_from_slice(&self.pixels[start..start + row_bytes]);
        }
        Some((taken, skip_x, skip_y, rect.width, rect.height))
    }

    /// Write rows taken from a copy of the source (already in canonical bytes).
    fn write_rows(&mut self, x: u16, y: u16, width: u16, height: u16, rows: &[u8]) {
        let stride = self.stride();
        let row_bytes = usize::from(width) * 4;
        for row in 0..height {
            let dst = usize::from(y + row) * stride + usize::from(x) * 4;
            self.pixels[dst..dst + row_bytes].copy_from_slice(&rows[usize::from(row) * row_bytes..][..row_bytes]);
        }
    }

    /// `PutImage`: client pixels in the wire format for `depth`.
    ///
    /// Depth 24/32 arrives as four bytes per pixel (our canonical order — the setup advertises the
    /// canonical visual), depth 16 as RGB565, and depth 1 as a bitmap whose rows are padded to 32
    /// bits, leftmost pixel in bit 0.
    pub fn put_image(&mut self, data: &[u8], depth: u8, width: u16, height: u16, x: i16, y: i16) -> Option<Rect> {
        let rect = Rect::new(0, 0, self.width, self.height);
        self.put_image_within(data, depth, width, height, x, y, rect)
    }

    /// [`Canvas::put_image`] restricted to `clip` (in this canvas's coordinates) as well as to the
    /// canvas itself.
    ///
    /// The extra rectangle is what a window needs when the canvas is the screen: an image written
    /// into a window must not spill onto its parent.
    pub fn put_image_within(
        &mut self,
        data: &[u8],
        depth: u8,
        width: u16,
        height: u16,
        x: i16,
        y: i16,
        clip: Rect,
    ) -> Option<Rect> {
        let mut changed: Option<Rect> = None;
        for part in self.parts(x, y, width, height) {
            let Some(rect) = part.intersect(&clip) else { continue };
            if let Some(landed) = self.put_image_rect(data, depth, width, height, x, y, rect) {
                changed = Some(match changed {
                    Some(so_far) => so_far.union(&landed),
                    None => landed,
                });
            }
        }
        changed
    }

    /// One rectangle of a `PutImage`, already inside this canvas and the clip.
    fn put_image_rect(
        &mut self,
        data: &[u8],
        depth: u8,
        width: u16,
        height: u16,
        x: i16,
        y: i16,
        rect: Rect,
    ) -> Option<Rect> {
        let skip_x = (i32::from(rect.x) - i32::from(x)).max(0) as usize;
        let skip_y = (i32::from(rect.y) - i32::from(y)).max(0) as usize;
        match depth {
            24 | 32 => {
                let source_stride = usize::from(width) * 4;
                if data.len() < source_stride * usize::from(height) {
                    return None;
                }
                let stride = self.stride();
                for row in 0..usize::from(rect.height) {
                    let src = (skip_y + row) * source_stride + skip_x * 4;
                    let dst = usize::from(rect.y + row as u16) * stride + usize::from(rect.x) * 4;
                    let bytes = usize::from(rect.width) * 4;
                    self.pixels[dst..dst + bytes].copy_from_slice(&data[src..src + bytes]);
                    if self.depth <= 24 {
                        // The fourth byte of a 32-bit image at depth 24 is padding: the wire leaves it
                        // undefined and clients fill it with whatever they like (Mesa sends 0xff).
                        // Our canonical pixel keeps it zero — see `PixelFormat::CANONICAL` — so a
                        // client cannot make the frame non-canonical, and a comparison against
                        // `0x00RRGGBB` (the tests, the RFB encoder) stays true.
                        for pixel in self.pixels[dst..dst + bytes].chunks_exact_mut(4) {
                            pixel[3] = 0;
                        }
                    }
                }
            }
            16 => {
                let source_stride = usize::from(width) * 2;
                if data.len() < source_stride * usize::from(height) {
                    return None;
                }
                let stride = self.stride();
                for row in 0..usize::from(rect.height) {
                    let dst_row = usize::from(rect.y + row as u16) * stride;
                    let src_row = (skip_y + row) * source_stride;
                    for column in 0..usize::from(rect.width) {
                        let at = src_row + (skip_x + column) * 2;
                        let value = u16::from_le_bytes([data[at], data[at + 1]]);
                        // RGB565 -> canonical: expand each channel to 8 bits.
                        let r = u32::from((value >> 11) & 0x1f) * 255 / 31;
                        let g = u32::from((value >> 5) & 0x3f) * 255 / 63;
                        let b = u32::from(value & 0x1f) * 255 / 31;
                        let pixel = ((r << 16) | (g << 8) | b).to_le_bytes();
                        let offset = dst_row + (usize::from(rect.x) + column) * 4;
                        self.pixels[offset..offset + 4].copy_from_slice(&pixel);
                    }
                }
            }
            1 => {
                let source_stride = bitmap_row_bytes(width);
                if data.len() < source_stride * usize::from(height) {
                    return None;
                }
                for row in 0..usize::from(rect.height) {
                    let src_row = (skip_y + row) * source_stride;
                    for column in 0..usize::from(rect.width) {
                        let bit = skip_x + column;
                        let byte = data[src_row + bit / 8];
                        let on = (byte >> (bit % 8)) & 1;
                        self.set(rect.x + column as u16, rect.y + row as u16, u32::from(on));
                    }
                }
            }
            _ => {
                // Depth 4 has no representation here at all; 8 without a colour map would be a
                // guess. Both are left alone rather than filled with garbage.
                return None;
            }
        }
        Some(rect)
    }

    /// The region's pixels, in the canonical order (what `Screen::blit_from` wants).
    pub fn read_region(&self, x: i16, y: i16, width: u16, height: u16) -> Vec<u8> {
        let Some(rect) = self.clip(x, y, width, height) else {
            return Vec::new();
        };
        let stride = self.stride();
        let row_bytes = usize::from(rect.width) * 4;
        let mut out = Vec::with_capacity(row_bytes * usize::from(rect.height));
        for row in 0..rect.height {
            let start = usize::from(rect.y + row) * stride + usize::from(rect.x) * 4;
            out.extend_from_slice(&self.pixels[start..start + row_bytes]);
        }
        out
    }

    /// `GetImage`'s data (no reply header — the backend adds that): `format` 1 is XYPixmap (one
    /// bitmap per plane in `plane_mask`), 2 is ZPixmap (pixels, scanlines padded to 4 bytes).
    pub fn get_image(&self, format: u8, x: i16, y: i16, width: u16, height: u16, plane_mask: u32) -> Vec<u8> {
        let Some(rect) = self.clip(x, y, width, height) else {
            return Vec::new();
        };
        if format == 1 {
            let stride = bitmap_row_bytes(width);
            let planes: Vec<u32> = (0..u32::from(self.depth)).filter(|plane| plane_mask & (1 << plane) != 0).collect();
            let mut out = vec![0u8; stride * usize::from(height) * planes.len()];
            for (index, plane) in planes.iter().enumerate() {
                for row in 0..usize::from(rect.height) {
                    let dst_row = (index * usize::from(height) + row) * stride;
                    for column in 0..usize::from(rect.width) {
                        let value = self.pixel(rect.x + column as u16, rect.y + row as u16);
                        if (value >> plane) & 1 == 1 {
                            // Leftmost pixel in bit 0 of the byte, rows padded to 32 bits.
                            let at = dst_row + column / 8;
                            out[at] |= 1 << (column % 8);
                        }
                    }
                }
            }
            return out;
        }
        match self.depth {
            1 => {
                let stride = bitmap_row_bytes(width);
                let mut out = vec![0u8; stride * usize::from(height)];
                for row in 0..usize::from(rect.height) {
                    for column in 0..usize::from(rect.width) {
                        if self.pixel(rect.x + column as u16, rect.y + row as u16) & 1 == 1 {
                            out[row * stride + column / 8] |= 1 << (column % 8);
                        }
                    }
                }
                out
            }
            8 => {
                let source_stride = usize::from(width).div_ceil(4) * 4;
                let mut out = vec![0u8; source_stride * usize::from(height)];
                for row in 0..usize::from(rect.height) {
                    for column in 0..usize::from(rect.width) {
                        out[row * source_stride + column] = self.pixel(rect.x + column as u16, rect.y + row as u16) as u8;
                    }
                }
                out
            }
            _ => self.read_region(
                rect.x as i16,
                rect.y as i16,
                rect.width,
                rect.height,
            ),
        }
    }
}

/// A bitmap row is padded to 32 bits, so it is a multiple of four bytes.
fn bitmap_row_bytes(width: u16) -> usize {
    usize::from(width).div_ceil(BITMAP_ROW_PAD) * (BITMAP_ROW_PAD / 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_confines_writing_but_not_reading() {
        // A clip belongs to the request, and only to writing: `GetImage` and a copy's *source* see
        // the whole drawable, which is why it is kept apart from the drawable's bounds.
        let mut canvas = Canvas::new(16, 16, 24);
        canvas.set_clip(Some(vec![Rect::new(4, 4, 4, 4)]));
        let changed = canvas.fill(0, 0, 16, 16, 0x0000_ff00).expect("something changed");
        assert_eq!(changed, Rect::new(4, 4, 4, 4), "only the clip changed");
        assert_eq!(canvas.pixel(4, 4), 0x0000_ff00);
        assert_eq!(canvas.pixel(7, 7), 0x0000_ff00);
        assert_eq!(canvas.pixel(3, 3), 0, "nothing outside it");
        assert_eq!(canvas.pixel(8, 8), 0);

        // Reading is not confined: the whole region comes back.
        assert_eq!(canvas.read_region(0, 0, 16, 16).len(), 16 * 16 * 4);

        // A copy is confined at its *destination*, and the source is read whole.
        let mut source = Canvas::new(16, 16, 24);
        source.fill(0, 0, 16, 16, 0x0000_00ff);
        canvas.copy(&source, 0, 0, 0, 0, 16, 16);
        assert_eq!(canvas.pixel(2, 2), 0, "outside the clip, still untouched");
        assert_eq!(canvas.pixel(5, 5), 0x0000_00ff, "inside it, the source's pixel");
    }

    #[test]
    fn several_clip_rectangles_are_all_drawn() {
        let mut canvas = Canvas::new(16, 16, 24);
        canvas.set_clip(Some(vec![Rect::new(0, 0, 2, 2), Rect::new(10, 10, 2, 2)]));
        canvas.fill(0, 0, 16, 16, 0x0000_ff00);
        assert_eq!(canvas.pixel(0, 0), 0x0000_ff00);
        assert_eq!(canvas.pixel(1, 1), 0x0000_ff00);
        assert_eq!(canvas.pixel(5, 5), 0, "between them, nothing");
        assert_eq!(canvas.pixel(10, 10), 0x0000_ff00);
        assert_eq!(canvas.pixel(11, 11), 0x0000_ff00);
    }

    #[test]
    fn an_empty_clip_allows_nothing() {
        // X says an empty clip is a clip that permits no drawing at all — not the absence of one.
        let mut canvas = Canvas::new(8, 8, 24);
        canvas.set_clip(Some(Vec::new()));
        assert!(canvas.fill(0, 0, 8, 8, 0x0000_ff00).is_none(), "nothing may be drawn");
        canvas.set(3, 3, 0x0000_ff00);
        assert_eq!(canvas.pixel(3, 3), 0, "not even a single pixel");
    }

    #[test]
    fn a_fill_clips_and_survives_a_write_at_depth_one() {
        let mut canvas = Canvas::new(8, 4, 1);
        canvas.fill(-2, -2, 4, 4, 0x00ff_ffff);
        assert_eq!(canvas.pixel(0, 0), 1, "a depth-1 drawable keeps bit 0");
        assert_eq!(canvas.pixel(1, 1), 1);
        assert_eq!(canvas.pixel(2, 2), 0, "outside the fill");
        assert_eq!(canvas.pixel(7, 3), 0);
    }

    #[test]
    fn a_copy_between_canvases_takes_the_source_region() {
        let mut src = Canvas::new(4, 4, 24);
        src.fill(0, 0, 4, 4, 0x0011_2233);
        let mut dst = Canvas::new(8, 8, 24);
        dst.copy(&src, 1, 1, 2, 3, 2, 2);
        assert_eq!(dst.pixel(2, 3), 0x0011_2233);
        assert_eq!(dst.pixel(3, 4), 0x0011_2233);
        assert_eq!(dst.pixel(1, 3), 0, "the copy starts where it was told to");
        assert_eq!(dst.pixel(4, 3), 0);
    }

    #[test]
    fn a_copy_that_overlaps_itself_does_not_smear() {
        let mut canvas = Canvas::new(4, 1, 24);
        canvas.set(0, 0, 0x0000_00ff);
        canvas.set(1, 0, 0x0000_ff00);
        canvas.set(2, 0, 0x00ff_0000);
        // Shift one pixel to the right: the source must be read before it is overwritten.
        canvas.copy_self(0, 0, 1, 0, 3, 1);
        assert_eq!(canvas.pixel(1, 0), 0x0000_00ff);
        assert_eq!(canvas.pixel(2, 0), 0x0000_ff00);
        assert_eq!(canvas.pixel(3, 0), 0x00ff_0000);
    }

    #[test]
    fn put_image_reads_a_bitmap_the_way_the_wire_writes_it() {
        // Two rows of 8 pixels: 0b1010_0000 then 0b0000_0101, leftmost pixel in bit 0.
        let data = [0b1010_0000u8, 0, 0, 0, 0b0000_0101u8, 0, 0, 0];
        let mut canvas = Canvas::new(8, 2, 1);
        canvas.put_image(&data, 1, 8, 2, 0, 0);
        assert_eq!(canvas.pixel(0, 0), 0);
        assert_eq!(canvas.pixel(1, 0), 0);
        assert_eq!(canvas.pixel(5, 0), 1);
        assert_eq!(canvas.pixel(7, 0), 1);
        assert_eq!(canvas.pixel(0, 1), 1);
        assert_eq!(canvas.pixel(2, 1), 1);
        assert_eq!(canvas.pixel(6, 1), 0);
        assert_eq!(canvas.pixel(3, 1), 0);
    }

    #[test]
    fn get_image_round_trips_a_zpixmap_and_a_bitmap() {
        let mut canvas = Canvas::new(3, 2, 24);
        canvas.set(0, 0, 0x0000_00ff);
        canvas.set(2, 1, 0x00ff_0000);
        let data = canvas.get_image(2, 0, 0, 3, 2, !0);
        assert_eq!(data.len(), 3 * 4 * 2);
        assert_eq!(&data[0..4], &0x0000_00ffu32.to_le_bytes());
        // Row 1 starts at byte 12; pixel (2,1) is the third pixel of that row.
        assert_eq!(&data[20..24], &0x00ff_0000u32.to_le_bytes());

        let mut bits = Canvas::new(8, 1, 1);
        bits.set(0, 0, 1);
        bits.set(7, 0, 1);
        assert_eq!(bits.get_image(2, 0, 0, 8, 1, !0), vec![0b1000_0001, 0, 0, 0]);
        // One plane, requested as a bitmap even from a deeper drawable.
        assert_eq!(bits.get_image(1, 0, 0, 8, 1, 1), vec![0b1000_0001, 0, 0, 0]);
    }

    #[test]
    fn a_region_read_back_outside_the_canvas_is_clipped_not_panicking() {
        let canvas = Canvas::new(2, 2, 24);
        assert_eq!(canvas.get_image(2, 0, 0, 8, 8, !0).len(), 2 * 4 * 2, "clipped to the canvas");
        assert_eq!(canvas.read_region(-4, -4, 2, 2).len(), 0, "entirely outside");
    }
}
