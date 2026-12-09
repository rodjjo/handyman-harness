//! The per-session job registry: id assignment, ownership fencing, reads, listing,
//! cancellation, and the settle notification.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::job::{self, Job, JobSpec, KillOutcome, StartError};
use crate::output::{Output, SpillDir, DEFAULT_MEMORY_CAP_BYTES};
use crate::status::JobStatus;

/// The completion notice for a settled job (spec §4.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobNotice {
    /// The settled job's id.
    pub job_id: String,
    /// The job family (`bash`).
    pub kind: String,
    /// The command that ran.
    pub command: String,
    /// How it settled.
    pub status: JobStatus,
}

impl JobNotice {
    /// The in-session message the agent receives, exactly as the spec words it:
    /// `background job bash-1 (bash: cargo build) finished [status: completed, exit 0].
    /// Read its output with job_output.`
    pub fn text(&self) -> String {
        format!(
            "background job {} ({}: {}) finished {}. Read its output with job_output.",
            self.job_id,
            self.kind,
            self.command,
            self.status.marker(),
        )
    }
}

/// A job as the UI (and `job_list`) sees it: identity, label, status, and the recent
/// output tail — never the model's unread cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobView {
    /// The job id (`bash-1`).
    pub id: String,
    /// The job family (`bash`).
    pub kind: String,
    /// The command's description, as the model wrote it.
    pub label: String,
    /// The command text.
    pub command: String,
    /// The current status.
    pub status: JobStatus,
    /// The most recent output bytes (a bounded tail).
    pub output: String,
    /// Where the complete stream is written.
    pub spill_path: String,
}

/// Something that happened to a job, pushed to the session's sink so the harness can
/// broadcast it to the browser (and turn a settle into the agent's notice).
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// A job was registered and spawned.
    Started(JobView),
    /// A running job produced output. Published at most every
    /// [`OUTPUT_PUBLISH_INTERVAL_MS`](crate::job::OUTPUT_PUBLISH_INTERVAL_MS), so a chatty
    /// command refreshes the browser's view without flooding the websocket; the model's
    /// own incremental reads are untouched.
    Output(JobView),
    /// A job settled; the notice is the agent-facing message (spec §4.5).
    Settled {
        /// The job's final view.
        view: JobView,
        /// The completion notice to deliver in-session.
        notice: JobNotice,
    },
}

/// The session's job-event sink (set once, called from the registry's own tasks).
pub type JobSink = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// Resolves the registry owning a session from its id. Built once (see
/// `harness-core`'s `add_bash_tools`) and closed over by the bash and job tools.
pub type JobRegistryResolver = Arc<dyn Fn(&str) -> Option<Arc<JobRegistry>> + Send + Sync>;

/// One agent session's jobs.
///
/// Ids are assigned sequentially (`bash-1`, `bash-2`, …) and the registry is the
/// ownership fence: a job id is only resolvable through the session's own registry, so
/// another session cannot read or kill it (it is simply `JOB_NOT_FOUND`).
pub struct JobRegistry {
    inner: Mutex<RegistryInner>,
    spill: SpillDir,
    cap: usize,
    sink: Option<JobSink>,
}

struct RegistryInner {
    next_id: u64,
    /// Jobs by id — a `BTreeMap` so `job_list` is stable and readable.
    jobs: BTreeMap<String, Arc<Job>>,
}

impl JobRegistry {
    /// A registry whose jobs spill into `spill`, publish every lifecycle change to
    /// `sink`, and retain [`DEFAULT_MEMORY_CAP_BYTES`] of unread output each.
    pub fn new(spill: SpillDir, sink: Option<JobSink>) -> Self {
        JobRegistry {
            inner: Mutex::new(RegistryInner { next_id: 0, jobs: BTreeMap::new() }),
            spill,
            cap: DEFAULT_MEMORY_CAP_BYTES,
            sink,
        }
    }

    /// Override the per-job unread-output bound (tests use a small cap).
    pub fn with_memory_cap(mut self, cap: usize) -> Self {
        self.cap = cap.max(1);
        self
    }

    /// Start `spec` and return its job id. The call returns as soon as the process is
    /// spawned and its pumps are attached — microseconds, never the command's runtime
    /// (spec §4.1).
    pub fn start(&self, spec: JobSpec) -> Result<String, StartError> {
        // Assign the id first: if the spawn fails there is no job to register, but the
        // ids stay monotonic.
        let id = {
            let mut inner = self.inner.lock().expect("job registry mutex poisoned");
            inner.next_id += 1;
            format!("{}-{}", spec.kind, inner.next_id)
        };
        // Spawn first: a failed spawn must not leave a stray spill file behind.
        let (child, pgid) = job::spawn_grouped(&spec)?;
        let output = Output::open(&self.spill, &id, self.cap);
        // The sink travels with the job's waiter task too, so a settle is published even
        // if the registry is dropped in the meantime.
        let job = job::track(id.clone(), &spec, child, pgid, output, self.sink.clone());
        self.inner
            .lock()
            .expect("job registry mutex poisoned")
            .jobs
            .insert(id.clone(), job.clone());
        if let Some(sink) = self.sink.as_ref() {
            sink(JobEvent::Started(job.view()));
        }
        Ok(id)
    }

    /// Find a job by id (the ownership fence: only this session's jobs resolve).
    pub fn get(&self, job_id: &str) -> Option<Arc<Job>> {
        self.inner.lock().expect("job registry mutex poisoned").jobs.get(job_id).cloned()
    }

    /// Every job of this session, oldest first.
    pub fn list(&self) -> Vec<Arc<Job>> {
        self.inner.lock().expect("job registry mutex poisoned").jobs.values().cloned().collect()
    }

    /// Whether this session has any job at all.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().expect("job registry mutex poisoned").jobs.is_empty()
    }

    /// How many jobs are still active (running or stopping).
    pub fn active_count(&self) -> usize {
        self.list().iter().filter(|job| job.status().is_active()).count()
    }

    /// The UI projection: every job with its status and recent output.
    pub fn views(&self) -> Vec<JobView> {
        self.list().into_iter().map(|job| job.view()).collect()
    }

    /// Read a job's new output, optionally waiting for a terminal status (spec §2.2 /
    /// §4.2). A timed-out wait returns whatever accumulated with the job still running
    /// — the process is **never** killed by a read.
    pub async fn read(&self, job_id: &str, wait: bool, timeout: Duration) -> Result<JobRead, JobReadError> {
        let job = self.get(job_id).ok_or_else(|| JobReadError::NotFound(job_id.to_string()))?;
        if wait && !job.is_terminal() {
            let _ = job.wait_terminal(timeout).await;
        }
        Ok(JobRead { job_id: job.id.clone(), chunk: job.take_unread(), status: job.status() })
    }

    /// Request cancellation of a job (spec §4.4). Returns immediately.
    pub fn kill(&self, job_id: &str, reason: &str) -> Result<KillOutcome, JobReadError> {
        let job = self.get(job_id).ok_or_else(|| JobReadError::NotFound(job_id.to_string()))?;
        Ok(job.kill(reason))
    }

    /// Terminate every active job's process tree (session teardown). Immediate: no
    /// grace period, because the session is going away either way.
    pub fn shutdown(&self) {
        for job in self.list() {
            job.force_kill();
        }
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        // Dropping the registry (session removed, server shutting down) must never
        // leave background processes behind.
        self.shutdown();
    }
}

impl std::fmt::Debug for JobRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRegistry").field("jobs", &self.list().len()).finish_non_exhaustive()
    }
}

/// The outcome of one `job_output` read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRead {
    /// The job that was read.
    pub job_id: String,
    /// The bytes appended since the previous read.
    pub chunk: crate::output::OutputChunk,
    /// The status at the moment of the read.
    pub status: JobStatus,
}

/// Why a job read or kill failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobReadError {
    /// No job with that id belongs to this session.
    NotFound(String),
}

impl std::fmt::Display for JobReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobReadError::NotFound(id) => write!(f, "background job {id} not found"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::job::{JobSpec, KillOutcome};

    /// A unique scratch directory per call (tests run in parallel).
    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "harness-jobs-reg-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A `bash -c` job spec, exactly what the bash tool hands the registry (minus the
    /// sandbox wrapper, which belongs to `harness-bash-tools`).
    fn spec(dir: &PathBuf, command: &str, label: &str) -> JobSpec {
        JobSpec {
            kind: crate::BASH_JOB_KIND.to_string(),
            label: label.to_string(),
            command: command.to_string(),
            program: PathBuf::from("/bin/bash"),
            args: vec!["-c".to_string(), command.to_string()],
            cwd: dir.clone(),
            env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
        }
    }

    fn registry(dir: &PathBuf) -> JobRegistry {
        JobRegistry::new(SpillDir::at(dir), None)
    }

    async fn settle(job: &Arc<Job>) {
        let status = job.wait_terminal(Duration::from_secs(10)).await;
        assert!(status.is_terminal(), "the job settled: {status:?}");
    }

    #[tokio::test]
    async fn a_job_runs_in_the_background_and_settles_cleanly() {
        let dir = scratch("settle");
        let registry = registry(&dir);
        let id = registry.start(spec(&dir, "echo hello; echo oops >&2", "say hello")).expect("start");
        assert_eq!(id, "bash-1", "ids are sequential and kind-prefixed");

        let job = registry.get(&id).expect("registered");
        settle(&job).await;

        let read = registry.read(&id, false, Duration::ZERO).await.expect("read");
        assert_eq!(read.status, JobStatus::Completed { exit_code: Some(0) });
        // stdout and stderr are multiplexed into one stream.
        assert!(read.chunk.text.contains("hello"), "{:?}", read.chunk.text);
        assert!(read.chunk.text.contains("oops"), "{:?}", read.chunk.text);
        // …and the read consumed it.
        let again = registry.read(&id, false, Duration::ZERO).await.expect("read");
        assert!(again.chunk.is_empty(), "the cursor advanced: {:?}", again.chunk.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_reported_with_its_code() {
        let dir = scratch("exit-code");
        let registry = registry(&dir);
        let id = registry.start(spec(&dir, "exit 3", "fail")).expect("start");
        let job = registry.get(&id).expect("job");
        settle(&job).await;
        assert_eq!(job.status(), JobStatus::Completed { exit_code: Some(3) });
        assert_eq!(job.status().marker(), "[status: completed, exit 3]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_bounded_wait_returns_as_soon_as_the_job_settles() {
        let dir = scratch("wait");
        let registry = registry(&dir);
        let id = registry.start(spec(&dir, "sleep 0.2; echo done", "wait for me")).expect("start");
        let read = registry.read(&id, true, Duration::from_secs(10)).await.expect("read");
        assert_eq!(read.status, JobStatus::Completed { exit_code: Some(0) });
        assert!(read.chunk.text.contains("done"), "{:?}", read.chunk.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_timed_out_wait_leaves_the_job_alive() {
        let dir = scratch("timeout");
        let registry = registry(&dir);
        let id = registry.start(spec(&dir, "echo starting; sleep 30", "long")).expect("start");
        let read = registry.read(&id, true, Duration::from_millis(200)).await.expect("read");
        assert_eq!(read.status, JobStatus::Running, "a read never kills the job");
        assert!(read.chunk.text.contains("starting"));
        let job = registry.get(&id).expect("job");
        assert!(job.status().is_active(), "still running after the timeout");
        // Clean up rather than leaving a `sleep` behind.
        assert_eq!(registry.kill(&id, "test cleanup").expect("kill"), KillOutcome::Requested);
        assert_eq!(job.wait_terminal(Duration::from_secs(10)).await, JobStatus::Killed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_kill_terminates_the_whole_process_tree() {
        let dir = scratch("tree");
        let registry = registry(&dir);
        let pid_file = dir.join("grandchild.pid");
        // The shell backgrounds a `sleep` (a grandchild of the harness) and then waits.
        let command = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let id = registry.start(spec(&dir, &command, "spawn descendants")).expect("start");
        let job = registry.get(&id).expect("job");

        // Wait for the grandchild to exist.
        let mut grandchild = None;
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    grandchild = Some(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild = grandchild.expect("the grandchild pid was written");
        assert!(process_alive(grandchild), "the grandchild is running");

        assert_eq!(registry.kill(&id, "not needed").expect("kill"), KillOutcome::Requested);
        assert_eq!(job.wait_terminal(Duration::from_secs(10)).await, JobStatus::Killed);

        // The process *group* was signalled, so the grandchild is gone too — that is the
        // whole point of `setpgid` + `kill(-pgid)`.
        let mut gone = false;
        for _ in 0..200 {
            if !process_alive(grandchild) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(gone, "the descendant process was killed with the job");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn process_alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn killing_a_settled_job_reports_it_had_already_finished() {
        let dir = scratch("already");
        let registry = registry(&dir);
        let id = registry.start(spec(&dir, "true", "quick")).expect("start");
        settle(&registry.get(&id).expect("job")).await;
        assert_eq!(
            registry.kill(&id, "too late").expect("kill"),
            KillOutcome::AlreadyFinished(JobStatus::Completed { exit_code: Some(0) }),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_job_publishes_one_start_and_one_settle_event() {
        let dir = scratch("notice");
        let events: Arc<Mutex<Vec<JobEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink: JobSink = {
            let events = Arc::clone(&events);
            Arc::new(move |event: JobEvent| events.lock().expect("events").push(event))
        };
        let registry = JobRegistry::new(SpillDir::at(&dir), Some(sink));
        let id = registry.start(spec(&dir, "exit 7", "failing build")).expect("start");

        // The start event is published synchronously (the job is already registered).
        let started = events.lock().expect("events").clone();
        assert!(
            matches!(started.as_slice(), [JobEvent::Started(view)] if view.id == "bash-1" && view.label == "failing build"),
            "{started:?}",
        );

        settle(&registry.get(&id).expect("job")).await;
        // The settle half runs from the waiter task; give it a moment to publish.
        for _ in 0..100 {
            if events.lock().expect("events").len() > 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = events.lock().expect("events").clone();
        assert_eq!(events.len(), 2, "exactly one start and one settle: {events:?}");
        match &events[1] {
            JobEvent::Settled { view, notice } => {
                assert_eq!(view.status, JobStatus::Completed { exit_code: Some(7) });
                assert_eq!(
                    notice.text(),
                    "background job bash-1 (bash: exit 7) finished [status: completed, exit 7]. Read its output with job_output.",
                );
            }
            other => panic!("expected a settle event, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_job_id_is_fenced_to_its_own_registry() {
        let dir = scratch("fence");
        let mine = registry(&dir);
        let theirs = registry(&dir);
        // Another session's registry simply does not know the id.
        assert!(theirs.get("bash-1").is_none());
        assert!(mine.get("bash-1").is_none(), "not registered yet");
        assert!(theirs.list().is_empty() && theirs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropping_the_registry_kills_its_running_jobs() {
        let dir = scratch("teardown");
        let pid_file = dir.join("child.pid");
        let command = format!("echo $$ > {}; sleep 30", pid_file.display());
        let (id, pid) = {
            let registry = registry(&dir);
            let id = registry.start(spec(&dir, &command, "outlives the session")).expect("start");
            // Wait for the pid file, then drop everything.
            let mut pid = None;
            for _ in 0..200 {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    if let Ok(value) = text.trim().parse::<i32>() {
                        pid = Some(value);
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            (id, pid.expect("the child pid"))
        };
        assert_eq!(id, "bash-1");
        // The registry is gone; the process tree must be too.
        let mut gone = false;
        for _ in 0..200 {
            if !process_alive(pid) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(gone, "session teardown killed the job");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_spawn_is_an_error_rather_than_a_registered_job() {
        let dir = scratch("spawn-fail");
        let registry = registry(&dir);
        let bad = JobSpec {
            kind: crate::BASH_JOB_KIND.to_string(),
            label: "missing binary".to_string(),
            command: "nope".to_string(),
            program: dir.join("does-not-exist"),
            args: vec![],
            cwd: dir.clone(),
            env: vec![],
        };
        let err = registry.start(bad).expect_err("spawn fails");
        assert!(matches!(err, crate::job::StartError::Spawn(_)), "{err:?}");
        assert!(registry.is_empty(), "nothing was registered");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_running_job_publishes_its_output_for_the_browser() {
        let dir = scratch("live-output");
        let events: Arc<Mutex<Vec<JobEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink: JobSink = {
            let events = Arc::clone(&events);
            Arc::new(move |event: JobEvent| events.lock().expect("events").push(event))
        };
        let registry = JobRegistry::new(SpillDir::at(&dir), Some(sink));
        // Writes with pauses: the throttle lets the first chunk through immediately and
        // then refreshes, so the browser sees progress instead of only the final tail.
        let id = registry
            .start(spec(&dir, "echo first; sleep 0.5; echo second; sleep 0.5; echo third", "chatty"))
            .expect("start");
        settle(&registry.get(&id).expect("job")).await;
        for _ in 0..200 {
            if events.lock().expect("events").iter().any(|event| matches!(event, JobEvent::Settled { .. })) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Give the pumps a moment to publish their last refresh before the settle.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let events = events.lock().expect("events").clone();
        let outputs: Vec<&JobEvent> = events.iter().filter(|event| matches!(event, JobEvent::Output(_))).collect();
        assert!(!outputs.is_empty(), "a running job publishes output: {events:?}");
        // The live refresh carries the recent tail, and every status is still `running`.
        let live = outputs
            .iter()
            .filter_map(|event| match event {
                JobEvent::Output(view) => Some(view),
                _ => None,
            })
            .find(|view| view.output.contains("second"))
            .expect("an intermediate refresh carried the second line");
        assert_eq!(live.status, JobStatus::Running, "the live refresh is not the settle");
        // The settle is last and carries the complete tail.
        match events.last().expect("an event") {
            JobEvent::Settled { view, .. } => {
                assert!(view.output.contains("third"), "{:?}", view.output);
                assert_eq!(view.status, JobStatus::Completed { exit_code: Some(0) });
            }
            other => panic!("the last event must be the settle, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
