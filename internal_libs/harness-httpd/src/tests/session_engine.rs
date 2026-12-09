//! The session engine's log, its rows, its usage and its paging window.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

use crate::routes::websocket::WsEnvelope;

#[test]
fn engine_appends_and_derives_messages() {
    // The engine appends through the bridge and derives the transcript + rows.
    let bridge = SessionBridge::default();
    bridge.append_user("hi".to_string());
    bridge.append_assistant(Some("there".to_string()), None);
    let snap = bridge.snapshot();
    assert_eq!(snap.messages.len(), 2);
    assert_eq!(snap.messages[0].role, "user");
    assert_eq!(snap.messages[1].role, "assistant");
    assert_eq!(snap.rows.len(), 2);
}

#[test]
fn engine_restores_messages_from_events() {
    // A persisted log replays into the derived transcript on load.
    let mut log = harness_surface::EventLog::new();
    log.append_user("hi".to_string());
    log.append_assistant(Some("there".to_string()), None);
    let events = log.events().to_vec();
    let db_session = harness_database::Session {
        id: "s1".to_string(),
        workspace: "ws1".to_string(),
        name: "Chat".to_string(),
        model: None,
        provider: None,
        created: harness_database::today(),
        messages: Vec::new(),
        events,
        visibility: harness_database::VISIBILITY_LISTING.to_string(),
    };
    let hub = hub_with_db("restore");
    hub.register_live(db_session);
    let snap = hub.snapshot("s1").unwrap();
    assert_eq!(snap.messages.len(), 2);
    assert_eq!(snap.messages[0].role, "user");
    assert_eq!(snap.messages[1].role, "assistant");
}

#[test]
fn a_retried_attempt_drops_the_partial_answer_it_had_streamed() {
    // A provider whose body stops mid-answer (`http error: error decoding response body`) never
    // finished that reply. The retry is announced with `discard_partial`, and the session drops
    // the attempt's live rows — so the operator sees the retried answer, not half of the dead one
    // followed by the whole of the good one. The durable transcript never held them (an assistant
    // node lands at the round's finish), which is why a reload was always clean.
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    engine.append_user("hi".to_string());
    engine.record(&SessionEvent::Thinking { text: "half a thought".to_string() });
    engine.record(&SessionEvent::Content { text: "half an answer".to_string() });
    engine.record(&SessionEvent::ToolCall { index: 0, call_id: "c1".to_string(), name: Some("read".to_string()), arguments: "{\"pa".to_string() });
    engine.record(&SessionEvent::ProviderRetry {
        attempt: 1,
        delay_ms: 5000,
        error: "http error: error decoding response body".to_string(),
        discard_partial: true,
    });
    let snapshot = engine.snapshot();
    assert!(
        !snapshot.rows.iter().any(|view| matches!(view.row, MessageRow::Content { .. } | MessageRow::Thinking { .. })),
        "the partial attempt's rows are gone: {:?}",
        snapshot.rows
    );
    assert!(snapshot.composing.is_empty(), "and its composing tool call went with them");
    assert!(snapshot.retry.is_some(), "while the wait itself is still shown");
    assert!(
        matches!(snapshot.rows.last().map(|view| &view.row), Some(MessageRow::User { .. })),
        "what came before is untouched: {:?}",
        snapshot.rows
    );

    // A request that never streamed anything passes `discard_partial: false`, and nothing is
    // dropped: the flag is what distinguishes the two, not the event alone.
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    engine.record(&SessionEvent::Content { text: "still here".to_string() });
    engine.record(&SessionEvent::ProviderRetry {
        attempt: 1,
        delay_ms: 5000,
        error: "http error: connection refused".to_string(),
        discard_partial: false,
    });
    assert!(
        engine.snapshot().rows.iter().any(|view| matches!(view.row, MessageRow::Content { .. })),
        "a connect failure discards nothing"
    );
}

#[test]
fn restored_rows_keep_the_streamed_thinking() {
    // Thinking never reaches the model (it is not part of the transcript), but it *is*
    // part of what the user watched — so a restored session must re-render it, in the
    // same position it streamed in.
    let mut engine = goal_test_engine();
    engine.append_user("hi".to_string());
    engine.append_thinking("Weighing the options.".to_string());
    engine.append_assistant(Some("here you go".to_string()), None);
    let events = engine.events().to_vec();
    assert_eq!(engine.resolve().len(), 2, "the transcript is user + assistant only");

    let mut restored = goal_test_engine();
    restored.restore(&events);
    let rows = restored.snapshot().rows;
    let kinds: Vec<&str> = rows
        .iter()
        .map(|view| match &view.row {
            MessageRow::User { .. } => "user",
            MessageRow::Instructions { .. } => "instructions",
            MessageRow::SystemPrompt { .. } => "system_prompt",
            MessageRow::Thinking { .. } => "thinking",
            MessageRow::Content { .. } => "content",
            MessageRow::ToolCalls { .. } => "tool_calls",
            MessageRow::ToolResult { .. } => "tool_result",
            MessageRow::Stopped { .. } => "stopped",
            MessageRow::Error { .. } => "error",
        })
        .collect();
    assert_eq!(kinds, ["user", "thinking", "content"], "thinking is re-interleaved in place");
    let thinking = rows
        .iter()
        .find_map(|view| match &view.row {
            MessageRow::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .expect("the thinking row survived");
    assert_eq!(thinking, "Weighing the options.");
    assert_eq!(restored.resolve().len(), 2, "and the transcript is still thinking-free");
}

#[test]
fn engine_restores_cumulative_usage_from_the_log() {
    // Invariant #1: persist → reload → token metrics match. A committed
    // response's usage is written to the log and re-folded on restore, so the
    // status bar's numerator survives a restart.
    let mut engine = goal_test_engine();
    let usage = harness_client::api::Usage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        cache_read_tokens: 40,
        cache_write_tokens: 10,
    };
    engine.observe_usage(Some(&usage));
    engine.commit_usage();

    let before = engine.snapshot().usage.expect("a live meter reports usage");
    assert_eq!(before.used, 120);
    assert_eq!(before.uncached_input, 50); // 100 − 40 − 10
    assert_eq!(before.output, 20);
    assert!(
        engine.events().iter().any(|e| matches!(e, harness_surface::Event::UsageCommit { .. })),
        "commit_usage writes a UsageCommit to the log"
    );

    // A fresh engine replaying that log lands on the same numbers.
    let mut restored = goal_test_engine();
    restored.restore(engine.events());
    let after = restored.snapshot().usage.expect("a restored meter reports usage");
    assert_eq!(after.used, before.used);
    assert_eq!(after.uncached_input, before.uncached_input);
    assert_eq!(after.output, before.output);
    assert_eq!(after.cache_read, before.cache_read);
    assert_eq!(after.cache_write, before.cache_write);
}

#[test]
fn commit_usage_broadcasts_the_live_totals() {
    // The status bar must track a running turn, not just the numbers that were
    // true when the websocket connected: each committed response broadcasts the
    // cumulative usage plus the context window it is measured against.
    let mut engine = goal_test_engine();
    let rows_before = engine.rows().len();
    let mut events = engine.events_rx();

    let usage = harness_client::api::Usage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        cache_read_tokens: 40,
        cache_write_tokens: 10,
    };
    engine.observe_usage(Some(&usage));
    engine.commit_usage();

    let mut live = None;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Usage { usage, context_length } = event {
            live = Some((usage, context_length));
        }
    }
    let (usage, context_length) = live.expect("commit_usage broadcasts a Usage event");
    assert_eq!(usage.used, 120);
    assert_eq!(usage.uncached_input, 50); // 100 − 40 − 10
    assert_eq!(usage.output, 20);
    assert_eq!(usage.cache_read, 40);
    assert!(context_length > 0, "the denominator rides along");
    assert_eq!(engine.rows().len(), rows_before, "usage is metadata, never a row");

    // The wire shape the browser folds (`type` tag + both fields).
    let json = serde_json::to_value(SessionEvent::Usage { usage, context_length }).expect("serializes");
    assert_eq!(json["type"], "Usage");
    assert_eq!(json["usage"]["used"], 120);
    assert_eq!(json["context_length"], context_length);
}

#[test]
fn forced_context_window_factory_overrides_the_default_for_every_engine() {
    // The `--force-ctx-size` hook: the forced window must reach the meter (the
    // status bar's denominator and the compaction trigger) on every session.
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "forced".into(),
        workspace: "ws".into(),
        name: "forced".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };

    let engine = SessionEngine::default_factory_with_context_window(Some(4096))(seed.clone(), tx.clone());
    assert_eq!(engine.snapshot().context_length, 4096);

    // Unset (or a nonsensical 0) keeps the built-in default.
    let engine = SessionEngine::default_factory_with_context_window(None)(seed.clone(), tx.clone());
    assert_eq!(engine.snapshot().context_length, engine::DEFAULT_CONTEXT_WINDOW);
    let engine = SessionEngine::default_factory_with_context_window(Some(0))(seed, tx);
    assert_eq!(engine.snapshot().context_length, engine::DEFAULT_CONTEXT_WINDOW);
}

#[test]
fn the_snapshot_carries_the_context_occupancy_of_the_real_envelope() {
    // Regression: the engine was booted with a placeholder system prompt and *no*
    // tool schemas, so the occupancy it reported (and priced pressure against)
    // missed thousands of tokens that every request actually sends.
    use harness_metering::{price_context, price_text};
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "occupancy".into(),
        workspace: "ws".into(),
        name: "occupancy".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let prompt = "You are handyman-harness, a careful coding agent.";
    let tool_schemas = r#"[{"type":"function","function":{"name":"read","description":"Read a file from the workspace."}}]"#;
    let mut config = EngineConfig::default();
    config.system_prompt = prompt.to_string();
    let mut engine = SessionEngine::new(seed, Box::new(engine::StubSummarizer), config, tool_schemas.to_string(), tx);
    engine.append_user("hello".to_string());

    let messages = engine.resolve();
    let expected = price_context(prompt, tool_schemas, &messages);
    assert_eq!(engine.snapshot().pressure_tokens, expected);
    assert!(
        engine.snapshot().pressure_tokens > price_text(prompt),
        "the occupancy includes the prompt and the tools, not just the transcript",
    );
    // The breakdown reports both halves of the envelope.
    let occupancy = engine.occupancy();
    assert_eq!(occupancy.breakdown.system_prompt, price_text(prompt));
    assert_eq!(occupancy.breakdown.tool_schemas, price_text(tool_schemas));
    assert!(occupancy.breakdown.tool_schemas > 0, "the tools are priced");
}

#[test]
fn the_production_factory_boots_engines_with_the_real_prompt_and_tools() {
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "factory".into(),
        workspace: "ws".into(),
        name: "factory".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let tool_schemas = r#"[{"type":"function","function":{"name":"bash","description":"Run a shell command."}}]"#;
    let factory = SessionEngine::engine_factory(
        Some(8192),
        harness_context::InstructionsConfig::default().without_user_home(),
        "Configured prompt".to_string(),
        Arc::new(move |_seed: &EngineSeed| tool_schemas.to_string()),
        // This test is about the envelope the factory boots with, so the stub summarizer is
        // fine (and its empty answer is refused by the engine rather than committed).
        crate::SummarizerChoice::Stub,
    );
    let engine = factory(seed, tx);
    assert_eq!(engine.system_prompt(), "Configured prompt");
    assert_eq!(engine.tool_schemas(), tool_schemas);
    assert_eq!(engine.snapshot().context_length, 8192);
    assert!(engine.snapshot().pressure_tokens > 0, "the booted envelope is priced");
}

#[test]
fn committing_a_response_broadcasts_the_refreshed_occupancy() {
    // The occupancy must be re-priced before it is broadcast: a round appends to
    // the transcript, and the live `ContextPressure` is what the status bar reads.
    let mut engine = goal_test_engine();
    let mut rx = engine.events_rx();
    engine.append_user("x".repeat(4000));
    // `occupancy` re-prices the meter, so `expected` is the price of the transcript as it now
    // stands (not the price installed before the round appended to it).
    let expected = engine.occupancy().pressure_tokens;

    engine.observe_usage(Some(&harness_client::api::Usage {
        prompt_tokens: expected,
        completion_tokens: 2,
        total_tokens: expected + 2,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    engine.commit_usage();

    let mut latest = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::ContextPressure { current_tokens, .. } = event {
            latest = Some(current_tokens);
        }
    }
    assert_eq!(latest, Some(expected), "the broadcast occupancy matches the transcript");

    // …and it follows the provider's own count for this content. A transcript the character
    // heuristic under-prices (tool output, code) must not keep reporting the optimistic number:
    // the response's exact `prompt_tokens` calibrate the broadcast.
    engine.append_user("y".repeat(4000));
    let grown = engine.occupancy().pressure_tokens;
    let provider_count = grown * 3;
    engine.observe_usage(Some(&harness_client::api::Usage {
        prompt_tokens: provider_count,
        completion_tokens: 2,
        total_tokens: provider_count + 2,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    engine.commit_usage();
    let mut calibrated = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::ContextPressure { current_tokens, .. } = event {
            calibrated = Some(current_tokens);
        }
    }
    assert_eq!(calibrated, Some(provider_count), "the broadcast is calibrated to the provider's count");
}

#[test]
fn a_tool_results_diff_metadata_reaches_the_row_the_log_and_a_restored_session() {
    // The card a reader sees for an `edit` is the change the tool applied. It rides with the
    // result as metadata (never in the tool message the model reads), is persisted with the log,
    // and comes back on a reload.
    use harness_surface::Event;
    let mut engine = goal_test_engine();
    let meta = serde_json::json!({ "diffs": [{ "path": "a.txt", "oldText": "one", "newText": "two" }] });
    engine.append_tool_result_with_meta("call-1".into(), "The file a.txt has been updated successfully.".into(), Some(meta.clone()));

    // The row the browser renders carries it…
    let row = engine.snapshot().rows.into_iter().find(|view| matches!(view.row, MessageRow::ToolResult { .. })).expect("a tool row").row;
    match row {
        MessageRow::ToolResult { meta: Some(row_meta), .. } => assert_eq!(row_meta, meta),
        other => panic!("the row carries the metadata: {other:?}"),
    }
    // …and so does the durable log, which is what a restored session rebuilds from.
    assert!(
        engine.events().iter().any(|event| matches!(
            event,
            Event::ToolResult { tool_call_id, meta: Some(entry), .. } if tool_call_id == "call-1" && entry == &meta
        )),
        "the metadata is on the log event",
    );
    // The tool *message* the model reads stays the plain sentence.
    let message = engine.snapshot().messages.into_iter().find(|m| m.role == "tool").expect("the tool message");
    assert_eq!(message.content.as_deref(), Some("The file a.txt has been updated successfully."));

    let events = engine.events().to_vec();
    let mut restored = goal_test_engine();
    restored.restore(&events);
    let row = restored.snapshot().rows.into_iter().find(|view| matches!(view.row, MessageRow::ToolResult { .. })).expect("a restored tool row").row;
    match row {
        MessageRow::ToolResult { meta: Some(row_meta), .. } => assert_eq!(row_meta, meta, "a reload keeps the diff card"),
        other => panic!("the restored row carries the metadata: {other:?}"),
    }
}

/// The text of a row that carries one — the operator's turn or the agent's reply. Every other
/// kind (a call, a result, thinking) is part of a message rather than one.
fn row_text(view: &RowView) -> Option<String> {
    match &view.row {
        MessageRow::User { text, .. } | MessageRow::Content { text, .. } => Some(text.clone()),
        _ => None,
    }
}

/// Walk every page behind `base_seq`, oldest page first, checking each page's own contract as it
/// goes. The returned rows are in conversation order.
fn walk_back(engine: &SessionEngine, base_seq: SeqNo, max_rows: usize) -> Vec<RowView> {
    let mut collected: Vec<RowView> = Vec::new();
    let mut cursor = base_seq;
    let mut pages = 0;
    loop {
        let page = engine.page_before(cursor, max_rows).expect("a page behind the cursor");
        assert_eq!(page.base_seq, page.rows[0].seq, "a page reports its own first row as the next cursor");
        assert!(page.rows.last().unwrap().seq < cursor, "a page ends before the cursor it was asked for");
        collected.splice(0..0, page.rows.iter().cloned());
        cursor = page.base_seq;
        pages += 1;
        if !page.has_more {
            break;
        }
        assert!(pages < 100, "the walk terminates");
    }
    collected
}

#[test]
fn a_long_conversation_ships_a_tail_window_and_pages_walk_back_over_the_rest() {
    // The regression this whole mechanism exists for: a session with hundreds of steps sent
    // every one of them on every connect. The snapshot is the tail; the rest is a page away.
    let mut engine = goal_test_engine();
    long_history(&mut engine, 150);

    let snapshot = engine.snapshot();
    assert_eq!(engine.rows().len(), 600, "the live fold holds the whole conversation");
    assert!(snapshot.rows_has_more, "600 rows cannot fit the initial window");
    assert!(snapshot.rows.len() <= engine::INITIAL_ROWS + 4, "the shipped rows are a window: {}", snapshot.rows.len());
    let base = snapshot.rows_base_seq.expect("a cursor into the older rows");
    assert_eq!(snapshot.rows[0].seq, base);
    assert!(matches!(snapshot.rows[0].row, MessageRow::User { .. }), "the window opens a turn");
    assert_eq!(snapshot.message_count, 300, "the count is the whole conversation, not the window");

    // Walking back rebuilds the older conversation exactly once, in order.
    let older = walk_back(&engine, base, engine::PAGE_ROWS);
    let expected: Vec<String> = (0..150).flat_map(|i| [format!("question {i}"), format!("answer {i}")]).collect();
    let page_texts: Vec<String> = older.iter().filter_map(row_text).collect();
    let window_texts: Vec<String> = snapshot.rows.iter().filter_map(row_text).collect();
    assert_eq!(page_texts.len() + window_texts.len(), expected.len(), "no row is dropped or repeated");
    assert_eq!([page_texts, window_texts].concat(), expected, "window + pages = the whole conversation");
    assert_eq!(older.len(), 400, "the log-derived prefix behind the window");
}

#[test]
fn every_page_of_a_long_conversation_opens_a_turn_and_keeps_a_call_with_its_result() {
    // A page must never open in the middle of a turn: the conversation folds a result into the
    // call that produced it, so a page starting at a result — or ending at a call — would split
    // one row's story across two fetches.
    let mut engine = goal_test_engine();
    long_history(&mut engine, 150);
    let mut cursor = engine.snapshot().rows_base_seq.expect("older rows exist");
    let mut pages = 0;
    loop {
        let page = engine.page_before(cursor, engine::PAGE_ROWS).expect("a page");
        assert!(matches!(page.rows[0].row, MessageRow::User { .. }), "a page starts a turn");
        assert!(
            !matches!(page.rows.last().unwrap().row, MessageRow::ToolCalls { .. }),
            "a page never ends with calls whose results are on the next page",
        );
        let mut pending: Vec<String> = Vec::new();
        for view in &page.rows {
            match &view.row {
                MessageRow::ToolCalls { tool_calls, .. } => {
                    pending.extend(tool_calls.iter().map(|call| call.call_id.clone()));
                }
                MessageRow::ToolResult { call_id, .. } => {
                    let at = pending.iter().position(|id| id == call_id)
                        .unwrap_or_else(|| panic!("result {call_id} without its call in the same page"));
                    pending.remove(at);
                }
                _ => {}
            }
        }
        assert!(pending.is_empty(), "every call in the page has its result: {pending:?}");
        assert_eq!(page.messages.len(), page.rows.len(), "the transcript slice covers the page's rows");
        pages += 1;
        if !page.has_more {
            break;
        }
        cursor = page.base_seq;
        assert!(pages < 100, "the walk terminates");
    }
    assert!(pages >= 2, "a long conversation takes several pages, took {pages}");
}

#[test]
fn a_page_is_exactly_the_log_prefix_that_joins_the_window() {
    // The page is re-derived from the log while the window came from the live fold, so the seam
    // is where a cursor bug would show: the two must tile the log with no gap and no overlap.
    let mut engine = goal_test_engine();
    long_history(&mut engine, 60);
    let events = engine.events().to_vec();
    let mut restored = goal_test_engine();
    restored.restore(&events);
    restored.rows_from_messages();
    let full: Vec<SeqNo> = restored.rows().iter().map(|view| view.seq).collect();
    assert_eq!(full.len(), 240, "the restored log holds every row");

    let snapshot = engine.snapshot();
    assert!(snapshot.rows_has_more, "240 rows are more than one window");
    let base = snapshot.rows_base_seq.expect("a cursor");
    let page = engine.page_before(base, engine::PAGE_ROWS).expect("the older page");
    let prefix = full.len() - snapshot.rows.len();
    assert_eq!(
        page.rows.iter().map(|view| view.seq).collect::<Vec<_>>(),
        full[..prefix],
        "the page is the log's rows before the window",
    );
    assert_eq!(
        snapshot.rows.iter().map(|view| view.seq).collect::<Vec<_>>(),
        full[prefix..],
        "and the window is the rest",
    );
    assert!(!page.has_more, "the walk is at the beginning of the conversation");
    assert_eq!(page.base_seq, full[0], "the last page's cursor is the conversation's first row");
}

#[test]
fn the_message_count_skips_injected_context_and_job_notices() {
    // The status bar's number has to mean the same thing with a window as it did without one:
    // the operator's turns and the agent's replies, not the frames the engine injected and not
    // the harness's own job notices.
    let mut engine = goal_test_engine();
    engine.append_user("hello".to_string());
    engine.append_assistant(Some("hi".to_string()), None);
    assert_eq!(engine.snapshot().message_count, 2);
    engine.append_user("Time sampled while preparing turn 2 (step 1)".to_string());
    engine.append_user("## Dynamic Runtime Context (snapshot)\n- cwd: /w".to_string());
    engine.append_user("Current runtime context: none. Earlier runtime-context snapshots no longer apply.".to_string());
    engine.append_user("background job bash-1 (bash: make) finished [status: completed, exit 0]. Read its output with job_output.".to_string());
    assert_eq!(engine.snapshot().message_count, 2, "only the operator's turn and the agent's reply count");
    engine.append_user("and another".to_string());
    assert_eq!(engine.snapshot().message_count, 3, "a real message after them still counts");
}

#[test]
fn the_init_snapshot_says_whether_a_turn_is_in_flight() {
    // Regression: the browser closes a session's websocket when it switches to
    // another one, so returning (or reloading) mid-turn re-runs the `init`
    // handshake. The snapshot used to leave the front end with `sending: false`,
    // which replaced the running turn's Stop control with a Send button. The turn
    // state is server state, and this is where the server reports it.
    let bridge = SessionBridge::new(goal_test_engine());
    assert!(!bridge.snapshot().sending, "an idle session is not sending");
    // The wire field the front end reads.
    let init = serde_json::to_value(WsEnvelope::Init { session: bridge.snapshot() }).expect("serializes");
    assert_eq!(init["type"], "init");
    assert_eq!(init["session"]["sending"], false);

    bridge.append_turn_start();
    assert!(bridge.snapshot().sending, "the open turn is reported");
    assert!(bridge.sending(), "and the cheap accessor the sidebar's poll uses agrees");
    let init = serde_json::to_value(WsEnvelope::Init { session: bridge.snapshot() }).expect("serializes");
    assert_eq!(init["session"]["sending"], true, "a reconnecting browser is told the session is working");

    bridge.append_turn_finished();
    assert!(!bridge.snapshot().sending, "the finished turn is not");
    assert!(!bridge.sending());
}

#[test]
fn a_tool_call_is_visible_while_the_model_writes_it_and_clears_when_it_runs() {
    // The complaint this implements: while the model generates a large `write`/`bash`
    // payload it spends thousands of tokens with *no* frontend feedback, because the
    // argument deltas are not conversation rows (only the assembled call is). They are
    // accumulated per index here, exposed in the snapshot, and dropped call by call when
    // each result lands.
    let mut engine = goal_test_engine();
    engine.record(&SessionEvent::ToolCall {
        index: 0,
        call_id: "c1".into(),
        name: Some("write".into()),
        arguments: "{\"file_path\":\"a.txt\"".into(),
    });
    engine.record(&SessionEvent::ToolCall {
        index: 0,
        call_id: String::new(),
        name: None,
        arguments: ",\"content\":\"hi\"}".into(),
    });
    // A second call interleaves: the grouping key is the index, not arrival order.
    engine.record(&SessionEvent::ToolCall {
        index: 1,
        call_id: "c2".into(),
        name: Some("bash".into()),
        arguments: "{\"command\":\"make".into(),
    });

    // A fragment is never a conversation row: the transcript records the assembled call.
    assert!(engine.snapshot().rows.is_empty(), "argument deltas add no row");

    let composing = engine.snapshot().composing;
    assert_eq!(composing.len(), 2, "{composing:?}");
    assert_eq!(composing[0].index, 0);
    assert_eq!(composing[0].call_id, "c1");
    assert_eq!(composing[0].name.as_deref(), Some("write"));
    assert_eq!(composing[0].arguments, "{\"file_path\":\"a.txt\",\"content\":\"hi\"}");
    assert_eq!(composing[1].arguments, "{\"command\":\"make");

    // The wire shape a reconnecting browser reads: the snapshot carries the characters
    // streamed so far, so a reload mid-composition is not blind.
    let init = serde_json::to_value(WsEnvelope::Init { session: engine.snapshot() }).expect("serializes");
    assert_eq!(init["session"]["composing"][0]["name"], "write");
    assert_eq!(init["session"]["composing"][0]["arguments"], "{\"file_path\":\"a.txt\",\"content\":\"hi\"}");
    assert_eq!(init["session"]["composing"][1]["index"], 1);

    // The assembled event binds the ids authoritatively (the argument deltas carried none).
    engine.record(&SessionEvent::ToolCalls {
        calls: vec![
            ToolCallInfo { index: 0, call_id: "c1".into(), name: "write".into(), arguments: "{\"file_path\":\"a.txt\",\"content\":\"hi\"}".into() },
            ToolCallInfo { index: 1, call_id: "c2".into(), name: "bash".into(), arguments: "{\"command\":\"make\"}".into() },
        ],
    });
    assert_eq!(engine.snapshot().composing.len(), 2, "the calls have not run yet");

    // Each result clears exactly its own entry, so parallel calls clear independently.
    engine.record(&SessionEvent::ToolResult { call_id: "c1".into(), content: "wrote a.txt".into(), meta: None });
    let composing = engine.snapshot().composing;
    assert_eq!(composing.len(), 1, "{composing:?}");
    assert_eq!(composing[0].call_id, "c2");
    engine.record(&SessionEvent::ToolResult { call_id: "c2".into(), content: "(no output)".into(), meta: None });
    assert!(engine.snapshot().composing.is_empty());
}

/// The `StreamRate` measurements an engine has broadcast since the last call.
fn stream_rates(events: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> Vec<(u64, u64, bool)> {
    let mut rates = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::StreamRate { tokens_per_second, tokens, exact } = event {
            rates.push((tokens_per_second.round() as u64, tokens, exact));
        }
    }
    rates
}

#[test]
fn the_streaming_rate_is_measured_from_the_deltas_and_made_exact_by_the_provider() {
    // The status bar's tok/s. While the model streams, the provider reports nothing to
    // divide, so the rate is a windowed estimate priced from the streamed characters (the
    // same 4-characters-per-token ratio the context meter uses); when the response ends,
    // the provider's own output count over the window the stream took is exact.
    let clock = StepClock::new();
    let (tx, _rx) = tokio::sync::broadcast::channel(64);
    let seed = EngineSeed {
        id: "rate".into(),
        workspace: "ws".into(),
        name: "rate".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    let mut engine = SessionEngine::new_with_clock(
        seed,
        Box::new(engine::StubSummarizer),
        EngineConfig::default(),
        String::new(),
        tx,
        std::sync::Arc::new(clock.clone()),
    );
    let mut events = engine.events_rx();

    // One delta is not a window: a rate would be a division by ~zero.
    engine.record(&SessionEvent::Content { text: "x".repeat(400) });
    assert!(stream_rates(&mut events).is_empty(), "no rate from a single delta");

    // A second 400-character delta one second later: 200 tokens over 1 s, throttled to one
    // measurement rather than one per token.
    clock.advance(1_000);
    engine.record(&SessionEvent::Content { text: "x".repeat(400) });
    let measured = stream_rates(&mut events);
    assert_eq!(measured.len(), 1, "one throttled measurement: {measured:?}");
    let (rate, tokens, exact) = measured[0];
    assert!(!exact, "nothing from the provider yet, so it is an estimate");
    assert_eq!(tokens, 200, "800 characters ≈ 200 tokens");
    assert!((180..=220).contains(&rate), "≈200 tok/s over the measured second: {rate}");

    // …and reasoning and tool-call arguments are model output too: they count.
    clock.advance(1_000);
    engine.record(&SessionEvent::Thinking { text: "y".repeat(400) });
    engine.record(&SessionEvent::ToolCall {
        index: 0,
        call_id: "c1".into(),
        name: Some("write".into()),
        arguments: "z".repeat(400),
    });
    let measured = stream_rates(&mut events);
    assert!(!measured.is_empty(), "reasoning and arguments move the rate");

    // The response's end makes it exact: the provider's own count over the same window.
    let usage = harness_client::api::Usage {
        prompt_tokens: 10,
        completion_tokens: 180,
        total_tokens: 190,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    };
    engine.observe_usage(Some(&usage));
    // 180 tokens over the 2 s the stream actually took (the four deltas above span two
    // one-second advances), which is the exact rate for *this* reply.
    assert_eq!(stream_rates(&mut events), vec![(90, 180, true)], "the provider's count, over the measured window");
    assert_eq!(
        engine.snapshot().stream_rate.map(|rate| (rate.tokens, rate.exact)),
        Some((180, true)),
        "the snapshot carries it, so a reconnect mid-stream is not blind",
    );

    // The next round measures from zero…
    engine.record(&SessionEvent::ToolCalls { calls: Vec::new() });
    engine.record(&SessionEvent::Content { text: "y".repeat(40) });
    assert!(stream_rates(&mut events).is_empty(), "a fresh window, too short to price");
    // …and a round that streams nothing leaves the last reply's measurement standing (an
    // idle status bar still says how fast the previous reply was written).
    engine.observe_usage(Some(&usage));
    assert!(stream_rates(&mut events).is_empty(), "nothing streamed, so nothing to report");
    assert_eq!(engine.snapshot().stream_rate.map(|rate| rate.tokens), Some(180));
}

#[test]
fn the_composing_view_never_lingers_into_the_next_turn() {
    // A killed or failed call never reaches its `ToolResult`, so the turn boundaries clear
    // the view too — otherwise a stale composition would sit there into the next turn.
    let mut engine = goal_test_engine();
    fn fragment(arguments: &str) -> SessionEvent {
        SessionEvent::ToolCall { index: 0, call_id: "c1".into(), name: Some("bash".into()), arguments: arguments.into() }
    }

    engine.record(&fragment("make -j"));
    engine.record(&SessionEvent::TurnComplete);
    assert!(engine.snapshot().composing.is_empty(), "a completed round clears");

    engine.record(&fragment("make -j"));
    engine.record(&SessionEvent::TurnEnd { reason: "finished".into() });
    assert!(engine.snapshot().composing.is_empty(), "the turn's end clears");

    engine.record(&fragment("make -j"));
    engine.record(&SessionEvent::Stopped);
    assert!(engine.snapshot().composing.is_empty(), "a stop mid-composition clears");

    engine.record(&fragment("make -j"));
    engine.record(&SessionEvent::Error { message: "boom".into() });
    assert!(engine.snapshot().composing.is_empty(), "a failed turn clears");
}

#[tokio::test]
async fn occupancy_endpoint_returns_context_snapshot() {
    use tower::ServiceExt;
    let hub = hub_with_db("occupancy");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    hub.get_bridge(&s.id).unwrap().append_user("hello there world".to_string());

    let resp = router(hub.clone())
        .clone()
        .oneshot(axum::http::Request::builder()
            .method(axum::http::Method::GET)
            .uri(format!("/api/session/occupancy?session_id={}", s.id))
            .body(axum::body::Body::empty())
            .unwrap())
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    // Unknown session returns 404, confirming the handler routes through the bridge.
    let missing = router(hub.clone())
        .clone()
        .oneshot(axum::http::Request::builder()
            .method(axum::http::Method::GET)
            .uri("/api/session/occupancy?session_id=missing")
            .body(axum::body::Body::empty())
            .unwrap())
        .await
        .unwrap()
        .status();
    assert_eq!(missing, StatusCode::NOT_FOUND);

    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    // The window is reported, the breakdown has the three parts, projected free
    // space is non-negative.
    assert!(v["context_window"].as_u64().map(|w| w > 0).unwrap_or(false));
    assert!(v["breakdown"].as_object().map(|o| o.len() == 3).unwrap_or(false));
    assert!(v["projected_tokens"].is_u64(), "projected free space is a non-negative integer");
}
