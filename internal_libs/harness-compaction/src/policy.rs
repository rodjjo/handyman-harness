//! Compression policy.
//!
//! A [`CompactionPolicy`] is the single source of truth for *when* and *how* the
//! engine compacts. Every numeric rule in the plan is a field here, so the tuning
//! lives in one place and every decision ([`CompactionPolicy::over_pressure`], the
//! Stage-1 prune threshold, the Stage-2 retain budget, the summarization budget and
//! retry budgets) reads a field rather than a magic number.

use std::fmt::Display;

/// The policy knobs controlling both stages of compression.
///
/// The defaults match the plan: trigger at ≥80% of the context window, preserve
/// the most-recent 16% verbatim, allow one extra summarization attempt, and prune
/// tool results larger than 50 000 code points down to first/last 1 000 code
/// points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionPolicy {
    /// Trigger Stage 1/2 once the context reaches this fraction of the window.
    pub threshold_ratio: f64,
    /// Preserve at least this fraction of the window verbatim in the tail.
    pub retain_ratio: f64,
    /// Optional explicit retain budget in tokens, overriding `retain_ratio` when
    /// `Some`.
    pub retain_tokens: Option<u64>,
    /// Summarization generation token budget.
    pub max_tokens: u64,
    /// Extra summarization attempts when still over threshold after a summary.
    pub compaction_retries: u32,
    /// Recovery attempts when a context-overflow error is hit.
    pub max_overflow_retries: u32,
    /// A tool result larger than this many code points is truncated in Stage 1.
    pub prune_code_point_limit: u64,
    /// The head/tail code points kept when a tool result is truncated in Stage 1.
    pub prune_keep: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        CompactionPolicy {
            threshold_ratio: 0.80,
            retain_ratio: 0.16,
            retain_tokens: None,
            max_tokens: 8192,
            compaction_retries: 1,
            max_overflow_retries: 1,
            prune_code_point_limit: 50_000,
            prune_keep: 1_000,
        }
    }
}

impl CompactionPolicy {
    /// The retain budget in tokens: `retain_tokens` when set, otherwise
    /// `retain_ratio * window`. Returns `None` for a non-positive window, in which
    /// case the engine has no window to size against.
    pub fn retain_budget(&self, window: u64) -> Option<u64> {
        if window == 0 {
            return None;
        }
        Some(match self.retain_tokens {
            Some(t) => t,
            None => (self.retain_ratio * window as f64) as u64,
        })
    }

    /// Whether the context price is at or above the trigger threshold for the given
    /// context window. A non-positive window can never be "over pressure", so this
    /// is `false`.
    pub fn over_pressure(&self, context_price: u64, window: u64) -> bool {
        if window == 0 {
            return false;
        }
        context_price as f64 / window as f64 >= self.threshold_ratio
    }

    /// The truncation marker placed between the head and tail of a pruned tool
    /// result, naming the number of removed code points.
    pub fn prune_marker(code_points_removed: u64) -> String {
        format!("\n[... tool output truncated: {code_points_removed} characters removed ...]\n")
    }
}

impl Display for CompactionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "threshold_ratio={:.2} retain_ratio={:.2} retain_tokens={:?} max_tokens={} retries={} overflow_retries={} prune_limit={} prune_keep={}",
            self.threshold_ratio,
            self.retain_ratio,
            self.retain_tokens,
            self.max_tokens,
            self.compaction_retries,
            self.max_overflow_retries,
            self.prune_code_point_limit,
            self.prune_keep
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_plan() {
        let p = CompactionPolicy::default();
        assert!((p.threshold_ratio - 0.80).abs() < 1e-9);
        assert!((p.retain_ratio - 0.16).abs() < 1e-9);
        assert_eq!(p.max_tokens, 8192);
        assert_eq!(p.compaction_retries, 1);
        assert_eq!(p.max_overflow_retries, 1);
        assert_eq!(p.prune_code_point_limit, 50_000);
        assert_eq!(p.prune_keep, 1_000);
    }

    #[test]
    fn retain_budget_prefers_explicit_override() {
        let explicit = CompactionPolicy { retain_tokens: Some(42), ..Default::default() };
        assert_eq!(explicit.retain_budget(1000), Some(42));
        // Without an override it is retain_ratio * window.
        let ratio = CompactionPolicy { retain_tokens: None, ..Default::default() };
        assert_eq!(ratio.retain_budget(1000), Some(160));
        // A non-positive window has no budget.
        assert_eq!(ratio.retain_budget(0), None);
    }

    #[test]
    fn over_pressure_is_a_fraction_of_the_window() {
        let p = CompactionPolicy::default();
        assert!(!p.over_pressure(700, 1000)); // 0.70 < 0.80
        assert!(p.over_pressure(800, 1000)); // 0.80 >= 0.80
        assert!(p.over_pressure(1200, 1000)); // overflow
        // No window can never be over pressure.
        assert!(!p.over_pressure(999, 0));
    }

    #[test]
    fn prune_marker_names_the_removed_count() {
        assert_eq!(
            CompactionPolicy::prune_marker(9),
            "\n[... tool output truncated: 9 characters removed ...]\n"
        );
    }
}
