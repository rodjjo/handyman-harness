//! A synthetic screen: the test pattern stage S0 serves before a real X server exists.
//!
//! It is also the fixture the protocol tests and the performance benchmark use, because it
//! publishes exactly what a display does: a frame plus the damage since the previous one.

use std::time::Duration;

use crate::frame::{accumulate_damage, Frame, Rect, Source};

/// Colours in the canonical layout: the value is `0x00RRGGBB` (R at shift 16, G at 8, B at 0).
pub const BLACK: u32 = 0x0000_0000;
pub const WHITE: u32 = 0x00ff_ffff;
pub const GREY: u32 = 0x0030_3030;
pub const RED: u32 = 0x00ff_0000;
pub const GREEN: u32 = 0x0000_ff00;
pub const BLUE: u32 = 0x0000_00ff;
pub const YELLOW: u32 = 0x00ff_ff00;
pub const CYAN: u32 = 0x0000_ffff;
pub const MAGENTA: u32 = 0x00ff_00ff;

/// The colour-bar strip at the top of the pattern, and how tall it is.
const COLOUR_BARS: [u32; 8] = [WHITE, YELLOW, CYAN, GREEN, MAGENTA, RED, BLUE, BLACK];
const BAR_HEIGHT: u16 = 32;

/// A screen that draws itself: a colour-bar strip, a grid, and a square that walks across it.
pub struct Synthetic {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    seq: u64,
    square: (i32, i32),
    velocity: (i32, i32),
    square_size: u16,
}

impl Synthetic {
    /// A new pattern, with the square at the top-left.
    pub fn new(width: u16, height: u16) -> Synthetic {
        let mut screen = Synthetic {
            width,
            height,
            pixels: vec![0; usize::from(width) * usize::from(height) * 4],
            seq: 0,
            square: (8, 8),
            velocity: (7, 5),
            square_size: 48,
        };
        screen.paint_base();
        screen.paint_square();
        screen
    }

    /// The current snapshot (no damage: nothing has moved since it was published).
    pub fn frame(&self) -> Frame {
        Frame::new(self.width, self.height, self.seq, self.pixels.clone(), Vec::new())
    }

    /// Move the square one step and return the frame, with the old and new positions as damage.
    pub fn step(&mut self) -> Frame {
        let previous = Rect::new(
            self.square.0.max(0) as u16,
            self.square.1.max(0) as u16,
            self.square_size,
            self.square_size,
        );
        // Erase where it was by restoring the *background* there — grey, the colour bars it may
        // overlap, and the grid — not a flat colour. A live probe caught both mistakes: a black
        // trail (flat black) and, after that fix, a grey bite out of the colour bars.
        self.restore_background(previous);

        self.square.0 += self.velocity.0;
        self.square.1 += self.velocity.1;
        let max_x = i32::from(self.width) - i32::from(self.square_size);
        let max_y = i32::from(self.height) - i32::from(self.square_size);
        if self.square.0 < 0 || self.square.0 > max_x {
            self.velocity.0 = -self.velocity.0;
            self.square.0 = self.square.0.clamp(0, max_x);
        }
        if self.square.1 < 0 || self.square.1 > max_y {
            self.velocity.1 = -self.velocity.1;
            self.square.1 = self.square.1.clamp(0, max_y);
        }
        self.paint_square();

        let current = Rect::new(
            self.square.0.max(0) as u16,
            self.square.1.max(0) as u16,
            self.square_size,
            self.square_size,
        );
        let mut damage = Vec::new();
        accumulate_damage(&mut damage, previous);
        accumulate_damage(&mut damage, current);
        self.seq += 1;
        Frame::new(self.width, self.height, self.seq, self.pixels.clone(), damage)
    }

    /// Publish the pattern on a timer, as a display would. Returns the reader's end.
    pub fn spawn(mut self, interval: Duration) -> Source {
        let (handle, source) = Source::channel(self.frame());
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                handle.publish(self.step());
            }
        });
        source
    }

    /// Repaint the background of one rectangle: grey, the colour bars it overlaps, and the grid.
    fn restore_background(&mut self, rect: Rect) {
        self.fill_rect(rect, GREY);
        if rect.y < BAR_HEIGHT {
            let bar_width = (self.width / 8).max(1);
            for (index, colour) in COLOUR_BARS.iter().enumerate() {
                let x = index as u16 * bar_width;
                let width = bar_width.min(self.width.saturating_sub(x));
                if let Some(bar) = Rect::new(x, 0, width, BAR_HEIGHT).intersect(&rect) {
                    self.fill_rect(bar, *colour);
                }
            }
        }
        self.paint_grid_in(rect);
    }

    fn paint_base(&mut self) {
        self.fill_rect(Rect::new(0, 0, self.width, self.height), GREY);
        // Eight colour bars across the top, each an eighth of the width.
        let bar_width = (self.width / 8).max(1);
        for (index, colour) in COLOUR_BARS.iter().enumerate() {
            let x = index as u16 * bar_width;
            let width = bar_width.min(self.width.saturating_sub(x));
            self.fill_rect(Rect::new(x, 0, width, BAR_HEIGHT), *colour);
        }
        self.paint_grid_in(Rect::new(0, 0, self.width, self.height));
    }

    /// A faint 32-pixel grid, so a partial update is obvious by eye.
    fn paint_grid_in(&mut self, rect: Rect) {
        let mut x = (rect.x / 32) * 32;
        while x < rect.x + rect.width {
            let column = Rect::new(x, rect.y, 1, rect.height);
            self.fill_rect(column, 0x0040_4040);
            x += 32;
        }
        let mut y = (rect.y / 32) * 32;
        while y < rect.y + rect.height {
            let row = Rect::new(rect.x, y, rect.width, 1);
            self.fill_rect(row, 0x0040_4040);
            y += 32;
        }
    }

    fn paint_square(&mut self) {
        let rect = Rect::new(
            self.square.0.max(0) as u16,
            self.square.1.max(0) as u16,
            self.square_size,
            self.square_size,
        );
        self.fill_rect(rect, WHITE);
        self.fill_rect(Rect::new(rect.x + 4, rect.y + 4, rect.width - 8, rect.height - 8), RED);
    }

    fn fill_rect(&mut self, rect: Rect, colour: u32) {
        let Some(rect) = rect.intersect(&Rect::new(0, 0, self.width, self.height)) else {
            return;
        };
        let pixel = colour.to_le_bytes();
        for y in rect.y..rect.y + rect.height {
            let row = y as usize * usize::from(self.width) * 4;
            for x in rect.x..rect.x + rect.width {
                let offset = row + x as usize * 4;
                self.pixels[offset..offset + 4].copy_from_slice(&pixel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_reports_only_the_two_square_positions_as_damage() {
        let mut screen = Synthetic::new(320, 240);
        let first = screen.frame();
        assert_eq!(first.damage.len(), 0);
        let moved = screen.step();
        assert_eq!(moved.seq, 1);
        assert!(!moved.damage.is_empty(), "the moving square is damage");
        // Untouched pixels are untouched.
        assert_eq!(moved.pixel(300, 200), first.pixel(300, 200));
        // The square is where it moved to…
        assert_eq!(moved.pixel(30, 30), RED, "the square's middle is red");
        // …and the pixel it left is *background* again: the first colour bar (the square started
        // under it), not a black or grey hole. Erasing to a flat colour left a visible trail on
        // the live canvas, which is how both mistakes were caught.
        assert_eq!(first.pixel(13, 30), RED, "it was inside the square before the step");
        assert_eq!(moved.pixel(13, 30), WHITE, "the bar it covered came back");
    }

    #[test]
    fn erasing_restores_the_bars_and_the_grid() {
        // The two things a flat erase destroys, pinned directly: the colour bars (above) and the
        // grid (which is drawn over everything).
        let mut screen = Synthetic::new(96, 96);
        screen.fill_rect(Rect::new(0, 0, 96, 32), BLACK);
        screen.restore_background(Rect::new(0, 0, 96, 32));
        let frame = screen.frame();
        assert_eq!(frame.pixel(6, 10), WHITE, "the first bar (white) came back");
        assert_eq!(frame.pixel(90, 10), BLACK, "the last bar (black) came back");

        screen.fill_rect(Rect::new(24, 40, 40, 40), BLACK);
        screen.restore_background(Rect::new(24, 40, 40, 40));
        let frame = screen.frame();
        assert_eq!(frame.pixel(32, 48), 0x0040_4040, "the grid column came back");
        assert_eq!(frame.pixel(48, 64), 0x0040_4040, "the grid row came back");
        assert_eq!(frame.pixel(40, 44), GREY, "and the background between them");
    }

    #[test]
    fn the_square_stays_inside_the_screen() {
        let mut screen = Synthetic::new(200, 120);
        for _ in 0..200 {
            let frame = screen.step();
            for rect in &frame.damage {
                assert!(rect.right() <= u32::from(frame.width), "{rect:?} leaves the screen");
                assert!(rect.bottom() <= u32::from(frame.height), "{rect:?} leaves the screen");
            }
        }
    }

    #[tokio::test]
    async fn publishing_on_a_timer_wakes_a_reader() {
        let mut source = Synthetic::new(64, 64).spawn(Duration::from_millis(5));
        assert_eq!(source.latest().seq, 0);
        assert!(source.changed().await);
        assert!(source.latest().seq >= 1);
    }
}
