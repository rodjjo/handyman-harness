//! One background job: what to launch, its status channel, and its process-group
//! lifecycle.
//!
//! A job is spawned in **its own process group**, which is what makes cancellation
//! trustworthy: `kill(-pgid, SIGTERM)` reaches the shell and every descendant it
//! started, then escalates to `SIGKILL` after a grace period. The same group also
//! carries the caller's sandbox: the `harness-sandbox-exec` wrapper `exec`s the
//! shell, so every descendant inherits the Landlock ruleset.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::output::{Output, OutputChunk};
use crate::registry::{JobEvent, JobSink, JobView};
use crate::status::JobStatus;

/// How long a `stopping` job is given to exit after `SIGTERM` before the harness
/// escalates to `SIGKILL` (spec §4.4: a ~3 s grace period).
pub const KILL_GRACE: Duration = Duration::from_secs(3);

/// How long the output pumps are given to reach EOF **after the job's own process has
/// exited** before the job is declared settled.
///
/// The process ending is what settles a job: a descendant it left behind (`nohup … &`, a
/// service it started) inherits the captured streams and holds the write end of the pipe
/// open, and waiting for that descendant to exit kept a finished job `running` — so
/// `job_output(wait: true, timeout_ms: 600000)` sat on the whole timeout instead of
/// returning. The grace only covers bytes the process wrote just before exiting, which is
/// normally instant; anything a descendant writes later is still read by the next call.
pub const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// How often a running job publishes its output for the browser. Live enough to watch a
/// build, coarse enough that a chatty command cannot flood the websocket (the model's
/// incremental reads are separate and never throttled).
pub const OUTPUT_PUBLISH_INTERVAL_MS: u64 = 200;

/// The polite cancellation signal.
#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
/// The forceful cancellation signal.
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
// Process-group signalling is a POSIX facility; the harness runs on Linux (the
// Landlock sandbox is Linux-only and the shell family fails closed elsewhere), so the
// fallbacks exist only to keep the crate compiling on other targets.
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// What the registry launches for one job. The caller (the `bash` tool) has already
/// wrapped the program in the sandbox and built the sanitized environment, so this
/// crate stays free of shell/sandbox policy.
#[derive(Debug, Clone)]
pub struct JobSpec {
    /// The job family, e.g. `bash`. It prefixes the job id (`bash-1`) and is rendered
    /// as `[bash]` by `job_list`.
    pub kind: String,
    /// The human-facing label (the model's `description`) shown in `job_list`/UI.
    pub label: String,
    /// The shell command text, echoed in the completion notice.
    pub command: String,
    /// The executable to run (the sandbox wrapper).
    pub program: PathBuf,
    /// Its arguments (the sandbox flags followed by `-- bash -c <command>`).
    pub args: Vec<String>,
    /// The working directory.
    pub cwd: PathBuf,
    /// The full, sanitized environment (the harness sets it explicitly; nothing is
    /// inherited).
    pub env: Vec<(String, String)>,
}

/// Why a job could not be started at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// The OS refused the spawn (missing executable, bad working directory, …).
    Spawn(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Spawn(detail) => write!(f, "spawn failed: {detail}"),
        }
    }
}

/// The outcome of a `job_kill` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillOutcome {
    /// The cancellation was requested; the process tree settles as `killed`.
    Requested,
    /// The job had already settled — nothing to cancel (spec §7: `ALREADY_FINISHED`).
    AlreadyFinished(JobStatus),
}

/// A registered background job.
///
/// The status travels on a `watch` channel (last-value semantics), so a waiter can
/// never miss a settle, and readers poll it without a lock.
pub struct Job {
    /// The job's id (`bash-1`), unique within its session's registry.
    pub id: String,
    /// The job family (`bash`).
    pub kind: String,
    /// The human-facing label.
    pub label: String,
    /// The shell command text.
    pub command: String,
    status: watch::Sender<JobStatus>,
    output: Mutex<Output>,
    /// The process group to signal (equal to the child's pid, because it is spawned
    /// with `setpgid(0, 0)`).
    pgid: i32,
    /// Epoch milliseconds of the last output publication (0 = never), so the pumps can
    /// throttle the browser feed without a lock per byte.
    last_published_ms: AtomicU64,
}

impl Job {
    /// Build the handle for a spawned child.
    fn new(id: String, spec: &JobSpec, pgid: i32, output: Output) -> Self {
        Job {
            id,
            kind: spec.kind.clone(),
            label: spec.label.clone(),
            command: spec.command.clone(),
            status: watch::channel(JobStatus::Running).0,
            output: Mutex::new(output),
            pgid,
            last_published_ms: AtomicU64::new(0),
        }
    }

    /// The job's current status.
    pub fn status(&self) -> JobStatus {
        self.status.borrow().clone()
    }

    /// Whether the job has settled.
    pub fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }

    /// Move the job to `status` (only the job's own tasks call this).
    fn set_status(&self, status: JobStatus) {
        self.status.send_replace(status);
    }

    /// Append bytes read from one of the child's streams.
    fn append(&self, bytes: &[u8]) {
        self.output.lock().expect("job output mutex poisoned").append(bytes);
    }

    /// Publish the current view to the session's sink if enough time has passed since the
    /// last publication — the browser's live output feed (spec §4.5/§8.5).
    fn publish_output(&self, sink: &Option<JobSink>) {
        let Some(sink) = sink else {
            return;
        };
        let now = now_ms();
        let last = self.last_published_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < OUTPUT_PUBLISH_INTERVAL_MS {
            return;
        }
        self.last_published_ms.store(now, Ordering::Relaxed);
        sink(JobEvent::Output(self.view()));
    }

    /// Take the bytes appended since the previous read, advancing the cursor.
    pub(crate) fn take_unread(&self) -> OutputChunk {
        self.output.lock().expect("job output mutex poisoned").take_unread()
    }

    /// The recent output for the UI (never advances the model's cursor).
    pub fn tail_text(&self) -> String {
        self.output.lock().expect("job output mutex poisoned").tail_text()
    }

    /// The UI/`job_list` projection of this job: identity, label, status, and the
    /// recent output tail (never the model's unread cursor).
    pub fn view(&self) -> JobView {
        JobView {
            id: self.id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            command: self.command.clone(),
            status: self.status(),
            output: self.tail_text(),
            spill_path: self.spill_path(),
        }
    }

    /// Where the complete stream is written.
    pub fn spill_path(&self) -> String {
        self.output
            .lock()
            .expect("job output mutex poisoned")
            .spill_path()
            .to_string_lossy()
            .into_owned()
    }

    /// Wait until the job settles or `timeout` expires (whichever comes first),
    /// returning the status at that point. The job is **never** killed by a timeout.
    pub async fn wait_terminal(&self, timeout: Duration) -> JobStatus {
        let mut rx = self.status.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let current = rx.borrow_and_update().clone();
            if current.is_terminal() {
                return current;
            }
            tokio::select! {
                changed = rx.changed() => {
                    // A closed channel cannot happen while we hold the sender, but be
                    // defensive rather than spin.
                    if changed.is_err() {
                        return self.status();
                    }
                }
                _ = tokio::time::sleep_until(deadline) => return self.status(),
            }
        }
    }

    /// Request cancellation (spec §2.4 / §4.4): returns immediately, then SIGTERMs the
    /// process group and escalates to SIGKILL if it has not exited within
    /// [`KILL_GRACE`]. The waiter task owns the final `killed` transition.
    pub fn kill(self: &Arc<Self>, reason: &str) -> KillOutcome {
        let current = self.status();
        if current.is_terminal() {
            return KillOutcome::AlreadyFinished(current);
        }
        if matches!(current, JobStatus::Stopping) {
            return KillOutcome::Requested;
        }
        self.set_status(JobStatus::Stopping);
        let this = Arc::clone(self);
        let reason = reason.trim().to_string();
        tokio::spawn(async move { this.terminate(&reason).await });
        KillOutcome::Requested
    }

    /// The SIGTERM → grace → SIGKILL escalation.
    async fn terminate(&self, reason: &str) {
        if reason.is_empty() {
            harness_log::info("harness-jobs", format!("stopping background job {}", self.id));
        } else {
            harness_log::info("harness-jobs", format!("stopping background job {}: {reason}", self.id));
        }
        self.signal(SIGTERM);
        let deadline = tokio::time::Instant::now() + KILL_GRACE;
        while self.status().is_active() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.status().is_active() {
            harness_log::warn(
                "harness-jobs",
                format!("background job {} ignored SIGTERM; sending SIGKILL", self.id),
            );
            self.signal(SIGKILL);
        }
    }

    /// Terminate the process tree immediately, without a grace period (session
    /// teardown, where nothing is left to wait for).
    pub(crate) fn force_kill(&self) {
        if self.status().is_active() {
            self.signal(SIGKILL);
            self.set_status(JobStatus::Killed);
        }
    }

    /// Deliver `signal` to the whole process group.
    ///
    /// Negative pid means "every process in this process group". The child was spawned
    /// with `setpgid(0, 0)`, so its pgid is its own pid and every descendant shares it —
    /// that is what makes this reach grandchildren too.
    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        unsafe {
            libc::kill(-self.pgid, signal);
        }
    }

    /// Process-group signalling is POSIX-only; see the `SIGTERM`/`SIGKILL` note above.
    #[cfg(not(unix))]
    fn signal(&self, _signal: i32) {}
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").field("id", &self.id).field("status", &self.status()).field("pgid", &self.pgid).finish()
    }
}

/// Spawn `spec` in its own process group and return the child plus its group id.
///
/// The group id is the child's pid (`setpgid(0, 0)`), so the caller can signal the
/// whole tree. Nothing is inherited: the spec carries the complete environment.
pub(crate) fn spawn_grouped(spec: &JobSpec) -> Result<(Child, i32), StartError> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    cmd.current_dir(&spec.cwd);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.stdin(std::process::Stdio::null());
    cmd.env_clear();
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", "/usr/bin:/bin");
    }
    // Its own process group: the sandbox wrapper `exec`s the shell, so the group
    // covers the shell and everything it starts. POSIX-only (see the SIGNAL note).
    #[cfg(unix)]
    cmd.process_group(0);
    // A descriptor the caller wants the child to hold (a command's network tap reports itself back
    // over a socket) needs no work here: the caller clears `CLOEXEC` on it (`vmnet::clear_cloexec`),
    // which is what inheritance means on Unix, and the registry closes nothing of its own.
    let child = cmd.spawn().map_err(|err| StartError::Spawn(err.to_string()))?;
    let pgid = child.id().map(|pid| pid as i32).ok_or_else(|| StartError::Spawn("the child exited before it could be registered".to_string()))?;
    Ok((child, pgid))
}

/// Build the handle for a spawned child, start its stream pumps, and settle it when it
/// exits. `on_settle` is called exactly once, after the terminal status is visible and
/// every byte the process wrote has been buffered.
pub(crate) fn track(
    id: String,
    spec: &JobSpec,
    mut child: Child,
    pgid: i32,
    output: Output,
    sink: Option<JobSink>,
) -> Arc<Job> {
    let job = Arc::new(Job::new(id, spec, pgid, output));

    // One pump per stream. Both append into the same multiplexed buffer, so the order
    // they land in is the order the harness read them — the chronological interleave.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = stdout.map(|stream| {
        let job = Arc::clone(&job);
        let sink = sink.clone();
        tokio::spawn(async move { pump(stream, job, sink).await })
    });
    let err_task = stderr.map(|stream| {
        let job = Arc::clone(&job);
        let sink = sink.clone();
        tokio::spawn(async move { pump(stream, job, sink).await })
    });

    let waiter_job = Arc::clone(&job);
    tokio::spawn(async move {
        let waited = child.wait().await;
        // The job's own process is gone, so the job is over — let the pumps take the bytes the
        // process wrote just before exiting, but only briefly. A descendant that inherited the
        // streams (`nohup … &`, a service) holds the pipe open after the leader exits; waiting for
        // EOF there kept the job `running` for as long as that descendant lived, so a waited read
        // with a big timeout sat on a finished job. The pumps keep draining in the background when
        // the grace runs out, and a later read still returns what they collected.
        let drained = tokio::time::timeout(DRAIN_GRACE, async {
            if let Some(task) = out_task {
                let _ = task.await;
            }
            if let Some(task) = err_task {
                let _ = task.await;
            }
        })
        .await
        .is_ok();
        // A job in `stopping` was terminated by the harness, whatever the wait says.
        let final_status = if matches!(waiter_job.status(), JobStatus::Stopping) {
            JobStatus::Killed
        } else {
            match waited {
                Ok(exit) => JobStatus::Completed { exit_code: exit.code() },
                Err(err) => JobStatus::Failed { reason: format!("wait failed: {err}") },
            }
        };
        waiter_job.set_status(final_status.clone());
        harness_log::info(
            "harness-jobs",
            format!(
                "background job {} settled {}{}",
                waiter_job.id,
                final_status.marker(),
                if drained { "" } else { " (a descendant still holds its output streams)" }
            ),
        );
        if let Some(sink) = sink {
            let notice = crate::JobNotice {
                job_id: waiter_job.id.clone(),
                kind: waiter_job.kind.clone(),
                command: waiter_job.command.clone(),
                status: final_status,
            };
            sink(JobEvent::Settled { view: waiter_job.view(), notice });
        }
    });
    job
}

/// Copy one child stream into the job's buffer until EOF, publishing throttled updates
/// so the browser can watch the output while the job runs.
async fn pump<R>(mut stream: R, job: Arc<Job>, sink: Option<JobSink>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                job.append(&buffer[..n]);
                job.publish_output(&sink);
            }
            Err(_) => break,
        }
    }
}

/// Epoch milliseconds (the throttle's clock; monotonicity is not required for a feed rate).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
