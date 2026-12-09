//! # harness-todo-tools
//!
//! The agent's **task list**: the `todo_write` tool, its schema, its validation, and the
//! invariants its durable log events must satisfy.
//!
//! The design follows the harness's existing shape rather than introducing a second
//! store: a task list is a *session-scoped, event-sourced projection*, exactly like the
//! goal registry. The tool validates one whole list and hands it to the session, which
//! appends a [`harness_surface::Event::TodoWrite`] snapshot to its log and broadcasts the
//! new list to the UI. There is no database of tasks and no cross-session list.
//!
//! Guarantees:
//!
//! 1. **Whole-list replacement** — every `todo_write` call carries the complete list and
//!    replaces the previous one. There are no ids, no partial updates, no per-item
//!    mutation.
//! 2. **Minimal item schema** — `content` (a trimmed, non-empty imperative line, unique
//!    within the list) plus `status` (`pending` / `in_progress` / `completed`).
//! 3. **Durable snapshots** — one `todo/write` event per call; a replay adopts the latest
//!    one, and a new turn retires the projection once the previous turn finished cleanly
//!    (an interrupted turn's list survives into the continuation that resumes it).
//! 4. **Concurrency discipline** — the deployment flag `allowParallelInProgress` decides
//!    whether several items may be `in_progress` at once; it is enforced at write time and
//!    deliberately **not** on replay, so a log recorded under one policy stays valid under
//!    another.
//! 5. **Owning-session authority** — a call with no session (or from a subagent /
//!    background caller) is rejected instead of writing to the wrong log.
//!
//! The payload types ([`TodoItem`], [`TodoStatus`], [`TodoCounts`]) live in
//! `harness-surface` with the other log payloads; this crate re-exports them so callers
//! use one crate.

use std::collections::HashSet;
use std::sync::Arc;

use harness_client::tools::{CallerContext, CallerSource, Tool, ToolError, ToolOptions};
use harness_surface::{TodoCounts, TodoItem, TodoStatus};
use serde_json::Value;

pub use harness_surface::{TodoCounts as Counts, TodoItem as Item, TodoStatus as Status};

/// The registered name of the tool.
pub const TODO_WRITE_TOOL_NAME: &str = "todo_write";

/// How long a `todo_write` call may take (it only validates and appends).
const TODO_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The error taxonomy of the tool (spec §7). Each variant carries the exact message the
/// model sees and a stable code for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoError {
    /// `content` was empty or whitespace only.
    EmptyContent,
    /// Two items shared the same trimmed content.
    DuplicateContent(String),
    /// Several items were `in_progress` while the deployment forbids it.
    ParallelViolation(usize),
    /// The call had no owning agent session.
    NoOwningSession,
    /// The tool arguments did not match the schema.
    Schema(String),
    /// The event could not be appended inside an open turn.
    OutsideTurn,
    /// The session refused the write (unknown session, log error).
    Session(String),
}

impl TodoError {
    /// The stable error code from the spec's taxonomy.
    pub fn code(&self) -> &'static str {
        match self {
            TodoError::EmptyContent => "EMPTY_CONTENT",
            TodoError::DuplicateContent(_) => "DUPLICATE_CONTENT",
            TodoError::ParallelViolation(_) => "PARALLEL_VIOLATION",
            TodoError::NoOwningSession => "NO_OWNING_SESSION",
            TodoError::Schema(_) => "SCHEMA",
            TodoError::OutsideTurn => "OUTSIDE_TURN",
            TodoError::Session(_) => "SESSION",
        }
    }

    /// The exact, model-facing message.
    pub fn message(&self) -> String {
        match self {
            TodoError::EmptyContent => "invalid todo: `content` must be a non-empty string".to_string(),
            TodoError::DuplicateContent(content) => format!("invalid todos: duplicate content \"{content}\""),
            TodoError::ParallelViolation(count) => {
                format!("invalid todos: at most one task may be in_progress (got {count})")
            }
            TodoError::NoOwningSession => "todo_write requires an owning agent session".to_string(),
            TodoError::Schema(detail) => format!("invalid todo_write arguments: {detail}"),
            TodoError::OutsideTurn => "todo/write appended outside any open turn".to_string(),
            TodoError::Session(detail) => format!("todo_write could not write the task list: {detail}"),
        }
    }

    /// As a [`ToolError`] carrying the taxonomy code and the model-facing message.
    pub fn into_tool_error(self) -> ToolError {
        ToolError::new(TODO_WRITE_TOOL_NAME, format!("[{}] {}", self.code(), self.message()))
    }
}

impl std::fmt::Display for TodoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

/// Where a validated list goes: the session that owns it. `harness-httpd` implements
/// this over its `SessionBridge`, so the tool crate never depends on the server.
pub trait TodoWriter: Send + Sync {
    /// Replace the session's task list, appending the durable `todo/write` event and
    /// broadcasting the new list. `Err` carries the reason (e.g. no open turn).
    fn write_todos(&self, caller: &CallerContext, todos: Vec<TodoItem>) -> Result<(), TodoError>;
}

/// Resolves the [`TodoWriter`] owning a session from its id. A single shared resolver is
/// built once (see `harness-core`'s `add_todo_tools`) and closed over by the tool.
pub type TodoWriterResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn TodoWriter>> + Send + Sync>;

/// The tool's parameter schema, exactly as specified.
pub fn parameter_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["todos"],
        "additionalProperties": false,
        "properties": {
            "todos": {
                "type": "array",
                "description": "The COMPLETE task list, replacing any previous list.",
                "items": {
                    "type": "object",
                    "required": ["content", "status"],
                    "additionalProperties": false,
                    "properties": {
                        "content": {
                            "type": "string",
                            "description": "What the task is — a short imperative line shown in the UI."
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "completed"],
                            "description": "pending (not started) | in_progress (now) | completed (done)."
                        }
                    }
                }
            }
        }
    })
}

/// The tool description, adapted to the deployment's concurrency discipline.
pub fn tool_description(allow_parallel_in_progress: bool) -> String {
    let discipline = if allow_parallel_in_progress {
        "Mark every todo being actively worked on `in_progress` — several at once when work genuinely runs in parallel (e.g. concurrent subagents or background commands), one for sequential work; while work remains, at least one task should be `in_progress`."
    } else {
        "Keep AT MOST ONE todo `in_progress` at a time; while work remains, exactly one active task should be `in_progress`."
    };
    format!(
        "Record and update a structured task list for the current work. Send the ENTIRE list every call — it REPLACES the previous list (there are no partial updates, no per-item edits). Use it to plan multi-step work and show progress: add one todo per concrete step before you start. {discipline} Mark a todo `completed` the moment it is done (do not batch completions), and allow no `in_progress` item only once all work is complete. Skip the list for trivial single-step tasks. Statuses: `pending` (not started), `in_progress` (being worked on now), `completed` (finished)."
    )
}

/// Validate raw tool arguments into a task list.
///
/// The checks run in the spec's order: schema shape, then values (trimmed non-empty,
/// unique, at most one `in_progress` unless parallel work is allowed).
pub fn validate_todos(args: &Value, allow_parallel_in_progress: bool) -> Result<Vec<TodoItem>, TodoError> {
    let object = args
        .as_object()
        .ok_or_else(|| TodoError::Schema("arguments must be an object".to_string()))?;
    if let Some(extra) = object.keys().find(|key| key.as_str() != "todos") {
        return Err(TodoError::Schema(format!("unexpected property `{extra}`")));
    }
    let raw = object
        .get("todos")
        .ok_or_else(|| TodoError::Schema("missing required property `todos`".to_string()))?;
    let items = raw
        .as_array()
        .ok_or_else(|| TodoError::Schema("`todos` must be an array".to_string()))?;

    let mut todos: Vec<TodoItem> = Vec::with_capacity(items.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let entry = item
            .as_object()
            .ok_or_else(|| TodoError::Schema(format!("`todos[{index}]` must be an object")))?;
        if let Some(extra) = entry.keys().find(|key| key.as_str() != "content" && key.as_str() != "status") {
            return Err(TodoError::Schema(format!("unexpected property `{extra}` in `todos[{index}]`")));
        }
        let content = entry
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|content| !content.is_empty())
            .ok_or(TodoError::EmptyContent)?;
        // The stored content is the trimmed one, so the log's own invariant
        // (`content.trim() == content`) always holds.
        let status = match entry.get("status").and_then(Value::as_str) {
            Some("pending") => TodoStatus::Pending,
            Some("in_progress") => TodoStatus::InProgress,
            Some("completed") => TodoStatus::Completed,
            Some(other) => {
                return Err(TodoError::Schema(format!(
                    "`todos[{index}].status` must be one of pending, in_progress, completed (got `{other}`)"
                )));
            }
            None => return Err(TodoError::Schema(format!("`todos[{index}].status` is required"))),
        };
        if !seen.insert(content.to_string()) {
            return Err(TodoError::DuplicateContent(content.to_string()));
        }
        todos.push(TodoItem { content: content.to_string(), status });
    }

    let in_progress = todos.iter().filter(|todo| todo.status == TodoStatus::InProgress).count();
    if !allow_parallel_in_progress && in_progress > 1 {
        return Err(TodoError::ParallelViolation(in_progress));
    }
    Ok(todos)
}

/// The model-facing confirmation line, e.g.
/// `Updated todo list: 3 pending, 1 in progress, 2 completed.`
pub fn summary_line(todos: &[TodoItem]) -> String {
    let counts = TodoCounts::of(todos);
    format!(
        "Updated todo list: {} pending, {} in progress, {} completed.",
        counts.pending, counts.in_progress, counts.completed
    )
}

/// The structured result payload (spec §4.2) that programmatic consumers read: the list
/// plus its counts under `inProgress`/`pending`/`completed`. The UI itself renders the
/// session projection (the snapshot + live `Todos` event) rather than the tool result.
pub fn result_payload(todos: &[TodoItem]) -> Value {
    let counts = TodoCounts::of(todos);
    serde_json::json!({
        "todos": todos,
        "counts": {
            "pending": counts.pending,
            "inProgress": counts.in_progress,
            "completed": counts.completed,
        }
    })
}

/// Build the `todo_write` tool.
///
/// `resolver` finds the session that owns the list; `allow_parallel_in_progress` is the
/// deployment discipline, reflected both in the description the model reads and in the
/// runtime check.
pub fn todo_write_tool(resolver: TodoWriterResolver, allow_parallel_in_progress: bool) -> Tool {
    let description = tool_description(allow_parallel_in_progress);
    let schema = parameter_schema();
    let handler: harness_client::tools::ToolHandler = Arc::new(move |ctx, args| {
        let resolver = resolver.clone();
        Box::pin(async move {
            if ctx.is_cancelled() {
                return Err(ToolError::cancelled(&ctx.tool_name));
            }
            // (1)+(2) Schema and values.
            let todos = validate_todos(&args, allow_parallel_in_progress).map_err(TodoError::into_tool_error)?;
            // (3) Owning-session authority: only a turn that belongs to a session may
            // write a task list, and a subagent / automated chain may not.
            let caller = &ctx.caller;
            let session_id = caller
                .session_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| TodoError::NoOwningSession.into_tool_error())?;
            if caller.source == CallerSource::Background {
                return Err(TodoError::NoOwningSession.into_tool_error());
            }
            let writer = resolver(session_id).ok_or_else(|| {
                TodoError::Session(format!("unknown session `{session_id}`")).into_tool_error()
            })?;
            // (4) Append the durable snapshot (the session enforces the open-turn
            // invariant) and (5) answer with the counts.
            writer.write_todos(caller, todos.clone()).map_err(TodoError::into_tool_error)?;
            Ok(summary_line(&todos))
        })
    });
    Tool::builder(TODO_WRITE_TOOL_NAME, Some(description), schema)
        .short_system_prompt("record the plan with this tool instead of narrating a task list in your reply.")
        .options(ToolOptions { timeout: Some(TODO_TOOL_TIMEOUT), ..ToolOptions::default() })
        .handler(handler)
}

/// The model-facing todo tools (currently just `todo_write`).
pub fn todo_tools(resolver: TodoWriterResolver, allow_parallel_in_progress: bool) -> Vec<Tool> {
    vec![todo_write_tool(resolver, allow_parallel_in_progress)]
}

/// The **durable-log invariant** companion (spec §5.2): validate a `todo/write` snapshot
/// as it was recorded, independently of the tool that wrote it.
///
/// Deliberately does *not* check `allowParallelInProgress`: a log written under a
/// parallel policy stays valid when replayed under a single-active one.
pub fn validate_logged_todos(todos: &[TodoItem]) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(todos.len());
    for (index, todo) in todos.iter().enumerate() {
        if todo.content.trim() != todo.content {
            return Err(format!("todos[{index}].content is not trimmed: {:?}", todo.content));
        }
        if todo.content.is_empty() {
            return Err(format!("todos[{index}].content is empty"));
        }
        if !seen.insert(todo.content.as_str()) {
            return Err(format!("todos[{index}].content is duplicated: {:?}", todo.content));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // --- validation ---------------------------------------------------------

    #[test]
    fn accepts_a_well_formed_list() {
        let parsed = validate_todos(
            &serde_json::json!({
                "todos": [
                    { "content": "Inspect the codebase", "status": "completed" },
                    { "content": "Write the tests", "status": "in_progress" },
                    { "content": "Ship it", "status": "pending" }
                ]
            }),
            false,
        )
        .expect("valid list");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].status, TodoStatus::Completed);
        assert_eq!(TodoCounts::of(&parsed).in_progress, 1);
    }

    #[test]
    fn trims_content_before_storing_it() {
        let parsed = validate_todos(&serde_json::json!({ "todos": [{ "content": "  padded  ", "status": "pending" }] }), false).unwrap();
        assert_eq!(parsed[0].content, "padded", "the stored content is trimmed");
        assert!(validate_logged_todos(&parsed).is_ok());
    }

    #[test]
    fn an_empty_list_is_allowed_so_work_can_be_cleared() {
        let parsed = validate_todos(&serde_json::json!({ "todos": [] }), false).unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn rejects_the_specs_error_cases() {
        let empty = validate_todos(&serde_json::json!({ "todos": [{ "content": "   ", "status": "pending" }] }), false)
            .expect_err("empty content");
        assert_eq!(empty, TodoError::EmptyContent);
        assert_eq!(empty.code(), "EMPTY_CONTENT");
        assert_eq!(empty.message(), "invalid todo: `content` must be a non-empty string");

        let dup = validate_todos(
            &serde_json::json!({ "todos": [
                { "content": "same", "status": "pending" },
                { "content": " same ", "status": "completed" }
            ] }),
            false,
        )
        .expect_err("duplicate");
        assert_eq!(dup, TodoError::DuplicateContent("same".into()));
        assert_eq!(dup.code(), "DUPLICATE_CONTENT");
        assert_eq!(dup.message(), "invalid todos: duplicate content \"same\"");

        let parallel = validate_todos(
            &serde_json::json!({ "todos": [
                { "content": "a", "status": "in_progress" },
                { "content": "b", "status": "in_progress" }
            ] }),
            false,
        )
        .expect_err("parallel");
        assert_eq!(parallel, TodoError::ParallelViolation(2));
        assert_eq!(parallel.message(), "invalid todos: at most one task may be in_progress (got 2)");
    }

    #[test]
    fn parallel_discipline_is_opt_in() {
        let two = serde_json::json!({ "todos": [
            { "content": "a", "status": "in_progress" },
            { "content": "b", "status": "in_progress" }
        ] });
        assert!(validate_todos(&two, false).is_err());
        assert_eq!(validate_todos(&two, true).unwrap().len(), 2);
    }

    #[test]
    fn schema_shape_is_enforced() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "todos": "nope" }),
            serde_json::json!({ "todos": [{ "content": "a" }] }),
            serde_json::json!({ "todos": [{ "content": "a", "status": "doing" }] }),
            serde_json::json!({ "todos": [{ "content": "a", "status": "pending", "id": "x" }] }),
            serde_json::json!({ "todos": [], "extra": true }),
            serde_json::json!({ "todos": ["plain string"] }),
        ] {
            let err = validate_todos(&bad, false).expect_err("must be rejected");
            assert_eq!(err.code(), "SCHEMA", "{bad} -> {err}");
        }
    }

    // --- description + result shape ----------------------------------------

    #[test]
    fn the_description_follows_the_deployment_discipline() {
        let single = tool_description(false);
        assert!(single.contains("AT MOST ONE todo `in_progress`"), "{single}");
        let parallel = tool_description(true);
        assert!(parallel.contains("several at once"), "{parallel}");
        for text in [single, parallel] {
            assert!(text.contains("REPLACES the previous list"), "{text}");
        }
    }

    #[test]
    fn the_summary_and_payload_carry_the_counts() {
        let todos = vec![
            TodoItem { content: "a".into(), status: TodoStatus::Pending },
            TodoItem { content: "b".into(), status: TodoStatus::InProgress },
            TodoItem { content: "c".into(), status: TodoStatus::Completed },
            TodoItem { content: "d".into(), status: TodoStatus::Completed },
        ];
        assert_eq!(summary_line(&todos), "Updated todo list: 1 pending, 1 in progress, 2 completed.");
        let payload = result_payload(&todos);
        assert_eq!(payload["counts"]["pending"], 1);
        assert_eq!(payload["counts"]["inProgress"], 1);
        assert_eq!(payload["counts"]["completed"], 2);
        assert_eq!(payload["todos"][1]["status"], "in_progress");
    }

    // --- the tool ------------------------------------------------------------

    /// A writer that records what it was asked to store.
    #[derive(Default)]
    struct RecordingWriter {
        written: Mutex<Vec<Vec<TodoItem>>>,
        fail: Option<TodoError>,
    }

    impl TodoWriter for RecordingWriter {
        fn write_todos(&self, _caller: &CallerContext, todos: Vec<TodoItem>) -> Result<(), TodoError> {
            if let Some(err) = &self.fail {
                return Err(err.clone());
            }
            self.written.lock().unwrap().push(todos);
            Ok(())
        }
    }

    fn resolver_for(writer: Arc<RecordingWriter>) -> TodoWriterResolver {
        Arc::new(move |id: &str| (id == "s1").then(|| writer.clone() as Arc<dyn TodoWriter>))
    }

    fn agent_caller() -> CallerContext {
        CallerContext { source: CallerSource::Agent, ..CallerContext::human_session("s1") }
    }

    #[tokio::test]
    async fn the_tool_writes_the_validated_list_and_reports_counts() {
        let writer = Arc::new(RecordingWriter::default());
        let tool = todo_write_tool(resolver_for(writer.clone()), false);
        let result = tool
            .spawn(
                "call-1".into(),
                serde_json::json!({ "todos": [
                    { "content": "first", "status": "completed" },
                    { "content": "second", "status": "in_progress" },
                    { "content": "third", "status": "pending" }
                ] }),
                agent_caller(),
            )
            .await
            .expect("the call succeeds");
        assert_eq!(result, "Updated todo list: 1 pending, 1 in progress, 1 completed.");
        let written = writer.written.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].len(), 3);
        assert_eq!(written[0][0].content, "first");
    }

    #[tokio::test]
    async fn the_tool_refuses_a_call_without_an_owning_agent_session() {
        let tool = todo_write_tool(resolver_for(Arc::new(RecordingWriter::default())), false);
        let err = tool
            .spawn("call-1".into(), serde_json::json!({ "todos": [] }), CallerContext::human())
            .await
            .expect_err("no session");
        assert!(err.message.contains("NO_OWNING_SESSION"), "{}", err.message);
        assert!(err.message.contains("requires an owning agent session"), "{}", err.message);

        let background = CallerContext { source: CallerSource::Background, ..CallerContext::human_session("s1") };
        let err = tool
            .spawn("call-2".into(), serde_json::json!({ "todos": [] }), background)
            .await
            .expect_err("background");
        assert!(err.message.contains("NO_OWNING_SESSION"), "{}", err.message);
    }

    #[tokio::test]
    async fn the_tool_surfaces_a_session_refusal() {
        let writer = Arc::new(RecordingWriter { written: Mutex::new(Vec::new()), fail: Some(TodoError::OutsideTurn) });
        let tool = todo_write_tool(resolver_for(writer), false);
        let err = tool
            .spawn("call-1".into(), serde_json::json!({ "todos": [] }), agent_caller())
            .await
            .expect_err("refused");
        assert!(err.message.contains("OUTSIDE_TURN"), "{}", err.message);
        assert!(err.message.contains("outside any open turn"), "{}", err.message);
    }

    #[tokio::test]
    async fn an_unknown_session_is_reported() {
        let tool = todo_write_tool(resolver_for(Arc::new(RecordingWriter::default())), false);
        let err = tool
            .spawn("call-1".into(), serde_json::json!({ "todos": [] }), CallerContext::human_session("other"))
            .await
            .expect_err("unknown");
        assert!(err.message.contains("unknown session"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_parallel_list_is_rejected_by_the_single_active_default() {
        let tool = todo_write_tool(resolver_for(Arc::new(RecordingWriter::default())), false);
        let err = tool
            .spawn(
                "call-1".into(),
                serde_json::json!({ "todos": [
                    { "content": "a", "status": "in_progress" },
                    { "content": "b", "status": "in_progress" }
                ] }),
                agent_caller(),
            )
            .await
            .expect_err("parallel violation");
        assert!(err.message.contains("PARALLEL_VIOLATION"), "{}", err.message);
        assert!(err.message.contains("(got 2)"), "{}", err.message);
    }

    // --- log invariants ------------------------------------------------------

    #[test]
    fn the_log_invariant_accepts_well_formed_snapshots_and_rejects_malformed_ones() {
        assert!(validate_logged_todos(&[TodoItem { content: "a".into(), status: TodoStatus::Pending }]).is_ok());
        // Parallel lists are valid history: the policy is not re-applied on replay.
        assert!(validate_logged_todos(&[
            TodoItem { content: "a".into(), status: TodoStatus::InProgress },
            TodoItem { content: "b".into(), status: TodoStatus::InProgress },
        ])
        .is_ok());
        assert!(validate_logged_todos(&[TodoItem { content: " a ".into(), status: TodoStatus::Pending }]).is_err());
        assert!(validate_logged_todos(&[TodoItem { content: String::new(), status: TodoStatus::Pending }]).is_err());
        assert!(validate_logged_todos(&[
            TodoItem { content: "a".into(), status: TodoStatus::Pending },
            TodoItem { content: "a".into(), status: TodoStatus::Completed },
        ])
        .is_err());
    }
}
