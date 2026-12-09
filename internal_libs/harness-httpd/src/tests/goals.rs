//! Goals: engine folding and the REST surface that drives them.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[tokio::test]
async fn a_goal_created_through_the_api_survives_a_restart() {
    // A `GoalChange` is a log event like any other: appending it leaves it in memory until the
    // session is written. A goal the operator made that a restart then lost is worse than one
    // that never appeared — the panel showed it, and it was simply gone afterwards.
    let dir = temp_db("goal-restart");
    let _ = std::fs::remove_dir_all(&dir);
    let first = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = first.create_workspace("proj", "/proj").unwrap();
    let s = first.create_session(&ws.id, "chat").unwrap();
    route_session(&first, &s.id);
    let sid = s.id.clone();
    let response = post_json(&first, "/api/goals", serde_json::json!({ "session_id": sid, "objective": "survive the restart" })).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(first.get_bridge(&sid).unwrap().goals().len(), 1, "the API created it");
    drop(first);

    // A restart: a second hub over the same directory.
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|s| s.id == sid).expect("the session is on disk");
    let id = second.register_live(stored);
    let goals = second.get_bridge(&id).unwrap().goals();
    assert_eq!(
        goals.iter().map(|g| g.objective.as_str()).collect::<Vec<_>>(),
        ["survive the restart"],
        "the goal was saved with the session, not left in memory"
    );
}

fn goal_change_count(engine: &SessionEngine) -> usize {
    engine.events().iter().filter(|e| matches!(e, harness_surface::Event::GoalChange { .. })).count()
}

#[test]
fn engine_persist_goals_writes_a_goal_change() {
    let mut engine = goal_test_engine();
    engine.create_goal("do a thing", 10);
    // A live human-created goal is persisted as a GoalChange in the log.
    assert_eq!(goal_change_count(&engine), 1);
}

#[test]
fn engine_persist_goals_is_idempotent_between_changes() {
    let mut engine = goal_test_engine();
    engine.create_goal("do a thing", 10);
    engine.persist_goals();
    engine.persist_goals();
    // No further state change: a second persist writes nothing.
    assert_eq!(goal_change_count(&engine), 1, "persisting twice with no change emits no new event");
    // A real change (a second goal) persists exactly one more GoalChange.
    engine.create_goal("a second thing", 10);
    engine.persist_goals();
    assert_eq!(goal_change_count(&engine), 2, "a later change persists a second GoalChange");
}

#[test]
fn engine_snapshot_includes_goals() {        let mut engine = goal_test_engine();
    engine.create_goal("first", 5);
    engine.create_goal("second", 5);
    let snap = engine.snapshot();
    assert_eq!(snap.goals.len(), 2);
    // Both goals are present. Same-millisecond creations tie on `created` and break
    // by a random UUID, so assert presence rather than strict order.
    assert!(snap.goals.iter().any(|g| g.objective == "first"));
    assert!(snap.goals.iter().any(|g| g.objective == "second"));
    // A goal the user adds starts Paused (and not armed): the user reviews it and
    // resumes it before the agent starts working.
    assert!(
        snap.goals.iter().all(|g| g.phase == harness_surface::GoalPhase::Paused),
        "user-added goals start Paused"
    );
    assert!(snap.goals.iter().all(|g| !g.activated), "and are not armed until resumed");
}

#[test]
fn adding_a_user_goal_queues_it_and_the_agent_keeps_working() {
    // Adding a goal asks for nothing yet: it starts Paused, and the agent's own Active goal — which
    // may be mid-round — keeps running. It used to be removed on creation, which the operator met as
    // *"the new one gets paused (correctly), the existing one that was active gets removed"*: a
    // destructive side effect of an action that only queues work, and one they could not reproduce
    // from the panel because a user goal and an agent goal look the same there.
    let mut engine = goal_test_engine();
    let agent_goal = engine.goals_system().create("agent plan", 5).unwrap().0;
    engine.persist_goals();
    assert_eq!(engine.goals_system().get(&agent_goal.goal_id).unwrap().origin, harness_surface::GoalOrigin::Agent);

    let user_goal = engine.create_goal("user goal", 5);

    let live = engine.goals();
    assert_eq!(live.len(), 2, "both goals are live: the agent's work and the user's queued goal");
    let queued = live.iter().find(|g| g.goal_id == user_goal.goal_id).expect("the user's goal");
    assert_eq!(queued.origin, harness_surface::GoalOrigin::User);
    assert_eq!(queued.phase, harness_surface::GoalPhase::Paused, "the new goal is queued, not started");
    let running = engine.goals_system().get(&agent_goal.goal_id).expect("the agent's goal is still there");
    assert_eq!(running.phase, harness_surface::GoalPhase::Active, "and the agent's goal keeps working");
    assert_ne!(running.phase, harness_surface::GoalPhase::Complete, "nothing was soft-deleted");
}

#[test]
fn engine_restore_loads_goals_disarmed() {
    // A persisted log carrying a goal event replays the goal into the engine,
    // Disarmed (Invariant #5).
    let mut log = harness_surface::EventLog::new();
    log.append_goal_change(harness_surface::GoalChangePayload {
        goal_id: "g1".into(),
        revision: 2,
        objective: "do a thing".into(),
        phase: harness_surface::GoalPhase::Active,
        origin: harness_surface::GoalOrigin::Agent,
        blocker: None,
        max_goal_rounds: 10,
        rounds_started: 1,
        updated: 5,
    });
    let events = log.events().to_vec();
    let mut engine = goal_test_engine();
    engine.restore(&events);
    let goal = engine.snapshot().goals.into_iter().next().expect("the goal restored");
    assert_eq!(goal.objective, "do a thing");
    assert_eq!(goal.origin, harness_surface::GoalOrigin::Agent, "restore preserves who created the goal");
    assert!(!goal.activated, "a restored goal loads Disarmed so a restart cannot auto-drive a runaway loop");
}

#[test]
fn engine_resolve_folds_an_attributed_goal_message_with_attribution() {
    let mut engine = goal_test_engine();
    engine.append_attributed_goal_message(harness_surface::AttributedGoalMessage {
        goal_id: "g1".into(),
        revision: 3,
        round: 1,
        text: "continue".into(),
        turn: 0,
        step: 0,
    });
    let messages = engine.resolve();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user", "a goal continuation resolves to a user message");
    assert_eq!(messages[0].name.as_deref(), Some("goal:g1@3"));
}

#[test]
fn engine_append_attributed_goal_message_folds_a_user_row() {
    let mut engine = goal_test_engine();
    engine.append_attributed_goal_message(harness_surface::AttributedGoalMessage {
        goal_id: "g1".into(),
        revision: 1,
        round: 1,
        text: "keep going".into(),
        turn: 0,
        step: 0,
    });
    // The continuation folds a visible row and stays on the surface (resolve).
    let snap = engine.snapshot();
    assert_eq!(snap.messages.len(), 1);
    assert_eq!(snap.messages[0].role, "user");
    assert_eq!(snap.rows.iter().map(|view| &view.row).filter(|r| matches!(r, MessageRow::User { .. })).count(), 1);
}

#[test]
fn hub_registers_a_session_with_persisted_goals_disarmed() {
    // A persisted session whose log carries a goal event restores the goal Disarmed
    // (the same path `fork` uses, since it copies the log then re-registers).
    let mut log = harness_surface::EventLog::new();
    log.append_goal_change(harness_surface::GoalChangePayload {
        goal_id: "g1".into(),
        revision: 1,
        objective: "do a thing".into(),
        phase: harness_surface::GoalPhase::Active,
        origin: harness_surface::GoalOrigin::Agent,
        blocker: None,
        max_goal_rounds: 5,
        rounds_started: 0,
        updated: 1,
    });
    let events = log.events().to_vec();
    let mut session = db_session("g1", "ws1", "Chat");
    session.events = events;
    let hub = hub_with_db("goal-register");
    hub.register_live(session);
    let goals = hub.snapshot("g1").unwrap().goals;
    assert_eq!(goals.len(), 1);
    assert!(!goals[0].activated, "a restored/forked goal loads Disarmed");
}

/// A fresh router over a hub with one live session (fresh temp DB per call).
///
/// The session is **routed**: resuming a goal is refused without a provider and a model to run it on
/// (see `resuming_a_goal_without_a_route_is_refused`), so these REST tests start from the state an
/// operator's session is in — one that can actually run a turn.
fn goal_router(session_id: &str) -> Router {
    let n = GOAL_ROUTER_CALLS.fetch_add(1, Ordering::Relaxed);
    let tag = format!("goal-rest-{session_id}-{n}");
    let hub = hub_with_db(&tag);
    hub.register_live(db_session(session_id, "ws", "RestSession"));
    route_session(&hub, session_id);
    router(hub)
}

#[tokio::test]
async fn goal_api_create_and_lists_goals() {
    let app = goal_router("s1");
    // Create a goal with a round cap.
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "ship the release", "max_goal_rounds": 7 }))).await;
    assert_eq!(status, StatusCode::OK, "create returns the snapshot: {body}");
    assert_eq!(body["objective"], "ship the release");
    // A user-added goal starts Paused: it only drives once the user resumes it.
    assert_eq!(body["phase"], "paused");
    assert!(body["goal_id"].as_str().unwrap().len() > 0);
    let goal_id = body["goal_id"].as_str().unwrap().to_string();
    let revision = body["revision"].as_u64().unwrap() as u32;

    // A second goal on the same session.
    let (status, _second) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "write docs" }))).await;
    assert_eq!(status, StatusCode::OK);

    // Listing returns both goals as a bare JSON array (like the other list
    // endpoints). `get_goals()` is oldest-first, but ties on the shared
    // millisecond `created` timestamp and falls back to the random UUID, so
    // assert position-independently.
    let (status, body) = goal_api(&app, goal_get("/api/goals?session_id=s1")).await;
    assert_eq!(status, StatusCode::OK);
    let goals = body.as_array().expect("a JSON array of goals");
    assert_eq!(goals.len(), 2);
    let by_id: HashMap<String, &serde_json::Value> = goals.iter().map(|g| (g["goal_id"].as_str().unwrap().to_string(), g)).collect();
    // The first-created goal is reachable by its id.
    assert_eq!(by_id[&goal_id]["objective"], "ship the release");
    assert_eq!(by_id[&goal_id]["max_goal_rounds"], 7);
    // The revision persisted matches what `create` returned.
    assert_eq!(by_id[&goal_id]["revision"].as_u64(), Some(revision as u64));
    // The second goal is present too.
    assert!(by_id.values().any(|g| g["objective"] == "write docs"));
}

#[tokio::test]
async fn resuming_a_user_goal_removes_agent_goals_created_while_it_was_paused() {
    // The user creates a goal (Paused); the agent may add its own while it waits.
    // Activating the user's goal asserts priority and removes the agent's goal.
    let hub = hub_with_db("goal-rest-purge-resume");
    hub.register_live(db_session("s1", "ws", "RestSession"));
    route_session(&hub, "s1");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let app = router(hub.clone());

    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "user goal" }))).await;
    assert_eq!(status, StatusCode::OK, "create: {body}");
    let user_goal_id = body["goal_id"].as_str().unwrap().to_string();
    let revision = body["revision"].as_u64().unwrap();

    // The agent adds a goal of its own while the user goal is Paused.
    let agent_goal = bridge.goals_system().create("agent plan", 5).unwrap().0;
    bridge.persist_goals();
    assert!(bridge.goals().iter().any(|g| g.goal_id == agent_goal.goal_id), "the agent goal is live");

    // The user activates theirs: the agent's competing goal is removed.
    let (status, body) = goal_api(
        &app,
        goal_post(
            &format!("/api/goals/{user_goal_id}/transition"),
            serde_json::json!({ "session_id": "s1", "action": "resume", "revision": revision }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resume: {body}");
    assert_eq!(body["phase"], "active");
    assert!(
        !bridge.goals().iter().any(|g| g.goal_id == agent_goal.goal_id),
        "the agent goal was purged when the user activated their goal",
    );
    assert_eq!(
        bridge.goals_system().get(&agent_goal.goal_id).unwrap().phase,
        harness_surface::GoalPhase::Complete,
        "the agent goal is soft-deleted, not lost from the log",
    );
}

#[tokio::test]
async fn goal_api_create_unknown_session_is_404() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "nope", "objective": "nowhere" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown session is 404: {body}");
}

#[tokio::test]
async fn bulk_goals_apply_an_action_to_every_live_goal() {
    // Backs the modal's "Resume all" / "Pause all" / "Remove all" buttons: one call
    // applies the action to every live goal and returns the remaining list.
    let app = goal_router("s1");
    let (_, first) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "one" }))).await;
    let one = first["goal_id"].as_str().unwrap().to_string();
    let rev = first["revision"].as_u64().unwrap();
    // Make the first goal Active so the two goals differ.
    let (status, activated) = goal_api(
        &app,
        goal_post(&format!("/api/goals/{one}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume", "revision": rev })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    let (_, second) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "two" }))).await;
    let two = second["goal_id"].as_str().unwrap().to_string();

    // Resume all: only the Paused goal changes; both end Active.
    let (status, body) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    assert_eq!(status, StatusCode::OK, "resume all: {body}");
    assert_eq!(body["changed"].as_u64(), Some(1), "only the paused goal changed: {body}");
    let phase_of = |body: &serde_json::Value, id: &str| {
        body["goals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["goal_id"].as_str() == Some(id))
            .map(|g| g["phase"].as_str().unwrap().to_string())
    };
    assert_eq!(phase_of(&body, &one).as_deref(), Some("active"));
    assert_eq!(phase_of(&body, &two).as_deref(), Some("active"));

    // Pause all: both stop.
    let (status, body) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "pause" }))).await;
    assert_eq!(status, StatusCode::OK, "pause all: {body}");
    assert_eq!(body["changed"].as_u64(), Some(2));
    assert!(body["goals"].as_array().unwrap().iter().all(|g| g["phase"] == "paused"));

    // Remove all: no live goals remain, and the listing agrees.
    let (status, body) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "clear" }))).await;
    assert_eq!(status, StatusCode::OK, "remove all: {body}");
    assert_eq!(body["changed"].as_u64(), Some(2));
    assert!(body["goals"].as_array().unwrap().is_empty());
    let (_, listed) = goal_api(&app, goal_get("/api/goals?session_id=s1")).await;
    assert!(listed.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn bulk_goals_rejects_an_unknown_action_and_an_unknown_session() {
    let app = goal_router("s1");
    let (status, _) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "explode" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an unknown bulk action is a 400");
    let (status, _) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "nope", "action": "pause" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown session is a 404");
}

#[tokio::test]
async fn goal_api_transition_resumes_pauses_then_completes() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "do a thing" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "paused", "a user-added goal starts Paused");
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    // Resume arms it...
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    assert_eq!(status, StatusCode::OK, "resume returns the snapshot: {body}");
    assert_eq!(body["phase"], "active");

    // ...pause it again, then resume and complete it.
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "pause" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "paused");
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "active");
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "complete" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "complete");
}

/// **An empty session's goal runs.** The operator creates a goal in a session nothing has been sent
/// to, presses Resume, and the work starts — which it could not, because the session had no route on
/// the server at all: the composer's (`provider`, `model`) pick lived in the browser until a *send*
/// carried it. The resume now carries it, exactly as a message does.
#[tokio::test]
async fn resuming_a_goal_carries_the_route_it_is_given() {
    let hub = hub_with_db("goal-rest-route-adopted");
    hub.register_live(db_session("s1", "ws", "FreshSession"));
    // The provider is declared in the deployment; the session has simply never been told to use it.
    route_session(&hub, "s1");
    hub.get_bridge("s1").expect("bridge").set_model(None);
    assert_eq!(hub.session_route("s1"), Some((Some("test".into()), None)), "the session has no model yet");
    let app = router(hub.clone());

    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "tidy the workspace" }))).await;
    assert_eq!(status, StatusCode::OK, "create: {body}");
    assert_eq!(body["phase"], "paused", "a user goal starts Paused");
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    // What the goals panel now sends: the route the operator picked in the composer.
    let (status, body) = goal_api(
        &app,
        goal_post(
            &format!("/api/goals/{goal_id}/transition"),
            serde_json::json!({ "session_id": "s1", "action": "resume", "provider": "test", "model": "test-model" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resume with a route: {body}");
    assert_eq!(body["phase"], "active");
    assert_eq!(
        hub.session_route("s1"),
        Some((Some("test".into()), Some("test-model".into()))),
        "the route the resume carried is the session's route now"
    );
}

/// A goal cannot be **activated** without a route: the harness keeps no default model, so the
/// operator's pick is the only one there is. The refusal names what to pick and leaves the goal
/// Paused — the state they can act on — instead of Active with nothing running.
#[tokio::test]
async fn resuming_a_goal_without_a_route_is_refused_and_leaves_it_paused() {
    let hub = hub_with_db("goal-rest-no-route");
    hub.register_live(db_session("s1", "ws", "UnroutedSession"));
    // The deployment declares the provider; nothing has picked it for this session yet, which is the
    // state a session opened but never sent to is in.
    route_session(&hub, "s1");
    hub.get_bridge("s1").expect("bridge").set_model(None);
    assert_eq!(hub.session_route("s1"), Some((Some("test".into()), None)), "the session has no model");
    let app = router(hub.clone());

    let (_, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "work with no model" }))).await;
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a route-less resume is refused: {body}");
    assert_eq!(body["code"], "no_model_route");
    assert!(
        body["detail"].as_str().unwrap_or_default().contains("pick one"),
        "the refusal says what to do about it: {body}"
    );
    let goal = hub.get_bridge("s1").unwrap().goals().into_iter().find(|g| g.goal_id == goal_id).expect("the goal is still there");
    assert_eq!(goal.phase, harness_surface::GoalPhase::Paused, "it stays Paused, not Active-and-undriven");
    assert!(!goal.activated, "and it is not armed for a drive");

    // Half a route is no route: a provider alone cannot run a turn either.
    let (status, _) = goal_api(
        &app,
        goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume", "provider": "test" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a provider with no model is refused too");

    // …and carrying both halves is what makes it runnable.
    let (_, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume", "provider": "test", "model": "test-model" }))).await;
    assert_eq!(body["phase"], "active", "the route makes it runnable: {body}");
}

/// **A provider that is not declared is not a route either.** The pick is only half the answer: a
/// provider the deployment no longer declares cannot build a client, so a goal resumed onto it would
/// fail at the drive — the same silence, one layer down.
#[tokio::test]
async fn a_provider_the_deployment_does_not_declare_is_not_a_route() {
    let hub = hub_with_db("goal-rest-ghost-provider");
    hub.register_live(db_session("s1", "ws", "UnroutedSession"));
    assert_eq!(hub.session_route("s1"), Some((None, None)), "nothing has been picked for this session");
    let app = router(hub.clone());
    let (_, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "work on a ghost" }))).await;
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    let (status, body) = goal_api(
        &app,
        goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume", "provider": "ghost", "model": "m" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "an undeclared provider is refused: {body}");
    assert_eq!(body["code"], "no_model_route");
}

/// "Resume all" is the same promise as one resume, so it is refused the same way — but only when it
/// would actually activate something: a batch whose goals are already Active runs no round, and
/// refusing it would name a problem the operator cannot fix from that button.
#[tokio::test]
async fn bulk_resume_without_a_route_is_refused_only_when_it_would_activate_a_goal() {
    let hub = hub_with_db("goal-rest-bulk-no-route");
    hub.register_live(db_session("s1", "ws", "UnroutedSession"));
    // The provider is declared in the deployment, but this session has picked nothing at all — the
    // empty session of the report.
    route_session(&hub, "s1");
    let bridge = hub.get_bridge("s1").expect("bridge");
    bridge.set_provider(None);
    bridge.set_model(None);
    assert_eq!(hub.session_route("s1"), Some((None, None)), "the session has no route at all");
    let app = router(hub.clone());
    let (_, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "work with no model" }))).await;
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    let (status, body) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "resume all with no route is refused: {body}");
    assert_eq!(body["code"], "no_model_route");
    let goal = hub.get_bridge("s1").unwrap().goals().into_iter().find(|g| g.goal_id == goal_id).expect("the goal is still there");
    assert_eq!(goal.phase, harness_surface::GoalPhase::Paused);

    // Pause all is untouched by the rule, and a resume all that carries the route is accepted.
    let (status, _) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "pause" }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = goal_api(&app, goal_post("/api/goals/bulk", serde_json::json!({ "session_id": "s1", "action": "resume", "provider": "test", "model": "test-model" }))).await;
    assert_eq!(status, StatusCode::OK, "resume all with a route: {body}");
    assert_eq!(body["changed"].as_u64(), Some(1));
}

/// The operator **edits** a goal from the management modal, and the edit is what the round
/// driver will read.
///
/// A user-added goal starts Paused, so an edit that required an Active goal would be
/// unreachable exactly where it is wanted: the operator would have to resume the agent onto the
/// wording they are about to replace. Any unfinished goal can be rewritten; a Complete one is
/// gone from every view, and a goal a round is driving is refused by the state machine.
#[tokio::test]
async fn goal_api_edits_an_unfinished_goal_and_persists_it() {
    let dir = temp_db("goal-edit");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let app = router(hub.clone());

    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": s.id, "objective": "first wording" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "paused", "a user-added goal starts Paused");
    let goal_id = body["goal_id"].as_str().unwrap().to_string();
    let revision = body["revision"].as_u64().unwrap();

    // Edit it while it is Paused, with the revision the modal read.
    let (status, body) = goal_api(
        &app,
        goal_post(
            &format!("/api/goals/{goal_id}/transition"),
            serde_json::json!({ "session_id": s.id, "action": "edit", "objective": "second wording", "revision": revision }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "editing a paused goal: {body}");
    assert_eq!(body["objective"], "second wording");
    assert_eq!(body["phase"], "paused", "an edit is not a resume");
    assert_eq!(body["revision"].as_u64().unwrap(), revision + 1, "the edit is its own revision");

    // The revision the modal read is now stale, and the CAS says so rather than overwriting.
    let (status, body) = goal_api(
        &app,
        goal_post(
            &format!("/api/goals/{goal_id}/transition"),
            serde_json::json!({ "session_id": s.id, "action": "edit", "objective": "third wording", "revision": revision }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale revision is a conflict: {body}");

    // …and the wording the operator saved is the one the list serves (a bare JSON array).
    let (status, listing) = goal_api(&app, goal_get(&format!("/api/goals?session_id={}", s.id))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listing[0]["objective"], "second wording", "{listing}");

    // It is written with the session, so a restart serves the same wording (the goal text is
    // the operator's, and a restart that brought the old one back would be a silent revert).
    drop(app);
    drop(hub);
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|stored| stored.id == s.id).expect("the session is on disk");
    let id = second.register_live(stored);
    assert_eq!(second.get_bridge(&id).unwrap().goals()[0].objective, "second wording");
}

#[tokio::test]
async fn goal_api_transition_unknown_goal_is_404() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals/does-not-exist/transition", serde_json::json!({ "session_id": "s1", "action": "pause" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown goal is 404: {body}");
}

#[tokio::test]
async fn goal_api_transition_conflicting_revision_is_409() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "do a thing" }))).await;
    assert_eq!(status, StatusCode::OK);
    let goal_id = body["goal_id"].as_str().unwrap().to_string();
    // A stale/wrong revision must surface as a CAS conflict.
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "pause", "revision": 999999 }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale revision is 409: {body}");
}

#[tokio::test]
async fn goal_api_transition_unknown_action_is_400() {
    let app = goal_router("s1");
    let (_status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "do a thing" }))).await;
    let goal_id = body["goal_id"].as_str().unwrap().to_string();
    // A known goal with an unknown verb fails in the handler (400), not the router.
    let (status, body) = goal_api(&app, goal_post(&format!("/api/goals/{goal_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "banana" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an unknown action is 400: {body}");
}

#[tokio::test]
async fn goal_api_delete_removes_the_goal() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "do a thing" }))).await;
    assert_eq!(status, StatusCode::OK, "create returns the snapshot: {body}");
    let goal_id = body["goal_id"].as_str().unwrap().to_string();

    // Deleting removes the goal from the session's live list entirely.
    let (status, body) = goal_api(&app, goal_delete(&format!("/api/goals/{goal_id}"), "s1")).await;
    assert_eq!(status, StatusCode::OK, "delete returns 200: {body}");
    assert_eq!(body["status"], "deleted");
    assert_eq!(body["goals"].as_array().map(Vec::len), Some(0), "the delete response lists no remaining goals: {body}");
    let (status, body) = goal_api(&app, goal_get("/api/goals?session_id=s1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().map(Vec::len), Some(0), "a deleted goal is not listed");

    // Deleting a goal on an unknown session is 404.
    let (status, _body) = goal_api(&app, goal_delete(&format!("/api/goals/{goal_id}"), "nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn completing_a_goal_removes_it_from_the_list() {
    let app = goal_router("s1");
    let (status, body) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "finish the thing" }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let goal_id = body["goal_id"].as_str().unwrap().to_string();
    // A second goal stays put while the first finishes.
    goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "the next thing" }))).await;
    assert_eq!(goal_api(&app, goal_get("/api/goals?session_id=s1")).await.1.as_array().unwrap().len(), 2);

    let (status, _body) = goal_api(&app, goal_post(
        &format!("/api/goals/{goal_id}/transition"),
        serde_json::json!({ "session_id": "s1", "action": "complete" }),
    ))
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = goal_api(&app, goal_get("/api/goals?session_id=s1")).await;
    let listed: Vec<&str> = body.as_array().unwrap().iter().map(|g| g["goal_id"].as_str().unwrap()).collect();
    assert!(!listed.contains(&goal_id.as_str()), "a completed goal is not listed: {body}");
    assert_eq!(listed.len(), 1, "the other goal is untouched");
}

#[tokio::test]
async fn creating_and_resuming_a_goal_wakes_the_idle_session() {
    use tower::ServiceExt;
    let hub = hub_with_db("goal-wake");
    let mut started = hub.take_notifications();
    hub.register_live(db_session("s1", "ws1", "Chat"));
    // A goal can only be resumed onto a model (see the route-less refusal below), so the session
    // starts from the state a working one is in; the test is about the **wake** the resume sends.
    route_session(&hub, "s1");
    let mut turns = started.try_recv().expect("the session's turn queue");
    assert_eq!(turns.id, "s1");

    // Adding a goal over REST does NOT wake the session: it starts Paused. The
    // resume below is what starts the work.
    let resp = router(hub.clone())
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/goals")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({ "session_id": "s1", "objective": "ship it", "max_goal_rounds": 3 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(turns.rx.try_recv().is_err(), "a paused goal does not wake the drive task");

    let goal_id = hub.get_bridge("s1").unwrap().goals()[0].goal_id.clone();

    async fn transition(hub: &SessionHub, goal_id: &str, action: &str) -> StatusCode {
        use tower::ServiceExt;
        router(hub.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri(format!("/api/goals/{goal_id}/transition"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "session_id": "s1", "action": action }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    // Resuming re-arms the goal, so it wakes the session — the wake-up an
    // agent-created (already Active) goal gets straight from creation.
    assert_eq!(transition(&hub, &goal_id, "resume").await, StatusCode::OK);
    assert_eq!(turns.rx.try_recv().unwrap(), TurnRequest::Goals, "resuming wakes the drive task");

    // A pause is not a wake-up.
    assert_eq!(transition(&hub, &goal_id, "pause").await, StatusCode::OK);
    assert!(turns.rx.try_recv().is_err(), "pausing does not wake the session");
}

/// Drain the live channel, returning every `GoalChange` it holds.
fn drained_goal_changes(live: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> Vec<harness_surface::GoalChangePayload> {
    let mut changes = Vec::new();
    while let Ok(event) = live.try_recv() {
        if let SessionEvent::GoalChange { change } = event {
            changes.push(change);
        }
    }
    changes
}

/// The **live** half of the goal surface: a goal tool mutates the goal system in memory, and the
/// diff that turns that change into a `GoalChange` event must run in the step the tool returns.
///
/// Reported from the front end: *"the front-end does not update the goal when it is created by the
/// agent, when it's completed by the agent it does not update."* The mutation was real and persisted
/// at the end of the turn (or of an autonomous round), so a turn that created a goal and then kept
/// working left the panel stale for as long as the turn ran. `append_tool_result_with_meta` is where
/// every tool result lands, so the flush belongs there.
#[test]
fn a_tool_result_broadcasts_the_goal_change_it_caused() {
    let dir = temp_db("goal-tool-flush");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let bridge = hub.get_bridge(&s.id).expect("bridge");
    let mut live = bridge.events_rx();

    // Exactly what the `create_goal` tool does, with no turn around it.
    let (created, _event) = bridge.goals_system().create("ship the release", 3).unwrap();
    assert!(
        drained_goal_changes(&mut live).is_empty(),
        "the mutation is in memory until the tool returns: nothing is broadcast yet"
    );

    // …and the tool's result is the step that flushes it.
    bridge.append_tool_result("call-goal".into(), format!("Goal {} created.", created.goal_id));
    let changes = drained_goal_changes(&mut live);
    assert!(
        changes.iter().any(|change| {
            change.goal_id == created.goal_id && change.phase == harness_surface::GoalPhase::Active
        }),
        "the creation is on the live stream in the step the tool returned: {changes:?}"
    );

    // A completion is the same step: the panel drops the goal without a reload.
    let revision = bridge.goals_system().get(&created.goal_id).expect("the goal").revision;
    bridge.goals_system().complete(&created.goal_id, revision).unwrap();
    bridge.append_tool_result("call-goal-done".into(), "Goal completed.".into());
    let changes = drained_goal_changes(&mut live);
    assert!(
        changes.iter().any(|change| {
            change.goal_id == created.goal_id && change.phase == harness_surface::GoalPhase::Complete
        }),
        "the completion is on the live stream in the step the tool returned: {changes:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
