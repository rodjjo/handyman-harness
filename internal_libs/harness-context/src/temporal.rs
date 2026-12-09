//! Temporal clock anchoring (spec §4.5 / §5.4).
//!
//! At each step boundary we sample the clock, resolve the target timezone, and
//! compute the elapsed time since the preceding step. The result is injected as a
//! user message so multi-step execution never loses its sense of time (which
//! otherwise encourages temporal hallucination).
//!
//! Time is abstracted behind the [`Clock`] trait so the anchoring logic is fully
//! deterministic under test; [`RealClock`] wires it to `Utc::now`.

use chrono::{DateTime, FixedOffset, Utc};

/// Supplies the current UTC time. Injectable so temporal anchoring is testable
/// without touching the real system clock.
pub trait Clock {
    /// The current time, expressed in UTC.
    fn now_utc(&self) -> DateTime<Utc>;
}

/// The real system clock.
#[derive(Debug, Default)]
pub struct RealClock;

impl Clock for RealClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Per-step temporal anchor. Holds the time of the preceding step (if any) and
/// the resolved timezone offset.
#[derive(Debug, Clone)]
pub struct TemporalAnchor {
    last: Option<DateTime<Utc>>,
    tz_offset_secs: i32,
}

impl Default for TemporalAnchor {
    fn default() -> Self {
        Self::new(0)
    }
}

impl TemporalAnchor {
    /// A new anchor with no preceding step and the given timezone offset in seconds
    /// (0 == UTC). Negative offsets are supported.
    pub fn new(tz_offset_secs: i32) -> Self {
        TemporalAnchor { last: None, tz_offset_secs }
    }

    /// A UTC anchor (offset 0), matching the spec's example format.
    pub fn utc() -> Self {
        Self::new(0)
    }

    /// The resolved timezone offset, in seconds east of UTC.
    pub fn tz_offset_secs(&self) -> i32 {
        self.tz_offset_secs
    }

    /// Anchor a step boundary and return the user-message text to inject, or `None`
    /// on the very first step (there is no preceding step to measure elapsed time
    /// against).
    ///
    /// The message matches the spec format:
    ///
    /// ```text
    /// Time sampled while preparing turn {t}, step {s}: <utc>  <tz>
    /// Elapsed since the preceding step context: <n>s.
    /// ```
    pub fn anchor_step(&mut self, turn: u64, step: u64, clock: &dyn Clock) -> Option<String> {
        let now = clock.now_utc();
        // Elapsed since the preceding step (0 on the first anchor, which has none).
        let elapsed = self.last.map(|last| (now - last).num_seconds()).unwrap_or(0);
        // We only emit once we actually have a recorded previous step.
        let have_prev = self.last.is_some();
        self.last = Some(now);
        if !have_prev {
            return None;
        }

        Some(format!(
            "Time sampled while preparing turn {turn}, step {step}: {} {}\nElapsed since the preceding step context: {elapsed}s.",
            now.with_timezone(&self.offset()).format("%Y-%m-%d %H:%M:%S"),
            Self::offset_label(self.tz_offset_secs)
        ))
    }

    fn offset(&self) -> FixedOffset {
        FixedOffset::east_opt(self.tz_offset_secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
    }

    /// The timezone label to append to the timestamp, e.g. `"UTC"`, `"+05:30"`,
    /// `"-08:00"`.
    fn offset_label(secs: i32) -> String {
        if secs == 0 {
            "UTC".to_string()
        } else {
            let abs = secs.abs();
            let sign = if secs < 0 { "-" } else { "+" };
            format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    struct FixedClock(DateTime<Utc>);

    impl Clock for FixedClock {
        fn now_utc(&self) -> DateTime<Utc> {
            self.0
        }
    }

    fn at(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> FixedClock {
        FixedClock(Utc.with_ymd_and_hms(year, month, day, h, m, s).single().unwrap())
    }

    #[test]
    fn first_step_emits_nothing_to_annotate() {
        let mut anchor = TemporalAnchor::utc();
        assert_eq!(anchor.anchor_step(1, 0, &at(2026, 9, 9, 21, 5, 0)), None);
    }

    #[test]
    fn second_step_emits_message_with_elapsed() {
        let mut anchor = TemporalAnchor::utc();
        anchor.anchor_step(1, 0, &at(2026, 9, 9, 21, 5, 0));
        let msg = anchor
            .anchor_step(2, 1, &at(2026, 9, 9, 21, 5, 14))
            .expect("message");
        assert_eq!(msg, "Time sampled while preparing turn 2, step 1: 2026-09-09 21:05:14 UTC\nElapsed since the preceding step context: 14s.");
    }

    #[test]
    fn elapsed_is_measured_between_successive_steps() {
        let mut anchor = TemporalAnchor::utc();
        anchor.anchor_step(0, 0, &at(2026, 1, 1, 0, 0, 0));
        anchor.anchor_step(0, 1, &at(2026, 1, 1, 0, 0, 30));
        let msg = anchor.anchor_step(0, 2, &at(2026, 1, 1, 0, 1, 5)).unwrap();
        assert!(msg.contains("Elapsed since the preceding step context: 35s."));
    }

    #[test]
    fn custom_timezone_uses_offset_label() {
        let mut anchor = TemporalAnchor::new(5 * 3600 + 30 * 60); // +05:30
        anchor.anchor_step(1, 0, &at(2026, 9, 9, 21, 5, 0));
        let msg = anchor.anchor_step(1, 1, &at(2026, 9, 9, 21, 5, 5)).unwrap();
        // UTC 21:05:05 at +05:30 rolls to the next day, 02:35:05.
        assert!(msg.contains("2026-09-10 02:35:05 +05:30"), "got: {msg}");
        assert!(msg.contains("Elapsed since the preceding step context: 5s."));
    }
}
