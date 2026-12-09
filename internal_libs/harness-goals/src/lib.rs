//! # harness-goals
//!
//! Autonomous goals for the event-sourced harness agent runtime. This crate turns
//! a human (or model) written *objective* into bounded, self-monitoring rounds of
//! autonomous work that the existing [`harness-core`] turn loop drives — without
//! ever leaving the event log or risking a runaway loop.
//!
//! The crate splits across three modules:
//!
//! - [`state`] — the **goal state machine**. A [`GoalState`] is a [`GoalSnapshot`]
//!   (the durable, event-persisted snapshot) plus in-memory runtime fields
//!   (`activated` — the only piece *never* serialized — a `drive_in_progress` flag,
//!   and the blocker-resistance counters). Every mutation funnels through a single
//!   [`state::GoalState::transition`] choke point that runs a compare-and-set on the
//!   revision, so the driver path and the model-tool path can never disagree about
//!   what a goal may become. [`errors`] carries the `GoalError` variants and their
//!   string `code`s (surfaced to the frontend and tools).
//! - [`driver`] — the **round driver**. [`driver::GoalDriver::run_round`] evaluates an
//!   Active goal against the conversation, using an injected [`driver::GoalDecider`]
//!   (an interface, *not* a transport: the real one is wired by `app`). It returns a
//!   [`driver::RunResult`] describing whether to drive the next turn and — when the
//!   goal continues — the [`driver::Continuation`] to inject as that turn's first
//!   user message. The decision JSON, its parser, and the continuation prompt live
//!   here too.
//! - [`system`] — the [`system::GoalSystem`] facade the engine and tools call: a
//!   registry of [`state::GoalState`]s keyed by `goal_id` with the six lifecycle
//!   verbs, the driver-facing `step`, and the frontend-facing `set_goal` /
//!   `get_goals` / `delete_goal`. [`errors::GoalEvent`] is the notification the
//!   frontend receives on each transition.
//!
//! ## Invariants
//!
//! 1. **Event-sourced, replay-deterministic** — a goal's whole history is
//!    `GoalChange` events in the session log (defined in `harness-surface`); the
//!    state is just a projection. Replaying reconstructs the identical revisions.
//! 2. **CAS integrity** — every successful mutation moves `revision` to `+1`; a
//!    stale-revision CAS mutates nothing and writes nothing.
//! 3. **Revision precedence + seen-ID set** — a later revision wins; a
//!    soft-deleted (`clear`) id is recorded so it cannot be reused in the session.
//! 4. **Bounded autonomy** — `max_goal_rounds` caps autonomous rounds; the round
//!    counter persists; exceeding the cap blocks and stops driving.
//! 5. **In-memory armed/disarmed** — `activated` is never serialized; a reloaded or
//!    forked session loads Disarmed and only an explicit `resume` arms it.
//! 6. **Blocker resistance** — a model `block` is rejected unless the identical
//!    blocker reason has persisted for `BLOCKED_AFTER_CONSECUTIVE_ROUNDS` rounds;
//!    the hard round-limit fence bypasses it.

pub mod driver;
pub mod errors;
pub mod state;
pub mod system;
pub mod tools;

pub use driver::{Continuation, DriverError, GoalDecider, GoalDriver, RunResult};
pub use errors::{GoalError, GoalEvent};
pub use state::{BlockerResistance, GoalState, GoalSnapshot, GoalView};
pub use system::{GoalCommand, GoalSystem};
pub use tools::{goal_tools, GoalSystemResolver, CREATE_GOAL_TOOL_NAME, GET_GOAL_TOOL_NAME, UPDATE_GOAL_TOOL_NAME};

/// How many consecutive rounds the identical blocker must persist before the
/// model is allowed to `block` its own goal (spec §4.3 / Invariant #4).
pub const BLOCKED_AFTER_CONSECUTIVE_ROUNDS: u64 = 3;
