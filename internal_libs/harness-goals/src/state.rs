//! The goal state machine.
//!
//! A [`GoalState`] is a durable [`GoalSnapshot`] (the piece persisted to the event log
//! as a `GoalChange`) plus in-memory runtime fields: [`GoalState::activated`] (the only
//! thing *never* serialized — see the crate-level Invariant #5), a `drive_in_progress`
//! flag, and the [`BlockerResistance`] counters (Invariant #4).
//!
//! Every mutation funnels through [`GoalState::transition`], which runs a compare-and-set
//! on the revision and bumps it on success — the single choke point shared by the driver
//! path and the model-tool path, so they can never disagree about what a goal may become.

use serde::{Deserialize, Serialize};
use chrono::Utc;
use harness_surface::{GoalChangeOperation, GoalChangePayload, GoalOrigin, GoalPhase};

use crate::errors::GoalError;
use crate::BLOCKED_AFTER_CONSECUTIVE_ROUNDS;

/// The durable, event-persisted snapshot of a goal. Matches [`GoalChangePayload`] field
/// for field so it can be copied into the event by value (see crate Invariant #1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalSnapshot {
    /// The goal identifier (UUID string).
    pub goal_id: String,
    /// The revision bumped on every lifecycle mutation (`clear` is the exception).
    pub revision: u32,
    /// The natural-language objective.
    pub objective: String,
    /// The durable lifecycle phase.
    pub phase: GoalPhase,
    /// Who created the goal (the agent's authority basis).
    pub origin: GoalOrigin,
    /// The blocker `(code, message)`, when `phase == Blocked`.
    pub blocker: Option<(String, String)>,
    /// The maximum number of autonomous rounds allowed (`0` = unlimited).
    pub max_goal_rounds: u64,
    /// Rounds already started for this goal.
    pub rounds_started: u64,
    /// The Unix-epoch-millis timestamp of the last write.
    pub updated: i64,
}

impl GoalSnapshot {
    /// Copy the snapshot's fields into a self-contained [`GoalChangePayload`] for the
    /// event log. `harness-surface` carries this by value — it must not hold a
    /// `harness-goals` type (that would reintroduce the surface ← goals cycle).
    pub fn to_payload(&self) -> GoalChangePayload {
        GoalChangePayload {
            goal_id: self.goal_id.clone(),
            revision: self.revision,
            objective: self.objective.clone(),
            phase: self.phase,
            origin: self.origin,
            blocker: self.blocker.clone(),
            max_goal_rounds: self.max_goal_rounds,
            rounds_started: self.rounds_started,
            updated: self.updated,
        }
    }

    /// Rebuild a snapshot from a persisted [`GoalChangePayload`]. Used by `restore`.
    pub fn from_payload(payload: &GoalChangePayload) -> Self {
        GoalSnapshot {
            goal_id: payload.goal_id.clone(),
            revision: payload.revision,
            objective: payload.objective.clone(),
            phase: payload.phase,
            origin: payload.origin,
            blocker: payload.blocker.clone(),
            max_goal_rounds: payload.max_goal_rounds,
            rounds_started: payload.rounds_started,
            updated: payload.updated,
        }
    }
}

/// The in-memory blocker-resistance state (Invariant #4). Not persisted: after a
/// restart the counters reset to zero, which is safe (a reloaded goal loads Disarmed
/// and never drives until an explicit resume).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockerResistance {
    /// The most recent blocker reason `(code, message)`.
    pub last_blocker: Option<(String, String)>,
    /// How many rounds in a row the identical blocker has been requested.
    pub consecutive_rounds: u64,
}

/// The full in-memory goal state the registry owns.
#[derive(Debug, Clone)]
pub struct GoalState {
    /// The durable snapshot.
    pub snapshot: GoalSnapshot,
    /// Epoch-ms time the goal was created (runtime only; not persisted in the event).
    pub created: i64,
    /// Whether this process is permitted to keep driving the goal (never serialized).
    pub activated: bool,
    /// Set by the driver while a round is in flight (an `edit` is rejected while true).
    pub drive_in_progress: bool,
    /// Blocker-resistance counters (Invariant #4).
    pub blocker: BlockerResistance,
    /// How many verification rounds the driver has asked for after the objective
    /// monitor judged the goal done (runtime only, like `activated`). The monitor may
    /// *ask for verification*, never complete the goal itself — the agent closes it by
    /// calling `update_goal` — so this bounds that exchange.
    pub review_rounds: u32,
}

impl GoalState {
    /// Build a brand-new Active goal. A freshly created goal is a live, human-originated
    /// objective, so it starts Armed (`activated = true`) and drivable. Goals that are
    /// *restored* from a prior log load Disarmed (see [`GoalSystem::restore`]) so boot can
    /// never re-launch a runaway loop without an explicit `resume`.
    ///
    /// `origin` records who created the goal and is the basis of the agent's authority
    /// over it (see [`GoalOrigin`]): the agent may pause/resume only a goal it created.
    pub fn create(goal_id: impl Into<String>, objective: impl Into<String>, max_goal_rounds: u64, origin: GoalOrigin, now: i64) -> Self {
        GoalState {
            snapshot: GoalSnapshot {
                goal_id: goal_id.into(),
                revision: 1,
                objective: objective.into(),
                phase: GoalPhase::Active,
                origin,
                blocker: None,
                max_goal_rounds,
                rounds_started: 0,
                updated: now,
            },
            created: now,
            activated: true,
            drive_in_progress: false,
            blocker: BlockerResistance::default(),
            review_rounds: 0,
        }
    }

    /// Force this goal Disarmed (`activated = false`) and make its phase say so.
    ///
    /// Used when restoring a goal from a prior log so a restart cannot auto-drive it. An
    /// Active goal that nothing is permitted to drive *is* a **Paused** goal to every
    /// reader — the panel, the driver, the API: leaving the phase Active showed the
    /// operator an "Active" badge with nothing running and offered only a Pause that did
    /// nothing, when what the goal needs is the explicit `resume` that re-arms it. A
    /// Complete or Blocked snapshot keeps its phase.
    pub fn disarm(&mut self) {
        self.activated = false;
        if self.snapshot.phase == GoalPhase::Active {
            self.snapshot.phase = GoalPhase::Paused;
        }
    }

    /// The read-only [`GoalView`] the frontend renders (snapshot + the runtime
    /// `activated` flag and `created` time).
    pub fn view(&self) -> GoalView {
        GoalView {
            goal_id: self.snapshot.goal_id.clone(),
            revision: self.snapshot.revision,
            objective: self.snapshot.objective.clone(),
            phase: self.snapshot.phase,
            origin: self.snapshot.origin,
            blocker: self.snapshot.blocker.clone(),
            max_goal_rounds: self.snapshot.max_goal_rounds,
            rounds_started: self.snapshot.rounds_started,
            updated: self.snapshot.updated,
            created: self.created,
            activated: self.activated,
        }
    }

    /// Whether the driver may autonomously drive this goal this round: it must be
    /// Active, armed, and not already in flight.
    pub fn can_drive(&self) -> bool {
        self.activated && self.snapshot.phase == GoalPhase::Active && !self.drive_in_progress
    }

    /// The single choke point for every mutation. Runs a compare-and-set on
    /// `expected_revision`; on success bumps `revision` (except `clear`, which is a
    /// soft-delete that does not bump, per spec §3.3) and updates `updated`.
    ///
    /// `block_force` bypasses blocker resistance and is used only by the driver's hard
    /// round-limit fence (`round-limit` code); a model `block` always passes `false`.
    pub fn transition(
        &mut self,
        operation: GoalChangeOperation,
        new_objective: Option<String>,
        new_blocker: Option<(String, String)>,
        block_force: bool,
        expected_revision: u32,
    ) -> Result<GoalSnapshot, GoalError> {
        if self.snapshot.revision != expected_revision {
            return Err(GoalError::Conflict { expected: expected_revision, got: self.snapshot.revision });
        }
        let now = Utc::now().timestamp_millis();
        let from = self.snapshot.phase;
        let result = match operation {
            // `create` constructs a fresh state; it is not a transition on an existing one.
            GoalChangeOperation::Create => Err(GoalError::InvalidTransition { from, to: GoalPhase::Active }),
            GoalChangeOperation::Edit => self.edit(new_objective, now),
            GoalChangeOperation::Pause => {
                if from != GoalPhase::Active {
                    Err(GoalError::InvalidTransition { from, to: GoalPhase::Paused })
                } else {
                    self.set_phase(GoalPhase::Paused, None, false, now)
                }
            }
            GoalChangeOperation::Resume => self.resume(now),
            GoalChangeOperation::Complete => self.set_phase(GoalPhase::Complete, None, false, now),
            GoalChangeOperation::Block => self.block(new_blocker, block_force, now),
            // Soft delete: mark Complete without bumping revision (spec §3.3).
            GoalChangeOperation::Clear => self.clear(now),
        };
        result.map(|()| self.snapshot.clone())
    }

    /// Rewrite the objective of an **unfinished** goal.
    ///
    /// Active, Paused or Blocked: the operator's edit is how they fix a goal they paused (or one
    /// that blocked on something the wording caused), and resuming it first to make it editable
    /// would start the agent on the very text they are trying to change. A Complete goal is gone
    /// from every view, so there is nothing left to rewrite; a goal a round is driving is refused
    /// because the round read this objective to build its work.
    fn edit(&mut self, new_objective: Option<String>, now: i64) -> Result<(), GoalError> {
        let goal_id = self.snapshot.goal_id.clone();
        if self.drive_in_progress {
            return Err(GoalError::DriveInProgress { goal_id });
        }
        if self.snapshot.phase == GoalPhase::Complete {
            return Err(GoalError::InvalidTransition { from: self.snapshot.phase, to: GoalPhase::Active });
        }
        let objective = new_objective.ok_or_else(|| GoalError::InvalidBlocker { reason: "edit requires an objective".into() })?;
        self.snapshot.objective = objective;
        self.snapshot.revision += 1;
        self.snapshot.updated = now;
        Ok(())
    }

    fn resume(&mut self, now: i64) -> Result<(), GoalError> {
        // `resume` revives any state back to Active and re-arms in memory.
        self.snapshot.phase = GoalPhase::Active;
        self.snapshot.revision += 1;
        self.snapshot.updated = now;
        // A fresh Active lifecycle clears any stale blocker-resistance state.
        self.blocker = BlockerResistance::default();
        self.activated = true;
        Ok(())
    }

    fn set_phase(&mut self, to: GoalPhase, blocker: Option<(String, String)>, _disarm: bool, now: i64) -> Result<(), GoalError> {
        self.snapshot.phase = to;
        self.snapshot.blocker = blocker;
        self.snapshot.revision += 1;
        self.snapshot.updated = now;
        // A terminal-ish transition disarms: only an explicit resume re-arms.
        self.activated = false;
        Ok(())
    }

    fn clear(&mut self, now: i64) -> Result<(), GoalError> {
        // Soft delete: mark Complete WITHOUT bumping revision (spec §3.3).
        self.snapshot.phase = GoalPhase::Complete;
        self.snapshot.blocker = None;
        self.snapshot.updated = now;
        self.activated = false;
        self.blocker = BlockerResistance::default();
        Ok(())
    }

    fn block(&mut self, new_blocker: Option<(String, String)>, block_force: bool, now: i64) -> Result<(), GoalError> {
        let goal_id = self.snapshot.goal_id.clone();
        let reason = new_blocker.ok_or_else(|| GoalError::InvalidBlocker { reason: "block requires a (code, message)".into() })?;

        // Blocker resistance (Invariant #4): a model `block` is rejected unless the
        // identical blocker has persisted for BLOCKED_AFTER_CONSECUTIVE_ROUNDS rounds.
        // A system fence (`block_force`, e.g. the round-limit cap) bypasses it.
        if !block_force {
            match &self.blocker.last_blocker {
                Some(prev) if *prev == reason => {
                    self.blocker.consecutive_rounds += 1;
                    if self.blocker.consecutive_rounds < BLOCKED_AFTER_CONSECUTIVE_ROUNDS {
                        return Err(GoalError::BlockedTooSoon { goal_id, reason: format!("{}: {}", reason.0, reason.1) });
                    }
                }
                _ => {
                    // A new/changed reason starts (resets) the counter at one.
                    self.blocker.last_blocker = Some(reason.clone());
                    self.blocker.consecutive_rounds = 1;
                    if self.blocker.consecutive_rounds < BLOCKED_AFTER_CONSECUTIVE_ROUNDS {
                        return Err(GoalError::BlockedTooSoon { goal_id, reason: format!("{}: {}", reason.0, reason.1) });
                    }
                }
            }
        } else {
            // A system fence (e.g. the round-limit cap) applies immediately, bypassing
            // the model-facing blocker-resistance window.
        }

        self.snapshot.phase = GoalPhase::Blocked;
        self.snapshot.blocker = Some(reason);
        self.snapshot.revision += 1;
        self.snapshot.updated = now;
        self.activated = false;
        // A successful (possibly force) block clears the transient resistance state.
        self.blocker = BlockerResistance::default();
        Ok(())
    }

    /// Increment the autonomous round counter (persisted). Runs the same CAS as
    /// `transition`. Per the plan, a round-tick is not a lifecycle mutation, so it
    /// bumps `rounds_started` only — `revision` moves on the explicit edit/pause/...
    /// verbs — keeping the round count stable across a goal's revisions.
    pub fn advance_round(&mut self, expected_revision: u32) -> Result<(), GoalError> {
        if self.snapshot.revision != expected_revision {
            return Err(GoalError::Conflict { expected: expected_revision, got: self.snapshot.revision });
        }
        self.snapshot.rounds_started += 1;
        self.snapshot.updated = Utc::now().timestamp_millis();
        Ok(())
    }

    /// Record that a round has begun and finished driving (the driver sets and clears
    /// this flag under the mutex, never across the LLM call or the turn loop).
    pub fn set_drive_in_progress(&mut self, in_progress: bool) {
        self.drive_in_progress = in_progress;
    }
}

/// The view the frontend renders: a [`GoalSnapshot`] plus the runtime `activated` flag
/// and the `created` timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalView {
    /// The goal identifier.
    pub goal_id: String,
    /// The current revision.
    pub revision: u32,
    /// The objective.
    pub objective: String,
    /// The phase.
    pub phase: GoalPhase,
    /// Who created the goal (the agent's authority basis).
    pub origin: GoalOrigin,
    /// The active blocker, if any.
    pub blocker: Option<(String, String)>,
    /// The autonomous-round cap.
    pub max_goal_rounds: u64,
    /// Rounds already started.
    pub rounds_started: u64,
    /// The last-update timestamp.
    pub updated: i64,
    /// The creation timestamp.
    pub created: i64,
    /// Whether the current process is permitted to drive the goal.
    pub activated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::GoalError;
    use crate::BLOCKED_AFTER_CONSECUTIVE_ROUNDS;

    const NOW: i64 = 1_700_000_000_000;

    fn goal(id: &str) -> GoalState {
        GoalState::create(id, "do a thing", 0, GoalOrigin::Agent, NOW)
    }

    // Invariant #2 — CAS integrity: a fresh goal is Active + Armed + revision 1.
    #[test]
    fn create_starts_active_and_armed() {
        let s = goal("g1");
        assert_eq!(s.snapshot.phase, GoalPhase::Active);
        assert_eq!(s.snapshot.revision, 1);
        assert_eq!(s.snapshot.rounds_started, 0);
        assert!(s.activated, "a live, human-created goal is Armed so it drives");
        assert!(s.can_drive());
    }

    #[test]
    fn edit_objective_bumps_revision() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Edit, Some("new objective".into()), None, false, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.objective, "new objective");
        assert_eq!(s.snapshot.revision, 2);
        assert_eq!(s.snapshot.phase, GoalPhase::Active);
    }

    #[test]
    fn edit_rewrites_a_paused_or_blocked_goal_too() {
        // The operator's edit: a goal they paused is the one they most often want to fix, and
        // resuming it first would start the agent on the text they are about to replace.
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Pause, None, None, false, s.snapshot.revision).unwrap();
        s.transition(GoalChangeOperation::Edit, Some("rewritten while paused".into()), None, false, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.objective, "rewritten while paused");
        assert_eq!(s.snapshot.phase, GoalPhase::Paused, "editing is not a resume");

        let mut blocked = goal("g2");
        blocked.transition(GoalChangeOperation::Block, None, Some(("code".into(), "why".into())), true, blocked.snapshot.revision).unwrap();
        assert_eq!(blocked.snapshot.phase, GoalPhase::Blocked);
        blocked.transition(GoalChangeOperation::Edit, Some("rewritten while blocked".into()), None, false, blocked.snapshot.revision).unwrap();
        assert_eq!(blocked.snapshot.objective, "rewritten while blocked");
        assert_eq!(blocked.snapshot.phase, GoalPhase::Blocked);
    }

    #[test]
    fn edit_is_rejected_on_a_complete_goal() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Complete, None, None, false, s.snapshot.revision).unwrap();
        assert!(matches!(s.transition(GoalChangeOperation::Edit, Some("x".into()), None, false, s.snapshot.revision), Err(GoalError::InvalidTransition { .. })));
    }

    #[test]
    fn edit_requires_an_objective() {
        let mut s = goal("g1");
        assert!(matches!(s.transition(GoalChangeOperation::Edit, None, None, false, s.snapshot.revision), Err(GoalError::InvalidBlocker { .. })));
    }

    #[test]
    fn edit_is_rejected_while_driving() {
        let mut s = goal("g1");
        s.set_drive_in_progress(true);
        assert!(matches!(s.transition(GoalChangeOperation::Edit, Some("x".into()), None, false, s.snapshot.revision), Err(GoalError::DriveInProgress { .. })));
    }

    #[test]
    fn pause_then_resume_revives_and_rearms() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Pause, None, None, false, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Paused);
        assert!(!s.activated, "pausing disarms");
        s.transition(GoalChangeOperation::Resume, None, None, false, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Active);
        assert!(s.activated, "resume re-arms in memory");
        assert!(s.can_drive());
    }

    #[test]
    fn complete_disarms_and_bumps_revision() {
        let mut s = goal("g1");
        let before = s.snapshot.revision;
        s.transition(GoalChangeOperation::Complete, None, None, false, before).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Complete);
        assert_eq!(s.snapshot.revision, before + 1);
        assert!(!s.activated);
        assert!(!s.can_drive());
    }

    // Invariant #2 / §3.3 — `clear` is a soft delete that marks Complete WITHOUT bumping.
    #[test]
    fn clear_marks_complete_without_bumping_revision() {
        let mut s = goal("g1");
        let before = s.snapshot.revision;
        s.transition(GoalChangeOperation::Clear, None, None, false, before).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Complete);
        assert_eq!(s.snapshot.revision, before, "clear does not bump revision");
        assert!(!s.activated);
    }

    #[test]
    fn resume_revives_from_complete() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Complete, None, None, false, s.snapshot.revision).unwrap();
        s.transition(GoalChangeOperation::Resume, None, None, false, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Active);
        assert!(s.activated);
    }

    #[test]
    fn pause_from_non_active_is_rejected() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Complete, None, None, false, s.snapshot.revision).unwrap();
        assert!(matches!(s.transition(GoalChangeOperation::Pause, None, None, false, s.snapshot.revision), Err(GoalError::InvalidTransition { .. })));
    }

    // Invariant #2 — a stale-revision CAS mutates nothing.
    #[test]
    fn stale_revision_conflicts_and_mutates_nothing() {
        let mut s = goal("g1");
        let stale = s.snapshot.revision - 1;
        assert!(matches!(s.transition(GoalChangeOperation::Pause, None, None, false, stale), Err(GoalError::Conflict { expected, .. }) if expected == stale));
        assert_eq!(s.snapshot.phase, GoalPhase::Active, "a rejected CAS mutates nothing");
    }

    // Invariant #4 / #6 — bounded autonomy + blocker resistance primitives.
    #[test]
    fn round_tick_counts_without_bumping_revision() {
        let mut s = goal("g1");
        let rev = s.snapshot.revision;
        s.advance_round(rev).unwrap();
        s.advance_round(rev).unwrap();
        assert_eq!(s.snapshot.rounds_started, 2);
        assert_eq!(s.snapshot.revision, rev, "a round-tick is not a lifecycle mutation");
    }

    // Invariant #6 — a model `block` is rejected before the identical reason persists 3 rounds.
    #[test]
    fn model_block_rejected_too_soon() {
        let mut s = goal("g1");
        let res = s.transition(GoalChangeOperation::Block, None, Some(("ambiguous".into(), "clarify".into())), false, s.snapshot.revision);
        assert!(matches!(res, Err(GoalError::BlockedTooSoon { .. })));
        assert_eq!(s.snapshot.phase, GoalPhase::Active, "a rejected block leaves the goal Active");
        assert_eq!(s.snapshot.revision, 1, "a rejected block bumps nothing");
    }

    #[test]
    fn block_succeeds_after_consecutive_rounds() {
        let mut s = goal("g1");
        let mut ok = false;
        for _ in 0..BLOCKED_AFTER_CONSECUTIVE_ROUNDS {
            match s.transition(GoalChangeOperation::Block, None, Some(("ambiguous".into(), "clarify".into())), false, s.snapshot.revision) {
                Ok(_) => { ok = true; break; }
                Err(GoalError::BlockedTooSoon { .. }) => {} // reason now persists one more round; revision unchanged
                other => panic!("unexpected result: {other:?}"),
            }
        }
        assert!(ok, "block succeeds once the identical reason persists BLOCKED_AFTER_CONSECUTIVE_ROUNDS rounds");
        assert_eq!(s.snapshot.phase, GoalPhase::Blocked);
        assert_eq!(s.snapshot.revision, 2, "the successful block bumps revision");
    }

    #[test]
    fn changed_reason_resets_the_counter() {
        let mut s = goal("g1");
        // Two attempts with reason A are both rejected (counter reaches 2, < 3).
        s.transition(GoalChangeOperation::Block, None, Some(("a".into(), "1".into())), false, s.snapshot.revision).unwrap_err();
        s.transition(GoalChangeOperation::Block, None, Some(("a".into(), "1".into())), false, s.snapshot.revision).unwrap_err();
        // Switching reason B resets the counter, so B is rejected again.
        s.transition(GoalChangeOperation::Block, None, Some(("b".into(), "2".into())), false, s.snapshot.revision).unwrap_err();
        assert_eq!(s.snapshot.phase, GoalPhase::Active);
        assert_eq!(s.snapshot.revision, 1);
    }

    // Invariant #4's hard round-limit fence bypasses blocker resistance.
    #[test]
    fn block_force_bypasses_resistance() {
        let mut s = goal("g1");
        s.transition(GoalChangeOperation::Block, None, Some(("round-limit".into(), "cap".into())), true, s.snapshot.revision).unwrap();
        assert_eq!(s.snapshot.phase, GoalPhase::Blocked);
        assert_eq!(s.snapshot.blocker, Some(("round-limit".into(), "cap".into())));
    }

    // Invariant #1 — the snapshot round-trips through the event payload by value.
    #[test]
    fn snapshot_roundtrips_through_payload() {
        let s = goal("g1");
        assert_eq!(GoalSnapshot::from_payload(&s.snapshot.to_payload()), s.snapshot);
    }
}
