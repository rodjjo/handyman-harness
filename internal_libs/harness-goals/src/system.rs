//! The [`GoalSystem`] facade — a registry of [`GoalState`]s the engine, driver, and
//! model tools all call. Every method takes `&self`: the registry and the per-goal
//! mutexes are `Arc`s, so a [`GoalSystem`] is cheaply `Clone`d and shared (a clone
//! shares the same underlying registry, which is exactly what the driver, tools, and
//! engine need).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use chrono::Utc;
use uuid::Uuid;
use harness_surface::{GoalChangeOperation, GoalChangePayload, GoalOrigin, GoalPhase};

use crate::errors::{GoalEvent, GoalError};
use crate::state::{BlockerResistance, GoalSnapshot, GoalState, GoalView};

/// An exclusive lock over one goal's state. Returned by [`GoalSystem::lock_goal`] so the
/// caller (the driver) can hold it, release it across the decider, and re-acquire.
pub struct GoalLock(Arc<Mutex<GoalState>>);

impl GoalLock {
    /// The exclusive guard over the goal's [`GoalState`].
    pub fn state(&self) -> std::sync::MutexGuard<'_, GoalState> {
        self.0.lock().unwrap()
    }
}

/// A frontend/engine mutation command dispatched by [`GoalSystem::set_goal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    /// Edit the objective of an unfinished goal (Active, Paused or Blocked).
    Edit { goal_id: String, objective: String, revision: u32 },
    /// Pause an Active goal.
    Pause { goal_id: String, revision: u32 },
    /// Resume a paused (or otherwise non-active) goal.
    Resume { goal_id: String, revision: u32 },
    /// Complete the goal.
    Complete { goal_id: String, revision: u32 },
    /// Block the goal on a `(code, message)` blocker.
    Block { goal_id: String, revision: u32, blocker: (String, String) },
    /// Soft-delete the goal.
    Clear { goal_id: String, revision: u32 },
}

/// A registry of goals: `goal_id -> Arc<Mutex<GoalState>>`.
#[derive(Clone)]
pub struct GoalSystem {
    registry: Arc<RwLock<HashMap<String, Arc<Mutex<GoalState>>>>>,
    /// Soft-deleted ids (via `clear`), so they cannot be reused in the session.
    seen_ids: Arc<Mutex<HashSet<String>>>,
    /// Insertion order (`goal_id -> monotonic seq`). Goals are exposed and driven
    /// FIFO — the goal added first goes first — independent of clock granularity
    /// (two goals created in the same millisecond) or restore timing.
    order: Arc<Mutex<HashMap<String, u64>>>,
    next_seq: Arc<AtomicU64>,
}

impl Default for GoalSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl GoalSystem {
    /// An empty registry.
    pub fn new() -> Self {
        GoalSystem {
            registry: Arc::new(RwLock::new(HashMap::new())),
            seen_ids: Arc::new(Mutex::new(HashSet::new())),
            order: Arc::new(Mutex::new(HashMap::new())),
            next_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Record `goal_id` in insertion order, returning its monotonic sequence.
    fn assign_order(&self, goal_id: &str) -> u64 {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        self.order.lock().unwrap().insert(goal_id.to_string(), seq);
        seq
    }

    /// Lock a goal's state for mutation/inspection, or `None` if it is unknown.
    pub fn lock_goal(&self, goal_id: &str) -> Option<GoalLock> {
        let registry = self.registry.read().unwrap();
        registry.get(goal_id).cloned().map(GoalLock)
    }

    /// Create a new Active (Armed) goal — the shape an **agent-created** goal starts in.
    ///
    /// The agent's own goals begin driving immediately; a goal the *user* adds starts
    /// Paused instead (see [`GoalSystem::create_paused`]) so it only runs once they
    /// resume it.
    pub fn create(&self, objective: impl Into<String>, max_goal_rounds: u64) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        self.insert(objective, max_goal_rounds, GoalPhase::Active, GoalOrigin::Agent)
    }

    /// Create a new **Paused** goal — the shape a goal added by the user (the front end
    /// / REST API) starts in. It does not drive until a `resume` transition arms it.
    pub fn create_paused(&self, objective: impl Into<String>, max_goal_rounds: u64) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        self.insert(objective, max_goal_rounds, GoalPhase::Paused, GoalOrigin::User)
    }

    /// Insert a goal in `phase` under a fresh uuid, returning its snapshot and the
    /// created [`GoalEvent`]. A goal is Armed (`activated = true`) only when it starts
    /// Active; `resume` arms a paused one. `origin` records who created it.
    fn insert(&self, objective: impl Into<String>, max_goal_rounds: u64, phase: GoalPhase, origin: GoalOrigin) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        let now = Utc::now().timestamp_millis();
        let goal_id = Uuid::new_v4().to_string();
        let mut state = GoalState::create(goal_id.clone(), objective, max_goal_rounds, origin, now);
        if phase != GoalPhase::Active {
            state.snapshot.phase = phase;
            state.activated = false;
        }
        let event = GoalEvent::created(state.snapshot.clone());
        let snapshot = state.snapshot.clone();
        self.assign_order(&goal_id);
        self.registry.write().unwrap().insert(goal_id, Arc::new(Mutex::new(state)));
        Ok((snapshot, event))
    }

    /// Whether any goal the **user** created is currently Active. While one is, an agent
    /// may not create a goal of its own: the user's goals have max priority.
    pub fn has_active_user_goal(&self) -> bool {
        self.get_goals()
            .iter()
            .any(|g| g.origin == GoalOrigin::User && g.phase == GoalPhase::Active)
    }

    /// Soft-delete every **agent-created** goal that is still live work (Active, Paused,
    /// or Blocked), returning the cleared ids. Called when the user creates a goal: the
    /// user's goals have max priority, so the agent's competing goals are removed. A
    /// no-op when the agent created nothing (or everything it created already finished).
    pub fn clear_agent_goals(&self) -> Vec<String> {
        let to_clear: Vec<(String, u32)> = self
            .get_goals()
            .into_iter()
            .filter(|g| g.origin == GoalOrigin::Agent && g.phase != GoalPhase::Complete)
            .map(|g| (g.goal_id, g.revision))
            .collect();
        let mut cleared = Vec::new();
        for (goal_id, revision) in to_clear {
            if self.clear(&goal_id, revision).is_ok() {
                cleared.push(goal_id);
            }
        }
        cleared
    }

    /// The read-only latest snapshot for `goal_id`.
    pub fn get(&self, goal_id: &str) -> Option<GoalSnapshot> {
        self.lock_goal(goal_id).map(|g| g.state().snapshot.clone())
    }

    /// A versioned read: `Some(current)` only if the goal exists *and* is at exactly
    /// `revision` (a CAS read to detect a stale reader), else `None`.
    pub fn snapshot(&self, goal_id: &str, revision: u32) -> Option<GoalSnapshot> {
        self.lock_goal(goal_id).and_then(|g| {
            let s = g.state();
            if s.snapshot.revision == revision {
                Some(s.snapshot.clone())
            } else {
                None
            }
        })
    }

    /// Whether `goal_id` exists.
    pub fn has_goal(&self, goal_id: &str) -> bool {
        self.lock_goal(goal_id).is_some()
    }

    /// All goals as [`GoalView`]s, **insertion order** (oldest/queued first).
    ///
    /// This is the full registry, including finished (`Complete`) goals — it is what
    /// [`persist_goals`](harness_httpd::SessionEngine) diffs to write the completion
    /// into the log, so it must not filter. Every **exposed** view uses
    /// [`GoalSystem::live_goals`] instead.
    pub fn get_goals(&self) -> Vec<GoalView> {
        // Snapshot the insertion order first (dropping that lock) so this never holds
        // two locks, then order by it: the goal added first is exposed/driven first.
        let order = self.order.lock().unwrap().clone();
        let registry = self.registry.read().unwrap();
        let mut views: Vec<GoalView> = registry.values().map(|arc| arc.lock().unwrap().view()).collect();
        views.sort_by_key(|v| order.get(&v.goal_id).copied().unwrap_or(u64::MAX));
        views
    }

    /// The goals that are still live work: everything except finished (`Complete`)
    /// goals, in insertion order.
    ///
    /// Goals are transient guidance — once one is complete it has done its job and is
    /// dropped from every exposed view: the `/api/goals` list, the session snapshot,
    /// and the round driver. The event log keeps the goal's `GoalChange` history, so
    /// replay still reconstructs it (and the conversation keeps the `update_goal` tool
    /// call that completed it) — the goal simply no longer exists as *work*.
    pub fn live_goals(&self) -> Vec<GoalView> {
        self.get_goals().into_iter().filter(|view| view.phase != GoalPhase::Complete).collect()
    }

    /// Edit the objective of an **unfinished** goal — Active, Paused or Blocked — rewriting what
    /// the agent is (or will be) working on. Rejected while a round is driving the goal, and on a
    /// goal that is already Complete (which is no longer exposed anywhere).
    pub fn edit(&self, goal_id: &str, objective: impl Into<String>, revision: u32) -> Result<GoalEvent, GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Edit, Some(objective.into()), None, false, revision)?;
        Ok(GoalEvent::edited(state.snapshot.clone()))
    }

    /// Pause an Active goal.
    pub fn pause(&self, goal_id: &str, revision: u32) -> Result<GoalEvent, GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Pause, None, None, false, revision)?;
        Ok(GoalEvent::paused(state.snapshot.clone()))
    }

    /// Resume a paused (or otherwise non-active) goal; re-arms in memory.
    pub fn resume(&self, goal_id: &str, revision: u32) -> Result<GoalEvent, GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Resume, None, None, false, revision)?;
        Ok(GoalEvent::resumed(state.snapshot.clone()))
    }

    /// Complete the goal.
    pub fn complete(&self, goal_id: &str, revision: u32) -> Result<GoalEvent, GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Complete, None, None, false, revision)?;
        Ok(GoalEvent::completed(state.snapshot.clone()))
    }

    /// Block the goal on a `(code, message)` blocker (subject to blocker resistance).
    pub fn block(&self, goal_id: &str, revision: u32, blocker: (String, String)) -> Result<GoalEvent, GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Block, None, Some(blocker), false, revision)?;
        Ok(GoalEvent::blocked(state.snapshot.clone()))
    }

    /// Soft-delete the goal (marks it Complete without bumping revision) and records the
    /// id on the seen-ID set so it cannot be reused.
    pub fn clear(&self, goal_id: &str, revision: u32) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        let guard = self.lock_goal(goal_id).ok_or_else(|| GoalError::NotFound { goal_id: goal_id.to_string() })?;
        let mut state = guard.state();
        state.transition(GoalChangeOperation::Clear, None, None, false, revision)?;
        self.seen_ids.lock().unwrap().insert(goal_id.to_string());
        let snapshot = state.snapshot.clone();
        Ok((snapshot.clone(), GoalEvent::cleared(snapshot)))
    }

    /// Dispatch a [`GoalCommand`] and return the resulting snapshot + event.
    pub fn set_goal(&self, command: GoalCommand) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        // Each arm produces a `GoalEvent` carrying the post-mutation snapshot (Clear
        // returns `(snapshot, event)`; take the event). The snapshot is recovered from
        // the event, so each verb is applied exactly once.
        let event = match command {
            GoalCommand::Edit { goal_id, objective, revision } => self.edit(&goal_id, objective, revision)?,
            GoalCommand::Pause { goal_id, revision } => self.pause(&goal_id, revision)?,
            GoalCommand::Resume { goal_id, revision } => self.resume(&goal_id, revision)?,
            GoalCommand::Complete { goal_id, revision } => self.complete(&goal_id, revision)?,
            GoalCommand::Block { goal_id, revision, blocker } => self.block(&goal_id, revision, blocker)?,
            GoalCommand::Clear { goal_id, revision } => self.clear(&goal_id, revision)?.1,
        };
        Ok((event.snapshot.clone(), event))
    }

    /// Soft-delete a goal (alias for [`GoalSystem::clear`]).
    pub fn delete_goal(&self, goal_id: &str, revision: u32) -> Result<(GoalSnapshot, GoalEvent), GoalError> {
        self.clear(goal_id, revision)
    }

    /// Rebuild the registry from persisted [`GoalChangePayload`]s (session restore /
    /// fork). Every goal loads Disarmed (`activated = false`) so a restart can never
    /// re-launch a runaway loop; a goal that was Active when the process went away comes
    /// back **Paused** (see [`GoalState::disarm`]), which is what the operator has to
    /// `resume` before it is driven again. In order; the latest payload per goal wins.
    pub fn restore(&self, payloads: &[GoalChangePayload]) {
        for payload in payloads {
            let existing = self.lock_goal(&payload.goal_id);
            match existing {
                Some(g) => {
                    let mut state = g.state();
                    state.snapshot = GoalSnapshot::from_payload(payload);
                    state.disarm();
                    state.blocker = BlockerResistance::default();
                    state.review_rounds = 0;
                }
                None => {
                    let mut state = GoalState {
                        snapshot: GoalSnapshot::from_payload(payload),
                        created: payload.updated,
                        activated: false,
                        drive_in_progress: false,
                        blocker: BlockerResistance::default(),
                        review_rounds: 0,
                    };
                    state.disarm();
                    // Assign insertion order from the replay order (creation order), so a
                    // restored session still exposes/drives its goals FIFO.
                    self.assign_order(&payload.goal_id);
                    self.registry.write().unwrap().insert(payload.goal_id.clone(), Arc::new(Mutex::new(state)));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_surface::GoalPhase;

    #[test]
    fn create_returns_a_new_armed_active_goal() {
        let system = GoalSystem::new();
        let (snap, evt) = system.create("do a thing", 0).unwrap();
        assert_eq!(snap.phase, GoalPhase::Active);
        assert_eq!(snap.origin, GoalOrigin::Agent, "create() is the agent's constructor");
        assert_eq!(snap.revision, 1);
        assert_eq!(evt.snapshot.goal_id, snap.goal_id, "the created event carries the snapshot");
        let lock = system.lock_goal(&snap.goal_id).unwrap();
        assert!(lock.state().activated, "a freshly created goal is Armed");
    }

    #[test]
    fn snapshot_rejects_a_stale_revision() {
        let system = GoalSystem::new();
        let (snap, _evt) = system.create("do a thing", 0).unwrap();
        assert!(system.snapshot(&snap.goal_id, snap.revision).is_some(), "an exact-revision read succeeds");
        assert!(system.snapshot(&snap.goal_id, snap.revision + 5).is_none(), "a stale read returns None");
    }

    #[test]
    fn get_goals_lists_every_created_goal_armed() {
        let system = GoalSystem::new();
        let (s1, _e) = system.create("one", 0).unwrap();
        let (s2, _e) = system.create("two", 0).unwrap();
        let goals = system.get_goals();
        assert_eq!(goals.len(), 2, "lists every goal in the registry");
        // Membership is deterministic even when `created` ties (then `goal_id` breaks it).
        assert!(goals.iter().any(|g| g.goal_id == s1.goal_id));
        assert!(goals.iter().any(|g| g.goal_id == s2.goal_id));
        assert!(goals.iter().all(|g| g.activated), "created goals are armed");
        assert!(goals.iter().all(|g| g.phase == GoalPhase::Active));
    }

    #[test]
    fn create_paused_starts_a_goal_that_does_not_drive_until_resumed() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create_paused("review me", 5).unwrap();
        assert_eq!(snap.phase, GoalPhase::Paused, "a user-added goal starts Paused");
        assert_eq!(snap.origin, GoalOrigin::User, "create_paused() is the user's constructor");
        assert!(!system.lock_goal(&snap.goal_id).unwrap().state().activated, "and is not armed");

        // Resuming arms and activates it.
        system.set_goal(GoalCommand::Resume { goal_id: snap.goal_id.clone(), revision: snap.revision }).unwrap();
        let resumed = system.get(&snap.goal_id).unwrap();
        assert_eq!(resumed.phase, GoalPhase::Active);
        assert!(system.lock_goal(&snap.goal_id).unwrap().state().activated, "resume arms it");
    }

    #[test]
    fn an_active_user_goal_has_priority_over_agent_goals() {
        // `has_active_user_goal` gates agent creation; `clear_agent_goals` is the purge
        // the user's create performs. Only agent-created, still-live goals are removed.
        let system = GoalSystem::new();
        assert!(!system.has_active_user_goal(), "nothing exists yet");

        let agent_goal = system.create("agent goal", 5).unwrap().0;
        let user_paused = system.create_paused("user goal", 5).unwrap().0;
        assert!(!system.has_active_user_goal(), "a Paused user goal does not block the agent");
        system.set_goal(GoalCommand::Resume { goal_id: user_paused.goal_id.clone(), revision: user_paused.revision }).unwrap();
        assert!(system.has_active_user_goal(), "an Active user goal blocks agent creation");

        // The user's create purges the agent's goals but leaves the user's own alone.
        let cleared = system.clear_agent_goals();
        assert_eq!(cleared, vec![agent_goal.goal_id.clone()], "only the agent goal was cleared");
        assert!(!system.has_goal(&agent_goal.goal_id) || system.get(&agent_goal.goal_id).unwrap().phase == GoalPhase::Complete);
        assert_eq!(system.get(&user_paused.goal_id).unwrap().phase, GoalPhase::Active, "the user's goal is untouched");
        // Idempotent: a second purge finds no live agent goal.
        assert!(system.clear_agent_goals().is_empty());
    }

    #[test]
    fn live_goals_excludes_completed_goals_but_get_goals_keeps_them() {
        let system = GoalSystem::new();
        let (done, _e) = system.create("finish me", 5).unwrap();
        let (kept, _e) = system.create("keep me", 5).unwrap();
        system.complete(&done.goal_id, done.revision).unwrap();

        // The exposed list drops the finished goal (it is no longer work)...
        let live: Vec<String> = system.live_goals().into_iter().map(|g| g.goal_id).collect();
        assert_eq!(live, vec![kept.goal_id.clone()], "only the unfinished goal is exposed");
        // ...while the full registry keeps it, so `persist_goals` still records the
        // completion and a replay reconstructs the same state.
        let all: Vec<String> = system.get_goals().into_iter().map(|g| g.goal_id).collect();
        assert_eq!(all, vec![done.goal_id.clone(), kept.goal_id.clone()], "the registry keeps both");
        assert_eq!(system.get(&done.goal_id).unwrap().phase, GoalPhase::Complete);
    }

    #[test]
    fn set_goal_dispatches_pause_then_resume() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 0).unwrap();
        let rev = snap.revision;
        system
            .set_goal(GoalCommand::Pause { goal_id: snap.goal_id.clone(), revision: rev })
            .unwrap();
        assert_eq!(system.get(&snap.goal_id).unwrap().phase, GoalPhase::Paused);
        let rev2 = system.get(&snap.goal_id).unwrap().revision;
        system
            .set_goal(GoalCommand::Resume { goal_id: snap.goal_id.clone(), revision: rev2 })
            .unwrap();
        assert_eq!(system.get(&snap.goal_id).unwrap().phase, GoalPhase::Active);
    }

    #[test]
    fn set_goal_propagates_a_conflict() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 0).unwrap();
        // A stale-revision pause must surface the conflict error and change nothing.
        let res = system.set_goal(GoalCommand::Pause { goal_id: snap.goal_id.clone(), revision: snap.revision + 9 });
        assert!(matches!(res, Err(GoalError::Conflict { .. })));
        assert_eq!(system.get(&snap.goal_id).unwrap().phase, GoalPhase::Active);
    }

    #[test]
    fn clear_marks_complete_records_seen_id_and_stops_driving() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 0).unwrap();
        let before = snap.revision;
        let (after, _e) = system.clear(&snap.goal_id, before).unwrap();
        assert_eq!(after.phase, GoalPhase::Complete);
        assert_eq!(after.revision, before, "clear does not bump revision");
        assert!(system_seen(&system, &snap.goal_id), "clear records the id on the seen-ID set");
        let lock = system.lock_goal(&snap.goal_id).unwrap();
        assert!(!lock.state().can_drive());
    }

    #[test]
    fn restore_loads_goals_disarmed() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 0).unwrap();
        let payload = snap.to_payload();
        system.restore(&[payload]);
        let lock = system.lock_goal(&snap.goal_id).unwrap();
        let st = lock.state();
        assert!(!st.activated, "restore loads the goal Disarmed");
        assert!(!st.can_drive(), "a Disarmed goal never drives");
        assert_eq!(st.snapshot.origin, GoalOrigin::Agent, "restore preserves who created the goal");
    }

    #[test]
    fn restore_returns_an_active_goal_as_paused() {
        // A goal the operator had resumed was Active when the process went away. Nothing
        // may drive it on boot, so its phase must say Paused: the panel keys both the
        // badge and the action off `phase`, and an "Active" goal with a Pause button that
        // pauses nothing cannot be resumed from the UI at all.
        let system = GoalSystem::new();
        let (queued, _e) = system.create_paused("a goal the operator queued", 0).unwrap();
        let (inflight, _e) = system.create("a goal in flight", 0).unwrap();
        // Both are Active at shutdown: the operator resumed the queued one.
        let revived = system.resume(&queued.goal_id, queued.revision).unwrap().snapshot;
        assert_eq!(revived.phase, GoalPhase::Active);
        let payloads = vec![revived.to_payload(), inflight.to_payload()];

        let restarted = GoalSystem::new();
        restarted.restore(&payloads);
        for goal_id in [&revived.goal_id, &inflight.goal_id] {
            let lock = restarted.lock_goal(goal_id).unwrap();
            let st = lock.state();
            assert_eq!(st.snapshot.phase, GoalPhase::Paused, "{goal_id} comes back Paused after a restart");
            assert!(!st.activated, "{goal_id} comes back Disarmed");
            assert!(!st.can_drive(), "{goal_id} never drives until it is resumed again");
        }

        // The explicit resume is what brings it back: Active and armed again.
        let resumed = restarted.resume(&revived.goal_id, revived.revision).unwrap().snapshot;
        assert_eq!(resumed.phase, GoalPhase::Active, "resuming the restored goal makes it Active");
        assert!(restarted.lock_goal(&revived.goal_id).unwrap().state().can_drive(), "…and drivable");
    }

    #[test]
    fn restore_leaves_a_paused_or_complete_goal_in_its_own_phase() {
        // Only a *drivable* goal is demoted. A goal the operator had paused stays Paused
        // (no extra revision, no surprise), and a completed one stays Complete so the
        // panel never resurrects finished work as a resumable goal.
        let system = GoalSystem::new();
        let (paused, _e) = system.create_paused("paused on purpose", 0).unwrap();
        let (done, _e) = system.create("finished work", 0).unwrap();
        let complete = system.complete(&done.goal_id, done.revision).unwrap().snapshot;
        let payloads = vec![paused.to_payload(), complete.to_payload()];

        let restarted = GoalSystem::new();
        restarted.restore(&payloads);
        assert_eq!(
            restarted.lock_goal(&paused.goal_id).unwrap().state().snapshot.phase,
            GoalPhase::Paused,
            "a paused goal comes back paused"
        );
        assert_eq!(
            restarted.lock_goal(&complete.goal_id).unwrap().state().snapshot.phase,
            GoalPhase::Complete,
            "a completed goal comes back complete, not resumable"
        );
    }

    #[test]
    fn get_goals_is_insertion_ordered() {
        let system = GoalSystem::new();
        let ids: Vec<String> = (0..5).map(|i| system.create(format!("goal {i}"), 0).unwrap().0.goal_id).collect();
        let got: Vec<String> = system.get_goals().into_iter().map(|g| g.goal_id).collect();
        assert_eq!(got, ids, "goals are exposed in the order they were added");
    }

    #[test]
    fn restore_keeps_insertion_order_not_timestamp_order() {
        let system = GoalSystem::new();
        // Three goals in creation (replay) order, but with *decreasing* `updated`
        // timestamps. Ordering by the timestamp (the old behaviour) would reverse them;
        // insertion order must win, so the goal queued first is exposed first.
        let payload = |id: &str, updated: i64| GoalChangePayload {
            goal_id: id.to_string(),
            revision: 1,
            objective: id.to_string(),
            phase: GoalPhase::Active,
            origin: GoalOrigin::Agent,
            blocker: None,
            max_goal_rounds: 0,
            rounds_started: 0,
            updated,
        };
        system.restore(&[payload("g1", 300), payload("g2", 200), payload("g3", 100)]);
        let got: Vec<String> = system.get_goals().into_iter().map(|g| g.goal_id).collect();
        assert_eq!(got, vec!["g1", "g2", "g3"], "restore preserves creation order, not timestamps");
    }

    #[cfg(test)]
    fn system_seen(system: &GoalSystem, goal_id: &str) -> bool {
        system.seen_ids.lock().unwrap().contains(goal_id)
    }
}
