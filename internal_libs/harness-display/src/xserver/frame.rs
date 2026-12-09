//! The frame the X server draws into, and the snapshots everything else reads.
//!
//! One `Screen` per session, owned by the process (not by a command, not by a viewer — spec §7.7).
//! The backend locks it for the duration of a drawing op; a publisher thread turns accumulated
//! damage into [`Frame`] snapshots for the RFB server and the screen tools. Readers only ever see
//! a snapshot, so encoding never blocks the server and never observes a half-drawn frame.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::frame::{accumulate_damage, Frame, Rect, Source, SourceHandle};
use crate::xserver::canvas::Canvas;

/// The screen's depth (the root visual's).
pub const SCREEN_DEPTH: u8 = 24;

/// How often the publisher looks around while nobody is watching: it has to notice a viewer
/// subscribing. Once somebody is watching, damage wakes it immediately, and this is only a fallback
/// — so an idle watched screen costs one wake a second instead of thirty.
pub const PUBLISH_INTERVAL: Duration = Duration::from_millis(33);
/// The fallback wait while a viewer is subscribed.
pub const WATCHED_IDLE_INTERVAL: Duration = Duration::from_secs(1);

/// The session's screen: canonical BGRA8888 pixels (see [`crate::PixelFormat::CANONICAL`]), plus
/// the damage accumulated since the last snapshot.
///
/// The pixels themselves are a [`Canvas`] (the same type a pixmap uses), so drawing into the screen
/// and drawing into an offscreen buffer are the same code; what `Screen` adds is the damage log the
/// publisher turns into frames.
pub struct Screen {
    canvas: Canvas,
    damage: Vec<Rect>,
    seq: u64,
    /// Where the pointer is, for the cursor a snapshot carries. `None` until something moves it: a
    /// screen nobody has touched shows no pointer.
    ///
    /// The pointer is **not** drawn into the canvas: it is composited into each snapshot, so moving
    /// it never destroys what is under it and the canvas stays exactly what the applications drew.
    pointer: Option<(i16, i16)>,
    /// Wakes the publisher the moment there is damage, so a viewer sees a change in the time the
    /// drawing takes rather than waiting for a poll. (The interval it replaces was the whole
    /// latency of a frame: a fixed tick meant up to one tick of delay after every drawing op.)
    ///
    /// An `Arc` because the publisher needs it *and* the guard it waits on: a reference borrowed from
    /// the guard would keep it from being moved into `wait_timeout`.
    wake: Arc<Condvar>,
}

impl Screen {
    /// A black screen of the given size (depth 24, our visual).
    pub fn new(width: u16, height: u16) -> Screen {
        Screen {
            canvas: Canvas::new(width, height, SCREEN_DEPTH),
            damage: Vec::new(),
            seq: 0,
            pointer: None,
            wake: Arc::new(Condvar::new()),
        }
    }

    /// The screen's width in pixels.
    pub fn width(&self) -> u16 {
        self.canvas.width
    }

    /// The screen's height in pixels.
    pub fn height(&self) -> u16 {
        self.canvas.height
    }

    /// Bytes per row.
    pub fn stride(&self) -> usize {
        self.canvas.stride()
    }

    /// One canonical pixel (R at shift 16, G at 8, B at 0).
    pub fn pixel(&self, x: u16, y: u16) -> u32 {
        self.canvas.pixel(x, y)
    }

    /// Fill a rectangle, clipped to the screen, and mark the damage.
    pub fn fill(&mut self, x: i16, y: i16, width: u16, height: u16, value: u32) {
        if let Some(rect) = self.canvas.fill(x, y, width, height, value) {
            accumulate_damage(&mut self.damage, rect);
            self.wake.notify_all();
        }
    }

    /// Copy a rectangle inside the screen (overlap-safe) and mark the damage.
    pub fn copy(&mut self, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16) {
        if let Some(rect) = self.canvas.copy_self(src_x, src_y, dst_x, dst_y, width, height) {
            accumulate_damage(&mut self.damage, rect);
            self.wake.notify_all();
        }
    }

    /// `PutImage`: client pixels in the client's wire format, copied onto the screen.
    pub fn put_image(&mut self, data: &[u8], depth: u8, width: u16, height: u16, x: i16, y: i16) {
        if let Some(rect) = self.canvas.put_image(data, depth, width, height, x, y) {
            accumulate_damage(&mut self.damage, rect);
            self.wake.notify_all();
        }
    }

    /// `PutImage` restricted to `clip` (in screen coordinates as well as to the screen).
    pub fn put_image_within(
        &mut self,
        data: &[u8],
        depth: u8,
        width: u16,
        height: u16,
        x: i16,
        y: i16,
        clip: crate::frame::Rect,
    ) {
        if let Some(rect) = self.canvas.put_image_within(data, depth, width, height, x, y, clip) {
            accumulate_damage(&mut self.damage, rect);
            self.wake.notify_all();
        }
    }

    /// Copy pixels from an offscreen canvas onto the screen (a pixmap being blitted to a window).
    pub fn blit_from(&mut self, src: &Canvas, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16) {
        if let Some(rect) = self.canvas.copy(src, src_x, src_y, dst_x, dst_y, width, height) {
            accumulate_damage(&mut self.damage, rect);
            self.wake.notify_all();
        }
    }

    /// A cheap signature of the canvas, for a test that wants to say "the same picture" without
    /// comparing every pixel by hand. Two calls with nothing drawn in between are equal; anything
    /// the compositor draws differently changes it.
    pub fn canvas_signature(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in self.canvas.bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// Whether anything has changed since the last snapshot (what the publisher waits on).
    pub fn has_damage(&self) -> bool {
        !self.damage.is_empty()
    }

    /// Wait until there is damage, or `timeout` passes.
    ///
    /// Takes and returns the guard the caller already holds: a `Condvar` waits on the very mutex the
    /// publisher locks the screen with, so no wake-up can be lost between the check and the wait.
    pub fn wait_for_damage<'a>(
        wake: &Condvar,
        guard: MutexGuard<'a, Screen>,
        timeout: Duration,
    ) -> MutexGuard<'a, Screen> {
        wake.wait_timeout(guard, timeout)
            .map(|(guard, _)| guard)
            .unwrap_or_else(|error| error.into_inner().0)
    }

    /// Copy pixels from the screen into an offscreen canvas (a window read back, or copied into a
    /// pixmap). No damage: the screen did not change.
    pub fn read_into(&self, dst: &mut Canvas, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16) {
        dst.copy(&self.canvas, src_x, src_y, dst_x, dst_y, width, height);
    }

    /// The screen as it is now, **without** taking the damage: a capture is a reader, not the
    /// publisher, so asking for a picture must not consume what a viewer is waiting for.
    ///
    /// It shares the frame counter with the publisher, so `frame_seq` really is "which picture of
    /// this screen is this" — two captures of one screen can be ordered, and a capture can be
    /// compared with the frame a viewer saw.
    pub fn capture(&mut self) -> Frame {
        self.seq += 1;
        self.frame(Vec::new())
    }

    /// Where the pointer is, when something has moved it.
    pub fn pointer(&self) -> Option<(i16, i16)> {
        self.pointer
    }

    /// Record where the pointer is, and damage the cursor's old and new places.
    ///
    /// The cursor is composited into snapshots rather than drawn into the canvas, so the *only*
    /// thing a move changes about the picture is where the arrow is: damaging both boxes is what
    /// tells a viewer to repaint the spot it left and the spot it arrived at.
    pub fn set_pointer(&mut self, x: i16, y: i16) {
        if self.pointer == Some((x, y)) {
            return;
        }
        let mut damaged = false;
        if let Some((old_x, old_y)) = self.pointer
            && let Some(rect) = cursor_rect(old_x, old_y, self.canvas.width, self.canvas.height)
        {
            accumulate_damage(&mut self.damage, rect);
            damaged = true;
        }
        if let Some(rect) = cursor_rect(x, y, self.canvas.width, self.canvas.height) {
            accumulate_damage(&mut self.damage, rect);
            damaged = true;
        }
        self.pointer = Some((x, y));
        if damaged {
            self.wake.notify_all();
        }
    }

    /// A snapshot of the screen, taking (and clearing) the damage accumulated so far.
    pub fn snapshot(&mut self) -> Option<Frame> {
        if self.damage.is_empty() && self.seq > 0 {
            return None;
        }
        let damage = std::mem::take(&mut self.damage);
        self.seq += 1;
        Some(self.frame(damage))
    }

    /// One snapshot: the canvas, plus the pointer when there is one.
    ///
    /// One copy into the frame's own `Arc`: the screen keeps its buffer, the reader gets a snapshot,
    /// and neither waits for the other.
    fn frame(&self, damage: Vec<Rect>) -> Frame {
        let mut pixels = self.canvas.bytes().to_vec();
        if let Some((x, y)) = self.pointer {
            draw_cursor(&mut pixels, self.canvas.width, self.canvas.height, x, y);
        }
        Frame::from_shared(self.canvas.width, self.canvas.height, self.seq, std::sync::Arc::from(pixels), damage)
    }
}

/// The pointer, as a 12x19 arrow: `' '` transparent, `'X'` the black outline, `'.'` the white fill.
///
/// Hand-drawn rather than fetched from a cursor font: the shape is cosmetic, and this way a screen
/// with no font path and no `libXcursor` still shows where the agent's pointer is — which is the
/// whole point of it.
#[rustfmt::skip]
const CURSOR: [&str; 19] = [
    "X           ",
    "XX          ",
    "X.X         ",
    "X..X        ",
    "X...X       ",
    "X....X      ",
    "X.....X     ",
    "X......X    ",
    "X.......X   ",
    "X........X  ",
    "X.....XXXXX ",
    "X..X..X     ",
    "X.X X..X    ",
    "XX  X..X    ",
    "X    X..X   ",
    "     X..X   ",
    "      X..X  ",
    "      X..X  ",
    "       XX   ",
];
/// The pointer bitmap's size, and the pixel values it draws.
const CURSOR_WIDTH: i16 = 12;
const CURSOR_HEIGHT: i16 = 19;
const CURSOR_OUTLINE: u32 = 0x0000_0000;
const CURSOR_FILL: u32 = 0x00ff_ffff;

/// The rectangle the pointer covers when its hotspot is at `(x, y)`, clipped to the screen.
fn cursor_rect(x: i16, y: i16, width: u16, height: u16) -> Option<Rect> {
    let left = i32::from(x).max(0);
    let top = i32::from(y).max(0);
    let right = (i32::from(x) + i32::from(CURSOR_WIDTH)).min(i32::from(width)).max(left);
    let bottom = (i32::from(y) + i32::from(CURSOR_HEIGHT)).min(i32::from(height)).max(top);
    (right > left && bottom > top).then(|| {
        Rect::new(left as u16, top as u16, (right - left) as u16, (bottom - top) as u16)
    })
}

/// Draw the pointer at `(x, y)` into canonical BGRA8888 pixels.
fn draw_cursor(pixels: &mut [u8], width: u16, height: u16, x: i16, y: i16) {
    let stride = width as usize * 4;
    for (row, line) in CURSOR.iter().enumerate() {
        let py = i32::from(y) + row as i32;
        if py < 0 || py >= i32::from(height) {
            continue;
        }
        for (column, mark) in line.bytes().enumerate() {
            let colour = match mark {
                b'X' => CURSOR_OUTLINE,
                b'.' => CURSOR_FILL,
                _ => continue,
            };
            let px = i32::from(x) + column as i32;
            if px < 0 || px >= i32::from(width) {
                continue;
            }
            let offset = py as usize * stride + px as usize * 4;
            pixels[offset..offset + 4].copy_from_slice(&colour.to_le_bytes());
        }
    }
}

/// The screen, shared between the backend (which draws) and the publisher (which snapshots).
pub type SharedScreen = Arc<Mutex<Screen>>;

/// A running publisher: the producer's handle plus the flag that stops the thread.
///
/// It deliberately keeps **no receiver of its own**: `reader_count` then counts exactly the real
/// viewers and tools, which is what the idle rule below is built on.
pub struct Publisher {
    handle: SourceHandle,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Publisher {
    /// Publish snapshots at [`PUBLISH_INTERVAL`] while there is damage **and a reader**.
    ///
    /// With no viewer and no tool, the thread only accumulates damage: snapshotting a 4 MiB frame 30
    /// times a second to hand it to nobody would be the opposite of idle (the spec's §8 budget).
    pub fn spawn(shared: SharedScreen, width: u16, height: u16) -> Publisher {
        // The starting frame is the blank screen; the receiver `channel` hands back is dropped on
        // purpose so that it does not count as a reader.
        let (handle, _nobody) = Source::channel(Frame::solid(width, height, 0, 0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            let handle = handle.clone();
            std::thread::Builder::new()
                .name("display-publisher".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        // Nobody watching: poll, because a viewer can arrive at any moment. Somebody
                        // watching: sleep until the screen wakes us (a drawing op), so a change is
                        // published as soon as it happens rather than up to a tick later.
                        let watched = handle.reader_count() > 0;
                        let wait = if watched { WATCHED_IDLE_INTERVAL } else { PUBLISH_INTERVAL };
                        let guard = shared.lock().expect("screen poisoned");
                        let mut screen = if guard.has_damage() {
                            guard
                        } else {
                            let wake = Arc::clone(&guard.wake);
                            Screen::wait_for_damage(&wake, guard, wait)
                        };
                        if handle.reader_count() == 0 {
                            continue;
                        }
                        let frame = screen.snapshot();
                        drop(screen);
                        if let Some(frame) = frame {
                            handle.publish(frame);
                        }
                    }
                })
                .expect("the publisher thread starts")
        };
        Publisher { handle, stop, thread: Some(thread) }
    }

    /// A reader for the screen. Every call is an independent reader, and every reader keeps the
    /// publisher working until it is dropped.
    pub fn source(&self) -> Source {
        self.handle.subscribe()
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pixel of a frame, as `0x00RRGGBB`.
    fn frame_pixel(frame: &Frame, x: u16, y: u16) -> u32 {
        frame.pixel(x, y)
    }

    #[test]
    fn the_pointer_is_composited_into_a_snapshot_and_leaves_the_canvas_alone() {
        // The cursor belongs to the *picture*, not to the pixels the applications drew: the frame
        // carries the arrow, and the canvas still holds exactly what was drawn, so moving the
        // pointer can never destroy what is under it.
        let mut screen = Screen::new(40, 40);
        screen.fill(0, 0, 40, 40, 0x0000_ff00);
        assert!(screen.has_damage());
        let before = screen.snapshot().expect("the fill is a frame");
        assert_eq!(frame_pixel(&before, 5, 5), 0x0000_ff00, "no pointer yet: the canvas as drawn");

        screen.set_pointer(5, 5);
        assert!(screen.has_damage(), "a move is damage");
        let after = screen.snapshot().expect("the move is a frame");
        assert_eq!(frame_pixel(&after, 5, 5), CURSOR_OUTLINE, "the arrow's outline");
        assert_eq!(frame_pixel(&after, 6, 7), CURSOR_FILL, "and its white fill");
        assert_eq!(frame_pixel(&after, 20, 20), 0x0000_ff00, "far from the arrow, the canvas");

        // The canvas itself is untouched: only the snapshot has the arrow.
        assert_eq!(screen.pixel(5, 5), 0x0000_ff00, "the arrow is not in the canvas");
        assert_eq!(screen.pointer(), Some((5, 5)));
    }

    #[test]
    fn moving_the_pointer_damages_both_the_place_it_left_and_the_one_it_reached() {
        let mut screen = Screen::new(80, 80);
        screen.fill(0, 0, 80, 80, 0x0000_0000);
        let _ = screen.snapshot().expect("the fill is a frame");
        screen.set_pointer(5, 5);
        let first = screen.snapshot().expect("the first position");
        assert!(
            first.damage.iter().any(|rect| rect.x <= 5 && rect.y <= 5 && rect.right() > 5u32 && rect.bottom() > 5u32),
            "the arrow's first place is damaged: {:?}",
            first.damage
        );

        screen.set_pointer(40, 40);
        let moved = screen.snapshot().expect("the move is a frame");
        let covered = |x: u16, y: u16| {
            moved.damage.iter().any(|rect| rect.x <= x && rect.y <= y && rect.right() > u32::from(x) && rect.bottom() > u32::from(y))
        };
        assert!(covered(5, 5), "where it was: {:?}", moved.damage);
        assert!(covered(40, 40), "where it is: {:?}", moved.damage);

        // A move that changes nothing is not damage: no viewer repaints for a no-op.
        screen.set_pointer(40, 40);
        assert!(!screen.has_damage(), "the same position again is not a frame");
        assert!(screen.snapshot().is_none());
    }

    #[test]
    fn a_pointer_off_the_screen_is_clipped_rather_than_drawn_out_of_bounds() {
        let mut screen = Screen::new(20, 20);
        screen.fill(0, 0, 20, 20, 0x0000_1234);
        let _ = screen.snapshot().unwrap();
        screen.set_pointer(-10, -10);
        let frame = screen.snapshot().expect("still a frame");
        assert_eq!(frame_pixel(&frame, 0, 0), CURSOR_OUTLINE, "the part that is on screen is drawn");
        assert_eq!(frame_pixel(&frame, 19, 19), 0x0000_1234, "and nothing wraps around");
        screen.set_pointer(19, 19);
        let frame = screen.snapshot().expect("a frame");
        assert_eq!(frame_pixel(&frame, 0, 0), 0x0000_1234, "a pointer at the far corner does not wrap");
        assert_eq!(frame_pixel(&frame, 19, 19), CURSOR_OUTLINE);
    }
}
