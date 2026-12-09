//! The job state machine and its status markers (spec §3).
//!
//! ```text
//!   running ──┬──► completed { exit_code }   [terminal]
//!             ├──► killed                    [terminal]
//!             └──► failed { reason }         [terminal]
//!   running ──► stopping ──► killed
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a background job is in its lifecycle.
///
/// Serialized for the session snapshot the UI reads: `{"state":"completed","exit_code":0}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobStatus {
    /// The subprocess is spawned and executing.
    Running,
    /// A cancellation was requested; the process group has been signalled and the
    /// harness is waiting for it to exit.
    Stopping,
    /// The process exited on its own. `exit_code` is `None` when it was terminated by
    /// a signal nobody in the harness sent (a self-`SIGKILL`, say).
    Completed {
        /// The process's exit code, when it reported one.
        #[serde(default)]
        exit_code: Option<i32>,
    },
    /// The process tree was terminated in response to `job_kill` or session teardown.
    Killed,
    /// The job could not run: the spawn failed, or its output could not be captured.
    Failed {
        /// Why the job failed.
        reason: String,
    },
}

impl JobStatus {
    /// Whether the job has settled (no further transition is possible).
    pub fn is_terminal(&self) -> bool {
        matches!(self, JobStatus::Completed { .. } | JobStatus::Killed | JobStatus::Failed { .. })
    }

    /// Whether the job is still occupying the process tree.
    pub fn is_active(&self) -> bool {
        matches!(self, JobStatus::Running | JobStatus::Stopping)
    }

    /// The short status label `job_list` prints, e.g. `running`,
    /// `completed, exit 0`, `killed`, `failed`.
    pub fn label(&self) -> String {
        match self {
            JobStatus::Running => "running".to_string(),
            JobStatus::Stopping => "stopping".to_string(),
            JobStatus::Completed { exit_code: Some(code) } => format!("completed, exit {code}"),
            JobStatus::Completed { exit_code: None } => "completed".to_string(),
            JobStatus::Killed => "killed".to_string(),
            JobStatus::Failed { reason } => format!("failed ({reason})"),
        }
    }

    /// The bracketed status marker every read and kill interaction ends with
    /// (spec §2.2 / §4.4): `[status: running]`, `[status: completed, exit 0]`,
    /// `[status: killed]`, `[status: failed, …]`.
    pub fn marker(&self) -> String {
        match self {
            JobStatus::Running => "[status: running]".to_string(),
            JobStatus::Stopping => "[status: stopping]".to_string(),
            JobStatus::Completed { exit_code: Some(code) } => format!("[status: completed, exit {code}]"),
            JobStatus::Completed { exit_code: None } => "[status: completed]".to_string(),
            JobStatus::Killed => "[status: killed]".to_string(),
            JobStatus::Failed { reason } => format!("[status: failed, {reason}]"),
        }
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.marker())
    }
}

/// A status marker as its own type, so callers that only need to render one (the
/// `bash` spawn-failure path, the UI) do not have to build a whole [`JobStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMarker(pub String);

impl StatusMarker {
    /// The marker for a failed spawn: `[status: failed, spawn failed: <os error>]`.
    pub fn spawn_failed(detail: impl fmt::Display) -> Self {
        StatusMarker(format!("[status: failed, spawn failed: {detail}]"))
    }

    /// The rendered marker text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StatusMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_and_active_partition_the_states() {
        assert!(JobStatus::Running.is_active() && !JobStatus::Running.is_terminal());
        assert!(JobStatus::Stopping.is_active() && !JobStatus::Stopping.is_terminal());
        for settled in [
            JobStatus::Completed { exit_code: Some(0) },
            JobStatus::Completed { exit_code: None },
            JobStatus::Killed,
            JobStatus::Failed { reason: "spawn failed".into() },
        ] {
            assert!(settled.is_terminal(), "{settled:?}");
            assert!(!settled.is_active(), "{settled:?}");
        }
    }

    #[test]
    fn the_markers_match_the_spec() {
        assert_eq!(JobStatus::Running.marker(), "[status: running]");
        assert_eq!(JobStatus::Stopping.marker(), "[status: stopping]");
        assert_eq!(JobStatus::Completed { exit_code: Some(0) }.marker(), "[status: completed, exit 0]");
        assert_eq!(JobStatus::Completed { exit_code: Some(137) }.marker(), "[status: completed, exit 137]");
        assert_eq!(JobStatus::Completed { exit_code: None }.marker(), "[status: completed]");
        assert_eq!(JobStatus::Killed.marker(), "[status: killed]");
        assert_eq!(
            JobStatus::Failed { reason: "spawn failed: ENOENT".into() }.marker(),
            "[status: failed, spawn failed: ENOENT]",
        );
        assert_eq!(StatusMarker::spawn_failed("ENOENT").as_str(), "[status: failed, spawn failed: ENOENT]");
    }

    #[test]
    fn the_list_label_is_concise() {
        assert_eq!(JobStatus::Running.label(), "running");
        assert_eq!(JobStatus::Completed { exit_code: Some(0) }.label(), "completed, exit 0");
        assert_eq!(JobStatus::Killed.label(), "killed");
        assert_eq!(JobStatus::Failed { reason: "spawn failed".into() }.label(), "failed (spawn failed)");
    }
}
