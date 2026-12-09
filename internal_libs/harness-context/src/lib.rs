//! # harness-context
//!
//! Dynamic context injection for the harness agent runtime — spec Module 3
//! (§4 / §5.4, Layer 2). It answers the question the static system prompt cannot:
//! *what needs to be in the agent's context right now that it was not in the
//! prompt that was assembled?*
//!
//! The system prompt is assembled **once per step** and then held static so the
//! provider's warm KV-cache is never invalidated. Everything that changes while a
//! turn is running is instead injected as a **user message onto the surface**:
//!
//! - **System-prompt assembly** ([`assembly`]): an ordered registry of prompt
//!   sections (sorted by priority) rendered into one prompt, with `{{variable}}`
//!   interpolation per call.
//! - **Dynamic runtime projection** ([`dynamic`]): volatile telemetry (background
//!   jobs, sandbox status) diffed against the previously injected snapshot; a
//!   changed snapshot is re-injected, an unchanged one is a 0-token no-op, and a
//!   cleared one emits the canonical "no longer apply" message.
//! - **Workspace instructions** ([`instructions`]): the `AGENTS.md` family
//!   discovered from the project root down to the working directory (see
//!   `harness-agent-instructions`), injected as a durable, byte-budgeted baseline
//!   and reconciled from the files the agent's own tools touch.
//! - **Temporal anchoring** ([`temporal`]): per-step clock sampling with a
//!   caller-resolved timezone, injecting the sampled time and elapsed-seconds.
//!
//! [`ContextEngine`] is the facade the step loop (see `harness-core`) drives.
//! Every apply method returns whether it actually appended a message, so
//! notifications and projections fire only on real changes.
//!
//! ## Invariants
//!
//! 1. **Static prompt, dynamic surface** — the assembled system prompt is never
//!    mutated in place; all runtime facts land on the surface as user messages,
//!    preserving KV-cache locality ([Invariant #3]).
//! 2. **No-op when unchanged** — an identical telemetry snapshot, an unchanged
//!    instruction file, or an already-present baseline injects nothing.

mod assembly;
mod dynamic;
mod engine;
mod instructions;
mod localdate;
mod temporal;

pub use assembly::{interpolate, Section, SectionRegistry};
pub use localdate::{english_date, local_spelled_date, today_sentence};
pub use dynamic::{DynamicContext, CLEARED_MESSAGE, SNAPSHOT_MARKER};
pub use engine::ContextEngine;
pub use instructions::{
    is_baseline_message, is_instruction_message, Change, ChangeAction, FileSystem, FileSource,
    InstructionState, InstructionsConfig, TrackedFile, INSTRUCTION_MARKER, SYSTEM_REMINDER_CLOSE,
    SYSTEM_REMINDER_OPEN,
};
pub use temporal::{Clock, RealClock, TemporalAnchor};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use chrono::TimeZone;
    use harness_surface::EventLog;

    /// A clock that always returns a fixed time.
    struct FixedClock;
    impl Clock for FixedClock {
        fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
            chrono::Utc.with_ymd_and_hms(2026, 9, 9, 21, 5, 0).single().unwrap()
        }
    }

    #[test]
    fn end_to_end_injects_all_three_surface_messages() {
        let mut engine = ContextEngine::new(0);

        // Layer 1: assemble a system prompt from ordered sections + interpolation.
        engine.add_section(-1000, "core", "core identity {{who}}");
        engine.add_section(500, "planning", "planning policy");
        let mut vars = HashMap::new();
        vars.insert("who".to_string(), "Ada".to_string());
        assert_eq!(engine.assemble_system_prompt(&vars), "core identity Ada\n\nplanning policy");

        let mut log = EventLog::new();

        // Layer 2: dynamic telemetry changes → injected; unchanged → no-op.
        assert!(engine.project_dynamic(&mut log, Some("jobs: [1]".into())));
        assert!(!engine.project_dynamic(&mut log, Some("jobs: [1]".into())));

        // Layer 2: temporal anchor. First step emits nothing, second emits — and the
        // text comes back so the caller can surface the frame it just injected.
        assert_eq!(engine.anchor_step(&mut log, 0, 0, &FixedClock), None);
        let anchor = engine.anchor_step(&mut log, 0, 1, &FixedClock).expect("the second step anchors");
        assert!(anchor.starts_with("Time sampled while preparing turn 0, step 1:"), "{anchor}");

        // Layer 2: workspace instructions. The baseline is injected once and is a
        // no-op while it stays current; a touched nested file then emits a delta.
        let root = std::env::temp_dir().join(format!("harness-context-instructions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Baseline rules").unwrap();
        let config = InstructionsConfig::default().without_user_home();
        engine.load_workspace_instructions(&root, config, Box::new(FileSystem));
        assert!(engine.ensure_instruction_baseline(&mut log).is_some());
        assert!(engine.ensure_instruction_baseline(&mut log).is_none(), "the baseline is durable and current");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/AGENTS.md"), "# Nested rules").unwrap();
        engine.note_instruction_touch(root.join("nested/file.rs"));
        assert!(engine.reconcile_instructions(&mut log).is_some());
        assert!(engine.reconcile_instructions(&mut log).is_none(), "an unchanged file costs nothing");

        let messages = log.resolve();
        // 5 appended user messages: dynamic, temporal, baseline, nested delta... plus
        // the trailing no-op calls above injected nothing.
        assert_eq!(messages.len(), 4);
        assert!(messages[0].content.as_deref().unwrap().contains("snapshot"));
        assert!(messages[1].content.as_deref().unwrap().contains("Time sampled while preparing turn 0, step 1"));
        assert!(messages[2].content.as_deref().unwrap().contains(INSTRUCTION_MARKER));
        assert!(messages[3].content.as_deref().unwrap().contains("Additional instructions from: nested/AGENTS.md"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cleared_dynamic_context_injects_canonical_message() {
        let mut engine = ContextEngine::new(0);
        let mut log = EventLog::new();
        engine.project_dynamic(&mut log, Some("jobs: [1]".into()));
        assert!(engine.project_dynamic(&mut log, None));
        let last = log.resolve().into_iter().last().unwrap();
        assert_eq!(last.content.as_deref(), Some(CLEARED_MESSAGE));
    }
}
