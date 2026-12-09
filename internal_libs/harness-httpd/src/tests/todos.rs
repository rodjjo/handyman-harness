//! The task list the engine projects and the tool that writes it.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

fn todo(content: &str, status: TodoStatus) -> TodoItem {
    TodoItem { content: content.to_string(), status }
}

#[test]
fn write_todos_appends_a_snapshot_and_updates_the_projection() {
    let mut engine = goal_test_engine();
    let mut rx = engine.events_rx();
    // Inside a turn: the snapshot lands on the log, the projection moves, and the
    // new list is broadcast for a connected UI.
    engine.append_turn_start();
    let list = vec![todo("inspect", TodoStatus::InProgress), todo("write", TodoStatus::Pending)];
    engine.write_todos(list.clone()).expect("inside a turn");
    assert_eq!(engine.todos(), list.as_slice());
    assert_eq!(engine.snapshot().todos, list);
    assert!(engine.events().iter().any(|e| matches!(e, harness_surface::Event::TodoWrite { .. })));
    let mut broadcast = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Todos { todos } = event {
            broadcast = Some(todos);
        }
    }
    assert_eq!(broadcast.as_deref(), Some(list.as_slice()), "the list is broadcast live");

    // A second write replaces the whole list (no merge).
    let next = vec![todo("inspect", TodoStatus::Completed), todo("write", TodoStatus::Completed)];
    engine.write_todos(next.clone()).unwrap();
    assert_eq!(engine.todos(), next.as_slice());

    // A turn that finished cleanly clears the projection at the next turn (and
    // broadcasts the clear); an interrupted one keeps it — see the test below.
    engine.append_turn_end(harness_surface::TurnEndReason::Completed);
    assert_eq!(engine.todos(), next.as_slice(), "the finished list stays for review");
    engine.append_turn_start();
    assert!(engine.todos().is_empty());
    let mut cleared = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Todos { todos } = event {
            cleared = Some(todos);
        }
    }
    assert_eq!(cleared, Some(Vec::new()), "the UI is told to clear the checklist");
}

#[test]
fn an_interrupted_turn_keeps_its_task_list_after_a_restart_and_continue() {
    // The operator's report: the model has a plan, the harness is stopped and started
    // again, and the next turn ("continue") made the list vanish. A turn the process
    // never closed is not a finished one, so its checklist belongs to the continuation.
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    let list = vec![todo("inspect", TodoStatus::Completed), todo("finish", TodoStatus::InProgress)];
    engine.write_todos(list.clone()).unwrap();

    // The harness dies mid-turn (no `TurnEnd`), and a fresh process restores the session.
    let mut restored = goal_test_engine();
    restored.restore(engine.events());
    assert_eq!(restored.todos(), list.as_slice(), "the plan comes back with the session");
    assert_eq!(restored.snapshot().todos, list);

    // "continue" opens the next turn: the plan is still there and the UI is told nothing
    // (no empty list), so the panel does not disappear.
    let mut rx = restored.events_rx();
    restored.append_turn_start();
    assert_eq!(restored.todos(), list.as_slice(), "continuing keeps the plan");
    assert_eq!(restored.snapshot().todos, list);
    let mut saw_clear = false;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Todos { todos } = event {
            saw_clear |= todos.is_empty();
        }
    }
    assert!(!saw_clear, "an interrupted turn broadcasts no clear");

    // The **stopped** turn behaves the same way: the user's Stop is not a finished plan.
    restored.append_turn_end(harness_surface::TurnEndReason::Aborted);
    restored.append_turn_start();
    assert_eq!(restored.todos(), list.as_slice(), "a stop keeps the plan too");

    // Only once a turn finishes cleanly is the list retired by the turn after it.
    restored.append_turn_end(harness_surface::TurnEndReason::Completed);
    restored.append_turn_start();
    assert!(restored.todos().is_empty(), "a finished plan does not leak into the next turn");
}

#[test]
fn write_todos_outside_a_turn_is_refused() {
    // The durable-log invariant: a `todo/write` event only ever lands inside an open
    // turn. Outside one the write is refused and nothing reaches the log.
    let mut engine = goal_test_engine();
    let err = engine.write_todos(vec![todo("nope", TodoStatus::Pending)]).expect_err("no open turn");
    assert_eq!(err, TodoInvariantError::OutsideTurn);
    assert!(!engine.events().iter().any(|e| matches!(e, harness_surface::Event::TodoWrite { .. })));
    assert!(engine.todos().is_empty());

    // A malformed snapshot is refused too, so a faulty writer cannot corrupt the log.
    engine.append_turn_start();
    let bad = vec![todo(" padded ", TodoStatus::Pending)];
    assert!(matches!(engine.write_todos(bad).expect_err("malformed"), TodoInvariantError::Malformed(_)));
    let dup = vec![todo("same", TodoStatus::Pending), todo("same", TodoStatus::Completed)];
    assert!(matches!(engine.write_todos(dup).expect_err("duplicate"), TodoInvariantError::Malformed(_)));
    assert!(!engine.events().iter().any(|e| matches!(e, harness_surface::Event::TodoWrite { .. })));
}

#[test]
fn a_restored_session_replays_its_task_list() {
    // The projection is a pure fold over the log, so a restart reproduces exactly the
    // list a live session showed (until the next turn clears it).
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    engine.write_todos(vec![todo("one", TodoStatus::Completed), todo("two", TodoStatus::InProgress)]).unwrap();

    let mut restored = goal_test_engine();
    restored.restore(engine.events());
    assert_eq!(restored.todos().len(), 2);
    assert_eq!(restored.snapshot().todos[1].content, "two");
    assert_eq!(restored.snapshot().todos[1].status, TodoStatus::InProgress);
    // The replay invariant holds for every snapshot in the replayed log.
    for event in restored.events() {
        if let harness_surface::Event::TodoWrite { todos, .. } = event {
            harness_todo_tools::validate_logged_todos(todos).expect("well-formed history");
        }
    }
}

#[test]
fn the_todo_tool_writes_through_the_session_bridge() {
    use harness_client::tools::{CallerContext, CallerSource};
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    let bridge = SessionBridge::new(engine);
    let resolver: harness_todo_tools::TodoWriterResolver = {
        let bridge = bridge.clone();
        Arc::new(move |id: &str| (id == "g").then(|| Arc::new(bridge.clone()) as Arc<dyn harness_todo_tools::TodoWriter>))
    };
    let tool = harness_todo_tools::todo_write_tool(resolver, false);
    let caller = CallerContext { source: CallerSource::Agent, ..CallerContext::human_session("g") };
    let args = serde_json::json!({ "todos": [
        { "content": "sketch", "status": "completed" },
        { "content": "build", "status": "in_progress" }
    ] });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    // `Tool::spawn` itself uses `tokio::spawn`, so it must run inside the runtime.
    let result = runtime
        .block_on(async move { tool.spawn("call-1".into(), args, caller).await })
        .expect("the tool succeeds");
    assert_eq!(result, "Updated todo list: 0 pending, 1 in progress, 1 completed.");
    let listed = bridge.todos();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].content, "build");
}
