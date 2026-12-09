//! The context-injection facade.
//!
//! [`ContextEngine`] owns the four independent concerns and turns their decisions
//! into real surface mutations:
//!
//! - [`SectionRegistry`] — ordered system-prompt assembly (Layer 1, static);
//! - [`DynamicContext`] — runtime-telemetry projection as attributed user messages;
//! - [`InstructionState`] — baseline + touch-driven workspace-instruction injection;
//! - [`TemporalAnchor`] — per-step clock anchoring as a user message.
//!
//! Every "apply" method returns whether it appended a message, so a caller can
//! propagate a `context_pressure` notification only when tokens actually changed —
//! an unchanged snapshot or an unmodified instruction file is a true no-op.

use std::collections::HashMap;
use std::path::PathBuf;

use harness_surface::EventLog;

use crate::assembly::SectionRegistry;
use crate::dynamic::DynamicContext;
use crate::instructions::{is_baseline_message, FileSource, InstructionState, InstructionsConfig};
use crate::temporal::{Clock, TemporalAnchor};

/// The dynamic context-injection engine driving the per-step lifecycle.
#[derive(Debug, Default)]
pub struct ContextEngine {
    assembly: SectionRegistry,
    dynamic: DynamicContext,
    temporal: TemporalAnchor,
    instructions: Option<InstructionState>,
}

impl ContextEngine {
    /// A fresh engine. `tz_offset_secs` sets the temporal anchor's timezone
    /// (0 == UTC).
    pub fn new(tz_offset_secs: i32) -> Self {
        ContextEngine {
            temporal: TemporalAnchor::new(tz_offset_secs),
            ..Default::default()
        }
    }

    // --- Layer 1: system-prompt assembly -------------------------------------

    /// Mutable access to the section registry used to assemble the system prompt.
    pub fn sections(&mut self) -> &mut SectionRegistry {
        &mut self.assembly
    }

    /// Register a section directly.
    pub fn add_section(&mut self, priority: i64, name: impl Into<String>, text: impl Into<String>) -> &mut Self {
        self.assembly.add(priority, name, text);
        self
    }

    /// Assemble the system prompt with the given per-call variables.
    pub fn assemble_system_prompt(&self, vars: &HashMap<String, String>) -> String {
        self.assembly.render(vars)
    }

    // --- Layer 2: surface messages -------------------------------------------

    /// Project the dynamic runtime context onto the surface and return whether a
    /// message was injected. See [`DynamicContext::evaluate`] for the
    /// change-detection rules.
    pub fn project_dynamic(&mut self, log: &mut EventLog, current: Option<String>) -> bool {
        match self.dynamic.evaluate(current) {
            Some(text) => {
                log.append_user(text);
                true
            }
            None => false,
        }
    }

    /// Anchor a step boundary with `clock` and inject the temporal message,
    /// returning whether a message was injected (never on the first step).
    /// Inject the temporal anchor for this step, returning the text that was appended.
    ///
    /// The caller keeps the text: the transcript holds the frame either way, but the
    /// browser only sees what is *surfaced*, and the conversation's details view is an
    /// audit of exactly what the model was given.
    pub fn anchor_step(&mut self, log: &mut EventLog, turn: u64, step: u64, clock: &dyn Clock) -> Option<String> {
        let text = self.temporal.anchor_step(turn, step, clock)?;
        log.append_user(text.clone());
        Some(text)
    }

    // --- Layer 2: workspace instructions -------------------------------------

    /// Load the workspace instructions for `root`: discover the project-root → cwd
    /// ancestor chain (plus the user-global file) and capture the baseline identity
    /// and version cache the deltas are diffed against.
    pub fn load_workspace_instructions(
        &mut self,
        root: impl Into<PathBuf>,
        config: InstructionsConfig,
        source: Box<dyn FileSource>,
    ) {
        self.instructions = Some(InstructionState::load(root, config, source));
    }

    /// The runtime's baseline identity, when instructions are loaded. A durable
    /// baseline carrying the same identity is reused untouched (KV-cache stable).
    pub fn instruction_identity(&self) -> Option<&str> {
        self.instructions.as_ref().map(|state| state.identity())
    }

    /// Ensure the durable instruction baseline is present **and current** on `log`,
    /// returning the injected message (or `None` when there was nothing to do).
    ///
    /// This is the reconciliation point for resume and compaction: the newest
    /// baseline already on the surface is compared with the runtime's identity, so
    /// an unchanged prefix is a no-op while a missing baseline (a brand-new session,
    /// or one whose prefix a compaction summarized away) or one recorded under a
    /// different policy is (re)injected — the replacement marked as superseding the
    /// earlier baselines.
    pub fn ensure_instruction_baseline(&mut self, log: &mut EventLog) -> Option<String> {
        let state = self.instructions.as_ref()?;
        let identity = state.identity().to_string();
        let durable = log
            .resolve()
            .iter()
            .filter_map(|message| message.content.as_deref().and_then(is_baseline_message))
            .next_back();
        if durable.as_deref() == Some(identity.as_str()) {
            return None;
        }
        let replacement = durable.is_some();
        let text = state.baseline_message(replacement)?;
        log.append_user(text.clone());
        Some(text)
    }

    /// Record a path the agent's file tools (`read`/`write`/`edit`) touched.
    pub fn note_instruction_touch(&mut self, path: impl Into<PathBuf>) {
        if let Some(state) = self.instructions.as_mut() {
            state.touch(path);
        }
    }

    /// Probe the directories crossed by the pending touches and append the
    /// set/replace/remove delta, if any. Returns the injected message, if one.
    pub fn reconcile_instructions(&mut self, log: &mut EventLog) -> Option<String> {
        let state = self.instructions.as_mut()?;
        let text = state.reconcile()?;
        log.append_user(text.clone());
        Some(text)
    }

    /// How many instruction slots the session currently has loaded.
    pub fn tracked_instructions(&self) -> usize {
        self.instructions.as_ref().map(|state| state.tracked().len()).unwrap_or(0)
    }
}
