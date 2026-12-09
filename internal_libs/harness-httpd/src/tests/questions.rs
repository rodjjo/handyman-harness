//! The ask_user_question handshake and the stop control.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// The one question every handshake test asks.
fn question_batch() -> Vec<UserQuestion> {
    vec![UserQuestion {
        id: "q".into(),
        question: "Which way?".into(),
        header: None,
        options: vec![
            harness_user_question::UserQuestionOption { label: "A (Recommended)".into(), description: None },
            harness_user_question::UserQuestionOption { label: "B".into(), description: None },
        ],
        multi_select: false,
        detail: None,
        intent: None,
    }]
}

#[test]
fn asking_without_a_connected_browser_is_refused() {
    let hub = hub_with_db("uq-no-provider");
    hub.register_live(db_session("s1", "ws", "Questions"));
    let bridge = hub.get_bridge("s1").expect("bridge");
    let err = bridge.ask(&human("s1"), question_batch()).expect_err("no browser");
    assert_eq!(err, UserQuestionError::NoProvider);
    assert!(bridge.pending_question().is_none(), "nothing was parked");
}

#[test]
fn a_second_question_cannot_replace_the_first() {
    let (hub, _rx) = question_fixture("uq-already-pending");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let _first = bridge.ask(&human("s1"), question_batch()).expect("asked");
    let err = bridge.ask(&human("s1"), question_batch()).expect_err("second");
    assert_eq!(err, UserQuestionError::AlreadyPending);
    assert!(bridge.pending_question().is_some(), "the first question is still pending");
}

#[tokio::test]
async fn the_answer_endpoint_releases_the_suspended_turn() {
    let (hub, mut rx) = question_fixture("uq-answer");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let app = router(hub.clone());

    let receiver = bridge.ask(&human("s1"), question_batch()).expect("asked");

    // The browser got the question, and the snapshot carries it so a reconnect
    // (or a reload) re-renders it.
    let events = drain(&mut rx);
    assert!(
        matches!(events.as_slice(), [SessionEvent::UserQuestion { questions, .. }] if questions.len() == 1),
        "expected one UserQuestion event, got {events:?}"
    );
    let snapshot = bridge.snapshot();
    assert!(snapshot.questions_enabled);
    let pending = snapshot.pending_question.clone().expect("pending question in the snapshot");
    assert_eq!(pending.questions[0].id, "q");

    // A batch naming an unknown option is rejected and the question stays pending,
    // so the user can correct it instead of losing the turn.
    let (status, _) = question_api(
        &app,
        question_post(
            "/api/sessions/s1/user-question/answer",
            serde_json::json!({ "answers": [{ "id": "q", "selected": ["Nope"] }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(bridge.pending_question().is_some(), "the question survives a bad batch");

    // The real answer resolves the tool call.
    let (status, body) = question_api(
        &app,
        question_post(
            "/api/sessions/s1/user-question/answer",
            serde_json::json!({ "answers": [{ "id": "q", "selected": ["A (Recommended)"] }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["question_id"], pending.question_id);
    let answers = receiver.await.expect("resolved").expect("ok");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].selected, vec!["A (Recommended)"]);
    assert!(bridge.pending_question().is_none());
    assert!(
        drain(&mut rx).iter().any(|event| matches!(event, SessionEvent::UserQuestionResolved { .. })),
        "the browser is told the composer can come back"
    );

    // Answering again is a conflict, not a second resolution.
    let (status, _) = question_api(
        &app,
        question_post("/api/sessions/s1/user-question/answer", serde_json::json!({ "answers": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cancelling_and_stopping_release_the_wait_with_the_specs_errors() {
    // "Chat about it" / the Abort button: the tool fails with ASK_CANCELLED.
    let (hub, _rx) = question_fixture("uq-cancel");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let app = router(hub.clone());
    let receiver = bridge.ask(&human("s1"), question_batch()).expect("asked");
    let (status, _) = question_api(&app, question_post("/api/sessions/s1/user-question/cancel", serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receiver.await.expect("resolved").expect_err("cancelled"), UserQuestionError::AskCancelled);
    // Idempotent: cancelling again is a no-op, not an error.
    let (status, _) = question_api(&app, question_post("/api/sessions/s1/user-question/cancel", serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::OK);

    // "Stop Generation": the aborted question is resolved before the abort signal,
    // because a suspended turn is not polling the abort channel.
    let (hub, _rx) = question_fixture("uq-stop");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let receiver = bridge.ask(&human("s1"), question_batch()).expect("asked");
    hub.stop("s1");
    assert_eq!(receiver.await.expect("resolved").expect_err("aborted"), UserQuestionError::AskAborted);
    assert!(bridge.pending_question().is_none());
}

#[tokio::test]
async fn the_questions_toggle_refuses_the_tool_and_surfaces_in_the_snapshot() {
    let (hub, mut rx) = question_fixture("uq-enabled");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let app = router(hub.clone());

    let (status, body) = question_api(
        &app,
        question_post("/api/sessions/s1/user-question/enabled", serde_json::json!({ "enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["questions_enabled"], false);
    assert!(!bridge.snapshot().questions_enabled, "the composer reads it from the snapshot");
    assert!(
        drain(&mut rx).iter().any(|event| matches!(event, SessionEvent::UserQuestionsEnabled { enabled: false })),
        "a second tab stays in sync"
    );

    let err = bridge.ask(&human("s1"), question_batch()).expect_err("disabled");
    assert_eq!(err, UserQuestionError::QuestionsDisabled);
    assert!(bridge.pending_question().is_none());

    // Re-enabling restores asking.
    let (status, _) = question_api(
        &app,
        question_post("/api/sessions/s1/user-question/enabled", serde_json::json!({ "enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _receiver = bridge.ask(&human("s1"), question_batch()).expect("asking is back on");
}
