//! The pending-message queue: steering, editing, holding and restart.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[test]
fn the_engine_inbox_queues_steers_and_claims_in_delivery_order() {
    use harness_surface::InboxTarget;
    let mut engine = goal_test_engine();
    let mut rx = engine.events_rx();
    engine.inbox_append(InboxTarget::NextTurn, pending("q1", "queued"));
    engine.inbox_append(InboxTarget::NextStep, pending("s1", "steer"));

    // The snapshot lists the inbox in delivery order: steering before queued.
    let snapshot = engine.snapshot();
    assert_eq!(
        snapshot.inbox.iter().map(|m| (m.id.as_str(), m.placement.as_str())).collect::<Vec<_>>(),
        [("s1", "steering"), ("q1", "queued")]
    );
    // …and every change was broadcast so a browser mirrors it.
    let mut latest = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Inbox { messages, held } = event {
            assert!(!held, "nothing stopped this session");
            latest = Some(messages);
        }
    }
    assert_eq!(latest.map(|m| m.len()), Some(2), "the inbox view was pushed");

    // A turn boundary claims every steer and exactly one queued prompt, in that order.
    let claimed = engine.inbox_claim(InboxTarget::NextTurn);
    assert_eq!(claimed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["s1", "q1"]);
    assert!(!engine.inbox().has_pending());
    assert!(engine.snapshot().inbox.is_empty());
}

#[test]
fn steering_a_queued_message_moves_it_to_the_running_turn() {
    use harness_surface::InboxTarget;
    let mut engine = goal_test_engine();
    engine.inbox_append(InboxTarget::NextTurn, pending("q1", "queued"));
    assert!(engine.inbox_steer("q1"), "the queued message moved");
    let inbox = engine.inbox();
    assert!(inbox.next_turn.is_empty());
    assert_eq!(inbox.next_step.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["q1"]);
    assert!(!engine.inbox_steer("missing"), "only a queued message can be steered");
    // The identity moved rather than being duplicated.
    assert_eq!(engine.snapshot().inbox.len(), 1);
}

#[test]
fn a_pending_message_can_be_edited_and_removed() {
    use harness_surface::InboxTarget;
    let mut engine = goal_test_engine();
    engine.inbox_append(InboxTarget::NextTurn, pending("q1", "original"));
    assert!(engine.inbox_replace("q1", pending("q1", "edited")));
    assert_eq!(engine.inbox().next_turn[0].text, "edited");
    assert!(!engine.inbox_replace("missing", pending("x", "x")), "an unknown id is not pending");
    assert!(engine.inbox_remove("q1"));
    assert!(!engine.inbox().has_pending());
    assert!(!engine.inbox_remove("q1"), "removing twice is not an error, just false");
}

#[test]
fn a_restored_session_replays_its_pending_inbox() {
    use harness_surface::InboxTarget;
    let mut engine = goal_test_engine();
    engine.inbox_append(InboxTarget::NextTurn, pending("q1", "queued"));
    engine.inbox_append(InboxTarget::NextStep, pending("s1", "steer"));
    // A stop held it before the restart.
    engine.hold_inbox();
    assert!(engine.snapshot().inbox_held);
    let events = engine.events().to_vec();

    let mut restored = goal_test_engine();
    restored.restore(&events);
    let inbox = restored.inbox();
    assert_eq!(inbox.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["q1"]);
    assert_eq!(inbox.next_step.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["s1"]);
    // The hold comes back with it: a restart must not resume a queue the operator stopped.
    assert!(restored.inbox_held());
    assert!(restored.snapshot().inbox_held);
    assert!(restored.inbox_claim(InboxTarget::NextTurn).is_empty(), "a held inbox claims nothing");
}

/// A message handed over while the agent is busy is **on disk before any turn runs it**.
///
/// This is the reported bug: the operator sends (or steers) a message during a long think → tool
/// → think loop, the harness is stopped and started again, and the message is gone. The window is
/// real because the drive task is *busy* for all of it — a tool round can run for minutes — so
/// the write cannot wait for the drive loop's next persist. This hub has no drive task at all,
/// which is that window taken to its limit.
#[tokio::test]
async fn a_message_handed_over_before_a_restart_is_already_on_disk() {
    let dir = temp_db("inbox-durable");
    let _ = std::fs::remove_dir_all(&dir);
    let first = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = first.create_workspace("proj", "/proj").unwrap();
    let s = first.create_session(&ws.id, "chat").unwrap();
    route_session(&first, &s.id);
    let response = post_json(&first, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "queued while the agent worked" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "accepted", "{body}");
    let response = post_json(&first, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "steered while the agent worked", "mode": "steer" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "accepted", "{body}");

    // The restart: a second hub over the same directory, and nothing in memory to fall back on.
    drop(first);
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|stored| stored.id == s.id).expect("the session is on disk");
    let id = second.register_live(stored);
    let inbox = second.get_bridge(&id).unwrap().inbox();
    assert_eq!(
        inbox.next_turn.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["queued while the agent worked"],
        "the queued message was written with the session, not left in memory"
    );
    assert_eq!(
        inbox.next_step.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["steered while the agent worked"],
        "and the steer kept its place on the running turn's list"
    );
}

/// Editing, steering and dropping a pending message are each written as they happen too: a
/// restart shows the operator's own copy of the queue, not the state it had before they touched
/// it.
#[tokio::test]
async fn a_restart_shows_the_queue_as_the_operator_edited_it() {
    let dir = temp_db("inbox-durable-edits");
    let _ = std::fs::remove_dir_all(&dir);
    let first = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = first.create_workspace("proj", "/proj").unwrap();
    let s = first.create_session(&ws.id, "chat").unwrap();
    route_session(&first, &s.id);

    let mut item_ids = Vec::new();
    for message in ["edit me", "steer me", "drop me"] {
        let response = post_json(&first, "/api/chat", serde_json::json!({ "session_id": s.id, "message": message })).await;
        let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        item_ids.push(body["item_id"].as_str().expect("an item id").to_string());
    }
    let (edit_id, steer_id, drop_id) = (item_ids[0].clone(), item_ids[1].clone(), item_ids[2].clone());

    let response = send_json(&first, axum::http::Method::PATCH, &format!("/api/sessions/{}/inbox/{edit_id}", s.id), serde_json::json!({ "text": "edited before the restart" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    let response = post_json(&first, &format!("/api/sessions/{}/inbox/{steer_id}/steer", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    let response = send_json(&first, axum::http::Method::DELETE, &format!("/api/sessions/{}/inbox/{drop_id}", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");

    drop(first);
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|stored| stored.id == s.id).expect("the session is on disk");
    let id = second.register_live(stored);
    let inbox = second.get_bridge(&id).unwrap().inbox();
    assert_eq!(
        inbox.next_turn.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["edited before the restart"],
        "the edit is the operator's text, not the message they first wrote"
    );
    assert_eq!(
        inbox.next_step.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["steer me"],
        "and the steer is still steering the running turn"
    );
    assert!(
        inbox.locate(&drop_id).is_none(),
        "the message they dropped did not come back with the restart"
    );
}

#[tokio::test]
async fn a_stop_holds_the_pending_inbox_and_the_next_instruction_releases_it() {
    use harness_surface::InboxTarget;
    let hub = hub_with_db("inbox-hold");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);
    let bridge = hub.get_bridge(&s.id).unwrap();

    // Two messages the harness is already holding, one of them steered.
    let _ = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "held queued" })).await;
    let _ = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "held steer", "mode": "steer" })).await;
    let _ = rx.try_recv();

    // Stop: the queue is kept — and the steer, which has no step boundary to be read at any
    // more, goes back onto it in front of what was queued before it.
    hub.stop(&s.id);
    assert!(bridge.inbox_held());
    assert!(bridge.snapshot().inbox_held, "the browser is told the queue is held");
    assert_eq!(bridge.inbox().next_step.len(), 0, "nothing is left steering a turn that is over");
    assert_eq!(
        bridge.inbox().next_turn.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["held steer", "held queued"]
    );
    assert!(bridge.inbox_claim(InboxTarget::NextTurn).is_empty(), "the wake behind a held message runs nothing");
    assert!(bridge.inbox_claim(InboxTarget::NextStep).is_empty());

    // The operator's next instruction releases it — and what was held goes first, one prompt per
    // turn, in order, with the new instruction last.
    let body: serde_json::Value =
        serde_json::from_str(&body_string(post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "carry on" })).await).await)
            .unwrap();
    assert_eq!(body["status"], "accepted", "{body}");
    assert!(!bridge.inbox_held());
    let claimed = bridge.inbox_claim(InboxTarget::NextTurn);
    assert_eq!(
        claimed.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["held steer"],
        "the message that was held first, in its own turn"
    );
    let claimed = bridge.inbox_claim(InboxTarget::NextTurn);
    assert_eq!(
        claimed.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["held queued"],
        "then the one queued before the stop"
    );
    assert_eq!(bridge.inbox().next_turn.len(), 1, "the new instruction is queued for its own turn");
}

#[test]
fn a_held_inbox_survives_a_database_round_trip() {
    // The restart a stop usually precedes is the whole point of the hold being in the log, so
    // the *file* has to carry it — not just an in-memory restore.
    use harness_surface::InboxTarget;
    let dir = temp_db("inbox-hold-roundtrip");
    let _ = std::fs::remove_dir_all(&dir);
    let first = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = first.create_workspace("proj", "/proj").unwrap();
    let s = first.create_session(&ws.id, "chat").unwrap();
    route_session(&first, &s.id);
    let sid = s.id.clone();
    let bridge = first.get_bridge(&sid).unwrap();
    bridge.inbox_append(InboxTarget::NextTurn, pending("q1", "held across the restart"));
    bridge.hold_inbox();
    first.persist(&sid).expect("persisted");
    drop(first);

    // A second hub over the same directory, as a restart builds.
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|s| s.id == sid).expect("the session is on disk");
    assert!(
        stored.events.iter().any(|e| matches!(e, harness_surface::Event::InboxHeld { held: true, .. })),
        "the hold was written to the session file: {:?}",
        stored.events.iter().filter(|e| matches!(e, harness_surface::Event::InboxSpliced { .. } | harness_surface::Event::InboxHeld { .. })).collect::<Vec<_>>()
    );
    let id = second.register_live(stored);
    let restored = second.get_bridge(&id).unwrap();
    assert!(restored.inbox_held(), "a restart must not resume a stopped queue");
    assert_eq!(restored.inbox().next_turn.len(), 1);
    assert!(restored.inbox_claim(InboxTarget::NextTurn).is_empty());
}

#[test]
fn a_stop_demotes_steering_to_the_queue_in_order() {
    // The turn a steer was steering into is over, so it is an ordinary pending prompt again: the
    // row must stop claiming a running turn, and it must run in its own turn, in order, ahead of
    // what was queued after it.
    use harness_surface::InboxTarget;
    let mut engine = goal_test_engine();
    engine.inbox_append(InboxTarget::NextTurn, pending("q1", "queued"));
    engine.inbox_append(InboxTarget::NextStep, pending("s1", "steer one"));
    engine.inbox_append(InboxTarget::NextStep, pending("s2", "steer two"));

    engine.demote_steering();

    let inbox = engine.inbox();
    assert!(inbox.next_step.is_empty(), "nothing is left on the steering list");
    assert_eq!(
        inbox.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["s1", "s2", "q1"],
        "the demoted messages keep their order, in front of what was already queued"
    );
    // The snapshot — what a browser renders — says queued for every row, in delivery order.
    assert_eq!(
        engine.snapshot().inbox.iter().map(|m| (m.id.as_str(), m.placement.as_str())).collect::<Vec<_>>(),
        [("s1", "queued"), ("s2", "queued"), ("q1", "queued")]
    );
}

#[tokio::test]
async fn resuming_a_goal_releases_a_stopped_inbox() {
    use harness_surface::InboxTarget;
    let dir = temp_db("inbox-goal-resume");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);
    let bridge = hub.get_bridge(&s.id).unwrap();

    let _ = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "kept", "mode": "steer" })).await;
    let _ = rx.try_recv();
    hub.stop(&s.id);
    assert!(bridge.inbox_held(), "the stop holds the queue");
    assert_eq!(bridge.inbox().next_step.len(), 0, "the stop pushed the steer back onto the queue");
    assert_eq!(bridge.inbox().next_turn.len(), 1);

    // Activating (or resuming) a goal is the operator asking for work: it releases the hold, so
    // the pending message is claimable and runs before the goal's first round.
    hub.enqueue_goal_drive(&s.id).expect("goal drive");
    assert!(!bridge.inbox_held(), "resuming a goal releases the hold");
    assert_eq!(rx.try_recv().expect("the goal wake"), TurnRequest::Goals);
    assert_eq!(
        bridge.inbox_claim(InboxTarget::NextTurn).iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["kept"],
        "the pending message is claimable again"
    );

    // …and the release is the operator's own queue state, so it is written where a restart reads
    // it: the session must not come back still holding a queue they had already let go of.
    drop(hub);
    let second = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let stored = second.list_sessions(&ws.id).into_iter().find(|stored| stored.id == s.id).expect("the session is on disk");
    let id = second.register_live(stored);
    assert!(!second.get_bridge(&id).unwrap().inbox_held(), "the released hold did not come back with the restart");
}

#[tokio::test]
async fn steering_a_held_message_is_asking_for_work_again() {
    let hub = hub_with_db("inbox-hold-steer");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);
    let bridge = hub.get_bridge(&s.id).unwrap();

    let body: serde_json::Value =
        serde_json::from_str(&body_string(post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "kept" })).await).await)
            .unwrap();
    let item = body["item_id"].as_str().expect("an item id").to_string();
    let _ = rx.try_recv();
    hub.stop(&s.id);
    assert!(bridge.inbox_held());

    // Clicking Steer is the operator asking for this message to run now, so it lets go of the
    // hold — otherwise the click would be one that did nothing.
    let response = post_json(&hub, &format!("/api/sessions/{}/inbox/{item}/steer", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    assert!(!bridge.inbox_held());
    assert_eq!(rx.try_recv().expect("the steer wakes the session"), TurnRequest::Inbox);
    assert_eq!(bridge.inbox_claim(harness_surface::InboxTarget::NextStep).len(), 1);
}

#[tokio::test]
async fn the_stop_control_pauses_the_sessions_active_goals() {
    // The browser's Stop is the user telling this session to stop working, so the goals it
    // was driving must end **Paused** — not Active (even disarmed), which the next user turn
    // could pick back up without asking. Paused is also what makes the state honest: nothing
    // is driving it, and only an explicit Resume starts it again.
    let dir = temp_db("stop-pauses-goals");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::new(&dir).unwrap();
    // The workspace has to exist: persisting a session checks it (a session never outlives
    // the workspace it belongs to).
    let ws = db.create_workspace("ws1", "/tmp/ws1").expect("workspace");
    let hub = SessionHub::new(db.clone(), SessionEngine::default_factory());
    let app = router(hub.clone());

    hub.register_live(db_session("s1", &ws.id, "S"));
    hub.register_live(db_session("s2", &ws.id, "Other"));
    // Both sessions can run a turn: a resume is refused on a session with no model to run the goal
    // on (see `tests::goals::resuming_a_goal_without_a_route_is_refused`), and this test is about
    // what a **stop** does to goals that were really driving.
    route_session(&hub, "s1");
    route_session(&hub, "s2");

    // Two goals in s1: one Active (the user resumed it), one Paused; and one Active in s2
    // that this stop must not touch.
    let (_, first) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "ship it" }))).await;
    let active_id = first["goal_id"].as_str().unwrap().to_string();
    let (_, second) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s1", "objective": "also this" }))).await;
    let paused_id = second["goal_id"].as_str().unwrap().to_string();
    let (_, other) = goal_api(&app, goal_post("/api/goals", serde_json::json!({ "session_id": "s2", "objective": "someone else's" }))).await;
    let other_id = other["goal_id"].as_str().unwrap().to_string();
    // A user-created goal starts Paused; resume the first (and s2's) to make them Active.
    goal_api(&app, goal_post(&format!("/api/goals/{active_id}/transition"), serde_json::json!({ "session_id": "s1", "action": "resume" }))).await;
    goal_api(&app, goal_post(&format!("/api/goals/{other_id}/transition"), serde_json::json!({ "session_id": "s2", "action": "resume" }))).await;
    let before = hub.snapshot("s1").expect("snapshot");
    assert_eq!(
        before.goals.iter().find(|goal| goal.goal_id == active_id).unwrap().phase,
        harness_surface::GoalPhase::Active,
    );
    let paused_revision = before.goals.iter().find(|goal| goal.goal_id == paused_id).unwrap().revision;

    // The Stop control.
    let (status, _) = goal_api(&app, goal_post("/api/stop", serde_json::json!({ "session_id": "s1" }))).await;
    assert_eq!(status, StatusCode::OK);

    let after = hub.snapshot("s1").expect("snapshot");
    let stopped = after.goals.iter().find(|goal| goal.goal_id == active_id).expect("the goal survives the stop");
    assert_eq!(stopped.phase, harness_surface::GoalPhase::Paused, "the goal the session was driving is paused");
    assert!(!stopped.activated, "and disarmed, so nothing drives it until a resume");
    assert!(stopped.revision > before.goals.iter().find(|g| g.goal_id == active_id).unwrap().revision);
    // The already-Paused goal is untouched (a stop is not a bulk reset)…
    let untouched = after.goals.iter().find(|goal| goal.goal_id == paused_id).expect("still there");
    assert_eq!(untouched.phase, harness_surface::GoalPhase::Paused);
    assert_eq!(untouched.revision, paused_revision);
    // …and another session's work is none of this stop's business.
    let other_after = hub.snapshot("s2").expect("snapshot");
    assert_eq!(
        other_after.goals.iter().find(|goal| goal.goal_id == other_id).unwrap().phase,
        harness_surface::GoalPhase::Active,
    );

    // The pause is **durable**: the session file carries the paused GoalChange, so a
    // restart replays a Paused goal rather than an Active one. (Goal mutations only live in
    // the log until someone persists the session; the stop does that itself.)
    let stored = db.load_session("s1").expect("the session file is readable").expect("the session was persisted");
    // Reloading the *persisted log* is the honest check: the pause is only durable if it
    // reached the file, not merely the live log. (A restored engine loads goals disarmed,
    // so the phase in the log is what the operator will see after a restart.)
    let mut reloaded = goal_test_engine();
    reloaded.restore(&stored.events);
    let phases: Vec<harness_surface::GoalPhase> = reloaded
        .events()
        .iter()
        .filter_map(|event| match event {
            harness_surface::Event::GoalChange { change, .. } if change.goal_id == active_id => Some(change.phase),
            _ => None,
        })
        .collect();
    assert_eq!(phases.last(), Some(&harness_surface::GoalPhase::Paused), "the persisted log ends paused: {phases:?}");

    // A second stop is harmless (nothing Active is left in s1).
    let (status, _) = goal_api(&app, goal_post("/api/stop", serde_json::json!({ "session_id": "s1" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hub.snapshot("s1").unwrap().goals.iter().find(|goal| goal.goal_id == active_id).unwrap().phase,
        harness_surface::GoalPhase::Paused,
    );

    let _ = std::fs::remove_dir_all(&dir);
}
