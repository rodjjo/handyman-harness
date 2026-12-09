//! # harness-metering
//!
//! Token metering for the agent runtime. It answers two questions about the
//! prompt that is about to be sent to the model:
//!
//! 1. **How big is it right now?** — via a deterministic, model-free heuristic
//!    estimator ([`pricing`]) that needs no provider round-trip.
//! 2. **How accurate is the estimate?** — via the Anchor-and-Delta model
//!    ([`state`]) that fuses the provider's exact per-request usage with the
//!    heuristic delta, so between responses the estimate stays exact.
//!
//! A [`Meter`] owns the state and exposes the three real-time projections the
//! spec requires:
//!
//! - **Token Usage Projection** — cumulative (retry-safe) per-bucket usage, see
//!   [`Meter::cumulative_usage`].
//! - **Context Pressure Projection** — current context tokens as a fraction of
//!   the context window, plus the projected free space, see
//!   [`Meter::context_pressure`].
//! - **Shadow-Price Protocol** — an O(1) fold that updates the current context
//!   price when the surface is shadowed, using the shadowed nodes' declared
//!   heuristic price and the replacement node's priced, see
//!   [`Meter::shadow_price_fold`].
//!
//! ## Shadow-Price Protocol
//!
//! A surface replace (compaction summary, tool-result prune) shadows a set of
//! nodes and inserts a replacement node. Pricing the replacement by re-running
//! the heuristic on it is cheap (a single node), but re-pricing the *shadowed*
//! nodes would be O(n) across the whole log. Instead the shadowing event declares
//! the heuristic price of the shadowed nodes (`shadowed_price`), so the fold is
//!
//! ```text
//! current_price = current_price − shadowed_price + price(replacement)
//! ```
//!
//! a single O(1) arithmetic step — this crate never walks the log at fold time.

mod pricing;
mod state;
mod throughput;

pub use pricing::{price_context, price_envelope, price_message, price_text, price_tool_call, IMAGE_OVERHEAD};
pub use state::{AnchorState, ProviderUsage};
pub use throughput::{StreamRate, Throughput, CHARS_PER_TOKEN, DEFAULT_WINDOW_MS};

use harness_client::api::Message;

/// A snapshot of the cumulative (retry-safe) token usage across the session.
///
/// Mirrors [`ProviderUsage`]'s buckets but is owned by the [`Meter`]'s cumulative
/// projection rather than a single provider response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageProjection {
    /// Cumulative uncached input tokens.
    pub uncached_input: u64,
    /// Cumulative output tokens.
    pub output: u64,
    /// Cumulative cache-read tokens.
    pub cache_read: u64,
    /// Cumulative cache-write tokens.
    pub cache_write: u64,
}

impl UsageProjection {
    fn from(u: ProviderUsage) -> Self {
        UsageProjection { uncached_input: u.uncached_input, output: u.output, cache_read: u.cache_read, cache_write: u.cache_write }
    }
}

/// A snapshot of the Context Pressure Projection: how full the context is, and
/// how many tokens of projected free space remain.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PressureProjection {
    /// `current_context_tokens / context_window` — `>= 1.0` means over budget.
    pub pressure_ratio: f64,
    /// Projected free space in the context window (`window − current`), floored
    /// at zero when the context already overflows.
    pub projected_tokens: u64,
    /// The context window this pressure is measured against.
    pub context_window: u64,
    /// The current prompt-side token price being measured.
    pub current_tokens: u64,
}

/// The token metering facade: heuristic pricing, Anchor-and-Delta estimation, and
/// the three projections, owned in one handle by the engine.
#[derive(Debug, Clone)]
pub struct Meter {
    context_window: u64,
    /// Heuristic price of the entire current prompt-side context.
    context_price: u64,
    /// Anchor-and-Delta state.
    anchor: AnchorState,
    /// The active (in-flight) request's usage, awaiting commit.
    active: ProviderUsage,
    /// Cumulative (retry-safe) usage across committed requests.
    cumulative: ProviderUsage,
}

impl Default for Meter {
    fn default() -> Self {
        Meter { context_window: 0, context_price: 0, anchor: AnchorState::new(), active: ProviderUsage::default(), cumulative: ProviderUsage::default() }
    }
}

impl Meter {
    /// A meter with the given context window and no usage observed yet.
    pub fn new(context_window: u64) -> Self {
        Meter { context_window, ..Default::default() }
    }

    /// Replace the context window used by the pressure projection.
    pub fn set_context_window(&mut self, context_window: u64) {
        self.context_window = context_window;
    }

    /// The current context window.
    pub fn context_window(&self) -> u64 {
        self.context_window
    }

    /// The heuristic price of the whole prompt-side context, recomputed from the
    /// envelope and the visible messages.
    pub fn context_price(&self) -> u64 {
        self.context_price
    }

    /// Recompute and install the current context's heuristic price from its
    /// envelope and visible messages, updating the anchor's view of the current
    /// price so the Anchor-and-Delta estimate follows.
    pub fn update_context(&mut self, system_prompt: &str, tool_schemas: &str, messages: &[Message]) {
        let price = price_context(system_prompt, tool_schemas, messages);
        self.context_price = price;
        self.anchor.update_current(price);
    }

    /// Recompute and install the current context price from a precomputed value.
    ///
    /// Use this when the engine already knows the price (e.g. right after a
    /// shadow-price fold).
    pub fn update_context_price(&mut self, price: u64) {
        self.context_price = price;
        self.anchor.update_current(price);
    }

    /// Record an active request's usage (the in-flight provider response). This
    /// does not yet add to the cumulative projection; call [`Meter::commit_usage`]
    /// once per logical response. A retry re-observes the same usage but skips
    /// committing, so the cumulative totals survive the retry.
    pub fn observe_usage(&mut self, usage: &harness_client::api::Usage) {
        self.active = ProviderUsage::from_usage(usage);
        self.anchor.anchor(self.active, self.context_price);
    }

    /// Fold the active request's usage into the cumulative projection.
    pub fn commit_usage(&mut self) {
        self.cumulative.add(self.active);
    }

    /// Re-fold a response's usage that was already committed in a previous life
    /// (replaying the log's `UsageCommit` events on restore).
    ///
    /// This adds straight to the cumulative projection and deliberately does
    /// **not** anchor: a restore is a replay of history, not an observation of the
    /// live context, so the Anchor-and-Delta state is left for the next real
    /// response to establish. It is what makes the status bar's numerator
    /// identical before and after a restart (Invariant #1).
    pub fn restore_committed_usage(&mut self, usage: &harness_client::api::Usage) {
        self.cumulative.add(ProviderUsage::from_usage(usage));
    }

    /// Clear the anchor, cumulative, and active usage, keeping the context window.
    /// Call this when starting a brand-new logical session/window.
    pub fn reset(&mut self) {
        self.context_price = 0;
        self.anchor = AnchorState::new();
        self.active = ProviderUsage::default();
        self.cumulative = ProviderUsage::default();
    }

    /// The O(1) Shadow-Price fold: subtract the declared heuristic price of the
    /// shadowed nodes and add the heuristic price of the replacement node.
    ///
    /// `replacement_price` is the price of the *new* node (e.g. a compaction
    /// summary or a truncated tool result), priced by the caller with
    /// [`price_message`] or [`price_context`].
    pub fn shadow_price_fold(&mut self, shadowed_price: u64, replacement_price: u64) {
        self.context_price = self.context_price.saturating_sub(shadowed_price).saturating_add(replacement_price);
        self.anchor.update_current(self.context_price);
    }

    /// The Token Usage Projection: cumulative usage across committed requests.
    pub fn cumulative_usage(&self) -> UsageProjection {
        UsageProjection::from(self.cumulative)
    }

    /// The Anchor-and-Delta estimate of the current full usage, if a provider
    /// response has been observed.
    pub fn estimated_usage(&self) -> Option<ProviderUsage> {
        self.anchor.estimated_usage()
    }

    /// The Anchor-and-Delta estimate of the current total token count, if
    /// anchored.
    pub fn estimated_total(&self) -> Option<u64> {
        self.anchor.estimated_total()
    }

    /// The Anchor-and-Delta estimate of the current prompt-side (input) tokens, if
    /// anchored.
    pub fn estimated_input(&self) -> Option<u64> {
        self.anchor.estimated_input()
    }

    /// The Context Pressure Projection: pressure ratio and projected free space
    /// for the current context.
    pub fn context_pressure(&self) -> PressureProjection {
        let window = self.context_window;
        if window == 0 {
            return PressureProjection::default();
        }
        let current = self.pressure_tokens();
        PressureProjection {
            pressure_ratio: current as f64 / window as f64,
            projected_tokens: window.saturating_sub(current),
            context_window: window,
            current_tokens: current,
        }
    }

    /// The prompt-side token count the pressure decisions are made on.
    ///
    /// This is the **Anchor-and-Delta** estimate, the same shape the reference token meter
    /// publishes: the provider's exact prompt size from the last successful
    /// response plus the *signed* heuristic movement of the context since that response. The anchor
    /// is exact, so a tool-heavy or code-heavy transcript is not under-counted the way a pure
    /// 4-characters-per-token guess is (the guess priced one tool-heavy context at 47 000 while the
    /// provider counted 127 000); the movement since the anchor is heuristic, which is why every
    /// response re-anchors. Before any response it is the raw heuristic.
    pub fn pressure_tokens(&self) -> u64 {
        self.anchor.estimated_input().unwrap_or(self.context_price)
    }

    /// [`Meter::pressure_tokens`] for a heuristic price the caller recomputed itself — the engine's
    /// snapshot prices the transcript as it stands without mutating the meter.
    pub fn pressure_for(&self, context_price: u64) -> u64 {
        self.anchor.estimated_prompt_for(context_price).unwrap_or(context_price)
    }

    /// A heuristic price scaled by the observed provider-to-heuristic density.
    ///
    /// Used where a **real-token** budget meets a per-node heuristic price — Stage 1 asking whether
    /// a tool result is larger than the tail compaction must retain. It is not the pressure number:
    /// the pressure is [`Meter::pressure_tokens`], anchored to the provider's exact count.
    pub fn calibrated(&self, context_price: u64) -> u64 {
        self.anchor.calibrated(context_price)
    }

    /// Anchor the estimate from a committed response's usage, when no live observation will do it.
    ///
    /// The restore path: a resumed session re-reads its last committed usage so its first turn is
    /// measured from the provider's exact prompt instead of the raw guess. The anchor price is the
    /// context as restored, so the delta starts at zero.
    pub fn restore_anchor(&mut self, usage: &harness_client::api::Usage) {
        let provider = ProviderUsage::from_usage(usage);
        self.anchor.anchor(provider, self.context_price);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_client::api::Usage;

    fn msg_user(s: impl Into<String>) -> Message {
        Message::user(s)
    }

    fn usage(prompt: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
        Usage { prompt_tokens: prompt, completion_tokens: output, total_tokens: prompt + output, cache_read_tokens: cache_read, cache_write_tokens: cache_write }
    }

    #[test]
    fn cumulative_usage_accumulates_across_requests() {
        let mut meter = Meter::new(1000);
        meter.update_context("system", "schemas", &[]);
        meter.observe_usage(&usage(100, 20, 60, 10));
        meter.commit_usage();
        meter.update_context("system", "schemas", &[]);
        meter.observe_usage(&usage(110, 25, 60, 10));
        meter.commit_usage();

        let c = meter.cumulative_usage();
        assert_eq!(c.uncached_input, 30 + 40); // (100−60−10) + (110−60−10)
        assert_eq!(c.cache_read, 120);
        assert_eq!(c.cache_write, 20);
        assert_eq!(c.output, 45);
    }

    #[test]
    fn retry_does_not_double_count_cumulative() {
        let mut meter = Meter::new(1000);
        meter.update_context("system", "schemas", &[]);
        meter.observe_usage(&usage(100, 20, 60, 10));
        // Commit once, then "retry": re-observe the identical usage but do not
        // commit again — the cumulative must not grow.
        meter.commit_usage();
        meter.observe_usage(&usage(100, 20, 60, 10));
        let c = meter.cumulative_usage();
        assert_eq!(c.output, 20);
        assert_eq!(c.cache_read, 60);
    }

    #[test]
    fn restore_committed_usage_rebuilds_the_cumulative_without_anchoring() {
        // A fresh meter that replays two persisted responses must land on the
        // same cumulative projection the live meter had — this is the "token
        // metrics match" half of Invariant #1 (persist → reload).
        let mut live = Meter::new(1000);
        live.update_context("system", "schemas", &[]);
        live.observe_usage(&usage(100, 20, 60, 10));
        live.commit_usage();
        live.observe_usage(&usage(110, 25, 60, 10));
        live.commit_usage();
        let expected = live.cumulative_usage();

        let mut restored = Meter::new(1000);
        restored.restore_committed_usage(&usage(100, 20, 60, 10));
        restored.restore_committed_usage(&usage(110, 25, 60, 10));
        assert_eq!(restored.cumulative_usage(), expected);

        // Replay is history, not a live observation: no anchor is established.
        assert_eq!(restored.estimated_input(), None);
    }

    #[test]
    fn shadow_price_fold_keeps_estimate_exact_for_unchanged_prompt() {
        let mut meter = Meter::new(100_000);
        // Anchor against a context so the delta is measured from a real price.
        let messages = vec![msg_user("hi")];
        meter.update_context("system", "schemas", &messages);
        let anchor_price = meter.context_price();
        meter.observe_usage(&usage(anchor_price, 10, 0, 0));
        meter.commit_usage();
        // With no change the estimate equals the provider's exact total.
        assert_eq!(meter.estimated_input(), Some(anchor_price));
        assert_eq!(meter.estimated_total(), Some(anchor_price + 10));

        // Shadow 3 heuristic tokens and insert a 20-token summary: context_price
        // must rise by exactly 17 and the estimate follows (O(1), no re-pricing).
        meter.shadow_price_fold(3, 20);
        assert_eq!(meter.context_price(), anchor_price + 17);
        assert_eq!(meter.estimated_input(), Some(anchor_price + 17));
        assert_eq!(meter.estimated_total(), Some(anchor_price + 17 + 10));
    }

    #[test]
    fn shadow_price_fold_reflects_growing_context_in_estimate() {
        let mut meter = Meter::new(100_000);
        let messages = vec![msg_user("a".repeat(800))];
        meter.update_context("system", "schemas", &messages);
        // The provider's prompt for this context (the anchor reuses it only when it is at least the
        // heuristic price, so it has to be the heuristic price here).
        let anchor = meter.context_price();
        meter.observe_usage(&usage(anchor, 10, 0, 0));
        meter.commit_usage();
        assert_eq!(meter.estimated_input(), Some(anchor));

        // Grow the context by ~400 more tokens via a fold; the estimate follows.
        meter.shadow_price_fold(0, 400);
        assert_eq!(meter.estimated_input(), Some(anchor + 400));
    }

    #[test]
    fn context_pressure_tracks_fill_and_projected_space() {
        let mut meter = Meter::new(1000);
        let messages = vec![msg_user("x".repeat(2000))]; // envelope 12 + (4 + 504) = 520 tokens
        meter.update_context("system", "schemas", &messages);
        let pressure = meter.context_pressure();
        assert_eq!(pressure.current_tokens, meter.context_price());
        assert_eq!(pressure.current_tokens, 520);
        assert!((pressure.pressure_ratio - 0.52).abs() < 1e-9);
        assert_eq!(pressure.projected_tokens, 480);
    }

    #[test]
    fn pressure_is_clamped_when_over_budget() {
        let mut meter = Meter::new(100);
        meter.update_context("system", "schemas", &[msg_user("y".repeat(1000))]);
        let pressure = meter.context_pressure();
        assert!(pressure.pressure_ratio >= 1.0);
        assert_eq!(pressure.projected_tokens, 0);
    }

    #[test]
    fn estimate_follows_anchor_after_a_fresh_response() {
        let mut meter = Meter::new(10_000);
        meter.update_context("system", "schemas", &[]);
        meter.observe_usage(&usage(50, 5, 0, 0));
        meter.commit_usage();
        assert_eq!(meter.estimated_input(), Some(50));
    }

    #[test]
    fn the_pressure_is_the_providers_prompt_plus_the_signed_movement_since_it() {
        // The regression behind "my tokens say 73 000 but the server says 400 over 100 000": the
        // 4-characters-per-token guess priced a tool-heavy context at 47 000 while the provider
        // counted 127 000. The pressure is therefore anchored to the provider's exact prompt and
        // only the *movement* since that response is heuristic — the shape the reference
        // implementation publishes as `projectedTokens = pressureTokens + surface delta`.
        let mut meter = Meter::new(100_000);
        meter.update_context("system", "schemas", &[]);
        let heuristic = meter.context_price();
        assert_eq!(meter.pressure_tokens(), heuristic, "before any response it is the raw heuristic");

        meter.observe_usage(&usage(heuristic * 3, 4, 0, 0));
        assert_eq!(meter.pressure_tokens(), heuristic * 3, "the provider's exact prompt");
        assert_eq!(meter.context_pressure().current_tokens, heuristic * 3);

        // Growth since the anchor is added heuristically.
        meter.update_context("system", "schemas", &[msg_user("z".repeat(80))]);
        let grown = meter.context_price();
        assert!(grown > heuristic, "the context grew");
        let expected = heuristic * 3 + (grown - heuristic);
        assert_eq!(meter.pressure_tokens(), expected);
        assert_eq!(meter.pressure_for(grown), expected);

        // A shrink (compaction's shadow-price fold) lowers it too: the delta is **signed**, or the
        // status bar would keep reporting the pre-compaction context.
        meter.shadow_price_fold(50, 5);
        let shrunk = meter.context_price();
        assert!(shrunk < grown);
        let expected_shrunk = heuristic * 3 - (heuristic - shrunk);
        assert_eq!(meter.pressure_tokens(), expected_shrunk);
    }

    #[test]
    fn a_provider_count_below_the_heuristic_anchor_is_not_reused() {
        // The reference's conservative guard: reuse the provider's exact count only when it is at
        // least the heuristic price of the anchored request; otherwise the larger heuristic stands.
        let mut meter = Meter::new(1_000_000);
        meter.update_context("system", "schemas", &[]);
        let heuristic = meter.context_price();
        meter.observe_usage(&usage(heuristic / 2, 1, 0, 0));
        assert_eq!(meter.pressure_tokens(), heuristic, "the conservative heuristic stands");

        let mut other = Meter::new(1_000_000);
        other.update_context("system", "schemas", &[]);
        other.observe_usage(&usage(heuristic * 2, 1, 0, 0));
        assert_eq!(other.pressure_tokens(), heuristic * 2, "a larger provider count is reused");
    }

    #[test]
    fn the_observed_density_scales_a_per_message_price() {
        // Where a real-token budget meets a per-node heuristic price (Stage 1 asking whether a tool
        // result fits the retained tail), the provider-to-heuristic density observed at the anchor
        // is what makes the comparison meaningful.
        let mut meter = Meter::new(100_000);
        meter.update_context("system", "schemas", &[]);
        let heuristic = meter.context_price();
        meter.observe_usage(&usage(heuristic * 3, 0, 0, 0));
        assert_eq!(meter.calibrated(1000), 3000);
    }

    #[test]
    fn restore_anchors_the_last_committed_usage() {
        // Resuming must not fall back to the raw guess for the first turn — that is exactly how a
        // session could be restored and immediately overflow again.
        let mut meter = Meter::new(1000);
        meter.update_context("system", "schemas", &[]);
        let heuristic = meter.context_price();
        meter.restore_anchor(&usage(heuristic * 3, 0, 0, 0));
        assert_eq!(meter.pressure_tokens(), heuristic * 3);
        assert_eq!(meter.estimated_input(), Some(heuristic * 3), "the restore is an anchor");
    }
}
