//! The AGENTS.md baseline the engine injects and keeps durable.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// A throwaway workspace with a `.git` marker and a root `AGENTS.md`.
fn instruction_workspace(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-httpd-instructions-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".git")).expect("workspace");
    std::fs::write(dir.join("AGENTS.md"), "# Repo rules\nAlways run the tests.\n").expect("AGENTS.md");
    dir
}

fn instruction_engine(root: &std::path::Path, config: EngineConfig) -> SessionEngine {
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "instructions".into(),
        workspace: "ws".into(),
        name: "instructions".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: Some(root.to_string_lossy().to_string()),
    };
    SessionEngine::new(seed, Box::new(engine::StubSummarizer), config, String::new(), tx)
}

fn baseline_messages(engine: &SessionEngine) -> Vec<String> {
    engine
        .resolve()
        .iter()
        .filter_map(|message| message.content.as_deref().and_then(is_baseline_message).map(|_| message.content.clone().unwrap_or_default()))
        .collect()
}

#[test]
fn the_instruction_baseline_is_injected_once_and_stays_durable() {
    let root = instruction_workspace("baseline");
    let mut engine = instruction_engine(&root, EngineConfig::default());

    // First call injects; a second call is a 0-token no-op (the durable baseline
    // matches the runtime identity, so the cached prefix is untouched).
    assert!(engine.ensure_instruction_baseline(), "the baseline is injected");
    assert!(!engine.ensure_instruction_baseline(), "the durable baseline is reused");

    let baselines = baseline_messages(&engine);
    assert_eq!(baselines.len(), 1);
    assert!(baselines[0].contains("# Repo rules"), "{}", baselines[0]);
    assert!(baselines[0].starts_with("<system-reminder>"));
    // It is a durable log node, not a live-only event.
    assert!(engine.events().iter().any(|event| matches!(event, harness_surface::Event::UserMessage { text, .. } if text.contains("# Repo rules"))));
    // ...and it is *visible*: the injection folds its own row so the user can see
    // when the workspace rules entered the context.
    let rows: Vec<&MessageRow> = engine.rows().iter().map(|view| &view.row).filter(|row| matches!(row, MessageRow::Instructions { .. })).collect();
    assert_eq!(rows.len(), 1, "one instruction row: {:?}", engine.rows().len());
    match rows[0] {
        MessageRow::Instructions { text, .. } => assert!(text.contains("# Repo rules")),
        other => panic!("expected an instructions row, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_touched_nested_directory_gets_its_own_instructions() {
    let root = instruction_workspace("nested");
    std::fs::create_dir_all(root.join("packages/server/src")).unwrap();
    let mut engine = instruction_engine(&root, EngineConfig::default());
    engine.ensure_instruction_baseline();

    // The agent reads a file under packages/server/, whose directory carries its
    // own AGENTS.md — the next reconciliation injects it.
    std::fs::write(root.join("packages/server/AGENTS.md"), "# Server rules\nRun cargo check first.\n").unwrap();
    engine.note_touched_file(root.join("packages/server/src/main.rs"));
    assert!(engine.reconcile_instructions(), "the crossed directory is reported");

    let last = engine.resolve().last().cloned().expect("a delta message");
    let text = last.content.unwrap_or_default();
    assert!(text.contains("Additional instructions from: packages/server/AGENTS.md"), "{text}");
    assert!(text.contains("Run cargo check first."), "{text}");
    // The delta is visible in the conversation too.
    let instructions = engine.rows().iter().map(|view| &view.row).filter(|row| matches!(row, MessageRow::Instructions { .. })).count();
    assert_eq!(instructions, 2, "the baseline + the nested delta");
    // Nothing changed since: a second reconcile is a no-op.
    assert!(!engine.reconcile_instructions());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_restored_session_reuses_its_baseline_and_a_policy_change_replaces_it() {
    let root = instruction_workspace("restore");
    let mut first = instruction_engine(&root, EngineConfig::default());
    first.ensure_instruction_baseline();
    let events = first.events().to_vec();

    // Same policy after a reload: the durable baseline is adopted as-is.
    let mut restored = instruction_engine(&root, EngineConfig::default());
    restored.restore(&events);
    assert!(!restored.ensure_instruction_baseline(), "the identity matches, so nothing is re-read");
    assert_eq!(baseline_messages(&restored).len(), 1);

    // A different budget changes the identity: the new baseline supersedes the
    // earlier one instead of silently keeping a policy that no longer applies.
    let mut changed = instruction_engine(&root, EngineConfig { instructions: EngineConfig::default().instructions.with_max_bytes(1024), ..EngineConfig::default() });
    changed.restore(&events);
    assert!(changed.ensure_instruction_baseline(), "an incompatible baseline is replaced");
    let baselines = baseline_messages(&changed);
    assert_eq!(baselines.len(), 2);
    assert!(baselines[1].contains("replaces all earlier workspace instruction baselines"), "{}", baselines[1]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_instruction_baseline_survives_compaction() {
    // Compaction summarizes a prefix-aligned head; if that head held the
    // baseline, the model would lose the workspace rules — so the pre-step
    // reconciliation must put it back.
    let root = instruction_workspace("compaction");
    let (tx, _rx) = tokio::sync::broadcast::channel(64);
    let seed = EngineSeed {
        id: "compacting".into(),
        workspace: "ws".into(),
        name: "compacting".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: Some(root.to_string_lossy().to_string()),
    };
    let mut config = EngineConfig::default();
    config.context_window = 60;
    let mut engine = SessionEngine::new(seed, Box::new(ShrinkingSummarizer("checkpoint".into())), config, String::new(), tx);

    engine.ensure_instruction_baseline();
    for i in 0..6 {
        engine.append_user(format!("question {i}"));
        engine.append_tool_result(format!("call_{i}"), "result".repeat(10));
    }
    engine.update_context("", "", &engine.resolve());
    let _ = engine.run_compaction(0);

    // Either compaction kept the baseline, or it swallowed it and the pre-step
    // reconciliation restores it — after which the rules are back on the surface.
    assert!(baseline_messages(&engine).is_empty(), "the summarized head carried the baseline away");
    assert!(engine.ensure_instruction_baseline(), "the pre-step reconciliation re-injects it");
    assert!(!baseline_messages(&engine).is_empty(), "the workspace rules survive compaction");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_restored_session_shows_the_injected_instructions_as_a_row() {
    // The frame is a durable user node; a reload rebuilds the rows from the
    // transcript, and it must come back as the same *instructions* row (not a
    // user bubble, and not hidden).
    let root = instruction_workspace("restore-row");
    let mut engine = instruction_engine(&root, EngineConfig::default());
    engine.ensure_instruction_baseline();
    engine.append_user("hello".to_string());
    let events = engine.events().to_vec();

    let mut restored = instruction_engine(&root, EngineConfig::default());
    restored.restore(&events);
    let rows = restored.snapshot().rows;
    let instructions: Vec<&MessageRow> = rows.iter().map(|view| &view.row).filter(|row| matches!(row, MessageRow::Instructions { .. })).collect();
    assert_eq!(instructions.len(), 1, "one instruction row after restore: {rows:?}");
    assert_eq!(
        rows.iter().map(|view| &view.row).filter(|row| matches!(row, MessageRow::User { .. })).count(),
        1,
        "and the human's message stays a user row",
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn instructions_are_not_loaded_without_a_workspace_root() {
    let mut engine = goal_test_engine();
    assert!(!engine.ensure_instruction_baseline());
    assert_eq!(engine.tracked_instructions(), 0);
    engine.note_touched_file("/anywhere/AGENTS.md");
    assert!(!engine.reconcile_instructions());
}
