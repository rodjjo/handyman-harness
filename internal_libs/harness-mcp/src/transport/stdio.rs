//! The `stdio` transport (spec §2.1): a child process, newline-delimited JSON-RPC over its
//! pipes.
//!
//! Four things here are security-relevant and deliberate:
//!
//! * **No shell.** The executable and its arguments go to the OS as an array; nothing is ever
//!   handed to `sh -c`, so a configured argument cannot become a command.
//! * **A scrubbed environment.** The child inherits only a baseline (`PATH`, `HOME`, `TMPDIR`,
//!   `SHELL`, `USER`); everything else the harness process happens to hold — cloud tokens,
//!   private keys, a CI's credentials — stays out unless the operator declares it in the
//!   server's own `env`, where a `${VAR}` reference is expanded from the harness environment
//!   so a secret need not be written to disk.
//! * **Its own process group**, so shutdown can signal the whole tree (SIGTERM, a grace
//!   period, then SIGKILL) instead of orphaning whatever the server started.
//! * **stderr is the operator's channel**, routed line by line into the harness log rather
//!   than interleaved with the protocol on stdout.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::ServerSpec;
use crate::error::McpError;
use crate::transport::{Connection, Outbound};

/// How long a child is given to exit after SIGTERM before it is killed outright.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// The environment a child inherits, and nothing else (spec §2.1 / §7.1).
pub const BASELINE_ENV: [&str; 5] = ["PATH", "HOME", "TMPDIR", "SHELL", "USER"];

/// A running `stdio` MCP server: the conversation plus the process that carries it.
pub struct StdioTransport {
    /// The JSON-RPC conversation.
    pub connection: Arc<Connection>,
    /// The child's process group (its pid), for signalling the whole tree.
    #[cfg(unix)]
    pgid: i32,
    tasks: Vec<JoinHandle<()>>,
}

impl StdioTransport {
    /// Launch `spec` and start its pumps.
    ///
    /// `cwd` is the directory to run in when the declaration does not name one: the harness's
    /// own working directory, which is the deployment root. A *global* server has no single
    /// session workspace to anchor to, so the deployment root is the honest default — and an
    /// operator who wants a specific directory sets `cwd`.
    pub fn spawn(spec: &ServerSpec, cwd: &std::path::Path) -> Result<StdioTransport, McpError> {
        let program = spec.command.clone().ok_or_else(|| McpError::Spawn {
            server: spec.server_name.clone(),
            reason: "no command is configured".to_string(),
        })?;
        let directory = spec.cwd.clone().map(PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
        let host: BTreeMap<String, String> = std::env::vars_os()
            .map(|(key, value)| (key.to_string_lossy().to_string(), value.to_string_lossy().to_string()))
            .collect();

        let mut command = Command::new(&program);
        command.args(&spec.args);
        command.current_dir(&directory);
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        command.env_clear();
        for (key, value) in baseline_env(host.iter()) {
            command.env(key, value);
        }
        for (key, value) in &spec.env {
            command.env(key, expand_env(value, &host));
        }
        // Its own process group, so shutdown reaches the server and everything it started.
        #[cfg(unix)]
        command.process_group(0);
        // A dropped handle must never leave the child behind.
        command.kill_on_drop(true);

        let mut child = command.spawn().map_err(|err| McpError::Spawn {
            server: spec.server_name.clone(),
            reason: format!("{program}: {err}"),
        })?;
        #[cfg(unix)]
        let pgid = child.id().map(|pid| pid as i32).unwrap_or(0);

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
        let connection = Connection::new(spec.server_name.clone(), outgoing_tx);

        let tasks = vec![
            spawn_writer(Arc::clone(&connection), stdin, outgoing_rx),
            spawn_stdout_pump(Arc::clone(&connection), stdout),
            spawn_stderr_pump(spec.server_name.clone(), stderr),
            spawn_reaper(Arc::clone(&connection), child),
        ];

        Ok(StdioTransport {
            connection,
            #[cfg(unix)]
            pgid,
            tasks,
        })
    }

    /// Ask the server to stop, escalating to SIGKILL if it ignores SIGTERM (spec §2.1).
    pub async fn shutdown(&self) {
        self.signal(SIGTERM);
        if tokio::time::timeout(SHUTDOWN_GRACE, self.connection.wait_closed()).await.is_err() {
            harness_log::warn(
                "harness-mcp",
                format!("MCP server \"{}\" ignored SIGTERM; sending SIGKILL", self.connection.server()),
            );
            self.signal(SIGKILL);
        }
    }

    /// Deliver `signal` to the child's whole process group.
    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        if self.pgid > 0 {
            unsafe {
                libc::kill(-self.pgid, signal);
            }
        }
    }

    /// Process-group signalling is POSIX-only; the harness's deployment target is Linux.
    #[cfg(not(unix))]
    fn signal(&self, _signal: i32) {}

    /// Wait for the transport's background tasks to finish (used on teardown).
    ///
    /// Bounded on purpose: a child that somehow survives its signals must not be able to stall
    /// the supervisor, so a task that will not finish is aborted and its handles dropped (which
    /// takes the process with them via `kill_on_drop`).
    pub async fn join(self) {
        for mut task in self.tasks {
            if tokio::time::timeout(Duration::from_millis(500), &mut task).await.is_err() {
                task.abort();
            }
        }
    }
}

/// The polite cancellation signal.
#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
/// The forceful cancellation signal.
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// The baseline environment: only the variables a program needs to run at all.
pub fn baseline_env<'a>(vars: impl Iterator<Item = (&'a String, &'a String)>) -> BTreeMap<String, String> {
    let wanted: std::collections::BTreeSet<&str> = BASELINE_ENV.into_iter().collect();
    vars.filter(|(key, _)| wanted.contains(key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect()
}

/// Expand `${VAR}` references from `vars`.
///
/// An unknown variable expands to nothing, so a server whose token is not in the harness's
/// environment starts without it rather than receiving the literal text `${TOKEN}` (which it
/// would then send to an API as a credential).
pub fn expand_env(value: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                if let Some(found) = vars.get(&after[..end]) {
                    out.push_str(found);
                }
                rest = &after[end + 1..];
            }
            // An unclosed reference is literal text, not a reason to fail.
            None => {
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Forward outbound frames to the child's stdin.
///
/// The task also watches for the connection closing, so teardown never waits on a writer that
/// is merely parked on an empty queue (the sender lives as long as any `Connection` handle).
fn spawn_writer(connection: Arc<Connection>, stdin: Option<ChildStdin>, mut outgoing: mpsc::UnboundedReceiver<Outbound>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(mut stdin) = stdin else {
            return;
        };
        loop {
            let frame = tokio::select! {
                frame = outgoing.recv() => match frame {
                    Some(frame) => frame,
                    None => return,
                },
                _ = connection.wait_closed() => return,
            };
            let write = async {
                stdin.write_all(frame.body.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
                stdin.flush().await
            };
            if let Err(err) = write.await {
                // A broken pipe is the child's death, which the reaper reports; writing more
                // would only repeat the same failure.
                harness_log::debug(
                    "harness-mcp",
                    format!("MCP server \"{}\" stdin write failed: {err}", connection.server()),
                );
                return;
            }
        }
    })
}

/// Read newline-delimited frames from the child's stdout into the connection.
fn spawn_stdout_pump(connection: Arc<Connection>, stdout: Option<ChildStdout>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(stdout) = stdout else {
            return;
        };
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        connection.handle_frame(trimmed);
                    }
                }
                // EOF: the child closed its end. The reaper owns the lifecycle from here.
                Ok(None) => return,
                Err(err) => {
                    harness_log::warn(
                        "harness-mcp",
                        format!("MCP server \"{}\" stdout read failed: {err}", connection.server()),
                    );
                    return;
                }
            }
        }
    })
}

/// Route the child's stderr into the harness log, one line per entry (spec §2.1).
fn spawn_stderr_pump(server: String, stderr: Option<ChildStderr>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(stderr) = stderr else {
            return;
        };
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                harness_log::info("harness-mcp", format!("[{server}] {line}"));
            }
        }
    })
}

/// Reap the child and close the connection with the reason it ended.
fn spawn_reaper(connection: Arc<Connection>, mut child: Child) -> JoinHandle<()> {
    tokio::spawn(async move {
        let reason = match child.wait().await {
            Ok(status) if status.success() => McpError::Closed {
                server: connection.server().to_string(),
                reason: "the server exited".to_string(),
            },
            Ok(status) => {
                harness_log::warn(
                    "harness-mcp",
                    format!("MCP server \"{}\" exited with {status}", connection.server()),
                );
                McpError::Terminated { server: connection.server().to_string() }
            }
            Err(err) => McpError::Closed {
                server: connection.server().to_string(),
                reason: format!("the process could not be waited on: {err}"),
            },
        };
        connection.close(reason);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/operator".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "hunter2".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_example".to_string()),
        ])
    }

    #[test]
    fn only_the_baseline_survives_the_scrub() {
        let scrubbed = baseline_env(host().iter());
        assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(scrubbed.get("HOME").map(String::as_str), Some("/home/operator"));
        assert!(!scrubbed.contains_key("AWS_SECRET_ACCESS_KEY"), "ambient credentials are not inherited");
        assert!(!scrubbed.contains_key("GITHUB_TOKEN"));
    }

    #[test]
    fn a_declared_variable_is_expanded_from_the_host() {
        let expanded = expand_env("Bearer ${GITHUB_TOKEN}", &host());
        assert_eq!(expanded, "Bearer ghp_example");
        assert_eq!(expand_env("${MISSING}", &host()), "", "an unknown reference expands to nothing");
        assert_eq!(expand_env("plain", &host()), "plain");
        assert_eq!(expand_env("${UNCLOSED", &host()), "${UNCLOSED", "an unclosed reference is literal");
    }
}
