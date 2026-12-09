//! The round driver.
//!
//! [`GoalDriver`] owns a [`crate::system::GoalSystem`] and an injected [`GoalDecider`]
//! (an *interface*, never a transport — the real one is wired by `app`; tests inject a
//! fake). [`GoalDriver::run_round`] evaluates an Active goal against the conversation and
//! returns a [`RunResult`] telling the orchestration whether to drive the next turn and,
//! when the goal continues, the [`Continuation`] to inject as that turn's first user
//! message (see crate Invariant #5 and the plan §8).
//!
//! The evaluation is grounded on the real single-turn loop: there is **no** next-turn
//! queue inside `drive_loop`; the continuation is a normal attributed user message,
//! injected by the orchestration as the *next* turn's first user message.

use harness_client::api::Message;
use harness_surface::{AttributedGoalMessage, GoalChangeOperation, GoalOrigin};
use std::sync::Arc;
use crate::errors::GoalError;
use crate::system::GoalSystem;
use crate::state::GoalSnapshot;

/// The raw-decision abstraction the driver calls. Deliberally NOT the harness-client
/// transport (per the plan's Validation note #4): the caller drains a completion call
/// into a single JSON string and returns it.
pub trait GoalDecider: Send + Sync {
    /// The single-shot decision call for one round. Returns the raw decision JSON
    /// (parse it with [`parse_decision`]).
    fn complete_decision(
        &self,
        goal: &GoalSnapshot,
        conversation_summary: &str,
        latest_turn: &str,
    ) -> Result<String, DriverError>;
}

/// A shared [`GoalDecider`] behind an `Arc` is itself a `GoalDecider`, forwarding the
/// call to the pointee. This lets the orchestrator own the decider once (as
/// `Arc<dyn GoalDecider + Send + Sync>`, cheaply cloned per session) and hand it to
/// [`GoalDriver::new`] without knowing the concrete decider type — a
/// `GoalDriver<Arc<dyn GoalDecider>>` is a valid driver. `?Sized` lets it apply to a
/// trait object inner type.
impl<T: GoalDecider + ?Sized> GoalDecider for Arc<T> {
    fn complete_decision(
        &self,
        goal: &GoalSnapshot,
        conversation_summary: &str,
        latest_turn: &str,
    ) -> Result<String, DriverError> {
        (**self).complete_decision(goal, conversation_summary, latest_turn)
    }
}

/// A [`Continuation`] the orchestration drives as the next turn is a conversation node;
/// the bridge appends it as an [`AttributedGoalMessage`] (an attributed user message
/// carrying `goal:{id}@{revision}`) so it both reaches the model and renders in the
/// surface.
impl From<Continuation> for AttributedGoalMessage {
    fn from(cont: Continuation) -> Self {
        AttributedGoalMessage {
            goal_id: cont.goal_id,
            revision: cont.revision,
            round: cont.round,
            text: cont.text,
            turn: cont.turn,
            step: cont.step,
        }
    }
}

/// Errors the driver can produce outside the state machine's [`GoalError`] set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverError {
    /// The goal is not in the registry.
    NotFound(String),
    /// The decider returned a non-JSON / malformed payload.
    Parse(String),
    /// The injected decider failed (transport / timeout).
    Decider(String),
    /// A [`GoalError`] from the state machine (propagated through the round).
    Goal(GoalError),
}

impl From<GoalError> for DriverError {
    fn from(e: GoalError) -> Self {
        DriverError::Goal(e)
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::NotFound(goal_id) => write!(f, "goal {goal_id} not found"),
            DriverError::Parse(detail) => write!(f, "invalid decision payload: {detail}"),
            DriverError::Decider(detail) => write!(f, "goal decider failed: {detail}"),
            DriverError::Goal(e) => write!(f, "{e}"),
        }
    }
}

/// The goal's verdict for one round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalDecisionKind {
    /// Keep the goal going (re-arm in memory; drive the next turn with the continuation).
    Continue,
    /// Finish the goal, with a one-line reason.
    Complete { reason: String },
    /// Ask the goal to block on a `(code, message)` blocker.
    Block { reason: BlockReason },
    /// Pause the goal (with an optional reason).
    Pause { reason: Option<String> },
    /// Edit the objective.
    Edit { objective: String },
    /// Soft-delete the goal.
    Clear,
    /// The decision could not be honored (leave the goal untouched).
    Error,
}

/// A blocker reason `(code, message)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockReason {
    /// A short, machine-readable code (e.g. `ambiguous_task`).
    pub code: String,
    /// A human-readable explanation.
    pub message: String,
}

/// How many verification rounds the monitor's "complete" verdict may ask for before the
/// goal is blocked as unverified (the agent never confirmed it by tool call).
pub const MAX_REVIEW_ROUNDS: u32 = 2;

impl BlockReason {
    fn pair(&self) -> (String, String) {
        (self.code.clone(), self.message.clone())
    }
}

/// A parsed decision: its kind plus the revision the instruction was made against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalDecision {
    /// The verdict.
    pub kind: GoalDecisionKind,
    /// The goal revision the decider was asked about (informational).
    pub revision: u32,
}

/// A continuation to inject as the next turn's first user message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Continuation {
    /// The prompt text (goal + objective + round).
    pub text: String,
    /// The goal this continuation belongs to.
    pub goal_id: String,
    /// The goal revision the instruction acts on.
    pub revision: u32,
    /// The round the driver was on when it queued this prompt.
    pub round: u64,
    /// The turn the prompt was queued in (for attribution / temporal anchoring).
    pub turn: u64,
    /// The step the prompt was queued in (for attribution / temporal anchoring).
    pub step: u64,
}

/// The outcome of one autonomous round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    /// Whether the orchestration should drive another turn this cycle.
    pub should_drive_turn: bool,
    /// The continuation to inject as the next turn's first user message, if continuing.
    pub continuation: Option<Continuation>,
    /// The goal's accumulated rounds-started after this round.
    pub drive_rounds: u64,
}

/// The round driver. Clone shares the underlying registry (see `GoalSystem::clone`).
#[derive(Clone)]
pub struct GoalDriver<D: GoalDecider> {
    system: GoalSystem,
    decider: D,
}

impl<D: GoalDecider> GoalDriver<D> {
    /// A new driver over `system` using `decider` as the evaluation backend.
    pub fn new(system: GoalSystem, decider: D) -> Self {
        GoalDriver { system, decider }
    }

    /// Evaluate one autonomous round for `goal_id`.
    ///
    /// Flow (see the plan §5.1): guard the goal (no-op if inactive), enforce the
    /// round-limit fence, count the round (CAS), call the decider *without holding the
    /// lock*, then apply the verdict and — when continuing — build the continuation.
    ///
    /// The goal's **first** round is an exception: it is driven unconditionally, with
    /// no decider call. Nothing has been done for the goal yet, so there is nothing for
    /// the objective monitor to review, and consulting it first would put a whole extra
    /// model round-trip on the critical path before the agent starts — seconds of dead
    /// time for every goal a user adds and for every queued goal picked up when the
    /// previous one completes. From the second round on the monitor is consulted as
    /// usual (its `complete` verdict buys the review round; it can never close a goal).
    pub fn run_round(
        &self,
        goal_id: &str,
        turn: u64,
        step: u64,
        conversation_summary: &str,
        latest_turn: &str,
    ) -> Result<RunResult, DriverError> {
        // (1) Read + CAS + count the round under the lock, then release it before the
        //     decider so we never block the LLM or another mutation on our lock.
        {
            let guard = self
                .system
                .lock_goal(goal_id)
                .ok_or_else(|| DriverError::NotFound(goal_id.to_string()))?;
            let mut state = guard.state();

            // Not drivable (inactive / paused / blocked / complete / already in flight).
            if !state.can_drive() {
                return Ok(RunResult { should_drive_turn: false, continuation: None, drive_rounds: state.snapshot.rounds_started });
            }

            // (2) Hard round-limit fence: bypass blocker resistance and block immediately.
            let max = state.snapshot.max_goal_rounds;
            if max > 0 && state.snapshot.rounds_started >= max {
                harness_log::info(
                    "harness-goals",
                    format!("goal {goal_id} reached max_goal_rounds ({max}); blocking"),
                );
                let rev = state.snapshot.revision;
                state.transition(
                    GoalChangeOperation::Block,
                    None,
                    Some(("round-limit".to_string(), format!("reached max_goal_rounds ({max})"))),
                    true,
                    rev,
                )?;
                return Ok(RunResult { should_drive_turn: false, continuation: None, drive_rounds: state.snapshot.rounds_started });
            }

            // (3) Count the round (CAS on the current revision) before asking the model.
            let rev = state.snapshot.revision;
            // The goal's very first round is unconditional: there is no work to review
            // yet, so the monitor is not consulted (see the method doc). Capture the
            // pre-increment count — `advance_round` moves it past zero below.
            let first_round = state.snapshot.rounds_started == 0;
            state.advance_round(rev)?;
            let round = state.snapshot.rounds_started;
            let snapshot_for_decider = state.snapshot.clone();
            state.set_drive_in_progress(true);
            drop(state);
            drop(guard);

            // (4) The first round drives directly; every later round asks the model
            //     (no lock held).
            let decision = if first_round {
                harness_log::info(
                    "harness-goals",
                    format!("goal {goal_id} first round: driving the agent without consulting the monitor"),
                );
                GoalDecision { kind: GoalDecisionKind::Continue, revision: snapshot_for_decider.revision }
            } else {
                let raw = self.decider.complete_decision(&snapshot_for_decider, conversation_summary, latest_turn)?;

                // (5) Parse; a non-conforming response is treated as Error (no state change).
                match parse_decision(&raw) {
                    Ok(d) => d,
                    Err(e) => {
                        harness_log::warn("harness-goals", format!("goal decision parse failed: {e}; leaving goal untouched"));
                        let guard = self
                            .system
                            .lock_goal(goal_id)
                            .expect("goal still exists after a failed decision parse");
                        let mut state = guard.state();
                        state.set_drive_in_progress(false);
                        return Ok(RunResult { should_drive_turn: false, continuation: None, drive_rounds: state.snapshot.rounds_started });
                    }
                }
            };

            // (6) Apply the verdict (CAS against the post-round revision).
            let guard = self
                .system
                .lock_goal(goal_id)
                .expect("goal still exists after the decider responded");
            let mut state = guard.state();
            let target_revision = state.snapshot.revision;
            // The objective monitor may *ask for verification*, but it never closes a
            // goal: only the agent does, by calling `update_goal` after checking the
            // workspace. A monitor verdict of "complete" therefore becomes a review
            // round (bounded), and an agent that keeps ignoring it blocks the goal as
            // unverified rather than reporting a completion nobody confirmed.
            let monitor_complete = matches!(decision.kind, GoalDecisionKind::Complete { .. });
            let mut review = false;
            let mut unverified = None;
            if monitor_complete {
                if state.review_rounds < MAX_REVIEW_ROUNDS {
                    state.review_rounds += 1;
                    state.activated = true; // stay drivable for the review round
                    review = true;
                } else {
                    let reason = match &decision.kind {
                        GoalDecisionKind::Complete { reason } => reason.clone(),
                        _ => String::new(),
                    };
                    unverified = Some(reason);
                }
            } else {
                apply_decision(&mut state, decision, target_revision)?;
            }
            state.set_drive_in_progress(false);
            drop(state);
            drop(guard);

            if let Some(reason) = unverified {
                let guard = self.system.lock_goal(goal_id).expect("goal still exists");
                let mut state = guard.state();
                let revision = state.snapshot.revision;
                let detail = if reason.trim().is_empty() {
                    "the agent did not confirm the objective against the workspace".to_string()
                } else {
                    format!("the agent did not confirm the objective against the workspace (monitor: {reason})")
                };
                harness_log::warn(
                    "harness-goals",
                    format!("goal {goal_id} judged done {MAX_REVIEW_ROUNDS}x but never verified by the agent; blocking as unverified"),
                );
                state.transition(
                    GoalChangeOperation::Block,
                    None,
                    Some(("unverified".to_string(), detail)),
                    true,
                    revision,
                )?;
                return Ok(RunResult { should_drive_turn: false, continuation: None, drive_rounds: state.snapshot.rounds_started });
            }

            // (7) Continuation when the goal continues — either the ordinary work prompt
            //     or the review prompt the monitor asked for.
            let guard = self.system.lock_goal(goal_id).expect("goal still exists");
            let state = guard.state();
            let continuation = if state.snapshot.phase == harness_surface::GoalPhase::Active && state.activated {
                let text = if review {
                    review_continuation_prompt(&state.snapshot, round)
                } else {
                    continuation_prompt(&state.snapshot, round)
                };
                Some(Continuation {
                    text,
                    goal_id: goal_id.to_string(),
                    revision: state.snapshot.revision,
                    round,
                    turn,
                    step,
                })
            } else {
                None
            };

            return Ok(RunResult {
                should_drive_turn: continuation.is_some(),
                continuation,
                drive_rounds: state.snapshot.rounds_started,
            });
        }
    }

    /// The goal system backing this driver (shared with the engine and tools).
    pub fn system(&self) -> &GoalSystem {
        &self.system
    }
}

fn apply_decision(state: &mut crate::state::GoalState, decision: GoalDecision, target_revision: u32) -> Result<(), DriverError> {
    match decision.kind {
        GoalDecisionKind::Continue => {
            // Keep Active, re-arm in memory (nothing to persist — the round was already
            // counted by advance_round).
            state.activated = true;
        }
        GoalDecisionKind::Complete { .. } => {
            state.transition(GoalChangeOperation::Complete, None, None, false, target_revision)?;
        }
        GoalDecisionKind::Block { reason } => {
            state.transition(GoalChangeOperation::Block, None, Some(reason.pair()), false, target_revision)?;
        }
        GoalDecisionKind::Pause { .. } => {
            // Pause belongs to the goal's creator. The monitor is agent-side, so it may
            // pause a goal the agent created; on a user-created goal it is ignored (the
            // goal stays Active and the work continues), because only the user manages a
            // goal they own.
            if state.snapshot.origin == GoalOrigin::Agent {
                state.transition(GoalChangeOperation::Pause, None, None, false, target_revision)?;
            } else {
                harness_log::warn(
                    "harness-goals",
                    "objective monitor requested a pause on a user-created goal; ignoring it (only the user manages that goal)",
                );
            }
        }
        GoalDecisionKind::Edit { objective } => {
            // Editing the objective is likewise the creator's call.
            if state.snapshot.origin == GoalOrigin::Agent {
                state.transition(GoalChangeOperation::Edit, Some(objective), None, false, target_revision)?;
            } else {
                harness_log::warn(
                    "harness-goals",
                    "objective monitor requested an edit on a user-created goal; ignoring it (only the user manages that goal)",
                );
            }
        }
        GoalDecisionKind::Clear => {
            // Removing the goal is the creator's call too.
            if state.snapshot.origin == GoalOrigin::Agent {
                state.transition(GoalChangeOperation::Clear, None, None, false, target_revision)?;
            } else {
                harness_log::warn(
                    "harness-goals",
                    "objective monitor requested a clear on a user-created goal; ignoring it (only the user manages that goal)",
                );
            }
        }
        GoalDecisionKind::Error => {
            // No state change.
        }
    }
    Ok(())
}

/// The fixed system prompt the driver sends with every decision call.
const GOAL_DECISION_SYSTEM_PROMPT: &str = "\
You are the objective-monitor for an autonomous agent. Given the agent's current goal \
snapshot, a summary of the conversation so far, and the latest user turn, decide whether \
the agent still has work to do on the objective. Judge ONLY against the objective: the \
conversation is context, not proof — an agent saying it is done is not evidence, and \
neither is work it did before this goal existed. If you cannot confirm from the \
conversation that the objective's deliverable exists, answer \"continue\". \
\"complete\" does not close the goal: it asks the agent to verify the objective against \
the workspace and close it itself. A goal the USER created is the user's to manage: for \
it you may only answer \"continue\", \"complete\" or \"block\" — never \"pause\", \"edit\" \
or \"clear\". Those management answers apply only to a goal the agent created (ORIGIN: \
agent). Respond ONLY with the JSON object described below and nothing else.";

/// Build the decision request (`system` + `user`) from a goal snapshot, a conversation
/// summary, and the latest user turn. Returns the messages the decider consumes.
pub fn build_request(goal: &GoalSnapshot, conversation_summary: &str, latest_turn: &str) -> Vec<Message> {
    let system = Message::system(GOAL_DECISION_SYSTEM_PROMPT);
    let user = Message::user(format!(
        "GOAL ID: {}\nPHASE: {:?}\nORIGIN: {:?}\nOBJECTIVE: {}\nMAX ROUNDS: {}\nROUND STARTED: {}\n\nCONVERSATION SUMMARY:\n{}\n\nLATEST USER TURN:\n{}\n\n\
        Decide whether the OBJECTIVE still needs work. Respond with a JSON object: \
        {{\"decision\":\"continue\"|\"complete\"|\"block\"|\"pause\"|\"edit\"|\"clear\"|\"error\",\"reason\":\"...\",\"objective\":\"...\" (edit only)}}. \
        Use \"continue\" unless the conversation itself shows the objective's deliverable \
        done; \"complete\" only asks the agent to verify and close it. \
        Pause/edit/clear apply only to a goal with ORIGIN: Agent; a User goal ignores them.",
        goal.goal_id,
        goal.phase,
        goal.origin,
        goal.objective,
        goal.max_goal_rounds,
        goal.rounds_started,
        summary_or_none(conversation_summary),
        summary_or_none(latest_turn),
    ));
    vec![system, user]
}

/// The continuation prompt injected as the next turn's first user message.
///
/// It is deliberately explicit: the objective is the *only* thing the agent is asked to
/// work on for this round, it must be verified against the workspace rather than
/// assumed from the earlier conversation, and the goal is closed by the agent calling
/// `update_goal` — never by the objective monitor.
pub fn continuation_prompt(goal: &GoalSnapshot, round: u64) -> String {
    format!(
        "[GOAL CONTINUE] goal {} (rev {}, round {})\n\
         OBJECTIVE: {}\n\n\
         Work on the OBJECTIVE now. It is independent of the earlier conversation, so \
         establish the current state before assuming anything:\n\
         1. Inspect the workspace (list the relevant files, read what the objective \
         refers to) and work out what is still missing.\n\
         2. Do the missing work with your tools (files, commands).\n\
         3. Verify the result against the workspace itself.\n\
         4. When — and only when — the objective is genuinely satisfied, call \
         `update_goal` with action \"complete\" and a short reason. If you cannot make \
         progress, call `update_goal` with action \"block\".\n\
         Never report the objective as complete without having checked the workspace \
         and called `update_goal`.",
        goal.goal_id, goal.revision, round, goal.objective
    )
}

/// The prompt injected when the objective monitor judged the goal done: the agent is
/// asked to *verify* that against the workspace and close the goal itself.
pub fn review_continuation_prompt(goal: &GoalSnapshot, round: u64) -> String {
    format!(
        "[GOAL REVIEW] goal {} (rev {}, round {})\n\
         OBJECTIVE: {}\n\n\
         The objective has NOT been verified yet, and the conversation alone is not \
         evidence. Before anything else:\n\
         1. Inspect the workspace — list the files and read what the objective refers \
         to — and check that its deliverable exists and is complete.\n\
         2. If anything is missing, do that work now with your tools.\n\
         3. Then call `update_goal` with action \"complete\" and a short reason, or with \
         action \"block\" if the objective cannot be satisfied.\n\
         Do not answer that the goal is complete without having called `update_goal`.",
        goal.goal_id, goal.revision, round, goal.objective
    )
}

fn summary_or_none(text: &str) -> String {
    if text.trim().is_empty() {
        "(none)".to_string()
    } else {
        text.to_string()
    }
}

/// The on-the-wire decision response the decider returns, parsed by [`parse_decision`].
#[derive(Debug, Deserialize)]
struct DecisionResponse {
    #[serde(rename = "decision")]
    kind: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    revision: Option<u32>,
}

use serde::Deserialize;

/// Parse a raw decision response into a [`GoalDecision`].
///
/// Models rarely answer with bare JSON — they wrap it in a fenced code block or add a
/// sentence around it — so the reply is scanned for its outermost JSON object first
/// ([`extract_json_object`]). A response with no object at all is a parse error, and
/// the round leaves the goal untouched.
pub fn parse_decision(raw: &str) -> Result<GoalDecision, DriverError> {
    let json = extract_json_object(raw)
        .ok_or_else(|| DriverError::Parse("no JSON object in the decision response".to_string()))?;
    let resp: DecisionResponse = serde_json::from_str(&json).map_err(|e| DriverError::Parse(format!("invalid decision JSON: {e}")))?;
    let kind = match resp.kind.as_str() {
        "continue" => GoalDecisionKind::Continue,
        "complete" => GoalDecisionKind::Complete { reason: resp.reason.unwrap_or_default() },
        "block" => {
            let reason = resp.reason.ok_or_else(|| DriverError::Parse("block decision requires a 'reason'".into()))?;
            let (code, message) = split_code_message(&reason);
            GoalDecisionKind::Block { reason: BlockReason { code, message } }
        }
        "pause" => GoalDecisionKind::Pause { reason: resp.reason },
        "edit" => {
            let objective = resp.objective.ok_or_else(|| DriverError::Parse("edit decision requires an 'objective'".into()))?;
            GoalDecisionKind::Edit { objective }
        }
        "clear" => GoalDecisionKind::Clear,
        "error" => GoalDecisionKind::Error,
        other => return Err(DriverError::Parse(format!("unknown decision '{other}'"))),
    };
    Ok(GoalDecision { kind, revision: resp.revision.unwrap_or(0) })
}

/// Extract the outermost `{ … }` object from a model reply.
///
/// Handles the shapes models actually produce: a fenced ```` ```json ```` block, a
/// sentence before the object, or trailing commentary after it. The scan is
/// string-aware, so a `}` inside a quoted reason does not end the object early.
fn extract_json_object(raw: &str) -> Option<String> {
    let start = raw.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in raw[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(raw[start..start + offset + ch.len_utf8()].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a model-provided reason into `(code, message)`: the text before the first `:`
/// is the code, the rest the message; if there is no `:`, the whole string is the
/// message and the code defaults to `blocked`.
fn split_code_message(reason: &str) -> (String, String) {
    match reason.split_once(':') {
        Some((code, message)) => (code.trim().to_string(), message.trim().to_string()),
        None => ("blocked".to_string(), reason.trim().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::GoalState;
    use crate::system::GoalSystem;

    /// A scripted decider returning a fixed JSON payload, recording the last inputs.
    struct Scripted {
        payload: String,
    }

    impl Scripted {
        fn new(payload: impl Into<String>) -> Self {
            Scripted { payload: payload.into() }
        }
    }

    impl GoalDecider for Scripted {
        fn complete_decision(&self, _goal: &GoalSnapshot, _summary: &str, _latest_turn: &str) -> Result<String, DriverError> {
            Ok(self.payload.clone())
        }
    }

    fn goal_at_max(max_rounds: u64) -> (GoalSystem, String) {
        // A created goal is Armed (see `GoalState::create`), so it drives without resume.
        let system = GoalSystem::new();
        let snapshot = system.create("do a thing", max_rounds).unwrap().0;
        (system, snapshot.goal_id)
    }

    /// A **user-created** Active goal (origin User), armed by a `resume`.
    fn user_goal_at_max(max_rounds: u64) -> (GoalSystem, String) {
        let system = GoalSystem::new();
        let snapshot = system.create_paused("do a thing", max_rounds).unwrap().0;
        system
            .set_goal(crate::system::GoalCommand::Resume { goal_id: snapshot.goal_id.clone(), revision: snapshot.revision })
            .expect("resume the goal");
        (system, snapshot.goal_id)
    }

    #[test]
    fn continue_drives_and_injects_attribution() {
        let (system, goal_id) = goal_at_max(10);
        let driver = GoalDriver::new(system, Scripted::new(r#"{"decision":"continue"}"#));
        let result = driver.run_round(&goal_id, 1, 0, "", "user turn").unwrap();
        assert!(result.should_drive_turn);
        let cont = result.continuation.expect("a continuation on continue");
        assert_eq!(cont.goal_id, goal_id);
        assert_eq!(cont.revision, 1);
        assert_eq!(cont.round, 1);
        // Continuation attribution: "goal <id> (rev N) round R: <objective>".
        assert!(cont.text.contains(&format!("goal {goal_id}")));
        assert!(cont.text.contains("do a thing"));
    }

    #[test]
    fn the_first_round_drives_without_consulting_the_monitor() {
        // Regression: the goal's first round must start the agent immediately. It used
        // to ask the objective monitor first, putting a whole extra model round-trip
        // (seconds, with a real model) between "a goal becomes drivable" and the agent's
        // first turn — for a user-added goal and for the next queued goal after one
        // completes. The monitor is consulted from the second round on.
        struct Counting {
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl GoalDecider for Counting {
            fn complete_decision(&self, _goal: &GoalSnapshot, _summary: &str, _latest: &str) -> Result<String, DriverError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(r#"{"decision":"continue"}"#.to_string())
            }
        }

        let (system, goal_id) = goal_at_max(10);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let driver = GoalDriver::new(system, Counting { calls: calls.clone() });

        let first = driver.run_round(&goal_id, 1, 0, "", "turn").unwrap();
        assert!(first.should_drive_turn, "the first round drives the agent");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no monitor call on the first round");
        assert!(first.continuation.expect("a continuation").text.starts_with("[GOAL CONTINUE]"));

        let second = driver.run_round(&goal_id, 2, 0, "", "turn").unwrap();
        assert!(second.should_drive_turn);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the monitor is consulted from the second round");
    }

    #[test]
    fn a_monitor_complete_asks_for_a_review_instead_of_closing_the_goal() {
        // The monitor never closes a goal: only the agent does, by calling `update_goal`
        // after checking the workspace. A "complete" verdict buys a review round. The
        // goal's first round is unconditional, so the monitor's verdict lands on the
        // second round here.
        let (system, goal_id) = goal_at_max(10);
        let driver = GoalDriver::new(system, Scripted::new(r#"{"decision":"complete","reason":"done"}"#));
        // Round 1: the agent is put to work without a monitor call.
        let first = driver.run_round(&goal_id, 1, 0, "", "turn").unwrap();
        assert!(first.should_drive_turn);
        assert!(first.continuation.expect("a work continuation").text.starts_with("[GOAL CONTINUE]"));
        // Round 2: the monitor's "complete" buys a review instead of closing the goal.
        let result = driver.run_round(&goal_id, 2, 0, "", "turn").unwrap();
        assert!(result.should_drive_turn, "the review round is driven");
        let cont = result.continuation.expect("a review continuation");
        assert!(cont.text.starts_with("[GOAL REVIEW]"), "{}", cont.text);
        assert!(cont.text.contains("update_goal"), "{}", cont.text);
        // The goal is still Active — nothing was completed behind the agent's back.
        let snap = driver.system().get(&goal_id).unwrap();
        assert_eq!(snap.phase, harness_surface::GoalPhase::Active);
    }

    #[test]
    fn a_monitor_that_keeps_insisting_blocks_an_unverified_goal() {
        // The first round drives directly; then two reviews, then the monitor's third
        // "complete" cannot be honored: the goal blocks as unverified rather than
        // reporting a completion nobody confirmed.
        let (system, goal_id) = goal_at_max(0);
        let driver = GoalDriver::new(system, Scripted::new(r#"{"decision":"complete","reason":"looks done"}"#));
        let first = driver.run_round(&goal_id, 1, 0, "", "turn").unwrap();
        assert!(first.should_drive_turn, "the unconditional first round drives");
        for round in 2..=(MAX_REVIEW_ROUNDS as u64 + 2) {
            let result = driver.run_round(&goal_id, round, 0, "", "turn").unwrap();
            if round <= MAX_REVIEW_ROUNDS as u64 + 1 {
                assert!(result.should_drive_turn, "review round {round} drives");
                assert_eq!(driver.system().get(&goal_id).unwrap().phase, harness_surface::GoalPhase::Active);
            } else {
                assert!(!result.should_drive_turn, "the last one stops");
                assert!(result.continuation.is_none());
            }
        }
        let snap = driver.system().get(&goal_id).unwrap();
        assert_eq!(snap.phase, harness_surface::GoalPhase::Blocked);
        let blocker = snap.blocker.as_ref().expect("a blocker reason");
        assert_eq!(blocker.0, "unverified");
        assert!(blocker.1.contains("did not confirm"), "{}", blocker.1);
    }

    #[test]
    fn the_monitor_pauses_only_a_goal_the_agent_created() {
        // Pause belongs to the goal's creator. The objective monitor is agent-side, so it
        // may pause a goal the agent created; on a user-created goal the verdict is
        // ignored and the work continues (only the user manages their own goal).
        let (agent_system, agent_goal) = goal_at_max(10);
        let driver = GoalDriver::new(agent_system, Scripted::new(r#"{"decision":"pause","reason":"take a break"}"#));
        // The first round is unconditional; the monitor's pause lands on the second.
        assert!(driver.run_round(&agent_goal, 1, 0, "", "turn").unwrap().should_drive_turn);
        let result = driver.run_round(&agent_goal, 2, 0, "", "turn").unwrap();
        assert_eq!(
            driver.system().get(&agent_goal).unwrap().phase,
            harness_surface::GoalPhase::Paused,
            "the agent may pause a goal it created",
        );
        assert!(!result.should_drive_turn, "a paused goal stops driving");

        let (user_system, user_goal) = user_goal_at_max(10);
        let driver = GoalDriver::new(user_system, Scripted::new(r#"{"decision":"pause","reason":"take a break"}"#));
        assert!(driver.run_round(&user_goal, 1, 0, "", "turn").unwrap().should_drive_turn);
        let result = driver.run_round(&user_goal, 2, 0, "", "turn").unwrap();
        assert_eq!(
            driver.system().get(&user_goal).unwrap().phase,
            harness_surface::GoalPhase::Active,
            "a user-created goal is never paused by the monitor",
        );
        assert!(result.should_drive_turn, "the user's goal keeps being worked");
        assert!(result.continuation.is_some(), "the work continuation is still injected");
    }

    #[test]
    fn rounds_are_bounded_by_max_goal_rounds() {
        let (system, goal_id) = goal_at_max(2);
        let driver = GoalDriver::new(system, Scripted::new(r#"{"decision":"continue"}"#));
        // Round 1 and 2 continue and count.
        let r1 = driver.run_round(&goal_id, 1, 0, "", "t1").unwrap();
        assert_eq!(r1.drive_rounds, 1);
        assert!(r1.should_drive_turn);
        let r2 = driver.run_round(&goal_id, 2, 0, "", "t2").unwrap();
        assert_eq!(r2.drive_rounds, 2);
        assert!(r2.should_drive_turn);
        // Round 3 exceeds the cap: the goal blocks (round-limit) and stops driving.
        let r3 = driver.run_round(&goal_id, 3, 0, "", "t3").unwrap();
        assert!(!r3.should_drive_turn);
        assert!(r3.continuation.is_none());
        let snap = driver.system().get(&goal_id).unwrap();
        assert_eq!(snap.phase, harness_surface::GoalPhase::Blocked);
        assert_eq!(snap.blocker.as_ref().unwrap().0.as_str(), "round-limit");
    }

    #[test]
    fn malformed_decision_leaves_goal_untouched_and_stops() {
        let (system, goal_id) = goal_at_max(10);
        let driver = GoalDriver::new(system, Scripted::new("not json at all"));
        // The first round is unconditional, so the malformed verdict lands on the
        // second — where it must leave the goal untouched and drive no turn.
        let first = driver.run_round(&goal_id, 1, 0, "", "turn").unwrap();
        assert!(first.should_drive_turn, "the first round drives without the monitor");
        let result = driver.run_round(&goal_id, 2, 0, "", "turn").unwrap();
        assert!(!result.should_drive_turn);
        assert!(result.continuation.is_none());
        // Goal is unchanged (still Active, still armed).
        assert_eq!(driver.system().get(&goal_id).unwrap().phase, harness_surface::GoalPhase::Active);
    }

    #[test]
    fn paused_goal_does_not_drive() {
        let (system, goal_id) = goal_at_max(10);
        system.pause(&goal_id, 1).unwrap();
        let driver = GoalDriver::new(system, Scripted::new(r#"{"decision":"continue"}"#));
        let result = driver.run_round(&goal_id, 1, 0, "", "turn").unwrap();
        assert!(!result.should_drive_turn);
        assert!(result.continuation.is_none());
    }

    #[test]
    fn parse_round_trips_decisions() {
        let d = parse_decision(r#"{"decision":"block","reason":"ambiguous_task: unclear what to do"}"#).unwrap();
        match d.kind {
            GoalDecisionKind::Block { reason } => {
                assert_eq!(reason.code, "ambiguous_task");
                assert_eq!(reason.message, "unclear what to do");
            }
            _ => panic!("expected block"),
        }
        let d = parse_decision(r#"{"decision":"edit","objective":"a new goal"}"#).unwrap();
        match d.kind {
            GoalDecisionKind::Edit { objective } => assert_eq!(objective, "a new goal"),
            _ => panic!("expected edit"),
        }
        let d = parse_decision(r#"{"decision":"pause"}"#).unwrap();
        match d.kind {
            GoalDecisionKind::Pause { reason } => assert!(reason.is_none()),
            _ => panic!("expected pause"),
        }
        let d = parse_decision(r#"{"decision":"clear"}"#).unwrap();
        match d.kind {
            GoalDecisionKind::Clear => {}
            _ => panic!("expected clear"),
        }
        assert!(parse_decision("garbage").is_err());
    }

    #[test]
    fn parse_decision_tolerates_fences_and_surrounding_prose() {
        // Models wrap their JSON in a fenced block or add a sentence around it; both
        // must still yield the verdict, or an active goal is silently abandoned.
        let fenced = "```json\n{\"decision\":\"complete\",\"reason\":\"done\"}\n```";
        assert_eq!(parse_decision(fenced).unwrap().kind, GoalDecisionKind::Complete { reason: "done".into() });

        let chatty = "Sure — here is my decision:\n{\"decision\":\"continue\"}\nLet me know if you need more.";
        assert_eq!(parse_decision(chatty).unwrap().kind, GoalDecisionKind::Continue);

        // A `}` inside the reason string does not end the object early.
        let nested = r#"{"decision":"block","reason":"blocked: the parser saw a } brace"}"#;
        assert_eq!(
            parse_decision(nested).unwrap().kind,
            GoalDecisionKind::Block {
                reason: BlockReason { code: "blocked".into(), message: "the parser saw a } brace".into() }
            }
        );
    }

    #[test]
    fn continuation_prompt_text_shape() {
        let state = GoalState::create("g1".to_string(), "the objective".to_string(), 5, GoalOrigin::Agent, 0);
        let snap = state.snapshot.clone();
        let text = continuation_prompt(&snap, 3);
        // The header still attributes the prompt to the goal and its round…
        assert!(text.starts_with("[GOAL CONTINUE] goal g1 (rev 1, round 3)"), "{text}");
        assert!(text.contains("OBJECTIVE: the objective"), "{text}");
        // …and it tells the agent how to actually satisfy it: verify the workspace,
        // never assume from the conversation, and close the goal with the tool.
        assert!(text.contains("independent of the earlier conversation"), "{text}");
        assert!(text.contains("Inspect the workspace"), "{text}");
        assert!(text.contains("update_goal"), "{text}");
        assert!(text.contains("complete"), "{text}");
    }

    #[test]
    fn review_prompt_requires_workspace_evidence_and_the_tool() {
        let state = GoalState::create("g2".to_string(), "document the app".to_string(), 0, GoalOrigin::Agent, 0);
        let text = review_continuation_prompt(&state.snapshot, 2);
        assert!(text.starts_with("[GOAL REVIEW] goal g2 (rev 1, round 2)"), "{text}");
        assert!(text.contains("OBJECTIVE: document the app"), "{text}");
        assert!(text.contains("NOT been verified"), "{text}");
        assert!(text.contains("Inspect the workspace"), "{text}");
        assert!(text.contains("update_goal"), "{text}");
        assert!(text.contains("without having called `update_goal`"), "{text}");
    }

    #[test]
    fn driver_error_propagates_goal_error() {
        let err = DriverError::from(GoalError::Conflict { expected: 1, got: 2 });
        match err {
            DriverError::Goal(GoalError::Conflict { expected, got }) => {
                assert_eq!(expected, 1);
                assert_eq!(got, 2);
            }
            _ => panic!("expected Goal(Conflict)"),
        }
    }
}
