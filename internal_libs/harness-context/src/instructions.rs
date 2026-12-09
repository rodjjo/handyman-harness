//! Workspace instructions: the harness's view of the [`harness_agent_instructions`]
//! engine.
//!
//! All discovery, root walking, deduplication, byte budgeting, framing, and the
//! touch-driven reconciliation live in the `harness-agent-instructions` crate; this
//! module re-exports the pieces the rest of the harness names, so callers keep
//! depending on `harness-context` (the injection facade) rather than reaching into
//! the subsystem crate directly.
//!
//! Two engine entry points drive it (see [`crate::ContextEngine`]):
//!
//! - [`crate::ContextEngine::ensure_instruction_baseline`] — the durable baseline,
//!   re-injected only when it is missing (a fresh session, or one whose prefix a
//!   compaction summarized away) or incompatible with the current policy;
//! - [`crate::ContextEngine::reconcile_instructions`] — the set/replace/remove
//!   deltas for the files the agent's own `read`/`write`/`edit` calls touched.

pub use harness_agent_instructions::{
    is_baseline_message, is_instruction_message, Change, ChangeAction, FileSource, FileSystem,
    InstructionState, InstructionsConfig, TrackedFile, BASELINE_MARKER, SYSTEM_REMINDER_CLOSE,
    SYSTEM_REMINDER_OPEN,
};

/// The first line of a baseline frame (kept as a named constant for callers that
/// recognized the old marker).
pub const INSTRUCTION_MARKER: &str = BASELINE_MARKER;
