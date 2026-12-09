//! The framebuffer and its published snapshots.

use std::sync::Arc;

use tokio::sync::watch;


/// A rectangle in framebuffer coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Rect { x, y, width, height }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn right(&self) -> u32 {
        u32::from(self.x) + u32::from(self.width)
    }

    pub fn bottom(&self) -> u32 {
        u32::from(self.y) + u32::from(self.height)
    }

    /// The overlap of two rectangles, when there is one.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = u32::from(self.x).max(u32::from(other.x));
        let y = u32::from(self.y).max(u32::from(other.y));
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= x || bottom <= y {
            return None;
        }
        Some(Rect::new(x as u16, y as u16, (right - x) as u16, (bottom - y) as u16))
    }

    /// The smallest rectangle containing both.
    pub fn union(&self, other: &Rect) -> Rect {
        let x = u32::from(self.x).min(u32::from(other.x));
        let y = u32::from(self.y).min(u32::from(other.y));
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(x as u16, y as u16, (right - x) as u16, (bottom - y) as u16)
    }

    /// Whether the two rectangles share any area (touching edges count: merging those keeps the
    /// damage list short).
    pub fn touches(&self, other: &Rect) -> bool {
        u32::from(self.x) <= other.right()
            && u32::from(other.x) <= self.right()
            && u32::from(self.y) <= other.bottom()
            && u32::from(other.y) <= self.bottom()
    }

    pub fn area(&self) -> u32 {
        u32::from(self.width) * u32::from(self.height)
    }
}

/// How many rectangles a damage list may hold before it collapses into one bounding rectangle.
const MAX_DAMAGE_RECTS: usize = 8;

/// Add `rect` to a damage list, merging what it touches and collapsing when the list grows too
/// long. A long list costs more protocol bytes than the pixels it saves.
pub fn accumulate_damage(damage: &mut Vec<Rect>, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    let mut merged = rect;
    let mut index = 0;
    while index < damage.len() {
        if damage[index].touches(&merged) {
            merged = merged.union(&damage.swap_remove(index));
        } else {
            index += 1;
        }
    }
    damage.push(merged);
    while damage.len() > MAX_DAMAGE_RECTS {
        let last = damage.pop().expect("non-empty");
        let first = damage.remove(0);
        let union = first.union(&last);
        damage.insert(0, union);
    }
}

/// One immutable snapshot of the screen.
///
/// The display thread owns the live buffer; readers (the RFB encoder, a capture tool, the
/// differential tests) only ever see a snapshot like this one, so a reader can never observe a
/// half-drawn frame and never blocks the producer.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    /// The snapshot id, monotonic per source.
    pub seq: u64,
    /// Bytes per row (at least `width * 4`).
    pub stride: usize,
    /// Canonical BGRA8888 pixels, top-left first (see [`PixelFormat::CANONICAL`]).
    pub pixels: Arc<[u8]>,
    /// What changed since the previous snapshot (empty on the first one).
    pub damage: Vec<Rect>,
}

impl Frame {
    /// Build a snapshot from canonical pixels. `damage` is what changed since the previous one.
    pub fn new(width: u16, height: u16, seq: u64, pixels: Vec<u8>, damage: Vec<Rect>) -> Frame {
        Frame::from_shared(width, height, seq, Arc::from(pixels), damage)
    }

    /// Build a snapshot from pixels that are already reference-counted.
    ///
    /// The path a published frame takes: a producer that keeps its own buffer copies it **once** into
    /// an `Arc<[u8]>` instead of copying into a `Vec` and then into the `Arc`.
    pub fn from_shared(width: u16, height: u16, seq: u64, pixels: Arc<[u8]>, damage: Vec<Rect>) -> Frame {
        let stride = usize::from(width) * 4;
        debug_assert!(pixels.len() >= stride * usize::from(height));
        Frame { width, height, seq, stride, pixels, damage }
    }

    /// A snapshot of a uniformly coloured screen (tests, and the "no display yet" placeholder).
    pub fn solid(width: u16, height: u16, seq: u64, bgra: u32) -> Frame {
        let pixel = bgra.to_le_bytes();
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
        for _ in 0..usize::from(width) * usize::from(height) {
            pixels.extend_from_slice(&pixel);
        }
        Frame::new(width, height, seq, pixels, Vec::new())
    }

    /// The whole screen as one rectangle.
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// One canonical pixel (BGRA8888 as a value with R at shift 16).
    #[inline]
    pub fn pixel(&self, x: u16, y: u16) -> u32 {
        let offset = y as usize * self.stride + x as usize * 4;
        u32::from_le_bytes([
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        ])
    }

    /// A rectangle clipped to this frame, if anything is left of it.
    pub fn clip(&self, rect: Rect) -> Option<Rect> {
        rect.intersect(&self.bounds())
    }
}

/// Where frames come from: a handle the producer owns, and any number of readers.
///
/// `watch` gives readers "the latest snapshot, and wake me when it changes" — the semantics the
/// RFB server and the screen tools need, with no lock held while encoding.
#[derive(Clone)]
pub struct Source {
    rx: watch::Receiver<Arc<Frame>>,
}

/// The producer's end of a [`Source`].
#[derive(Clone)]
pub struct SourceHandle {
    tx: watch::Sender<Arc<Frame>>,
}

impl SourceHandle {
    /// Publish a snapshot. Readers that have not seen it yet will.
    pub fn publish(&self, frame: Frame) {
        // `send_replace` never fails: it replaces the value even when no reader is subscribed,
        // which is what a session with no viewer needs.
        self.tx.send_replace(Arc::new(frame));
    }

    /// The current snapshot.
    pub fn frame(&self) -> Arc<Frame> {
        self.tx.borrow().clone()
    }

    /// An independent reader for this source: a viewer, a capture, a test.
    pub fn subscribe(&self) -> Source {
        Source { rx: self.tx.subscribe() }
    }

    /// How many readers are attached. A publisher that nobody is watching has nothing to do.
    pub fn reader_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl Source {
    /// A source and its producer handle, starting from `frame`.
    pub fn channel(frame: Frame) -> (SourceHandle, Source) {
        let (tx, rx) = watch::channel(Arc::new(frame));
        (SourceHandle { tx }, Source { rx })
    }

    /// The latest snapshot.
    pub fn latest(&self) -> Arc<Frame> {
        self.rx.borrow().clone()
    }

    /// An independent reader at the same position.
    pub fn subscribe(&self) -> Source {
        Source { rx: self.rx.clone() }
    }

    /// The current snapshot's id (the publisher uses it to know what it has already sent).
    pub fn seq(&self) -> u64 {
        self.rx.borrow().seq
    }

    /// Wait for the next snapshot. `false` means the producer is gone.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let frame = self.latest();
        f.debug_struct("Source")
            .field("size", &(frame.width, frame.height))
            .field("seq", &frame.seq)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_intersect_union_and_touch() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(&b), Some(Rect::new(5, 5, 5, 5)));
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert!(a.touches(&b));
        assert_eq!(a.intersect(&Rect::new(20, 20, 1, 1)), None);
        assert!(!a.touches(&Rect::new(20, 20, 1, 1)));
        // Touching edges merge: they cost one rectangle instead of two.
        assert!(a.touches(&Rect::new(10, 0, 5, 5)));
        assert!(a.intersect(&Rect::new(10, 0, 5, 5)).is_none());
    }

    #[test]
    fn damage_merges_and_collapses() {
        let mut damage = Vec::new();
        accumulate_damage(&mut damage, Rect::new(0, 0, 4, 4));
        accumulate_damage(&mut damage, Rect::new(2, 2, 4, 4));
        assert_eq!(damage, vec![Rect::new(0, 0, 6, 6)], "overlapping damage becomes one rect");

        let mut many = Vec::new();
        for i in 0..16u16 {
            accumulate_damage(&mut many, Rect::new(i * 100, 0, 10, 10));
        }
        assert!(many.len() <= MAX_DAMAGE_RECTS, "the list stays bounded: {}", many.len());
    }

    #[test]
    fn a_solid_frame_reads_back_its_own_pixel() {
        let frame = Frame::solid(4, 3, 1, 0x0012_3456);
        assert_eq!((frame.width, frame.height, frame.stride), (4, 3, 16));
        assert_eq!(frame.pixel(0, 0), 0x0012_3456);
        assert_eq!(frame.pixel(3, 2), 0x0012_3456);
        assert_eq!(frame.bounds(), Rect::new(0, 0, 4, 3));
    }

    #[tokio::test]
    async fn a_published_frame_wakes_readers_and_the_latest_wins() {
        let (handle, mut reader) = Source::channel(Frame::solid(2, 2, 0, 0));
        assert_eq!(reader.latest().seq, 0);
        handle.publish(Frame::solid(2, 2, 1, 0x0000_00ff));
        assert!(reader.changed().await);
        assert_eq!(reader.latest().seq, 1);
        // Publishing twice without a reader in between still leaves the newest frame.
        handle.publish(Frame::solid(2, 2, 2, 0x0000_ff00));
        handle.publish(Frame::solid(2, 2, 3, 0x00ff_0000));
        assert!(reader.changed().await);
        assert_eq!(reader.latest().seq, 3);
    }

    #[test]
    fn clipping_keeps_only_the_visible_part() {
        let frame = Frame::solid(10, 10, 0, 0);
        assert_eq!(frame.clip(Rect::new(5, 5, 10, 10)), Some(Rect::new(5, 5, 5, 5)));
        assert_eq!(frame.clip(Rect::new(20, 20, 5, 5)), None);
    }
}
