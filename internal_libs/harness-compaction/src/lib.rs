//! # harness-compaction
//!
//! Two-stage context compression for the agent runtime.
//!
//! Long conversations must be compressed before they blow the model's context
//! window. Rather than mutate the live transcript, this crate operates on the
//! event-sourced [`EventLog`] (`harness_surface`): every compression step is a
//! logged event whose [shadowing](harness_surface::EventLog::shadow_range) keeps the
//! raw log intact for replay/audit, and the [`Meter`] (`harness_metering`) tracks
//! pressure with an O(1) [Shadow-Price fold](harness_metering::Meter::shadow_price_fold)
//! so the context price is always exact without re-scanning the log.
//!
//! Compression is staged:
//!
//! 1. **Deterministic pruning** truncates any tool result larger than the policy's
//!    code-point limit down to its first and last `prune_keep` code points.
//! 2. **Model-driven range compaction** summarizes a compacted head of the
//!    conversation into a single `<compacted-summary>` node, respecting a
//!    tool-pairing invariant (a cut never splits an assistant's tool call from its
//!    result), taking a compaction lock so two compactions can't run concurrently,
//!    and enforcing [shrink verification](CompactionError::NotShrinking) so a
//!    summary is never as large as the range it replaces.
//!
//! The [`CompactionEngine::run`] method is the entry point. It takes an [`EventLog`],
//! a [`Meter`], a [`Summarizer`] (the abstraction over the model call), and a turn
//! id, and drives the whole two-stage process — folding every shadowed price into
//! the meter as it goes and always closing the compaction lock, even on failure.
//!
//! ## Invariants
//!
//! 1. **Replay determinism** — every compaction step is an [`EventLog`] event, so
//!    the surface rebuilds identically from the log.
//! 2. **Tool-pairing integrity** — the Stage-2 cut (`balanced_cut`) is decremented
//!    until it lands on a boundary that never splits an `AssistantMessage` with tool
//!    calls from its matching `ToolResult`.
//! 3. **Shrink guarantee** — the summary is strictly smaller (by heuristic token
//!    price) than the shadowed range, so each compaction makes the context smaller.
//! 4. **No lock leakage** — a `CompactionStart` is always closed by a matching
//!    `CompactionEnd`, even when summarization fails or the summary does not shrink.

mod engine;
mod policy;

pub use engine::{
    CompactionEngine, CompactionError, CompactionOutcome, CompactionPlan, CompactionPrep, Summarization, Summarizer,
    SUMMARIZATION_DIRECTIVE,
};
pub use policy::CompactionPolicy;
