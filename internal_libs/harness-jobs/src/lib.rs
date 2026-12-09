//! # harness-jobs
//!
//! Background jobs for the single-node harness: long-running work (builds, test
//! suites, daemons, installs) is not forced to finish inside one model turn.
//!
//! The `bash` tool starts a job, the model is told a `bash-N` handle, and the job keeps
//! running while the agent does something else. Three companion tools make the registry
//! observable and governable:
//!
//! - [`job_output`](JOB_OUTPUT_TOOL_NAME) — incremental reads of the multiplexed
//!   stdout/stderr, optionally with a bounded wait;
//! - [`job_list`](JOB_LIST_TOOL_NAME) — every job of the owning session;
//! - [`job_kill`](JOB_KILL_TOOL_NAME) — SIGTERM (then SIGKILL) the whole process tree.
//!
//! ## The registry
//!
//! One [`JobRegistry`] belongs to one agent session; it owns the session's jobs and is
//! reached from the tools through an injected [`JobRegistryResolver`] (the same seam the
//! todo and goal tools use), so this crate never depends on the server. Ids are
//! sequential per registry (`bash-1`, `bash-2`, …), which is also the ownership fence: a
//! job id is only resolvable through the registry that issued it, so another session
//! reading or killing it gets `JOB_NOT_FOUND` rather than access.
//!
//! ## Lifecycle
//!
//! ```text
//!   start ──► running ──┬──► completed { exit code }   [terminal]
//!                       ├──► killed   (job_kill/teardown)  [terminal]
//!                       └──► failed   (wait/IO failure)     [terminal]
//!   job_kill ──► stopping ──► killed
//! ```
//!
//! Every job is spawned in its **own process group**, so cancellation signals the whole
//! tree (`kill(-pgid)`) and no orphaned descendant survives a `job_kill` or a session
//! teardown. The group also carries the caller's sandbox: the `harness-sandbox-exec`
//! wrapper `exec`s the shell, so every descendant inherits the Landlock ruleset.
//!
//! ## Output model
//!
//! stdout and stderr are multiplexed chronologically into one buffer with a
//! **single-consumer cursor**: each [`JobRegistry::read`] returns only what was appended
//! since the previous read. Memory is bounded — the unread region is capped, and bytes
//! dropped from it are flagged while the complete stream stays in a per-job spill file —
//! so a chatty command can never grow the harness's memory or the model's context.
//!
//! ## Settling
//!
//! A settled job fires the registry's `on_settle` sink exactly once, after every byte it
//! wrote has been buffered. The session turns that into the agent's completion notice;
//! this crate only reports it ([`JobNotice`]).

mod job;
mod output;
mod registry;
mod status;
mod tools;

pub use job::{Job, JobSpec, KillOutcome, StartError, KILL_GRACE};
pub use output::{DEFAULT_MEMORY_CAP_BYTES, OutputChunk, SpillDir};
pub use registry::{
    JobEvent, JobNotice, JobRead, JobReadError, JobRegistry, JobRegistryResolver, JobSink, JobView,
};
pub use status::{JobStatus, StatusMarker};
pub use tools::{
    DEFAULT_WAIT_MS, JOB_KILL_TOOL_NAME, JOB_LIST_TOOL_NAME, JOB_OUTPUT_TOOL_NAME, MAX_WAIT_MS,
    job_kill_tool, job_list_tool, job_output_tool, job_tools,
};

/// The job `kind` a shell command registers as (`job_list` renders it as `[bash]`).
pub const BASH_JOB_KIND: &str = "bash";
