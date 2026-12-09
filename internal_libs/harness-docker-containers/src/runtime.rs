//! The **runtime seam**: what the lifecycle asks of the half that touches the kernel.
//!
//! §13.3 is still an open question — a vendored pure-Rust `libcontainer`, the archive's `crun`, or our
//! own helper — and this module is what keeps it a question. The manager speaks to a [`Runtime`] and
//! nothing else, so the lifecycle (state, scoping, sweeps, volumes) is testable on its own, and the
//! answer to §13.3 becomes one implementation rather than a rewrite.
//!
//! The shape is deliberately small. A container's *namespaces* have to outlive the call that creates
//! them (the network namespace especially: the manager builds it, the relay holds a peer on it, and the
//! container joins it), so a runtime is asked to **spawn** a helper that becomes the container and
//! stays; everything else — signalling, waiting, tearing the kernel state down — is addressed to what
//! that spawn produced.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::spec::ContainerSpec;
use crate::state::Exit;

/// What a spawn produced: the process the container became, and the tap it reported.
///
/// Not `Clone`/`Eq`: a `File` is a handle, not a value, and copying one would be a second owner of the
/// same interface.
#[derive(Debug)]
pub struct Spawned {
    /// The helper parent's pid. It owns the namespaces from outside the new PID namespace, which is why
    /// `exec` joins this process and `wait` reaps it.
    pub pid: u32,
    /// PID 1 **inside the container's PID namespace**, as a host-visible pid. This is what a `stop` signals:
    /// killing the helper parent alone orphaned PID 1, leaving the container and its overlay alive after a
    /// stop.
    pub init_pid: u32,
    /// The container's tap, when it was given a network: the descriptor the helper created inside its
    /// own network namespace and reported back. The caller attaches it to the relay and holds it for as
    /// long as the container lives — the interface exists while a descriptor to it is open, so this is
    /// the handle, not a copy.
    pub tap: Option<std::fs::File>,
    /// The other end of the container's terminal or stdin pipe, when the caller requested `-i`/`-t`.
    /// A terminal is read and written; a non-terminal stdin pipe is write-only.
    pub stdio: Option<std::fs::File>,
}

/// The half of the container that touches the kernel.
pub trait Runtime: Send + Sync {
    /// Make whatever must exist before the container runs (namespaces, the overlay, the cgroup), without
    /// starting a process. `create` is allowed to be a no-op when the spawn does all of it.
    fn create(&self, spec: &ContainerSpec) -> Result<(), String>;

    /// Start the container's process.
    fn spawn(&self, spec: &ContainerSpec) -> Result<Spawned, String>;

    /// Start draining a terminal master into the container's bounded log. Called by the lifecycle after
    /// spawn has returned the handle; other runtimes may decline this capability.
    fn capture_stdio(&self, _pid: u32, _stream: std::fs::File) -> Result<(), String> {
        Err("this runtime cannot capture container terminal output".to_string())
    }

    /// Send a signal to the container's process (or to its whole namespace, which is what "kill the
    /// container" means: a descendant it left behind dies with it).
    fn signal(&self, spec: &ContainerSpec, pid: u32, signal: i32) -> Result<(), String>;

    /// Wait for the container to exit, answering `None` when it is still running after `timeout`.
    ///
    /// A `timeout` of `None` waits for as long as it takes (what a `docker run` without a limit does);
    /// the grace period of a stop is a `Some`.
    fn wait(&self, spec: &ContainerSpec, pid: u32, timeout: Option<Duration>) -> Result<Option<Exit>, String>;

    /// Run one command **inside** a running container and answer what it printed.
    ///
    /// `pid` is the process whose namespaces are joined — the container's own, as [`Runtime::spawn`]
    /// reported it. A runtime that cannot join a process says so with a sentence rather than pretending:
    /// the policy already allows `exec` (§6.3), so this is a capability answer, never a permission one.
    fn exec(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        command: &[String],
        env: &[String],
    ) -> Result<ExecOutput, String>;

    /// Run one command inside a running container **with its stdio left open**, for an interactive
    /// surface: the caller pumps the client's bytes in and the command's bytes out. `tty` asks for a pty
    /// inside the container (what `docker exec -it` means) instead of pipes.
    fn exec_stream(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        command: &[String],
        tty: bool,
        env: &[String],
    ) -> Result<ExecProcess, String>;

    /// The same as [`Runtime::exec`], with a **deadline**: a check that hangs must not hold its runner for
    /// ever, so a command that outlives `timeout` is killed and reported as a failure. The default ignores
    /// the deadline and runs `exec` — a runtime whose `exec` cannot be interrupted — and
    /// [`ProcessRuntime`] honours it.
    fn exec_bounded(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        command: &[String],
        env: &[String],
        _timeout: Option<Duration>,
    ) -> Result<ExecOutput, String> {
        self.exec(spec, pid, command, env)
    }

    /// Whether this runtime can give an `exec` a **terminal** (a pty inside the container, Docker's
    /// `-t`). A runtime that cannot says so here, which lets a surface answer a capability question with a
    /// sentence *before* it promises a stream it could not complete.
    fn supports_tty(&self) -> bool {
        false
    }

    /// Copy a path **out** of a container. `pid` is the running helper, or `None` for a stopped container
    /// whose overlay needs a one-shot mount.
    fn archive_out(
        &self,
        _spec: &ContainerSpec,
        _pid: Option<u32>,
        _path: &str,
    ) -> Result<Vec<u8>, String> {
        Err("this runtime does not implement the container archive door".to_string())
    }

    /// Copy a tar archive **into** a path inside a container. `pid` is the running helper, or `None` for a
    /// stopped container.
    fn archive_in(&self, _spec: &ContainerSpec, _pid: Option<u32>, _path: &str, _archive: &[u8]) -> Result<(), String> {
        Err("this runtime does not implement the container archive door".to_string())
    }

    /// The stat Docker's `HEAD /containers/{id}/archive` reports for a path inside a container.
    fn archive_stat(
        &self,
        _spec: &ContainerSpec,
        _pid: Option<u32>,
        _path: &str,
    ) -> Result<crate::archive::PathStat, String> {
        Err("this runtime does not implement the container archive door".to_string())
    }

    /// Stream a build's overlay upper as a layer while the container's user namespace still exists.
    fn archive_upper(
        &self,
        _spec: &ContainerSpec,
        _pid: u32,
        _owners: &std::collections::BTreeMap<PathBuf, (u32, u32)>,
        _output: &mut dyn Write,
    ) -> Result<bool, String> {
        Err("this runtime cannot archive a build upper inside its user namespace".to_string())
    }

    /// Grant the host's deleter search/write access to upper directories after the build is over.
    fn prepare_upper_for_removal(&self, _spec: &ContainerSpec, _pid: Option<u32>) -> Result<(), String> {
        Err("this runtime cannot prepare a build upper for removal inside its user namespace".to_string())
    }

    /// Undo what [`Runtime::create`] made, if anything, whether or not the container ever ran. Called
    /// when a container is removed and when a create fails half-way.
    fn destroy(&self, spec: &ContainerSpec) -> Result<(), String>;

    /// Forget whatever kernel handle this runtime keeps for a pid whose container is gone.
    ///
    /// A no-op for a runtime that keeps none; [`ProcessRuntime`] drops the container's pidfd here, so a
    /// long-lived harness does not hold one fd for every container it has ever run.
    fn forget(&self, _pid: u32) {}
}

/// How much of a container's own output is kept in its log.
///
/// 64 MiB is far more than any real container writes (a full `apt-get` build is a few megabytes) and small
/// enough that a container stuck in a write loop cannot take the host's disk: the operator's machine was
/// at 100% because three test containers had written 130 GB each. What is past the cap is dropped, with one
/// line in the log saying so — never a silent truncation, and never a full disk.
pub const LOG_CAP: u64 = 64 * 1024 * 1024;

/// The container's log file, and how much of the cap is left.
struct LogSink {
    file: std::fs::File,
    written: u64,
    capped: bool,
}

/// Drain one of a container's output streams into its log, stopping at [`LOG_CAP`].
///
/// The stream is read to the very end even after the cap — a reader that stopped would fill the pipe and
/// block the container — but nothing past the cap is written.
fn capture(sink: Arc<Mutex<LogSink>>, stream: impl Read + Send + 'static) {
    capture_with(sink, stream, LOG_CAP);
}

/// The same, with the cap as an argument, so a test can prove the boundary without writing 64 MiB.
fn capture_with(sink: Arc<Mutex<LogSink>>, mut stream: impl Read + Send + 'static, cap: u64) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 64 * 1024];
        loop {
            match stream.read(&mut buffer) {
                // The container ended, or the pipe went: either way this stream is done.
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut sink = sink.lock().expect("the container's log");
                    if sink.capped {
                        continue;
                    }
                    let room = cap.saturating_sub(sink.written) as usize;
                    if read <= room {
                        let _ = sink.file.write_all(&buffer[..read]);
                        sink.written += read as u64;
                    } else {
                        let _ = sink.file.write_all(&buffer[..room]);
                        sink.written += room as u64;
                        let notice = format!(
                            "\n[harness] the container's log reached its cap of {} MiB; the rest of its output is not kept\n",
                            cap / (1024 * 1024)
                        );
                        let _ = sink.file.write_all(notice.as_bytes());
                        sink.capped = true;
                        harness_log::warn(
                            "harness-docker-containers",
                            format!(
                                "a container's log reached its cap of {} MiB; the rest of its output is being dropped",
                                cap / (1024 * 1024)
                            ),
                        );
                    }
                }
            }
        }
    })
}

/// One command **running inside** a container with its stdio still open: what an interactive surface needs
/// (`docker exec -i`/`-it`, where the client's bytes and the command's bytes flow both ways), and what a
/// captured [`ExecOutput`] cannot express.
pub struct ExecProcess {
    child: tokio::process::Child,
    tty: bool,
}

impl ExecProcess {
    /// The helper process's pid — what a `resize` is addressed to.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Whether the command was given a terminal (the pty is its stdin **and** stdout, so there is no
    /// separate stderr to read).
    pub fn tty(&self) -> bool {
        self.tty
    }

    /// Take the command's stdin, once: what the client's input is written to.
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Take the command's stdout, once: what the client reads.
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the command's stderr, once (empty for a terminal: a pty merges the two).
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Wait for the command to finish, answering its exit status the way a shell reports it.
    pub async fn wait(&mut self) -> Result<Exit, String> {
        let status = self
            .child
            .wait()
            .await
            .map_err(|err| format!("cannot wait for the command inside the container: {err}"))?;
        Ok(exit_of(status))
    }
}

/// The OCI runtime convention, shared by the helper and the runtime that drives it: **125** means the
/// runtime could not set the container (or the `exec`'d command) up, as opposed to the process's own exit
/// status. The helper exits with it and [`ProcessRuntime::exec`] reads it as *a refusal with a sentence*
/// rather than a command that happened to end at 125.
pub const EXIT_RUNTIME_FAILURE: i32 = 125;

/// What one command run **inside** a container produced (`docker exec`, the agent's `container_exec`).
///
/// Stdout and stderr are kept apart because the Docker API multiplexes them (stream 1 and stream 2) and
/// an agent reads them differently; `exit` is the command's own status, exactly as the container's would
/// be — a signal death is the 128+signal every shell agrees on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit: Exit,
}

/// The `--env NAME=value` flags one `exec` carries, in the helper's own spelling: a pair with no `=` is
/// skipped, because forwarding it would put a broken value in the container's environment.
///
/// The helper is the one that merges them (the container's own values are the base), so the runtime does
/// not have to know what the container was started with.
fn env_pairs(env: &[String]) -> Vec<std::ffi::OsString> {
    let mut flags = Vec::with_capacity(env.len() * 2);
    for pair in env {
        if !pair.contains('=') {
            continue;
        }
        flags.push(std::ffi::OsString::from("--env"));
        flags.push(std::ffi::OsString::from(pair));
    }
    flags
}

/// A process's exit status as the status every shell (and the Docker API) reports: the code, or
/// `128 + signal` when the kernel ended it.
fn exit_of(status: std::process::ExitStatus) -> Exit {
    use std::os::unix::process::ExitStatusExt as _;
    match status.code() {
        Some(code) => Exit::code(code),
        None => status
            .signal()
            .map(|signal| Exit::signalled(signal))
            .unwrap_or_else(|| Exit::code(crate::EXIT_RUNTIME_FAILURE)),
    }
}

/// Wait for the container's readiness marker (`<bundle>/started`), written by the helper one step before
/// the container's own `execve`.
///
/// A container is not running the moment its helper process exists: the namespaces, the overlay and the
/// pivot come first, and a join that arrives in between lands in the **host's** mount namespace (which is
/// either refused, or — worse — accepted against the host's mounts). One byte, written once, is the line
/// between "the process exists" and "the container is up".
///
/// A helper that **exits without writing it** is not a timeout: the container was refused while it was
/// being set up (an image that asks for a user this rootless mapping cannot represent, a mount that could
/// not be made), and that is a container which *ran and failed* — its exit status and the sentence in its
/// log are the answer, exactly as they were before there was a marker. Only a helper that is still alive
/// and still has not marked the container started is the error.
fn wait_until_started(bundle: &std::path::Path, pid: u32, timeout: Duration) -> Result<(), String> {
    let marker = bundle.join("started");
    let deadline = std::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(1);
    loop {
        match std::fs::metadata(&marker) {
            Ok(metadata) if metadata.len() > 0 => return Ok(()),
            // The marker is created empty and written once, so an empty file means "not yet".
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("cannot read '{}': {err}", marker.display())),
        }
        if helper_has_exited(pid) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "the container did not become ready within {}s: its namespaces or its root filesystem were \
                 not set up",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(delay);
        // A short ramp: a container is usually ready in a few milliseconds, and a slow one should not be
        // polled every millisecond for thirty seconds.
        delay = (delay * 2).min(Duration::from_millis(25));
    }
}

/// Whether the helper process has ended, **without reaping it**: the manager's own `wait` is what collects
/// a container's status, and a `try_wait` here would leave it with `ECHILD`.
///
/// A zombie counts as ended: the helper waits for the container's process and exits with its status, so a
/// helper that has become a zombie means the container is already over — and the marker it never wrote
/// will never come.
fn helper_has_exited(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // `comm` may contain spaces, so the state is the first field after the closing parenthesis.
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(|state| state == "Z")
            .unwrap_or(false),
        // No `/proc` entry at all: it is gone.
        Err(_) => true,
    }
}

/// The runtime half as it is actually run: one `harness-container-exec` invocation per container.
///
/// The helper holds the container's namespaces for as long as it lives — it is PID 1's parent, the
/// network namespace's owner and the thing that reaps the process — so the manager spawns it and
/// addresses everything afterwards (a signal, a wait) to the pid it produced. When the helper exits, the
/// namespaces it created go with it, which is requirement 4 by construction rather than by cleanup.
pub struct ProcessRuntime {
    binary: PathBuf,
    /// The **pidfds** of the containers this runtime started, by pid.
    ///
    /// A number is not an identity: the kernel hands a pid out again once its process is gone, and a
    /// `stop` signals a **bare number** — which would then reach whatever inherited it. The spec has said
    /// since §9.1 that the harness holds a pidfd precisely so a container's end is its own; this is that,
    /// honoured. A pidfd names the process itself, and the kernel answers `ESRCH` for one that has ended,
    /// whatever the number has since become. Where the kernel has no `pidfd_open` (pre-5.3) the signal
    /// falls back to checking that the process is still this container's own helper — weaker, but never
    /// wrong about *identity*.
    pidfds: Mutex<HashMap<u32, OwnedFd>>,
    /// The PID 1 in each container's namespace, by its helper parent's pid (`Spawned::pid`).
    child_pids: Mutex<HashMap<u32, u32>>,
    /// The bounded log sinks, kept until the helper is reaped so lifecycle can attach the terminal reader.
    log_sinks: Mutex<HashMap<u32, Arc<Mutex<LogSink>>>>,
}

impl ProcessRuntime {
    /// A runtime driving `binary`.
    pub fn new(binary: impl Into<PathBuf>) -> ProcessRuntime {
        ProcessRuntime {
            binary: binary.into(),
            pidfds: Mutex::new(HashMap::new()),
            child_pids: Mutex::new(HashMap::new()),
            log_sinks: Mutex::new(HashMap::new()),
        }
    }

    /// Take out a pidfd for a container this runtime just spawned.
    fn remember_pidfd(&self, pid: u32) {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) };
        if fd < 0 {
            // An older kernel: the fallback in `signal` is what keeps identity honest.
            return;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        self.pidfds.lock().expect("the pidfds").insert(pid, fd);
    }

    /// Remember both handles of a running container: the helper parent (wait/exec, the parent's PID
    /// namespace) and the container's init (what a stop must signal, inside that namespace).
    fn remember_container(&self, helper: u32, init: u32) {
        self.remember_pidfd(helper);
        self.remember_pidfd(init);
        self.child_pids.lock().expect("the container child pids").insert(helper, init);
    }

    /// Drop both pidfds and the association when the helper is reaped or the record is removed.
    fn forget_container(&self, helper: u32) {
        let init = self.child_pids.lock().expect("the container child pids").remove(&helper);
        let mut pidfds = self.pidfds.lock().expect("the pidfds");
        pidfds.remove(&helper);
        if let Some(init) = init {
            pidfds.remove(&init);
        }
        drop(pidfds);
        self.log_sinks.lock().expect("the log sinks").remove(&helper);
    }

    /// Whether a pid is still this container's own helper (the fallback when there is no pidfd).
    fn is_the_helper(&self, spec: &ContainerSpec, pid: u32) -> bool {
        is_the_helper(&self.binary, &spec.plan.bundle, pid)
    }

    /// `waitid(P_PIDFD, …)` for a container: whether a pidfd was there at all, and the exit when one was.
    fn waitid_once(&self, pid: u32, flags: libc::c_int) -> Result<(bool, Option<Exit>), String> {
        // The fd is **cloned out and the table lock dropped before the wait**: a blocking `waitid` held
        // under the lock was the bug that stalled a second container's spawn for as long as the first
        // container's reaper was waiting (the reaper holds `WEXITED` for the whole container lifetime).
        use std::os::fd::OwnedFd;
        let fd: OwnedFd = {
            let pidfds = self.pidfds.lock().expect("the pidfds");
            let Some(fd) = pidfds.get(&pid) else { return Ok((false, None)) };
            fd.try_clone().map_err(|err| format!("cannot use the container's pidfd: {err}"))?
        };
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::waitid(libc::P_PIDFD, fd.as_raw_fd() as libc::id_t, &mut info, flags) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            // `ECHILD` means it has already been reaped (another wait got there first): not an error, and
            // no exit status is left to report.
            if err.raw_os_error() == Some(libc::ECHILD) {
                return Ok((true, None));
            }
            return Err(format!("cannot wait for the container (pid {pid}): {err}"));
        }
        // A `WNOHANG` poll that found nothing leaves `si_pid` at zero.
        let reaped = unsafe { info.si_pid() };
        if reaped == 0 {
            return Ok((true, None));
        }
        Ok((true, Some(exit_of_siginfo(&info))))
    }

    /// The one-shot archive helper: `--join` uses the running helper's mount namespace; no pid mounts the
    /// stopped bundle's overlay in a temporary user/mount namespace.
    fn archive_command(&self, spec: &ContainerSpec, pid: Option<u32>, operation: &str, path: &str) -> std::process::Command {
        let mut command = std::process::Command::new(&self.binary);
        command.arg("--bundle").arg(&spec.plan.bundle);
        if let Some(pid) = pid {
            command.arg("--join").arg(pid.to_string());
        }
        command.arg(operation).arg(path);
        command
    }

    /// The helper that ships beside the running harness binary.
    pub fn beside_the_harness() -> Result<ProcessRuntime, String> {
        let exe = std::env::current_exe().map_err(|err| format!("cannot find the harness binary: {err}"))?;
        let directory = exe.parent().ok_or_else(|| "the harness binary has no directory".to_string())?;
        Ok(ProcessRuntime::new(directory.join("harness-container-exec")))
    }

    /// The helper this runtime drives.
    pub fn binary(&self) -> &Path {
        &self.binary
    }
}

impl Runtime for ProcessRuntime {
    /// The helper allocates a pty inside the container (`--tty`), so an interactive `exec` is real here.
    fn supports_tty(&self) -> bool {
        true
    }

    fn archive_out(&self, spec: &ContainerSpec, pid: Option<u32>, path: &str) -> Result<Vec<u8>, String> {
        let mut command = self.archive_command(spec, pid, "--archive-out", path);
        command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let output = command
            .output()
            .map_err(|err| format!("cannot start the container archive helper: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "cannot copy '{path}' out of the container: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        if output.stdout.len() > crate::archive::ARCHIVE_CAP {
            return Err(format!("the container archive exceeds the {} MiB `docker cp` limit", crate::archive::ARCHIVE_CAP / (1024 * 1024)));
        }
        Ok(output.stdout)
    }

    fn archive_in(&self, spec: &ContainerSpec, pid: Option<u32>, path: &str, archive: &[u8]) -> Result<(), String> {
        if archive.len() > crate::archive::ARCHIVE_CAP {
            return Err(format!("the uploaded archive is larger than the {} MiB `docker cp` limit", crate::archive::ARCHIVE_CAP / (1024 * 1024)));
        }
        use std::io::Write as _;
        let mut command = self.archive_command(spec, pid, "--archive-in", path);
        command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start the container archive helper: {err}"))?;
        let write = child.stdin.take().ok_or_else(|| "the archive helper has no stdin".to_string())?;
        let mut write = write;
        write.write_all(archive).map_err(|err| format!("cannot send the archive into the helper: {err}"))?;
        drop(write);
        let output = child
            .wait_with_output()
            .map_err(|err| format!("cannot wait for the container archive helper: {err}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "cannot copy into '{path}' in the container: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn archive_stat(&self, spec: &ContainerSpec, pid: Option<u32>, path: &str) -> Result<crate::archive::PathStat, String> {
        let mut command = self.archive_command(spec, pid, "--archive-stat", path);
        command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let output = command
            .output()
            .map_err(|err| format!("cannot start the container archive helper: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "cannot stat '{path}' in the container: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        serde_json::from_slice(&output.stdout).map_err(|err| format!("the archive helper's stat is invalid: {err}"))
    }

    fn archive_upper(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        owners: &std::collections::BTreeMap<PathBuf, (u32, u32)>,
        output: &mut dyn Write,
    ) -> Result<bool, String> {
        let owner_bytes = serde_json::to_vec(owners).map_err(|err| format!("cannot encode build file owners: {err}"))?;
        let mut command = std::process::Command::new(&self.binary);
        command
            .arg("--bundle")
            .arg(&spec.plan.bundle)
            .arg("--join")
            .arg(pid.to_string())
            .arg("--archive-upper-out")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start the build-layer helper: {err}"))?;
        let mut input = child.stdin.take().ok_or_else(|| "the build-layer helper has no stdin".to_string())?;
        if let Err(err) = input.write_all(&owner_bytes) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot send build file owners to the layer helper: {err}"));
        }
        drop(input);
        let mut stdout = child.stdout.take().ok_or_else(|| "the build-layer helper has no stdout".to_string())?;
        let copied = std::io::copy(&mut stdout, output)
            .map_err(|err| format!("cannot receive the build layer from its user namespace: {err}"))?;
        drop(stdout);
        let result = child
            .wait_with_output()
            .map_err(|err| format!("cannot wait for the build-layer helper: {err}"))?;
        if !result.status.success() {
            return Err(format!(
                "cannot archive the build container's upper: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
        Ok(copied > 0)
    }

    fn prepare_upper_for_removal(&self, spec: &ContainerSpec, pid: Option<u32>) -> Result<(), String> {
        let mut command = std::process::Command::new(&self.binary);
        command.arg("--bundle").arg(&spec.plan.bundle);
        if let Some(pid) = pid {
            command.arg("--join").arg(pid.to_string());
        }
        let output = command
            .arg("--prepare-upper-removal")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|err| format!("cannot start upper-removal helper: {err}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "cannot prepare the build container's upper for removal: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn create(&self, _spec: &ContainerSpec) -> Result<(), String> {
        // The helper builds the namespaces, the overlay and the mounts when it is spawned: there is
        // nothing to make before it, and a container that is created but never started costs nothing.
        Ok(())
    }

    fn spawn(&self, spec: &ContainerSpec) -> Result<Spawned, String> {
        if !self.binary.is_file() {
            return Err(format!("the container runtime '{}' is not there", self.binary.display()));
        }
        // A container must not inherit the harness's stdio, and the helper's **setup** failures have to
        // be readable: they are written to the same log the container writes to, which is what
        // `docker logs` shows and what an operator is told to read. Sending them to /dev/null (the
        // first thing this did) made a container that failed to start completely silent.
        //
        // The output passes **through this process** rather than going straight into the file, because a
        // log needs a cap: a container that writes in a loop (a missing command inside a `while`, an
        // application in a spin) otherwise fills the host's disk. Measured — one test container wrote
        // **130 GB** of `sh: sleep: not found` in eight hours and took the operator's disk to 100%; there
        // is no bound in a plain redirect, and a container must not be able to do that (§9.2 says the log
        // sink is bounded). The first [`LOG_CAP`] bytes are kept, the cap is written into the log **once**,
        // and everything after it is read and dropped so the container is never blocked on a full pipe.
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.plan.log)
            .map_err(|err| format!("cannot open the container's log '{}': {err}", spec.plan.log.display()))?;
        let sink = Arc::new(Mutex::new(LogSink { file: log, written: 0, capped: false }));
        // The descriptors the helper reports back over `SCM_RIGHTS`: the tap (when the container has a
        // network) and the far end of its stdin/terminal (when it asked for `-i`/`-t`). Each is its own
        // socket pair, placed at the fixed number the plan names, and read back **before** `spawn`
        // returns so a caller never holds a running container whose network or stdin it has not taken.
        let mut reports: Vec<(&'static str, i32, std::os::unix::net::UnixStream, std::os::unix::net::UnixStream, i32)> = Vec::new();
        if spec.plan.network.is_some() {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()
                .map_err(|err| format!("cannot open the socket the container reports its tap on: {err}"))?;
            // The child's end has to survive `exec`, and it has to *be* `REPORT_FD`: the plan was
            // written to disk before this, so both ends agree on the number without talking.
            use std::os::fd::AsRawFd as _;
            let child_end = theirs.as_raw_fd();
            harness_vm_network::tap::inherit(child_end)?;
            reports.push(("network", crate::spec::REPORT_FD, ours, theirs, child_end));
        }
        if spec.plan.wants_stdio {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()
                .map_err(|err| format!("cannot open the socket the container reports its stdio on: {err}"))?;
            use std::os::fd::AsRawFd as _;
            let child_end = theirs.as_raw_fd();
            harness_vm_network::tap::inherit(child_end)?;
            reports.push(("stdio", spec.plan.stdio_report_fd, ours, theirs, child_end));
        }
        let mut command = std::process::Command::new(&self.binary);
        // **The stale-marker trap**: on a restart, the previous run's `started` marker and `init.pid` are
        // still on disk. `wait_until_started` polls the marker and returns as soon as it has a byte, so a
        // marker left by the last run makes a start report "running" before the new helper has even
        // unshared — and `init.pid` would then name the *previous* container's PID 1, which stop would
        // signal (or fail to). Both are cleared here, before the helper exists to write them.
        let _ = std::fs::remove_file(spec.plan.bundle.join("started"));
        let _ = std::fs::remove_file(spec.plan.bundle.join("init.pid"));
        command
            .arg("--bundle")
            .arg(&spec.plan.bundle)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if !reports.is_empty() {
            let placements: Vec<(i32, i32)> = reports
                .iter()
                .map(|(_, target, _, _, child_end)| (*child_end, *target))
                .collect();
            // SAFETY: `pre_exec` runs in the forked child before `exec`; all it does is place an
            // already-open descriptor at the number the plan names (`dup2` clears `FD_CLOEXEC`), and the
            // descriptors belong to this process.
            unsafe {
                command.pre_exec(move || {
                    for (child_end, target) in &placements {
                        if child_end != target && libc::dup2(*child_end, *target) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start the container runtime '{}': {err}", self.binary.display()))?;
        // Keep the log sink reachable by pid: the lifecycle attaches the terminal's reader to it (so a
        // tty container's output still lands in `<bundle>/log`), and it goes when the container is reaped.
        self.log_sinks.lock().expect("the log sinks").insert(child.id(), sink.clone());
        // Both streams are drained into the one log the manager reads — the container's stdout and
        // stderr are one file here (§9.2) — and the reader threads live as long as the pipes do.
        if let Some(stdout) = child.stdout.take() {
            capture(sink.clone(), stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            capture(sink, stderr);
        }
        // The reported descriptors come back before this returns. The parent's copy of the child's end
        // goes first, so a helper that refuses reads as end-of-file here rather than waiting on a socket
        // this process is itself holding open.
        let mut tap = None;
        let mut stdio = None;
        for (label, _target, ours, theirs, _) in reports {
            drop(theirs);
            let (fd, _report) = harness_vm_network::tap::recv_fd(&ours)
                .map_err(|err| format!("the container's {label} never arrived: {err}"))?;
            let file = std::fs::File::from(fd);
            match label {
                "network" => tap = Some(file),
                _ => stdio = Some(file),
            }
        }
        // **Wait until the container is really up** before reporting it running. The helper creates the
        // namespaces, mounts the root filesystem and pivots, and only then writes one byte to
        // `<bundle>/started` (just before the container's `execve`). Without that wait a caller could
        // `exec` into a container whose mount namespace is still the host's — measured, and the reason the
        // marker exists. A container whose command fails immediately still writes it, so a fast exit is
        // not a timeout.
        let started = wait_until_started(&spec.plan.bundle, child.id(), Duration::from_secs(30));
        started.map_err(|err| {
            format!("{err} (the container's own log has what happened: {})", spec.plan.log.display())
        })?;
        // The helper parent writes the **host-visible PID of PID 1** to the bundle immediately after its
        // fork. Keep a pidfd for both: wait/exec address the helper parent, while stop must signal the
        // container's own PID 1 or it leaves that process (and its overlay) orphaned.
        //
        // A helper that **refused before it forked** (an image asking for another uid, a missing
        // `/dev/net/tun`, a bundle it cannot read) writes nothing: it exits 125 with its sentence on the
        // log, and the start is then reported by the reaper as that exit. Falling back to the helper's own
        // pid keeps that path intact — a stop of something that never ran is a no-op either way.
        let init_pid = match std::fs::read_to_string(spec.plan.bundle.join("init.pid")) {
            Ok(text) => text.trim().parse::<u32>().map_err(|err| format!("the helper's init pid is not a number: {err}"))?,
            Err(_) => {
                harness_log::warn(
                    "harness-docker-containers",
                    format!("the helper for '{}' recorded no init pid; it did not get as far as its namespace", spec.plan.name),
                );
                child.id()
            }
        };
        self.remember_container(child.id(), init_pid);
        // The handle is dropped on purpose: the helper is reaped by pidfd; the container's own init is
        // separately addressed by its pidfd.
        Ok(Spawned { pid: child.id(), init_pid, tap, stdio })
    }

    fn exec(&self, spec: &ContainerSpec, pid: u32, command: &[String], env: &[String]) -> Result<ExecOutput, String> {
        if !self.binary.is_file() {
            return Err(format!("the container runtime '{}' is not there", self.binary.display()));
        }
        if command.is_empty() {
            return Err("exec needs a command to run inside the container".to_string());
        }
        // The command's own stdio is piped back to this process — `exec`'s answer is what the command
        // printed, not the container's log, which stays the container's own output.
        let child = std::process::Command::new(&self.binary)
            .arg("--bundle")
            .arg(&spec.plan.bundle)
            .arg("--join")
            .arg(pid.to_string())
            .args(env_pairs(env))
            .arg("--")
            .args(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| format!("cannot run a command inside the container: {err}"))?;
        let output = child
            .wait_with_output()
            .map_err(|err| format!("cannot read what the command inside the container printed: {err}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let code = exit_of(output.status).code;
        // The OCI convention the helper follows: **125** is the runtime failing to set the command up
        // (the container is gone, a namespace could not be joined, the pty could not be made). That is a
        // refusal with a sentence, not a command that exited 125 — and the sentence is on stderr.
        if code == crate::EXIT_RUNTIME_FAILURE {
            let sentence = stderr.trim();
            return Err(if sentence.is_empty() {
                "the container runtime could not run that command inside the container".to_string()
            } else {
                sentence.strip_prefix("harness-container-exec: ").unwrap_or(sentence).to_string()
            });
        }
        Ok(ExecOutput {
            stdout,
            stderr,
            exit: Exit::code(code),
        })
    }

    /// `exec` with a deadline. The pipes are drained by their own threads — a check that printed more than
    /// a pipe buffer would otherwise block for ever and be killed as a timeout — and the child is killed
    /// when the time is up, which is what `--timeout` means.
    fn exec_bounded(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        command: &[String],
        env: &[String],
        timeout: Option<Duration>,
    ) -> Result<ExecOutput, String> {
        if !self.binary.is_file() {
            return Err(format!("the container runtime '{}' is not there", self.binary.display()));
        }
        if command.is_empty() {
            return Err("exec needs a command to run inside the container".to_string());
        }
        let mut child = std::process::Command::new(&self.binary)
            .arg("--bundle")
            .arg(&spec.plan.bundle)
            .arg("--join")
            .arg(pid.to_string())
            .args(env_pairs(env))
            .arg("--")
            .args(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| format!("cannot run a command inside the container: {err}"))?;
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(err) => return Err(format!("cannot wait for the command inside the container: {err}")),
            }
            if deadline.map(|deadline| Instant::now() >= deadline).unwrap_or(false) {
                let _ = child.kill();
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = child.wait().map_err(|err| format!("cannot collect the command's status: {err}"))?;
        let stdout = stdout.join().unwrap_or_default();
        let stderr = stderr.join().unwrap_or_default();
        if timed_out {
            return Ok(ExecOutput {
                stdout,
                stderr: if stderr.is_empty() { "the check did not answer in time".to_string() } else { stderr },
                // The code `timeout(1)` uses, so a caller that only reads the code still sees a timeout.
                exit: Exit::code(124),
            });
        }
        let code = exit_of(status).code;
        if code == crate::EXIT_RUNTIME_FAILURE {
            let sentence = stderr.trim();
            return Err(if sentence.is_empty() {
                "the container runtime could not run that command inside the container".to_string()
            } else {
                sentence.strip_prefix("harness-container-exec: ").unwrap_or(sentence).to_string()
            });
        }
        Ok(ExecOutput { stdout, stderr, exit: Exit::code(code) })
    }

    fn exec_stream(
        &self,
        spec: &ContainerSpec,
        pid: u32,
        command: &[String],
        tty: bool,
        env: &[String],
    ) -> Result<ExecProcess, String> {
        if !self.binary.is_file() {
            return Err(format!("the container runtime '{}' is not there", self.binary.display()));
        }
        if command.is_empty() {
            return Err("exec needs a command to run inside the container".to_string());
        }
        let mut command_line = tokio::process::Command::new(&self.binary);
        command_line
            .arg("--bundle")
            .arg(&spec.plan.bundle)
            .arg("--join")
            .arg(pid.to_string());
        if tty {
            command_line.arg("--tty");
        }
        command_line
            .args(env_pairs(env))
            .arg("--")
            .args(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = command_line
            .spawn()
            .map_err(|err| format!("cannot run a command inside the container: {err}"))?;
        Ok(ExecProcess { child, tty })
    }

    fn signal(&self, spec: &ContainerSpec, pid: u32, signal: i32) -> Result<(), String> {
        // A container that is already gone is not a failure to signal: the caller wanted it stopped.
        let gone = |err: &std::io::Error| err.raw_os_error() == Some(libc::ESRCH);
        {
            let pidfds = self.pidfds.lock().expect("the pidfds");
            if let Some(fd) = pidfds.get(&pid) {
                let rc = unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd() as libc::c_long,
                        signal as libc::c_long,
                        0 as libc::c_long,
                        0 as libc::c_long,
                    )
                };
                if rc == 0 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if gone(&err) {
                    return Ok(());
                }
                return Err(format!("cannot signal the container (pid {pid}) with {signal}: {err}"));
            }
        }
        // No pidfd: this container was started by another process (a record read back from disk) or the
        // kernel has none to give. The target may be the helper (legacy record) or the container's PID 1;
        // signal only an identity we can still tie to this bundle, never a bare reused number.
        if !self.is_the_helper(spec, pid) && !is_container_init(spec, pid) {
            return Ok(());
        }
        if unsafe { libc::kill(pid as libc::pid_t, signal) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if gone(&err) {
            return Ok(());
        }
        Err(format!("cannot signal the container (pid {pid}) with {signal}: {err}"))
    }

    fn wait(&self, _spec: &ContainerSpec, pid: u32, timeout: Option<Duration>) -> Result<Option<Exit>, String> {
        // With a pidfd the wait is immune to the number being reused, and it is what a container this
        // process started always has: `waitid(P_PIDFD, …)` either reports the container's own end or
        // nothing at all.
        let mut pidfd = self.pidfds.lock().expect("the pidfds").contains_key(&pid);
        if pidfd {
            let deadline = timeout.map(|timeout| Instant::now() + timeout);
            loop {
                let flags = libc::WEXITED | if deadline.is_some() { libc::WNOHANG } else { 0 };
                match self.waitid_once(pid, flags)? {
                    (false, _) => {
                        pidfd = false;
                        break;
                    }
                    (true, Some(exit)) => {
                        self.forget_container(pid);
                        return Ok(Some(exit));
                    }
                    (true, None) => {
                        if deadline.map(|deadline| Instant::now() >= deadline).unwrap_or(false) {
                            return Ok(None);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
        let _ = pidfd;
        // Without a pidfd (a record read back from disk, or a kernel without `pidfd_open`): one blocking
        // wait without a timeout, which is what `docker run` wants; a grace period is a poll, because a
        // `waitpid` cannot be given a deadline and a container that ignores SIGTERM must not hold the
        // harness's shutdown open.
        if timeout.is_none() {
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
            if reaped < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ECHILD) {
                    return Ok(None);
                }
                return Err(format!("cannot wait for the container (pid {pid}): {err}"));
            }
            let exit = exit_from_status(status);
            self.forget_container(pid);
            return Ok(Some(exit));
        }
        let deadline = std::time::Instant::now() + timeout.expect("a timeout");
        loop {
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            if reaped == pid as libc::pid_t {
                let exit = exit_from_status(status);
                self.forget_container(pid);
                return Ok(Some(exit));
            }
            if reaped < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ECHILD) {
                    return Ok(None);
                }
                return Err(format!("cannot wait for the container (pid {pid}): {err}"));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn capture_stdio(&self, pid: u32, stream: std::fs::File) -> Result<(), String> {
        // The container's terminal master is read here and appended to the same bounded log the helper's
        // own stdout/stderr feed, so `docker logs` keeps working for a `-t` container. The reader lives
        // until the last slave closes (the master reports `EIO`), which is when the container has ended.
        let sink = self.log_sinks.lock().expect("the log sinks").get(&pid).cloned();
        match sink {
            Some(sink) => {
                capture(sink, stream);
                Ok(())
            }
            None => Err(format!("no log sink is registered for the container (pid {pid})")),
        }
    }

    fn destroy(&self, _spec: &ContainerSpec) -> Result<(), String> {
        // Nothing outlives the helper: its namespaces, its mounts and its overlay all die with the
        // process, which is why a removed container leaves no kernel state behind to unwind.
        Ok(())
    }

    fn forget(&self, pid: u32) {
        self.forget_container(pid);
    }


}

/// Whether a pid still belongs to the helper of **this** container: its command line names the helper
/// binary and the bundle it was given. Used only where the kernel gave no pidfd.
fn is_the_helper(binary: &Path, bundle: &Path, pid: u32) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let text = String::from_utf8_lossy(&cmdline);
    text.contains(&binary.to_string_lossy().to_string()) && text.contains(&bundle.to_string_lossy().to_string())
}

/// Fallback identity for the container's init when no pidfd is available: it inherits the bundle log as
/// fd 1 and 2 before pivoting/chrooting. A process whose stdout/stderr no longer names this bundle is
/// never signalled by this fallback.
fn is_container_init(spec: &ContainerSpec, pid: u32) -> bool {
    [1, 2].into_iter().any(|fd| {
        std::fs::read_link(format!("/proc/{pid}/fd/{fd}"))
            .map(|target| target == spec.plan.log.as_path())
            .unwrap_or(false)
    })
}

/// A `waitid` siginfo as the exit the API reports.
fn exit_of_siginfo(info: &libc::siginfo_t) -> Exit {
    let status = unsafe { info.si_status() };
    match info.si_code {
        libc::CLD_KILLED | libc::CLD_DUMPED => Exit::signalled(status),
        _ => Exit::code(status),
    }
}

/// Read a pipe to the end on its own thread, so a command that outruns the pipe buffer cannot block while
/// its caller is watching a deadline.
fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    })
}

/// A `wait` status as the exit the API reports.
fn exit_from_status(status: libc::c_int) -> Exit {
    if libc::WIFEXITED(status) {
        Exit::code(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Exit::signalled(libc::WTERMSIG(status))
    } else {
        // Stopped or continued: nothing has ended, so the caller sees the least surprising thing — a
        // zero exit would be a lie and a signal would be a guess.
        Exit::code(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `waitid` that blocks must not hold the pidfd table.
    ///
    /// The reaper of the **first** container calls `wait(pid, None)`, which blocks in `waitid(WEXITED)`
    /// for the container's whole lifetime. `waitid_once` used to hold the `pidfds` mutex across that call,
    /// so the second container's `spawn` blocked in `remember_pidfd` for as long as the first one lived —
    /// measured live: the second container's start never returned. This is the regression: a blocking wait
    /// on one pid must leave the table free for another.
    #[test]
    fn a_blocking_wait_does_not_hold_the_pidfd_table() {
        let runtime = std::sync::Arc::new(ProcessRuntime::new("/bin/sleep"));
        let first = std::process::Command::new("/bin/sleep").arg("30").spawn().expect("a child");
        let first_pid = first.id() as u32;
        runtime.remember_pidfd(first_pid);

        // The reaper's shape: a blocking wait, on another thread.
        let waiter = {
            let runtime = std::sync::Arc::clone(&runtime);
            std::thread::spawn(move || runtime.waitid_once(first_pid, libc::WEXITED))
        };
        // Let the waiter take the table lock (the old code held it here), then a second container's spawn
        // must be able to remember its own pidfd at once.
        std::thread::sleep(Duration::from_millis(100));
        let second = std::process::Command::new("/bin/sleep").arg("30").spawn().expect("a second child");
        let second_pid = second.id() as u32;
        let before = std::time::Instant::now();
        runtime.remember_pidfd(second_pid);
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "remembering a second pidfd waited on the first container's reaper"
        );

        // End the first child so the waiter unblocks, and reap both so nothing lingers.
        unsafe {
            libc::kill(first_pid as libc::pid_t, libc::SIGKILL);
            libc::kill(second_pid as libc::pid_t, libc::SIGKILL);
        }
        assert!(waiter.join().expect("the waiter").is_ok());
        unsafe {
            libc::waitpid(first_pid as libc::pid_t, std::ptr::null_mut(), 0);
            libc::waitpid(second_pid as libc::pid_t, std::ptr::null_mut(), 0);
        }
    }


    /// A log that a container cannot fill the disk with: the cap keeps the first bytes, says so **once**,
    /// and everything after it is dropped rather than written. It was 130 GB of `sh: sleep: not found`
    /// from one container stuck in a `while` loop that took the operator's machine to 100% (measured), and
    /// nothing in a plain file redirect bounds that.
    #[test]
    fn a_container_log_stops_at_its_cap_and_says_so() {
        let cap = 2 * 1024 * 1024;
        let path = std::env::temp_dir().join(format!("harness-log-cap-{}.log", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .expect("the log");
        let sink = Arc::new(Mutex::new(LogSink { file, written: 0, capped: false }));

        // Three megabytes into a two-megabyte cap, in one stream.
        let reader = std::io::repeat(b'x').take(cap + 1024 * 1024);
        capture_with(sink.clone(), reader, cap).join().expect("the reader");
        drop(sink);

        let text = std::fs::read_to_string(&path).expect("the log");
        assert!(text.starts_with("xxx"), "what the container wrote is kept");
        assert!(
            text.contains("reached its cap of 2 MiB; the rest of its output is not kept"),
            "and the cap is written into the log once, in the operator's words"
        );
        assert_eq!(
            text.matches("reached its cap").count(),
            1,
            "the notice is written once, not once per block"
        );
        assert!(text.len() as u64 >= cap, "the whole cap is used: {} bytes", text.len());
        assert!(
            text.len() as u64 <= cap + 200,
            "and the file is the cap plus the notice and nothing else: {} bytes",
            text.len()
        );
        let _ = std::fs::remove_file(&path);
    }
}
