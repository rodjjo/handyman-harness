//! Context pressure, summarization and the compaction endpoints.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[test]
fn the_snapshot_carries_the_checkpoint_a_compaction_pass_is_writing() {
    // Stage 2 is a *model call*, so for a large context it is tens of seconds in which the
    // transcript stops moving. The fragments the drive loop streams must therefore reach both
    // the live socket and a browser that (re)connects mid-call, and they must never become
    // conversation rows — the committed checkpoint is a context node, not a transcript of
    // fragments.
    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    let seed = EngineSeed {
        id: "compaction-view".into(),
        workspace: "ws".into(),
        name: "compaction-view".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let mut engine = SessionEngine::new(seed, Box::new(engine::StubSummarizer), EngineConfig::default(), String::new(), tx);
    let rows_before = engine.rows().len();

    // Nothing is compacting in an idle session.
    assert_eq!(engine.snapshot().compaction, None);

    engine.note_compaction_thinking("deciding what to keep");
    engine.note_compaction_progress("Session passphrase: ZEBRA-3.");
    engine.note_compaction_progress(" Codename: MERIDIAN-3.");

    let view = engine.snapshot().compaction.expect("the pass is visible while it runs");
    assert!(view.active, "a pass with fragments in flight is active");
    assert_eq!(view.text, "Session passphrase: ZEBRA-3. Codename: MERIDIAN-3.");
    assert_eq!(view.thinking, "deciding what to keep");
    assert_eq!(engine.rows().len(), rows_before, "compaction fragments are never rows");

    // The live stream carries the fragments (so a connected browser watches them grow), with
    // the wire tags the frontend folds.
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event);
    }
    assert!(matches!(seen.first(), Some(SessionEvent::CompactionThinking { text }) if text == "deciding what to keep"));
    assert!(matches!(seen.get(1), Some(SessionEvent::CompactionProgress { text }) if text == "Session passphrase: ZEBRA-3."));
    let json = serde_json::to_value(&seen[1]).expect("serializes");
    assert_eq!(json["type"], "CompactionProgress");
    assert_eq!(json["text"], "Session passphrase: ZEBRA-3.");

    // The turn's end is what clears the live view (the checkpoint text is worth reading for
    // as long as the turn runs, and is a context node from then on).
    engine.record(&SessionEvent::TurnEnd { reason: "finished".to_string() });
    assert_eq!(engine.snapshot().compaction, None);
}

#[test]
fn the_summarizer_maps_a_response_and_refuses_an_empty_one() {
    use engine::summarization_from;
    use harness_client::api::{ChatCompletionResponse, Choice, ResponseMessage, Usage};

    let response = |content: Option<&str>, usage: Option<Usage>| ChatCompletionResponse {
        id: "cmpl-1".into(),
        object: "chat.completion".into(),
        choices: vec![Choice {
            index: 0,
            message: ResponseMessage { role: "assistant".into(), content: content.map(str::to_string), tool_calls: None },
            finish_reason: Some("stop".into()),
        }],
        usage,
    };

    let usage = Usage { prompt_tokens: 100, completion_tokens: 20, total_tokens: 120, cache_read_tokens: 0, cache_write_tokens: 0 };
    let mapped = summarization_from(response(Some("  checkpoint text  "), Some(usage.clone())), "http://host/v1".into(), "m".into(), 8192)
        .expect("a checkpoint maps");
    assert_eq!(mapped.text, "checkpoint text", "the text is trimmed");
    assert_eq!(mapped.provider, "http://host/v1");
    assert_eq!(mapped.model, "m");
    assert_eq!(mapped.max_tokens, 8192);
    assert_eq!(mapped.usage, Some(usage), "the call's usage is carried for the compaction event");

    // The answers that must never become a checkpoint: nothing at all, and whitespace.
    for empty in [None, Some(""), Some("   \n\t ")] {
        let error = summarization_from(response(empty, None), "p".into(), "m".into(), 8192)
            .expect_err("an empty checkpoint is refused");
        assert!(error.contains("no checkpoint text"), "{error}");
    }
    // A response with no choices is a failure too, not an empty checkpoint.
    let no_choices = ChatCompletionResponse { id: "x".into(), object: String::new(), choices: Vec::new(), usage: None };
    assert!(summarization_from(no_choices, "p".into(), "m".into(), 1).is_err());
}

#[tokio::test]
async fn compaction_endpoint_refuses_an_empty_or_working_session_and_queues_the_rest() {
    use tower::ServiceExt;
    let hub = hub_with_db("compaction-http");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let mut turns = hub.take_notifications().try_recv().expect("the session's turn queue");
    assert_eq!(turns.id, s.id);

    let compact = |hub: &SessionHub, id: &str| {
        router(hub.clone()).oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/session/compaction")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&serde_json::json!({ "session_id": id })).unwrap()))
                .unwrap(),
        )
    };

    // A session with **no conversation yet** has nothing to summarize: refused with the sentence,
    // and nothing is queued for its drive task.
    let empty = compact(&hub, &s.id).await.unwrap();
    assert_eq!(empty.status(), StatusCode::CONFLICT);
    let empty_body: serde_json::Value = serde_json::from_str(&body_string(empty).await).unwrap();
    assert!(empty_body["error"].as_str().unwrap().contains("no conversation yet"), "{empty_body}");
    assert!(turns.rx.try_recv().is_err(), "a refused compaction wakes nothing");

    // A session that is **working** is refused too: a pass would race the turn writing the context.
    let bridge = hub.get_bridge(&s.id).expect("bridge");
    bridge.append_user("hello".to_string());
    bridge.append_turn_start();
    let working = compact(&hub, &s.id).await.unwrap();
    assert_eq!(working.status(), StatusCode::CONFLICT);
    let working_body: serde_json::Value = serde_json::from_str(&body_string(working).await).unwrap();
    assert!(working_body["error"].as_str().unwrap().contains("is working"), "{working_body}");
    assert!(turns.rx.try_recv().is_err(), "a refused compaction wakes nothing");

    // Idle and with a conversation: accepted, and the pass is **queued** to the session's own drive
    // task (where the automatic one runs) rather than run inside this request.
    bridge.append_turn_finished();
    let ok = compact(&hub, &s.id).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let ok_body: serde_json::Value = serde_json::from_str(&body_string(ok).await).unwrap();
    assert_eq!(ok_body["status"], "ok");
    assert_eq!(turns.rx.try_recv().expect("the pass was queued"), TurnRequest::Compact);

    // An unknown session is a 404, like every other per-session route.
    let missing = compact(&hub, "missing").await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

/// A conversation whose head cannot be retained: six tool pairs in a 60-token window.
///
/// Shared by the compaction tests below, which all need a *compactable* transcript — one that
/// is over pressure and has a head worth shadowing.
fn compactable_conversation(engine: &mut SessionEngine) {
    use harness_client::api::FunctionCall;
    for i in 0..6 {
        engine.append_user(format!("question {i}"));
        engine.append_assistant(
            None,
            Some(vec![ToolCall {
                id: format!("call_{i}"),
                kind: "function".into(),
                function: FunctionCall { name: "f".into(), arguments: "{}".into() },
            }]),
        );
        engine.append_tool_result(format!("call_{i}"), "result".repeat(10));
    }
    // Re-price the meter from the resolved transcript, as the orchestrator does per message;
    // the engine only tracks pressure from `update_context`.
    engine.update_context("", "", &engine.resolve());
    assert!(engine.over_pressure(), "the window must be over pressure");
}

/// A session with a compactable conversation and the given summarizer.
fn compactable_engine(id: &str, summarizer: Box<dyn harness_compaction::Summarizer + Send>) -> SessionEngine {
    let (tx, _rx) = tokio::sync::broadcast::channel(64);
    let seed = EngineSeed {
        id: id.into(),
        workspace: "ws".into(),
        name: id.into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let mut config = EngineConfig::default();
    config.context_window = 60; // small window: a compactable conversation is over pressure
    let mut engine = SessionEngine::new(seed, summarizer, config, String::new(), tx);
    compactable_conversation(&mut engine);
    engine
}

#[test]
fn a_finished_compaction_leaves_no_live_view() {
    // The live view exists to show the pass *while it runs*. Keeping it after the commit was
    // the reported bug: the strip above the composer went on saying "compacting context…" (so
    // the ordinary "deep diving…" feedback never came back for the rest of the turn), and the
    // Composing tab kept a panel for a pass that was already over.
    let mut engine = compactable_engine("live-view", Box::new(engine::StubSummarizer));

    let plan = engine.begin_compaction(0).expect("planning works").expect("the head is compactable");
    engine.note_compaction_progress("half a checkpoint");
    let view = engine.snapshot().compaction.expect("the pass is visible while it runs");
    assert!(view.active, "{view:?}");

    engine
        .finish_compaction(
            plan,
            harness_compaction::Summarization {
                text: "checkpoint".into(),
                provider: "test".into(),
                model: "test".into(),
                max_tokens: 0,
                usage: None,
            },
        )
        .expect("the shrinking summary commits");
    assert_eq!(engine.snapshot().compaction, None, "a finished pass leaves no live view");

    // The committed checkpoint is still on the surface — the live *view* is what goes away.
    assert!(
        engine.resolve().iter().any(|m| m.content.as_deref().unwrap_or("").contains("<compacted-summary>checkpoint</compacted-summary>")),
        "the checkpoint itself must remain in the transcript",
    );
}

#[test]
fn a_restored_session_shows_the_conversation_the_live_one_did() {
    // The regression a compaction used to hide: the *live* rows held every turn the reader had
    // watched, while a restore rebuilt them from the model's surface — where the summarized span
    // had become a checkpoint. So a restart silently deleted the middle of the conversation (and
    // took the "See more" pages with it, because the remaining window looked like everything).
    let mut engine = compactable_engine("restore-after-compaction", Box::new(ShrinkingSummarizer("checkpoint".into())));
    let outcome = engine.run_compaction(0);
    assert!(outcome.is_ok(), "the pass commits: {outcome:?}");
    let live = engine.snapshot();
    let live_texts: Vec<String> = live
        .rows
        .iter()
        .filter_map(|view| match &view.row {
            MessageRow::User { text, .. } | MessageRow::Content { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(live_texts.iter().any(|text| text == "question 0"), "the live view kept the early turns");

    let events = engine.events().to_vec();
    let mut restored = goal_test_engine();
    restored.restore(&events);
    let after = restored.snapshot();
    let after_texts: Vec<String> = after
        .rows
        .iter()
        .filter_map(|view| match &view.row {
            MessageRow::User { text, .. } | MessageRow::Content { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(after_texts, live_texts, "a reload shows the same conversation");
    assert_eq!(after.message_count, live.message_count, "and counts the same messages");
    assert!(
        !after_texts.iter().any(|text| text.contains("<compacted-summary>")),
        "the checkpoint is context for the model, not a row the reader wrote: {after_texts:?}",
    );
    // Every row the live view had is still there, with the same kind, in the same order.
    let kinds = |snapshot: &Session| snapshot.rows.iter().map(|view| row_kind(&view.row)).collect::<Vec<_>>();
    assert_eq!(kinds(&after), kinds(&live));

    // …and with a long enough conversation the history behind the window is reachable **after a
    // restart**: the window says there is more, and walking back reaches the turn a compaction
    // summarized.
    let mut long = compactable_engine("restore-after-compaction-long", Box::new(ShrinkingSummarizer("checkpoint".into())));
    long.run_compaction(0).expect("the pass commits");
    long_history(&mut long, 150);
    let mut restored = goal_test_engine();
    restored.restore(&long.events());

    let (window, base, has_more) = restored.row_window();
    assert!(has_more, "the window is a window: {} rows", window.len());
    let mut cursor = base.expect("a cursor");
    let mut pages = 0;
    // The walk stops on the page with nothing older behind it, and *that* page's first
    // row is the conversation's first turn — so the value is the loop's result, rather
    // than a variable assigned once per iteration and read only after the last one.
    let first_row = loop {
        let page = restored.page_before(cursor, engine::PAGE_ROWS).expect("a page behind the cursor");
        cursor = page.base_seq;
        pages += 1;
        if !page.has_more {
            break page.rows[0].clone();
        }
        assert!(pages < 50, "the walk terminates");
    };
    assert!(pages >= 2, "the conversation takes several pages, took {pages}");
    assert!(
        matches!(&first_row.row, MessageRow::User { text, .. } if text == "question 0"),
        "the walk reaches the conversation's first turn",
    );
}

/// The row's kind, for comparing two snapshots row by row.
fn row_kind(row: &MessageRow) -> &'static str {
    match row {
        MessageRow::User { .. } => "user",
        MessageRow::Instructions { .. } => "instructions",
        MessageRow::SystemPrompt { .. } => "system_prompt",
        MessageRow::Thinking { .. } => "thinking",
        MessageRow::Content { .. } => "content",
        MessageRow::ToolCalls { .. } => "tool_calls",
        MessageRow::ToolResult { .. } => "tool_result",
        MessageRow::Stopped { .. } => "stopped",
        MessageRow::Error { .. } => "error",
    }
}

#[test]
fn engine_compacts_a_long_tool_result_conversation() {
    let mut engine = compactable_engine("c", Box::new(ShrinkingSummarizer("checkpoint".into())));

    // run_compaction summarizes the compactable head and records its lifecycle
    // events (Invariant #2 never splits a tool pair; Invariant #3 stays local).
    let outcome = engine.run_compaction(0);
    assert!(outcome.is_ok(), "compaction should commit a shrinking summary (got {:?})", outcome);

    let summaries: Vec<_> = engine.events().iter().filter(|e| matches!(e, harness_surface::Event::CompactionSummary { .. })).collect();
    assert!(!summaries.is_empty(), "a compaction summary should be recorded");
    let ends: Vec<_> = engine.events().iter().filter(|e| matches!(e, harness_surface::Event::CompactionEnd { .. })).collect();
    assert_eq!(ends.len(), 1, "exactly one compaction end closes the pass");
}

#[test]
fn appended_conversation_alone_raises_pressure() {
    // Regression: the context price must track the transcript as it grows.
    // Appends fold nothing, so every pressure read re-prices; without that a
    // fresh session's price stays at its initial value and a small (or forced)
    // window could never make compaction fire.
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "p".into(),
        workspace: "ws".into(),
        name: "p".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let mut config = EngineConfig::default();
    config.context_window = 60;
    let mut engine = SessionEngine::new(seed, Box::new(ShrinkingSummarizer("checkpoint".into())), config, String::new(), tx);

    assert!(!engine.over_pressure(), "an empty session starts under pressure");

    // No manual `update_context`: appending a large node is enough.
    engine.append_user("x".repeat(400));
    assert!(engine.over_pressure(), "appending a large node must trip the threshold");

    // The occupancy read reports the same, current pressure.
    let occ = engine.occupancy();
    assert_eq!(occ.context_window, 60);
    assert!(
        occ.pressure_tokens as f64 / occ.context_window as f64 >= 0.80,
        "occupancy must report the fresh price, got {occ:?}"
    );
}
