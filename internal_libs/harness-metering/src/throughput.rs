//! Streaming throughput: how fast the model is *writing*, in tokens per second.
//!
//! The status bar's `tok/s` answers "is this thing actually working, and how fast?" — the one
//! question a spinner cannot. It has two sources, and they answer slightly different things:
//!
//! - **while the model streams**, the provider reports nothing at all, so the rate is a
//!   *windowed estimate* priced from the characters of each delta. The ratio is the same one
//!   [`crate::price_text`] prices with (4 characters per token), so "token" means one thing
//!   across the harness — but it is applied to counts rather than rounded per delta: pricing a
//!   1-character delta with `price_text` would charge it a whole token, which overstates a
//!   stream by roughly 4×;
//! - **when the request finishes**, the provider's own `completion_tokens` over the window the
//!   stream actually took is exact, and that is the number worth keeping — a non-streaming
//!   provider has no window to measure and simply reports nothing.
//!
//! Samples are `(at_ms, characters)` pairs and every method takes the current time, so the
//! window is testable without a clock or a sleep.

use std::collections::VecDeque;

/// Characters per token: the ratio [`crate::price_text`] prices a *string* with.
pub const CHARS_PER_TOKEN: f64 = 4.0;

/// The default sliding window: long enough to smooth a burst, short enough to react.
pub const DEFAULT_WINDOW_MS: u64 = 2_500;

/// Below this span a rate is noise, not a measurement (two samples 20 ms apart say nothing).
const MIN_SPAN_MS: u64 = 250;

/// How often a *live* measurement may be emitted. The deltas arrive far faster than anyone can
/// read, and this is a display metric, so it is throttled rather than per-token.
const EMIT_INTERVAL_MS: u64 = 300;

/// A tokens-per-second measurement for the status bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamRate {
    /// Tokens per second over the measured window.
    pub tokens_per_second: f64,
    /// Tokens in this reply: the provider's count when `exact`, else the stream estimate.
    pub tokens: u64,
    /// Whether the number comes from the provider's usage (`completion_tokens`) rather than
    /// from pricing the streamed characters.
    pub exact: bool,
}

/// A sliding-window estimate of the streaming rate, plus the last measurement taken.
///
/// The last measurement survives a round ending: an idle status bar still shows how fast the
/// previous reply was written, which is the only way to compare one request with another.
#[derive(Debug, Clone)]
pub struct Throughput {
    window_ms: u64,
    /// `(arrival ms, characters)` for the round in flight, oldest first.
    samples: VecDeque<(u64, u64)>,
    /// Characters counted in the round in flight.
    chars: u64,
    /// When the round's first and latest samples arrived (the generation window).
    first_at: Option<u64>,
    last_at: Option<u64>,
    /// This round's windowed estimate (cleared when the round ends).
    live: Option<StreamRate>,
    /// The most recent measurement overall — this round's estimate, or the exact one a finished
    /// request left. It survives the round so an idle status bar still shows the last reply.
    last: Option<StreamRate>,
    /// When a live measurement was last handed out (the throttle).
    last_emit_ms: Option<u64>,
}

impl Default for Throughput {
    fn default() -> Self {
        Self::new()
    }
}

impl Throughput {
    /// A tracker with the default window.
    pub fn new() -> Self {
        Self::with_window(DEFAULT_WINDOW_MS)
    }

    /// A tracker with a specific window (tests use short ones).
    pub fn with_window(window_ms: u64) -> Self {
        Throughput {
            window_ms,
            samples: VecDeque::new(),
            chars: 0,
            first_at: None,
            last_at: None,
            live: None,
            last: None,
            last_emit_ms: None,
        }
    }

    /// Note `chars` more streamed characters arriving at `at_ms`.
    ///
    /// Returns the measurement to emit when enough time has passed since the previous one —
    /// `None` while the window is still too short to price, or while the throttle holds.
    pub fn note(&mut self, chars: u64, at_ms: u64) -> Option<StreamRate> {
        if chars == 0 {
            return None;
        }
        self.samples.push_back((at_ms, chars));
        self.chars = self.chars.saturating_add(chars);
        self.first_at.get_or_insert(at_ms);
        self.last_at = Some(at_ms);
        self.evict(at_ms);

        if let Some(rate) = self.window_rate(at_ms) {
            self.live = Some(StreamRate { tokens_per_second: rate, tokens: self.tokens(), exact: false });
            self.last = self.live;
        }

        // The throttle: a live measurement at most every `EMIT_INTERVAL_MS`.
        if let Some(previous) = self.last_emit_ms {
            if at_ms.saturating_sub(previous) < EMIT_INTERVAL_MS {
                return None;
            }
        }
        let rate = self.live?;
        self.last_emit_ms = Some(at_ms);
        Some(rate)
    }

    /// The request finished: measure it from the provider's own output count when there is one.
    ///
    /// `output_tokens` is `completion_tokens` for this response. Without it (or without a long
    /// enough stream to divide by) the live estimate is kept as the last measurement instead.
    pub fn finish(&mut self, output_tokens: Option<u64>) -> Option<StreamRate> {
        // Nothing streamed this round (a tool round, or a provider that does not stream): there
        // is no window to measure and nothing of *this* reply to report, so the last reply's
        // measurement stands untouched rather than being re-announced as this one's.
        let (Some(first), Some(last)) = (self.first_at, self.last_at) else {
            return None;
        };
        let span_ms = last.saturating_sub(first);
        match output_tokens {
            Some(tokens) if tokens > 0 && span_ms >= MIN_SPAN_MS => {
                let exact = StreamRate { tokens_per_second: tokens as f64 / (span_ms as f64 / 1000.0), tokens, exact: true };
                self.last = Some(exact);
                Some(exact)
            }
            // No provider count (or too short a window to divide by): the estimate is all there
            // is, and only if this round produced one.
            _ => self.live,
        }
    }

    /// The round ended (or the turn did): drop the window, keep the last measurement so the
    /// status bar can still show how fast the previous reply was written.
    pub fn round_finished(&mut self) {
        self.samples.clear();
        self.chars = 0;
        self.first_at = None;
        self.last_at = None;
        self.live = None;
        self.last_emit_ms = None;
    }

    /// The most recent measurement, live or exact.
    pub fn last(&self) -> Option<StreamRate> {
        self.last
    }

    /// Tokens counted in the round in flight (estimated from the streamed characters).
    pub fn tokens(&self) -> u64 {
        (self.chars as f64 / CHARS_PER_TOKEN).round() as u64
    }

    /// Drop the samples that fell out of the window.
    fn evict(&mut self, at_ms: u64) {
        let cutoff = at_ms.saturating_sub(self.window_ms);
        while let Some((at, _)) = self.samples.front() {
            if *at < cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Tokens per second over the samples still in the window, when the span can carry one.
    fn window_rate(&self, at_ms: u64) -> Option<f64> {
        let cutoff = at_ms.saturating_sub(self.window_ms);
        let mut window = self.samples.iter().filter(|(at, _)| *at >= cutoff);
        let first = window.next()?.0;
        let last = self.samples.back()?.0;
        let span_ms = last.saturating_sub(first);
        if span_ms < MIN_SPAN_MS {
            return None;
        }
        let chars: u64 = self.samples.iter().filter(|(at, _)| *at >= cutoff).map(|(_, chars)| *chars).sum();
        Some((chars as f64 / CHARS_PER_TOKEN) / (span_ms as f64 / 1000.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_estimate_needs_a_window_worth_dividing_by() {
        let mut through = Throughput::with_window(2_000);
        // One delta: a rate would be a division by ~zero.
        assert_eq!(through.note(400, 0), None);
        assert!(through.last().is_none());
        // A second sample 100 ms later is still too short a span.
        assert_eq!(through.note(400, 100), None);
        // 300 ms apart, 200 tokens over 0.3 s ≈ 667 tok/s.
        let rate = through.note(0, 300);
        assert_eq!(rate, None, "a zero-character delta is not a measurement");
        let rate = through.note(400, 300).expect("the span now carries a rate");
        assert!(!rate.exact);
        assert!((rate.tokens_per_second - 300.0 / 0.3).abs() < 1.0, "{rate:?}");
        assert_eq!(rate.tokens, 300, "1200 characters ≈ 300 tokens");
    }

    #[test]
    fn the_window_forgets_old_samples_and_the_throttle_limits_emits() {
        let mut through = Throughput::with_window(1_000);
        through.note(4_000, 0);
        assert!(through.note(4_000, 300).is_some(), "first emit (10 tokens / 0.3 s)");
        // Inside the throttle interval nothing is emitted, even with a fresh rate.
        assert_eq!(through.note(4_000, 400), None);
        assert_eq!(through.note(4_000, 500), None);
        // Past it, the next measurement goes out.
        assert!(through.note(4_000, 700).is_some());

        // A long silence: the old samples have left the window, so the rate is a fresh burst
        // rather than an average dragged down by the pause.
        let rate = through.note(400, 1_900);
        assert!(rate.is_some(), "the throttle has long expired");
        let rate = through.note(400, 2_200).expect("a new window");
        // Only the samples inside the 1 s window count: 800 characters at 300 ms apart.
        assert!((rate.tokens_per_second - 200.0 / 0.3).abs() < 1.0, "{rate:?}");
    }

    #[test]
    fn a_finished_request_uses_the_providers_own_count() {
        let mut through = Throughput::with_window(2_000);
        through.note(4_000, 0);
        through.note(4_000, 1_000);
        // 100 tokens reported over the 1 s generation window.
        let rate = through.finish(Some(100)).expect("exact");
        assert!(rate.exact);
        assert_eq!(rate.tokens, 100);
        assert!((rate.tokens_per_second - 100.0).abs() < 0.001, "{rate:?}");
        assert_eq!(through.last(), Some(rate), "the exact number is what the status bar keeps");

        // Without provider usage the estimate stands, still flagged as an estimate.
        let mut estimated = Throughput::with_window(2_000);
        estimated.note(4_000, 0);
        estimated.note(4_000, 1_000);
        let rate = estimated.finish(None).expect("the estimate stands in");
        assert!(!rate.exact);
        assert_eq!(rate.tokens, 2_000);
    }

    #[test]
    fn a_short_or_silent_request_reports_nothing_and_the_last_reply_survives() {
        let mut through = Throughput::with_window(2_000);
        // One instant, however many tokens: no window to divide by, so no rate at all.
        through.note(40_000, 0);
        assert_eq!(through.finish(Some(10_000)), None);
        assert!(through.last().is_none());

        // A measured reply, then a round that streams nothing (a tool call round): the
        // measurement of the last reply is what the status bar keeps.
        through.note(4_000, 1_000);
        through.note(4_000, 1_500);
        let measured = through.finish(Some(50)).expect("exact");
        through.round_finished();
        assert_eq!(through.last(), Some(measured));
        assert_eq!(through.tokens(), 0, "the next round starts from zero tokens");
        assert_eq!(through.finish(Some(50)), None, "nothing streamed, nothing to measure");
        assert_eq!(through.last(), Some(measured), "and the last reply is still shown");
    }

    #[test]
    fn tokens_are_priced_per_count_not_per_delta() {
        // The per-delta trap: `price_text` rounds *up*, so pricing each 1-character delta
        // would charge a whole token for each character. Counting characters and dividing
        // keeps the ratio honest.
        let mut through = Throughput::with_window(2_000);
        for at in 0..40 {
            through.note(1, at * 10);
        }
        through.note(1, 400);
        assert_eq!(through.tokens(), 10, "41 characters ≈ 10 tokens, not 41");
        let rate = through.last().expect("a measured estimate");
        assert!(!rate.exact);
        assert!(rate.tokens_per_second > 0.0);
    }
}
