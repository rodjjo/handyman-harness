//! Anchor-and-Delta evaluation state.
//!
//! The provider reports *exact* token usage, but only **after** the response
//! arrives — too late to size the context that is about to be sent. The
//! heuristic estimator (see [`crate::pricing`]) gives an immediate *estimate*,
//! but it is not exact. The Anchor-and-Delta model combines both:
//!
//! - The **anchor** is the provider's exact usage from the most recent successful
//!   request, paired with the heuristic price of the context that produced it.
//! - The **delta** is `price(current) − price(anchor)`, the change in the
//!   heuristic estimate since the anchor.
//! - The **estimate** is `anchor_exact + delta`.
//!
//! When nothing has changed the delta is zero and the estimate equals the
//! provider's exact number; as the context grows or shrinks the heuristic delta
//! adjusts the anchor's exact total. Output tokens depend only on the response,
//! so they are carried verbatim from the anchor — they have no delta.

use harness_client::api::Usage;

/// The provider's exact token usage, expressed in the four session buckets:
/// uncached input, output tokens, cache-read tokens, and cache-write tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderUsage {
    /// Input tokens not served from the KV cache.
    pub uncached_input: u64,
    /// Output (completion) tokens.
    pub output: u64,
    /// Tokens served from the KV cache on the input side.
    pub cache_read: u64,
    /// Tokens written to the KV cache on the input side.
    pub cache_write: u64,
}

impl ProviderUsage {
    /// Build from the provider's raw [`Usage`] object, splitting the reported
    /// `prompt_tokens` into uncached input and cache buckets (floored at zero).
    ///
    /// The cache buckets are clamped to the reported `prompt_tokens` so that
    /// `input() == uncached_input + cache_read + cache_write` always equals the
    /// provider's true prompt-side total even for contradictory data.
    pub fn from_usage(u: &Usage) -> Self {
        let prompt = u.prompt_tokens;
        let cache_write = u.cache_write_tokens.min(prompt);
        let cache_read = u.cache_read_tokens.min(prompt.saturating_sub(cache_write));
        ProviderUsage {
            uncached_input: prompt.saturating_sub(cache_read).saturating_sub(cache_write),
            output: u.completion_tokens,
            cache_read,
            cache_write,
        }
    }

    /// Total prompt-side input: uncached input plus cache hits and writes.
    pub fn input(&self) -> u64 {
        self.uncached_input + self.cache_read + self.cache_write
    }

    /// Total tokens: prompt-side input plus output.
    pub fn total(&self) -> u64 {
        self.input() + self.output
    }

    /// Add another provider usage into this one, bucket by bucket.
    pub fn add(&mut self, other: ProviderUsage) {
        self.uncached_input = self.uncached_input.saturating_add(other.uncached_input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

impl std::fmt::Display for ProviderUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "uncached_input={} cache_read={} cache_write={} output={}", self.uncached_input, self.cache_read, self.cache_write, self.output)
    }
}

/// The Anchor-and-Delta state: exact provider usage plus the heuristic prices of
/// the anchored and current contexts, from which real-time estimates are derived.
#[derive(Debug, Clone, Default)]
pub struct AnchorState {
    /// The provider's exact usage at the anchor, if any response has been seen.
    provider: Option<ProviderUsage>,
    /// The heuristic price of the context at the anchor time.
    anchor_context_price: u64,
    /// The heuristic price of the current context.
    current_context_price: u64,
    /// The observed ratio of the provider's exact prompt tokens to the heuristic price at the
    /// anchor.
    ///
    /// The character heuristic assumes ~4 characters per token, and real transcripts break that
    /// assumption badly: tool output, code, logs and digits tokenize at two or three characters per
    /// token, so a context the heuristic prices at 47 000 tokens can be 127 000 to the model's own
    /// tokenizer — compaction then triggers far too late and the provider refuses the request. The
    /// ratio is measured from every response (exact prompt tokens ÷ heuristic price) and applied to
    /// the price, so the reported pressure and the compaction trigger track the provider's own
    /// count for the content this session actually contains.
    ratio: Option<f64>,
    /// Whether a provider response has been observed (the estimate is set).
    anchored: bool,
}

impl AnchorState {
    /// A fresh, un-anchored state.
    pub fn new() -> Self {
        AnchorState::default()
    }

    /// Anchor the estimate: record the provider's exact usage and the heuristic
    /// price of the context that produced it, making the estimate live.
    pub fn anchor(&mut self, usage: ProviderUsage, context_price: u64) {
        self.provider = Some(usage);
        self.anchor_context_price = context_price;
        self.current_context_price = context_price;
        self.anchored = true;
        self.calibrate(usage.input(), context_price);
    }

    /// Record the exact prompt token count a request really used, as a ratio against the heuristic
    /// price of the context that produced it. A zero on either side leaves the previous ratio.
    ///
    /// Used both when a response anchors (see [`AnchorState::anchor`]) and when a restored session
    /// re-reads the last committed usage from its log — a resumed session must not fall back to the
    /// raw 4-characters-per-token guess for its first turn.
    pub fn calibrate(&mut self, provider_input: u64, context_price: u64) {
        if provider_input == 0 || context_price == 0 {
            return;
        }
        self.ratio = Some(provider_input as f64 / context_price as f64);
    }

    /// The provider-measured tokens for a heuristic price, once a ratio has been observed.
    pub fn calibrated(&self, context_price: u64) -> u64 {
        match self.ratio {
            Some(ratio) => (context_price as f64 * ratio).round() as u64,
            None => context_price,
        }
    }

    /// The observed exact-to-heuristic ratio, if any response has calibrated it.
    pub fn ratio(&self) -> Option<f64> {
        self.ratio
    }

    /// Record the current context's heuristic price (after a surface change or a
    /// new prompt), so the next estimate reflects the delta since the anchor.
    pub fn update_current(&mut self, context_price: u64) {
        self.current_context_price = context_price;
    }

    /// The current context's heuristic price.
    pub fn current_context_price(&self) -> u64 {
        self.current_context_price
    }

    /// Whether a provider response has anchored the estimate.
    pub fn is_anchored(&self) -> bool {
        self.anchored
    }

    /// The **signed** token delta since the anchor: `current − anchor`.
    ///
    /// Signed, not clamped: a compaction pass shrinks the surface, and the estimate has to follow it
    /// down. The reference token meter publishes
    /// `projectedTokens = max(0, pressureTokens + surfaceTokens − sampledSurfaceTokens)` for exactly
    /// this reason — the provider anchor is exact, the movement since it is a heuristic delta, and a
    /// delta that can only grow would keep reporting the old, larger context after compaction.
    pub fn delta(&self) -> i64 {
        self.current_context_price as i64 - self.anchor_context_price as i64
    }

    /// Estimated prompt-side (input) tokens for a context whose current heuristic price is
    /// `current_price`: the provider's exact prompt anchor plus the signed heuristic movement since
    /// it, floored at zero.
    ///
    /// The anchor is reused only when it is at least the heuristic price of the request that
    /// produced it (`provider.input() >= anchor_context_price`), the conservative guard the reference
    /// implementation applies: a provider that reports *fewer* tokens than the heuristic would
    /// otherwise make the estimate shrink below a conservative heuristic. `None` before any
    /// response (the caller falls back to the raw heuristic).
    pub fn estimated_prompt_for(&self, current_price: u64) -> Option<u64> {
        let provider = self.provider?;
        let baseline = provider.input().max(self.anchor_context_price);
        let delta = current_price as i64 - self.anchor_context_price as i64;
        Some(baseline.saturating_add_signed(delta))
    }

    /// [`AnchorState::estimated_prompt_for`] at the current context price.
    pub fn estimated_input(&self) -> Option<u64> {
        self.estimated_prompt_for(self.current_context_price)
    }

    /// Estimated total tokens = anchor total + the heuristic delta.
    pub fn estimated_total(&self) -> Option<u64> {
        self.provider.map(|p| p.total().saturating_add_signed(self.delta()))
    }

    /// Estimated full usage across all four buckets:
    ///
    /// - uncached input gains the heuristic delta (growing the prompt adds
    ///   uncached input);
    /// - cache_read / cache_write / output are carried verbatim from the anchor
    ///   (they are response/cache properties, not a function of prompt growth).
    pub fn estimated_usage(&self) -> Option<ProviderUsage> {
        let anchor = self.provider?;
        let mut estimate = anchor;
        estimate.uncached_input = anchor.uncached_input.saturating_add_signed(self.delta());
        Some(estimate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_client::api::Usage;

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> ProviderUsage {
        ProviderUsage { uncached_input: input, output, cache_read, cache_write }
    }

    #[test]
    fn from_usage_splits_prompt_into_uncached_and_cache() {
        let u = Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cache_read_tokens: 60,
            cache_write_tokens: 10,
        };
        let p = ProviderUsage::from_usage(&u);
        assert_eq!(p.uncached_input, 30); // 100 − 60 − 10
        assert_eq!(p.cache_read, 60);
        assert_eq!(p.cache_write, 10);
        assert_eq!(p.output, 20);
        assert_eq!(p.input(), 100);
        assert_eq!(p.total(), 120);
    }

    #[test]
    fn from_usage_floors_uncached_input_at_zero() {
        let u = Usage { prompt_tokens: 5, completion_tokens: 0, total_tokens: 5, cache_read_tokens: 4, cache_write_tokens: 3 };
        let p = ProviderUsage::from_usage(&u);
        assert_eq!(p.uncached_input, 0); // 5 − 4 − 3 floored
        assert_eq!(p.input(), 5);
    }

    #[test]
    fn estimate_reuses_the_provider_count_when_it_is_at_least_the_heuristic() {
        let mut s = AnchorState::new();
        assert!(!s.is_anchored());
        let u = usage(1200, 20, 60, 10); // prompt side: 1200 + 60 + 10 = 1270
        let price = 1000u64;
        s.anchor(u, price);
        // No change: the estimate is the provider's exact prompt.
        assert_eq!(s.estimated_input(), Some(1270));
        assert_eq!(s.estimated_total(), Some(1290));
        assert_eq!(s.estimated_usage(), Some(u));

        // A provider that reports *less* than the heuristic anchor is not reused: the conservative
        // heuristic stands (the reference implementation's guard).
        let mut guarded = AnchorState::new();
        guarded.anchor(usage(90, 20, 60, 10), price);
        assert_eq!(guarded.estimated_input(), Some(price));
    }

    #[test]
    fn delta_is_added_only_to_uncached_input() {
        let mut s = AnchorState::new();
        s.anchor(usage(1200, 20, 60, 10), 1000);
        // The context grew by 250 heuristic tokens.
        s.update_current(1250);
        let est = s.estimated_usage().unwrap();
        // Uncached input grows by the delta; cache/output stay anchored.
        assert_eq!(est.uncached_input, 1200 + 250);
        assert_eq!(est.cache_read, 60);
        assert_eq!(est.cache_write, 10);
        assert_eq!(est.output, 20);
        assert_eq!(s.estimated_input(), Some(1270 + 250));
    }

    #[test]
    fn a_shrinking_context_lowers_the_estimate() {
        // The delta is signed: compaction shrinks the surface, and a clamped-at-zero delta would
        // keep reporting the pre-compaction context (the reference publishes `max(0, …)` on the
        // total, never on the delta).
        let mut s = AnchorState::new();
        s.anchor(usage(1200, 20, 60, 10), 1000);
        s.update_current(700);
        assert_eq!(s.delta(), -300);
        assert_eq!(s.estimated_input(), Some(1270 - 300));
        assert_eq!(s.estimated_usage().unwrap().uncached_input, 1200 - 300);
    }

    #[test]
    fn estimate_is_none_before_anchor() {
        let s = AnchorState::new();
        assert_eq!(s.estimated_input(), None);
        assert_eq!(s.estimated_total(), None);
        assert_eq!(s.estimated_usage(), None);
    }
}
