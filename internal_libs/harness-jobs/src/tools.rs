//! The three companion tools: `job_output`, `job_list`, `job_kill` (spec §2.2–§2.4).
//!
//! They are thin, session-scoped views over the registry: each resolves the caller's
//! [`JobRegistry`] through the injected [`JobRegistryResolver`] and renders the
//! registry's answer in the spec's text grammar (`[status: …]`, `(no background jobs)`,
//! …). Nothing here owns state, so the same three definitions serve every session.

use std::sync::Arc;
use std::time::Duration;

use harness_tools::{Tool, ToolError, ToolOptions};
use serde_json::Value;

use crate::job::KillOutcome;
use crate::registry::{JobReadError, JobRegistry, JobRegistryResolver};
use crate::status::JobStatus;

/// Read a background job's incremental output.
pub const JOB_OUTPUT_TOOL_NAME: &str = "job_output";
/// List this session's background jobs.
pub const JOB_LIST_TOOL_NAME: &str = "job_list";
/// Cancel a running background job.
pub const JOB_KILL_TOOL_NAME: &str = "job_kill";

/// The default bounded wait for `job_output(wait: true)` (spec §2.2).
pub const DEFAULT_WAIT_MS: u64 = 30_000;
/// The server's maximum wait; larger requests are clamped (spec §2.2 / §2.5).
pub const MAX_WAIT_MS: u64 = 600_000;

/// The instant tools (list/kill) only touch memory; a short deadline catches a bug
/// rather than letting a call hang.
const INSTANT_TIMEOUT: Duration = Duration::from_secs(5);

// --- Error taxonomy (spec §7) ------------------------------------------------

const E_INVALID_JOB_ID: &str = "invalid job_id: expected a non-empty string";
const E_INVALID_WAIT: &str = "invalid wait: expected a boolean";
const E_INVALID_TIMEOUT: &str = "invalid timeout_ms: expected a positive number";
const E_NO_CONTROLLER: &str = "background jobs unavailable: load background task runtime controller";

fn invalid_job_id(tool: &str) -> ToolError {
    ToolError::new(tool, E_INVALID_JOB_ID)
}

fn not_found(tool: &str, job_id: &str) -> ToolError {
    ToolError::new(tool, format!("background job {job_id} not found"))
}

fn no_controller(tool: &str) -> ToolError {
    ToolError::new(tool, E_NO_CONTROLLER)
}

/// The required, non-empty `job_id` argument.
fn job_id_arg(args: &Value, tool: &str) -> Result<String, ToolError> {
    args.get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| invalid_job_id(tool))
}

/// Resolve the caller's registry, or `NO_CONTROLLER` (no session / not live).
fn registry_for(ctx: &harness_tools::ToolContext, resolver: &JobRegistryResolver, tool: &str) -> Result<Arc<JobRegistry>, ToolError> {
    let session_id = ctx.caller.session_id.as_deref().unwrap_or_default();
    if session_id.trim().is_empty() {
        return Err(no_controller(tool));
    }
    resolver(session_id).ok_or_else(|| no_controller(tool))
}

/// The effective wait for a `job_output` call: the caller's `timeout_ms` (validated
/// positive, clamped to [`MAX_WAIT_MS`]) or [`DEFAULT_WAIT_MS`].
fn wait_ms(args: &Value) -> Result<u64, ToolError> {
    match args.get("timeout_ms") {
        None | Some(Value::Null) => Ok(DEFAULT_WAIT_MS),
        Some(value) => {
            let n = value.as_f64().ok_or_else(|| ToolError::new(JOB_OUTPUT_TOOL_NAME, E_INVALID_TIMEOUT))?;
            if !n.is_finite() || n <= 0.0 {
                return Err(ToolError::new(JOB_OUTPUT_TOOL_NAME, E_INVALID_TIMEOUT));
            }
            Ok((n as u64).min(MAX_WAIT_MS))
        }
    }
}

/// Render one `job_output` result: the new chunk (or `(no new output)`), an optional
/// truncation marker, and the status marker last (spec §3.2 / §4.2).
fn render_read(chunk: &crate::output::OutputChunk, status: &JobStatus) -> String {
    let mut body = String::new();
    if chunk.is_empty() {
        body.push_str("(no new output)");
    } else {
        body.push_str(&chunk.text);
        if !body.ends_with('\n') {
            body.push('\n');
        }
    }
    if chunk.truncated {
        match &chunk.spill_path {
            Some(path) => body.push_str(&format!("[output truncated; full output: {path}]\n")),
            None => body.push_str("[output truncated]\n"),
        }
    }
    body.push_str(&status.marker());
    body
}

/// Render one `job_list` line: `bash-1 [bash] running — cargo build --release`.
fn render_list_line(view: &crate::registry::JobView) -> String {
    format!("{} [{}] {} — {}", view.id, view.kind, view.status.label(), view.label)
}

/// The `job_output` tool (spec §2.2).
pub fn job_output_tool(resolver: JobRegistryResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["job_id"],
        "properties": {
            "job_id": { "type": "string", "description": "Job id returned by the tool that started the background work (e.g. 'bash-1')." },
            "wait": { "type": "boolean", "description": "Block until the job reaches a terminal status or the timeout expires. Defaults to false." },
            "timeout_ms": { "type": "number", "description": "Max wait in milliseconds (only applicable when wait: true). Defaults to 30000; capped at 600000." }
        }
    });
    Tool::builder(
        JOB_OUTPUT_TOOL_NAME,
        Some(
            "Read a background job. Stream jobs return only output produced since the previous read. Every response ends with `[status: ...]`. Reads are non-blocking unless `wait: true`, which blocks until the job reaches a terminal status or the timeout expires. A timed-out wait returns [status: running] and leaves the job alive."
                .to_string(),
        ),
        parameters,
    )
    .short_system_prompt("collect a background job's output with this tool; never poll it with `ps`, `cat` or a sleep loop — you are told when it finishes.")
    // A bounded wait is the point of this tool, so the dispatch deadline is left to the
    // wait itself (capped at 600 s) rather than the generic tool timeout.
    .options(ToolOptions { timeout: None, cancellable: true, parallel: true, ..ToolOptions::default() })
    .handler(Arc::new(move |ctx, args| {
        let resolver = resolver.clone();
        Box::pin(async move {
            if ctx.is_cancelled() {
                return Err(ToolError::cancelled(&ctx.tool_name));
            }
            let job_id = job_id_arg(&args, JOB_OUTPUT_TOOL_NAME)?;
            let wait = match args.get("wait") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err(ToolError::new(JOB_OUTPUT_TOOL_NAME, E_INVALID_WAIT)),
            };
            let timeout = Duration::from_millis(if wait { wait_ms(&args)? } else { 0 });
            let registry = registry_for(&ctx, &resolver, JOB_OUTPUT_TOOL_NAME)?;
            match registry.read(&job_id, wait, timeout).await {
                Ok(read) => Ok(render_read(&read.chunk, &read.status)),
                Err(JobReadError::NotFound(id)) => Err(not_found(JOB_OUTPUT_TOOL_NAME, &id)),
            }
        })
    }))
}

/// The `job_list` tool (spec §2.3).
pub fn job_list_tool(resolver: JobRegistryResolver) -> Tool {
    let parameters = serde_json::json!({ "type": "object", "properties": {} });
    Tool::builder(
        JOB_LIST_TOOL_NAME,
        Some("List your background jobs (running, stopping, and finished) with their ids, kinds, statuses, and command labels.".to_string()),
        parameters,
    )
    .short_system_prompt("list background jobs with this tool instead of `jobs` or `ps`.")
    .options(ToolOptions { timeout: Some(INSTANT_TIMEOUT), ..ToolOptions::default() })
    .handler(Arc::new(move |ctx, _args| {
        let resolver = resolver.clone();
        Box::pin(async move {
            let registry = registry_for(&ctx, &resolver, JOB_LIST_TOOL_NAME)?;
            let views = registry.views();
            if views.is_empty() {
                return Ok("(no background jobs)".to_string());
            }
            Ok(views.iter().map(render_list_line).collect::<Vec<_>>().join("\n"))
        })
    }))
}

/// The `job_kill` tool (spec §2.4).
pub fn job_kill_tool(resolver: JobRegistryResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["job_id"],
        "properties": {
            "job_id": { "type": "string", "description": "Job id returned by the tool that started the background work." },
            "reason": { "type": "string", "description": "Optional short reason for stopping the job, recorded in session logs." }
        }
    });
    Tool::builder(
        JOB_KILL_TOOL_NAME,
        Some("Request cancellation of a running background job by job id. Returns immediately; the job settles as killed once its process tree actually stops.".to_string()),
        parameters,
    )
    .short_system_prompt("stop a background job with this tool instead of `kill`.")
    .options(ToolOptions { timeout: Some(INSTANT_TIMEOUT), ..ToolOptions::default() })
    .handler(Arc::new(move |ctx, args| {
        let resolver = resolver.clone();
        Box::pin(async move {
            let job_id = job_id_arg(&args, JOB_KILL_TOOL_NAME)?;
            let reason = args.get("reason").and_then(Value::as_str).unwrap_or_default().to_string();
            let registry = registry_for(&ctx, &resolver, JOB_KILL_TOOL_NAME)?;
            match registry.kill(&job_id, &reason) {
                Ok(KillOutcome::Requested) => Ok(format!("requested cancellation of job {job_id}")),
                Ok(KillOutcome::AlreadyFinished(status)) => {
                    Ok(format!("job {job_id} had already finished {}", status.marker()))
                }
                Err(JobReadError::NotFound(id)) => Err(not_found(JOB_KILL_TOOL_NAME, &id)),
            }
        })
    }))
}

/// The background-job tool family: `job_output`, `job_list`, `job_kill`.
pub fn job_tools(resolver: JobRegistryResolver) -> Vec<Tool> {
    vec![job_output_tool(resolver.clone()), job_list_tool(resolver.clone()), job_kill_tool(resolver)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use harness_tools::CallerContext;

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "harness-jobs-tools-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn spec(dir: &PathBuf, command: &str, label: &str) -> crate::JobSpec {
        crate::JobSpec {
            kind: crate::BASH_JOB_KIND.to_string(),
            label: label.to_string(),
            command: command.to_string(),
            program: PathBuf::from("/bin/bash"),
            args: vec!["-c".to_string(), command.to_string()],
            cwd: dir.clone(),
            env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
        }
    }

    fn resolver_for(registry: Arc<JobRegistry>) -> JobRegistryResolver {
        Arc::new(move |session_id: &str| (session_id == "s1").then(|| Arc::clone(&registry)))
    }

    fn caller() -> CallerContext {
        CallerContext::human_session("s1")
    }

    #[tokio::test]
    async fn job_list_says_so_when_there_is_nothing_then_renders_each_job() {
        let dir = scratch("list");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_list_tool(resolver_for(Arc::clone(&registry)));

        let empty = tool.spawn("c1".into(), serde_json::json!({}), caller()).await.expect("empty list");
        assert_eq!(empty, "(no background jobs)");

        registry.start(spec(&dir, "sleep 5", "cargo build --release")).expect("start");
        let listed = tool.spawn("c2".into(), serde_json::json!({}), caller()).await.expect("list");
        assert!(listed.starts_with("bash-1 [bash] "), "{listed}");
        assert!(listed.contains("cargo build --release"), "{listed}");
        assert!(listed.contains("running"), "{listed}");

        registry.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn job_output_reads_incrementally_and_ends_with_the_status_marker() {
        let dir = scratch("output");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_output_tool(resolver_for(Arc::clone(&registry)));
        let id = registry.start(spec(&dir, "echo one; sleep 1; echo two", "two lines")).expect("start");

        // A non-blocking read is a snapshot: the very first instant may legitimately
        // report `(no new output)`. Poll briefly until the first line lands.
        let mut first = String::new();
        for _ in 0..200 {
            first = tool
                .spawn("c1".into(), serde_json::json!({ "job_id": id }), caller())
                .await
                .expect("first read");
            if first.contains("one") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(first.contains("one"), "{first}");
        assert!(!first.contains("two"), "only what was produced so far: {first}");
        assert!(first.ends_with("[status: running]"), "{first}");

        // A bounded wait picks up the rest and the terminal marker.
        let second = tool
            .spawn("c2".into(), serde_json::json!({ "job_id": id, "wait": true, "timeout_ms": 10_000 }), caller())
            .await
            .expect("waited read");
        assert!(second.contains("two"), "{second}");
        assert!(second.ends_with("[status: completed, exit 0]"), "{second}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_waited_read_returns_when_the_process_ends_not_when_its_descendant_does() {
        // Regression: the job settled only after both output pumps reached EOF, and a descendant the
        // leader leaves behind inherits the captured streams. A finished job therefore looked
        // `running` for as long as that descendant lived, and `job_output(wait: true, timeout_ms:
        // 600000)` sat on it instead of returning — the reported symptom.
        let dir = scratch("drain");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_output_tool(resolver_for(Arc::clone(&registry)));
        // The leader exits at once; the backgrounded `sleep` holds stdout/stderr open for 30 s.
        let id = registry.start(spec(&dir, "sleep 30 & echo leader done", "leaves a holder")).expect("start");

        let started = std::time::Instant::now();
        let out = tool
            .spawn("c1".into(), serde_json::json!({ "job_id": id, "wait": true, "timeout_ms": 600_000 }), caller())
            .await
            .expect("waited read");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "the wait ends when the job's process ends, not {}s later", took.as_secs());
        assert!(out.contains("leader done"), "the output written before exiting is returned: {out}");
        assert!(out.ends_with("[status: completed, exit 0]"), "{out}");

        // The descendant is still out there: the harness's own teardown must clean it up.
        registry.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn job_output_rejects_bad_arguments_and_unknown_jobs() {
        let dir = scratch("output-errors");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_output_tool(resolver_for(Arc::clone(&registry)));

        let missing = tool.spawn("c1".into(), serde_json::json!({}), caller()).await.expect_err("missing id");
        assert!(missing.message.contains("invalid job_id: expected a non-empty string"), "{}", missing.message);

        let blank = tool
            .spawn("c2".into(), serde_json::json!({ "job_id": "   " }), caller())
            .await
            .expect_err("blank id");
        assert!(blank.message.contains("invalid job_id"), "{}", blank.message);

        let unknown = tool
            .spawn("c3".into(), serde_json::json!({ "job_id": "bash-99" }), caller())
            .await
            .expect_err("unknown");
        assert!(unknown.message.contains("background job bash-99 not found"), "{}", unknown.message);

        let bad_wait = tool
            .spawn("c4".into(), serde_json::json!({ "job_id": "bash-1", "wait": "yes" }), caller())
            .await
            .expect_err("bad wait");
        assert!(bad_wait.message.contains("invalid wait"), "{}", bad_wait.message);

        let bad_timeout = tool
            .spawn("c5".into(), serde_json::json!({ "job_id": "bash-1", "wait": true, "timeout_ms": -5 }), caller())
            .await
            .expect_err("bad timeout");
        assert!(bad_timeout.message.contains("invalid timeout_ms"), "{}", bad_timeout.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_wait_is_clamped_to_the_server_maximum() {
        assert_eq!(wait_ms(&serde_json::json!({})).unwrap(), DEFAULT_WAIT_MS);
        assert_eq!(wait_ms(&serde_json::json!({ "timeout_ms": 5000 })).unwrap(), 5_000);
        assert_eq!(wait_ms(&serde_json::json!({ "timeout_ms": 9_000_000 })).unwrap(), MAX_WAIT_MS);
        assert!(wait_ms(&serde_json::json!({ "timeout_ms": 0 })).is_err(), "zero is not a positive timeout");
    }

    #[tokio::test]
    async fn job_kill_reports_both_outcomes() {
        let dir = scratch("kill");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_kill_tool(resolver_for(Arc::clone(&registry)));

        let id = registry.start(spec(&dir, "sleep 30", "runaway")).expect("start");
        let requested = tool
            .spawn("c1".into(), serde_json::json!({ "job_id": id, "reason": "superseded" }), caller())
            .await
            .expect("kill");
        assert_eq!(requested, "requested cancellation of job bash-1");
        let job = registry.get(&id).expect("job");
        let _ = job.wait_terminal(Duration::from_secs(10)).await;

        let again = tool
            .spawn("c2".into(), serde_json::json!({ "job_id": id }), caller())
            .await
            .expect("second kill");
        assert_eq!(again, "job bash-1 had already finished [status: killed]");

        let unknown = tool
            .spawn("c3".into(), serde_json::json!({ "job_id": "bash-42" }), caller())
            .await
            .expect_err("unknown");
        assert!(unknown.message.contains("not found"), "{}", unknown.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_controller_is_reported_for_every_tool() {
        let none: JobRegistryResolver = Arc::new(|_session: &str| None);
        for tool in job_tools(none) {
            let name = tool.name().to_string();
            let err = tool
                .spawn("c1".into(), serde_json::json!({ "job_id": "bash-1" }), caller())
                .await
                .expect_err("no controller");
            assert!(
                err.message.contains("background jobs unavailable: load background task runtime controller"),
                "{name}: {}",
                err.message,
            );
        }
        // A caller with no session is the same condition.
        let dir = scratch("no-session");
        let registry = Arc::new(JobRegistry::new(crate::SpillDir::at(&dir), None));
        let tool = job_list_tool(resolver_for(Arc::clone(&registry)));
        let err = tool
            .spawn("c1".into(), serde_json::json!({}), CallerContext::human())
            .await
            .expect_err("no session");
        assert!(err.message.contains("background jobs unavailable"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
