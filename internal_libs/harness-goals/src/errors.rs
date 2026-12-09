//! Error and event types for the goal system.
//!
//! [`GoalError`] is the single error type for every goal mutation (both the driver
//! path and the model-tool path funnel through [`state::GoalState::transition`], so
//! callers see one coherent error surface with stable string `code`s — the codes
//! are what the frontend and the goal tools render). [`GoalEvent`] is the change
//! notification the engine broadcasts to the frontend on each transition.

use serde::{Deserialize, Serialize};
use harness_surface::{GoalChangeOperation, GoalPhase};
use crate::state::GoalSnapshot;

/// Every failure a goal mutation can produce. The variants are exhaustive over the
/// illegal directions in [`state::GoalState::transition`]; each maps cleanly to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum GoalError {
    /// The goal id does not exist (or was soft-deleted and is on the seen-ID set).
    NotFound { goal_id: String },
    /// The goal exists but not at the caller's `revision`.
    NotFoundByRevision { goal_id: String, revision: u32 },
    /// Compare-and-set failed: the caller's `revision` did not match the stored one.
    Conflict { expected: u32, got: u32 },
    /// The goal is paused; the verb requires an Active goal.
    Paused { goal_id: String },
    /// The goal is already in the required target state (e.g. resuming a goal that
    /// is not paused).
    NotComplete { goal_id: String, current: GoalPhase },
    /// The verb is illegal from the goal's current phase.
    InvalidTransition { from: GoalPhase, to: GoalPhase },
    /// A `block` was requested without a `(code, message)` reason.
    InvalidBlocker { reason: String },
    /// The goal is currently being driven by the round loop; an `edit` is rejected
    /// until the round finishes.
    DriveInProgress { goal_id: String },
    /// A model `block` was rejected: the identical blocker has not yet persisted for
    /// `BLOCKED_AFTER_CONSECUTIVE_ROUNDS` rounds (spec §4.3 / Invariant #4).
    BlockedTooSoon { goal_id: String, reason: String },
    /// The model kept requesting the same blocker for `BLOCKED_AFTER_CONSECUTIVE_ROUNDS`
    /// rounds without resolving it; the transition was applied as a hard `block`.
    BlockerExceeded { goal_id: String },
}

impl GoalError {
    /// A stable, machine-readable error code (surfaced to the frontend and goal tools
    /// as JSON). `snake_case`, matching the `#[serde(tag = "code")]` representation.
    pub fn code(&self) -> &'static str {
        match self {
            GoalError::NotFound { .. } => "not_found",
            GoalError::NotFoundByRevision { .. } => "not_found_by_revision",
            GoalError::Conflict { .. } => "conflict",
            GoalError::Paused { .. } => "paused",
            GoalError::NotComplete { .. } => "not_complete",
            GoalError::InvalidTransition { .. } => "invalid_transition",
            GoalError::InvalidBlocker { .. } => "invalid_blocker",
            GoalError::DriveInProgress { .. } => "drive_in_progress",
            GoalError::BlockedTooSoon { .. } => "blocked_too_soon",
            GoalError::BlockerExceeded { .. } => "blocker_exceeded",
        }
    }

    /// A short, human-readable message for the tool-response / frontend toast.
    pub fn message(&self) -> String {
        match self {
            GoalError::NotFound { goal_id } => format!("goal {goal_id} not found"),
            GoalError::NotFoundByRevision { goal_id, revision } => {
                format!("goal {goal_id} is not at revision {revision}")
            }
            GoalError::Conflict { expected, got } => {
                format!("revision conflict: expected {expected}, stored {got}")
            }
            GoalError::Paused { goal_id } => format!("goal {goal_id} is paused"),
            GoalError::NotComplete { goal_id, current } => {
                format!("goal {goal_id} is {current:?} and cannot resume")
            }
            GoalError::InvalidTransition { from, to } => {
                format!("cannot transition {from:?} -> {to:?}")
            }
            GoalError::InvalidBlocker { reason } => format!("invalid blocker: {reason}"),
            GoalError::DriveInProgress { goal_id } => {
                format!("goal {goal_id} is being driven; try again shortly")
            }
            GoalError::BlockedTooSoon { goal_id, reason } => {
                format!("goal {goal_id} blocker is not stable yet ({reason})")
            }
            GoalError::BlockerExceeded { goal_id } => format!("goal {goal_id} blocker exceeded the stability window"),
        }
    }
}

impl std::fmt::Display for GoalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for GoalError {}

/// A change notification the engine broadcasts to the frontend on every successful
/// goal transition. Mirrors the existing `SessionEvent` shape (a tagged payload the
/// websocket handler serializes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalEvent {
    /// The verb that produced the change.
    pub operation: GoalChangeOperation,
    /// The goal snapshot immediately after the transition.
    pub snapshot: GoalSnapshot,
}

impl GoalEvent {
    /// A new goal.
    pub fn created(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Create, snapshot }
    }
    /// The objective was edited.
    pub fn edited(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Edit, snapshot }
    }
    /// The goal was paused.
    pub fn paused(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Pause, snapshot }
    }
    /// The goal was resumed.
    pub fn resumed(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Resume, snapshot }
    }
    /// The goal was completed.
    pub fn completed(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Complete, snapshot }
    }
    /// The goal was blocked.
    pub fn blocked(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Block, snapshot }
    }
    /// The goal was soft-deleted.
    pub fn cleared(snapshot: GoalSnapshot) -> Self {
        GoalEvent { operation: GoalChangeOperation::Clear, snapshot }
    }
}
