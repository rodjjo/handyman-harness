//! Persistent PTY session manager (spec §4.2).
//!
//! Allocates one long-lived `bash` per agent session on a real pseudo-terminal (via
//! [`rust_pty`]) and serves commands over it using the delimiter-sentinel protocol
//! from [`crate::pty`]. Because the shell persists, `cd` and exported variables
//! survive between calls (spec §4.2 / §4.4) — unlike the one-shot `bash` tool, which
//! runs each command in a fresh `bash -c` subshell.
//!
//! Lifecycle (spec §4.2): open once; terminal echo is suppressed with `stty -echo`
//! (otherwise the terminal would echo the sentinel-bearing input line and the parser
//! would match the echoed sentinels instead of the real output); each command is then
//! wrapped ([`wrap_command`]) and written to the master, and the master is read until
//! the END sentinel appears before the envelope is parsed ([`parse_pty_output`]). A
//! command past its deadline, or a shell that exits/dies mid-command, kills the PTY;
//! the markers distinguish shell death from a non-zero command exit (spec §5.1).

use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_sandbox::PathPolicy;
use rust_pty::{PtyConfig, PtySystem, UnixPtyChild, UnixPtyMaster, UnixPtySystem};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::pty::{parse_pty_output, wrap_command, END_SENTINEL, START_SENTINEL};
use crate::{build_shell_env, render_shell_result};

/// Default per-command wall-clock deadline (spec §4.2 timeouts).
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for the `stty -echo` echo to drain before the first command.
const ECHO_DRAIN: Duration = Duration::from_millis(150);

/// The notice appended when the persistent shell died and the next call will respawn
/// it from the workspace root with a clean environment (spec §4.2 clean-reset rule).
pub const SHELL_RESET_NOTICE: &str =
    "The persistent bash shell was reset; the next bash call starts from the workspace with a fresh current directory and environment.";

/// The outcome of one persistent-shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecOutcome {
    /// The command finished; the sentinel envelope carried its output and exit code.
    Completed { output: String, exit_code: i32 },
    /// The command exceeded its deadline; the session was killed and must be reset.
    TimedOut { timeout_ms: u64 },
    /// The persistent shell itself exited or was signalled mid-command (spec §5.1).
    ShellDied { exit_code: Option<i32>, signal: Option<i32>, output: String },
    /// A PTY I/O error left the session unusable.
    Io(String),
}

impl ExecOutcome {
    /// Render the outcome using the shared §5 output grammar.
    pub fn render(&self) -> String {
        match self {
            ExecOutcome::Completed { output, exit_code } => render_shell_result(output, "", Some(*exit_code), None, false, None),
            ExecOutcome::TimedOut { timeout_ms } => render_shell_result("", "", None, Some(*timeout_ms), false, None),
            ExecOutcome::ShellDied { exit_code, signal, output } => {
                let mut body = output.trim_end().to_string();
                let marker = match (exit_code, signal) {
                    (_, Some(sig)) => format!("[shell killed by signal: {}]", signal_name(*sig)),
                    (Some(code), None) => format!("[shell exited: code {code}]"),
                    (None, None) => "[shell exited: status unknown]".to_string(),
                };
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&marker);
                body.push('\n');
                body.push_str(SHELL_RESET_NOTICE);
                body
            }
            ExecOutcome::Io(detail) => format!("[shell error: {detail}]"),
        }
    }
}

/// Map a POSIX signal number to its conventional name for the §5.1 marker.
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("signal {sig}"),
    }
    .to_string()
}

/// One long-lived persistent shell on a PTY (spec §4.2). Dropping it kills the shell.
pub struct PtySession {
    /// The PTY master: async read/write to the shell.
    master: UnixPtyMaster,
    /// The spawned `bash` process.
    child: UnixPtyChild,
    /// True once the shell has died or been killed; the next call respawns it.
    dead: bool,
    /// True once the session was explicitly closed; it must not be respawned.
    closed: bool,
    /// Per-command deadline.
    timeout: Duration,
    /// Working directory the shell starts in (reused when the shell is respawned).
    workdir: PathBuf,
    /// Caller session id (reused for the sanitized `SYSTEM_*` env on respawn).
    session_id: String,
    /// The workspace's environment variables, as resolved when the shell was opened (reused on
    /// respawn: a shell that died and came back must run with the same workspace).
    workspace_env: Vec<(String, String)>,
    /// The path policy in force when the shell was opened (reused on respawn).
    policy: PathPolicy,
    /// The display (and its cookie) the shell was spawned with — the session's virtual
    /// screen, when it was up — reused on respawn so a reset keeps putting windows in the
    /// same place.
    display: Option<crate::DisplayInfo>,
    /// The process-side sandbox shape (namespaces, `/dev`, `/proc`, the session's `/tmp`),
    /// reused on respawn so a reset never loses the isolation. It carries **no** tap: each shell
    /// (and each respawn) joins the workspace network with a lease of its own.
    profile: crate::sandbox::SandboxProfile,
    /// Whether this workspace runs as the operator (`specs/full-access-specs.md`): the shell is
    /// spawned directly, with the harness's own environment, and joins no workspace network. Reused on
    /// respawn, because a reset must not quietly put the sandbox back.
    full_access: bool,
    /// The workspace network this shell joins (see [`crate::vmnet::VmNetwork`]). `None` only in the
    /// low-level [`PtySession::open`], which has no deployment behind it; the production path
    /// ([`crate::PtyRuntime`]) refuses to open a shell without one, exactly as the one-shot tool
    /// does.
    vm_network: Option<std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
    /// The address this shell holds, which keeps it on the network: dropped (and the peer detached)
    /// when the shell dies, is closed, or is replaced by a respawn.
    network: Option<crate::VmNetGuard>,
    /// What to tell the model about where this shell sits, handed out once by
    /// [`PtySession::take_network_note`].
    network_note: Option<String>,
}

impl PtySession {
    /// Open a persistent `bash` in `workdir` under a sanitized environment (spec §4.2),
    /// confined by `policy` through the `harness-sandbox-exec` wrapper.
    pub async fn open(workdir: &Path, session_id: &str, policy: &PathPolicy, display: Option<&str>) -> Result<Self, String> {
        let display = display.map(|display| crate::DisplayInfo { display: display.to_string(), xauthority: None });
        Self::open_with_profile(
            workdir,
            session_id,
            policy,
            display,
            crate::sandbox::SandboxProfile::default(),
            Vec::new(),
            None,
            false,
        )
        .await
    }

    /// [`PtySession::open`] with the process-side sandbox profile: the persistent shell runs
    /// in the same namespaces, with the same private `/dev`/`/proc` and the same session
    /// `/tmp`, as a one-shot command.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_with_profile(
        workdir: &Path,
        session_id: &str,
        policy: &PathPolicy,
        display: Option<crate::DisplayInfo>,
        profile: crate::sandbox::SandboxProfile,
        workspace_env: Vec<(String, String)>,
        vm_network: Option<std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
        full_access: bool,
    ) -> Result<Self, String> {
        let mut profile = profile;
        // No sandbox means no tap either: the shell is on the host's network (`§2.2`).
        let mut network = if full_access {
            None
        } else {
            join_workspace_network(vm_network.as_ref(), session_id, workdir, &mut profile)?
        };
        let (mut master, mut child) =
            spawn_shell(workdir, session_id, policy, display.as_ref(), &profile, &workspace_env, full_access).await?;
        // The tap the wrapper made arrives on the report socket; this shell is its relay from here
        // on. Failing to take it means the shell has no network — refused, never left half-joined.
        if let Some(guard) = network.as_mut() {
            if let Err(reason) = guard.hand_over() {
                let _ = child.kill();
                let _ = master.close();
                return Err(reason.as_content());
            }
        }
        let network_note = network.as_ref().map(crate::VmNetGuard::peer_note);
        let mut session = Self {
            workspace_env,
            master,
            child,
            dead: false,
            closed: false,
            timeout: DEFAULT_COMMAND_TIMEOUT,
            workdir: workdir.to_path_buf(),
            session_id: session_id.to_string(),
            policy: policy.clone(),
            display,
            profile,
            full_access,
            vm_network,
            network,
            network_note,
        };
        session.suppress_echo().await;
        Ok(session)
    }

    /// Where this shell sits on the workspace network, said once (a fresh shell after a respawn
    /// says it again, because its address is new).
    pub fn take_network_note(&mut self) -> Option<String> {
        self.network_note.take()
    }

    /// Whether the underlying shell is still alive and usable.
    pub fn is_alive(&self) -> bool {
        !self.closed && !self.dead && self.child.is_running()
    }

    /// Run one command, returning its output and exit code (or a death/timeout marker).
    pub async fn exec_command(&mut self, command: &str) -> ExecOutcome {
        if self.closed {
            return ExecOutcome::Io("persistent shell session is closed".to_string());
        }
        // Clean-reset rule (spec §4.2): if the shell died during or before the previous
        // call, respawn it from the workspace root and flag the notice for this result.
        let reset = if self.dead || !self.child.is_running() {
            self.dead = true;
            match self.respawn().await {
                Ok(()) => true,
                Err(err) => return ExecOutcome::Io(err),
            }
        } else {
            false
        };
        // Every command is wrapped in the sentinel envelope, then newline-terminated so
        // the persistent shell reads it as one input line.
        let input = format!("{}\n", wrap_command(command));
        if let Err(err) = self.master.write_all(input.as_bytes()).await {
            self.dead = true;
            return ExecOutcome::Io(err.to_string());
        }
        let _ = self.master.flush().await;

        let mut acc: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            // A complete START..END envelope means the command finished.
            if let Some((output, exit_code)) = parse_pty_output(&String::from_utf8_lossy(&acc), START_SENTINEL, END_SENTINEL) {
                // Surface the clean-reset notice on the first command after a respawn.
                let output = if reset { format!("{output}{SHELL_RESET_NOTICE}\n") } else { output };
                return ExecOutcome::Completed { output, exit_code };
            }
            // The shell exited/died before producing END.
            if !self.child.is_running() {
                return self.shell_died(acc);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return self.timed_out();
            }
            match tokio::time::timeout(remaining, self.master.read(&mut buf)).await {
                Ok(Ok(0)) => return self.shell_died(acc), // EOF: the shell went away
                Ok(Ok(n)) => acc.extend_from_slice(&buf[..n]),
                Ok(Err(err)) => {
                    // A read error on the master means the slave side closed (the shell
                    // exited), which Linux surfaces as EIO rather than EOF. The child may
                    // not be reaped the instant the error surfaces, so confirm the death
                    // with a bounded wait before calling it a real I/O fault.
                    if self.confirm_death().await {
                        return self.shell_died(acc);
                    }
                    self.dead = true;
                    return ExecOutcome::Io(err.to_string());
                }
                Err(_) => return self.timed_out(),
            }
        }
    }

    /// Respawn a fresh shell from the workspace root after a death or timeout (spec §4.2).
    async fn respawn(&mut self) -> Result<(), String> {
        let _ = self.child.kill();
        let _ = self.master.close();
        // The dead shell's address goes back with it, and the new shell takes one of its own:
        // detaching first keeps the relay's address book from holding a peer nothing speaks for.
        self.network = None;
        let mut profile = self.profile.clone();
        let mut network = if self.full_access {
            None
        } else {
            join_workspace_network(self.vm_network.as_ref(), &self.session_id, &self.workdir, &mut profile)?
        };
        let (mut master, mut child) = spawn_shell(
            &self.workdir,
            &self.session_id,
            &self.policy,
            self.display.as_ref(),
            &profile,
            &self.workspace_env,
            self.full_access,
        )
        .await?;
        if let Some(guard) = network.as_mut() {
            if let Err(reason) = guard.hand_over() {
                let _ = child.kill();
                let _ = master.close();
                return Err(reason.as_content());
            }
        }
        self.network_note = network.as_ref().map(crate::VmNetGuard::peer_note);
        self.network = network;
        self.master = master;
        self.child = child;
        self.dead = false;
        self.suppress_echo().await;
        Ok(())
    }

    /// Kill the shell and release the PTY (spec §4.2 teardown). After this the session
    /// is closed permanently and will not be respawned.
    pub fn close(&mut self) {
        self.closed = true;
        self.dead = true;
        let _ = self.child.kill();
        let _ = self.master.close();
    }

    /// Turn off terminal echo before any wrapped command (spec §4.2).
    async fn suppress_echo(&mut self) {
        if self.master.write_all(b"stty -echo\n").await.is_err() {
            return;
        }
        let _ = self.master.flush().await;
        // Drain the one-line echo (bounded). It carries no sentinels, so a miss is
        // harmless — the parser discards everything before START anyway.
        let _ = tokio::time::timeout(ECHO_DRAIN, async {
            let mut buf = [0u8; 4096];
            loop {
                match self.master.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
    }

    /// Build the `ShellDied` outcome and mark the session dead for a reset.
    fn shell_died(&mut self, acc: Vec<u8>) -> ExecOutcome {
        let (exit_code, signal) = self.exit_status();
        self.dead = true;
        ExecOutcome::ShellDied { exit_code, signal, output: String::from_utf8_lossy(&acc).into_owned() }
    }

    /// After a master read error, wait briefly for the shell to be reaped. On a PTY an
    /// error means the slave closed (the shell exited); tokio's reaper may not have
    /// recorded the status yet. Returns true once the child reports a terminal status.
    async fn confirm_death(&mut self) -> bool {
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        !self.child.is_running()
    }

    /// Kill the shell on deadline expiry and mark the session dead.
    fn timed_out(&mut self) -> ExecOutcome {
        let _ = self.child.kill();
        self.dead = true;
        ExecOutcome::TimedOut { timeout_ms: self.timeout.as_millis() as u64 }
    }

    /// The shell's exit status, if it has already terminated.
    fn exit_status(&mut self) -> (Option<i32>, Option<i32>) {
        match self.child.try_wait() {
            Ok(Some(status)) => (status.code(), status.signal()),
            _ => (None, None),
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.master.close();
    }
}

/// Reserve this shell's place on its workspace's network and put the tap in `profile`.
///
/// A deployment that wired no network refuses the shell instead of running it outside the network
/// of its workspace: the rule is the one the one-shot tool states, because a persistent shell is
/// just as much an element of the workspace as a command is. `None` (the low-level constructor,
/// which has no deployment behind it) is the only way to open a shell without joining.
fn join_workspace_network(
    vm_network: Option<&std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
    session_id: &str,
    workdir: &Path,
    profile: &mut crate::sandbox::SandboxProfile,
) -> Result<Option<crate::VmNetGuard>, String> {
    let Some(network) = vm_network.cloned() else {
        return Ok(None);
    };
    let peer = network.reserve(session_id)?;
    crate::VmNetGuard::start(network, peer, workdir, profile)
        .map(Some)
        .map_err(|err| err.as_content())
}

/// Spawn one `bash` on a fresh PTY in `workdir`, under the sanitized environment and
/// confined by `policy`. The `harness-sandbox-exec` wrapper is the program spawned on
/// the PTY; it applies Landlock and then `exec`s `bash`, so the restriction survives for
/// the shell's whole lifetime. Fail-closed: an unavailable sandbox is an error.
///
/// With `full_access` the wrapper is simply **not there**: `bash` itself is spawned, with the harness
/// process's own environment (`specs/full-access-specs.md` §2.1, §2.3) — the same rule the one-shot and
/// background modalities follow, because a persistent shell is the same command, only longer-lived.
async fn spawn_shell(
    workdir: &Path,
    session_id: &str,
    policy: &PathPolicy,
    display: Option<&crate::DisplayInfo>,
    profile: &crate::sandbox::SandboxProfile,
    workspace_env: &[(String, String)],
    full_access: bool,
) -> Result<(UnixPtyMaster, UnixPtyChild), String> {
    let config = shell_config(workdir, session_id, display, workspace_env, full_access);
    let (program, args) = if full_access {
        (
            std::path::PathBuf::from("bash"),
            vec![std::ffi::OsString::from("--norc"), std::ffi::OsString::from("--noprofile")],
        )
    } else {
        crate::sandbox::wrap_command_with(profile, policy, workdir, "bash", &["--norc", "--noprofile"])?
    };
    UnixPtySystem::spawn(program, args, &config)
        .await
        .map_err(|err| format!("failed to spawn persistent bash: {err}"))
}

/// Build the PTY config: work in `workdir` under the sanitized, `SYSTEM_*`-injected
/// environment shared with the one-shot tool (spec §7), with a controlling terminal — or, for a
/// full-access workspace, under the harness process's own environment (`§2.3`).
fn shell_config(
    workdir: &Path,
    session_id: &str,
    display: Option<&crate::DisplayInfo>,
    workspace_env: &[(String, String)],
    full_access: bool,
) -> PtyConfig {
    let mut builder = PtyConfig::builder().working_directory(workdir).env_clear();
    let env = if full_access {
        crate::build_full_access_env(session_id, &workdir.to_string_lossy(), workspace_env)
    } else {
        build_shell_env(session_id, &workdir.to_string_lossy(), display, workspace_env)
    };
    for (key, value) in env {
        builder = builder.env(key, value);
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh scratch dir under the project-local `temp/` (AGENTS.md rules 1–2). The
    /// manifest dir is `<root>/internal_libs/harness-bash-tools`, so `../../temp` is
    /// the ignored project scratch space — never `/tmp`.
    fn scratch_dir(name: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp/pty-session-test");
        let dir = base.join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[tokio::test]
    async fn command_returns_output_and_exit_code() {
        let dir = scratch_dir("basic");
        let mut session = PtySession::open(&dir, "s1", &PathPolicy::new(), None).await.expect("open persistent bash");
        assert!(session.is_alive(), "shell is alive after open");
        match session.exec_command("echo hello").await {
            ExecOutcome::Completed { output, exit_code } => {
                assert!(output.contains("hello"), "captured stdout: {output:?}");
                assert_eq!(exit_code, 0, "clean exit");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        session.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported() {
        let dir = scratch_dir("nonzero");
        let mut session = PtySession::open(&dir, "s1", &PathPolicy::new(), None).await.expect("open");
        // A subshell keeps the persistent shell alive while reporting a non-zero code.
        match session.exec_command("(exit 3)").await {
            ExecOutcome::Completed { exit_code, .. } => assert_eq!(exit_code, 3, "non-zero exit code"),
            other => panic!("expected Completed, got {other:?}"),
        }
        session.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cwd_and_env_persist_across_calls() {
        let dir = scratch_dir("persist");
        std::fs::create_dir_all(dir.join("sub")).expect("sub dir");
        let mut session = PtySession::open(&dir, "s1", &PathPolicy::new(), None).await.expect("open");

        // First call changes directory and exports a variable.
        let first = match session.exec_command("cd sub && export PERSIST_MARK=kept && pwd").await {
            ExecOutcome::Completed { output, exit_code } => {
                assert_eq!(exit_code, 0);
                output
            }
            other => panic!("expected Completed, got {other:?}"),
        };
        assert!(first.contains("sub"), "cd took effect: {first:?}");

        // Second call must observe both the new cwd and the exported variable.
        let second = match session.exec_command("pwd; echo \"MARK=$PERSIST_MARK\"").await {
            ExecOutcome::Completed { output, exit_code } => {
                assert_eq!(exit_code, 0);
                output
            }
            other => panic!("expected Completed, got {other:?}"),
        };
        assert!(second.contains("sub"), "cwd persisted across calls: {second:?}");
        assert!(second.contains("MARK=kept"), "exported env persisted across calls: {second:?}");

        session.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_desktop_display_is_exported_into_the_shell() {
        // A persistent shell is spawned with the desktop's display, so a window an
        // agent opens from it lands on the screen the browser is watching.
        let dir = scratch_dir("display");
        let mut session = PtySession::open(&dir, "s1", &PathPolicy::new(), Some(":100")).await.expect("open");
        match session.exec_command("echo \"[$DISPLAY]\"").await {
            ExecOutcome::Completed { output, exit_code } => {
                assert_eq!(exit_code, 0);
                assert!(output.contains("[:100]"), "the desktop display reaches the shell: {output:?}");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        session.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dead_shell_is_reset_on_next_call() {
        let dir = scratch_dir("reset");
        let mut session = PtySession::open(&dir, "s1", &PathPolicy::new(), None).await.expect("open");

        // `exit 7` terminates the persistent shell mid-envelope (no END sentinel).
        let death = session.exec_command("exit 7").await;
        assert!(matches!(death, ExecOutcome::ShellDied { .. }), "expected ShellDied, got {death:?}");
        assert!(!session.is_alive(), "session is dead after the shell exits");

        // The next call respawns from the workspace root and appends the reset notice.
        match session.exec_command("echo recovered").await {
            ExecOutcome::Completed { output, exit_code } => {
                assert_eq!(exit_code, 0);
                assert!(output.contains("recovered"), "command ran in the fresh shell: {output:?}");
                assert!(output.contains(SHELL_RESET_NOTICE), "reset notice appended: {output:?}");
            }
            other => panic!("expected Completed after a reset, got {other:?}"),
        }
        assert!(session.is_alive(), "the respawned shell is alive");

        // A closed session is permanently unusable and is never respawned.
        session.close();
        assert!(!session.is_alive());
        assert!(matches!(session.exec_command("echo nope").await, ExecOutcome::Io(_)), "closed session rejects commands");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_died_render_uses_the_shell_markers() {
        let exited = ExecOutcome::ShellDied { exit_code: Some(7), signal: None, output: String::new() };
        assert!(exited.render().contains("[shell exited: code 7]"), "{}", exited.render());
        let signalled = ExecOutcome::ShellDied { exit_code: None, signal: Some(9), output: "partial".into() };
        let rendered = signalled.render();
        assert!(rendered.contains("[shell killed by signal: SIGKILL]"), "{rendered}");
        assert!(rendered.contains(SHELL_RESET_NOTICE), "reset notice present: {rendered}");
    }

    #[test]
    fn timeout_render_uses_the_timeout_marker() {
        // No output stream means the `(no output)` fallback, then the marker (§5 grammar).
        assert_eq!(ExecOutcome::TimedOut { timeout_ms: 250 }.render(), "(no output)\n[timed out after 250ms]");
    }
}
