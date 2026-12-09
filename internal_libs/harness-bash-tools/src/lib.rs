//! # harness-bash-tools
//!
//! Concrete tools that *run commands* the agent asks for, mediated by the same
//! policy-governed capability subsystem as the [`harness_filesystem_tools`]
//! filesystem family. `harness-client` knows how to register, execute, track,
//! cancel, time, and parallelise tools — but not *what* a command does. This crate
//! supplies the shell family of tools.
//!
//! The spec (see `temp/filesystem-and-bash-tool-calls.md`) groups every shell tool
//! here (one-shot `bash`, the persistent `bash` PTY, the PTY manager, stream
//! wrappers, and `shell-env`) in its own crate, with no cyclic dependency on
//! `harness-filesystem-tools` and shared primitives (sandbox hierarchy, error
//! taxonomy) living in common crates.
//!
//! ## Execution modalities
//!
//! ## Part II: Shell Capability Family
//!
//! ### One-shot `bash` (spec §4.1)
//! Executes a single command in an isolated subshell (`bash -c <command>`). Each
//! call runs in a fresh shell: no state (cwd, variables, functions) persists
//! between calls — pass `workdir` instead of `cd`. Non-zero exits, signals, and
//! timeouts are captured as descriptive markers in the result rather than throwing
//! an infrastructure error, so the model can inspect and self-correct (spec §5.1).
//!
//! Output is a plain-text body followed by diagnostic status markers:
//!
//! - stdout emitted verbatim up to a memory-retention ceiling; overflow is mirrored
//!   to a disk spill file and flagged with `[output truncated; full output: …]`.
//! - stderr appended under a `[stderr]` header when present.
//! - `[exit code: N]` on a non-zero clean exit (clean exit 0 emits no marker);
//!   `[timed out after Nms]` when a wall-clock limit expires and the process is
//!   killed.
//! - `[no output]` when a command produces neither stream.
//!
//! Subprocesses run in a **sanitized** environment (spec §7): ambient host
//! credentials (env var names containing API-key / token / secret fragments) are
//! stripped before spawn, and trusted system variables (`SYSTEM_SHELL`,
//! `SYSTEM_HOME`, `SYSTEM_SESSION_ID`, `SYSTEM_WORKSPACE_ROOT`) are injected.
//!
//! ### Parameter invariants (spec §4.1)
//!
//! `command` and `description` must be non-empty (one-shot). `run_in_background`
//! requires an enabled background flag and a loaded job runtime. There is no way to ask
//! for a wider sandbox: a command runs under the workspace's path policy, which is
//! `workspace-write` — reads and writes inside the workspace, writes refused outside it.
//!
//! ## Scope of this increment
//!
//! Implemented: the one-shot `bash` tool (§4.1), the §5 output grammar, the §7 managed
//! environment, the §8 shell error codes, and the sandboxed spawn itself (the Landlock
//! ruleset built from the workspace's path policy, which is always `workspace-write`).
//!
//! The persistent PTY modality (spec §4.2) lives in the [`pty`] and [`pty_session`]
//! modules: [`pty`] holds the pure sentinel wrap/parse protocol and [`pty_session`] runs
//! one long-lived `bash` per agent session on a real PTY so `cd` and exports persist
//! between calls. Registering the persistent tool (one session per `CallerContext`) is
//! the next increment.

/// The persistent PTY command protocol: wrap a command in delimiter sentinels before
/// writing to a PTY master, and parse the terminal scrollback back into
/// `(output, exit_code)` (spec §4.2 / §5.1). Pure, unit-testable helpers only; see
/// [`pty`] for details.
pub mod pty;

/// The `harness-sandbox-exec` wrapper wiring: both shell modalities run under a
/// Landlock sandbox built from the operator's shared [`PathPolicy`].
pub mod sandbox;
pub use sandbox::{shared_policy, SharedPathPolicy};

/// The persistent PTY session manager (spec §4.2): one long-lived `bash` per agent
/// session on a real pseudo-terminal via `rust-pty`, serving commands over the
/// [`pty`] sentinel protocol so `cd` and exports survive between calls. Unix only
/// (it distinguishes exit codes from terminating signals).
#[cfg(unix)]
pub mod pty_session;
pub mod vmnet;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_tools::{Tool, ToolError};
use harness_sandbox::PathPolicy;
use tokio::process::Command;

/// The registered name of the shell tool. Both one-shot and persistent modalities
/// are named `bash` in the spec; this instrument registers the one-shot one.
pub const BASH_TOOL_NAME: &str = "bash";

// --- Limits -----------------------------------------------------------------

/// Default command timeout (ms) when the caller does not supply one.
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Maximum command timeout (ms); larger requests are capped here.
const MAX_TIMEOUT_MS: u64 = 300_000;
/// Maximum bytes of stdout / stderr retained in memory per stream. Excess is
/// mirrored to a disk spill file rather than held in the model's context window.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// How long the output readers are given to finish **after** the command's deadline has passed and
/// the process group has been signalled. By then nothing is producing output any more, so this only
/// covers what is already sitting in the pipe buffer — it is what keeps a timed-out command's last
/// lines instead of discarding them with the abandoned readers.
const DRAIN_GRACE: Duration = Duration::from_millis(250);

// --- Output markers (spec §5) -----------------------------------------------

/// Header preceding the stderr body (spec §5.1).
const STDERR_HEADER: &str = "[stderr]";
/// Emitted verbatim when a command produces no stdout and no stderr.
const NO_OUTPUT: &str = "(no output)";

// --- Error taxonomy (spec §8) -----------------------------------------------

const E_INVALID_COMMAND: &str = "invalid command: expected a non-empty string";
const E_INVALID_DESCRIPTION: &str = "invalid description: expected a non-empty string";
const E_INVALID_TIMEOUT: &str = "invalid timeoutMs: expected a positive number";
const E_BACKGROUND_DISABLED: &str = "run_in_background is disabled for this deployment (enableRunInBackground: false)";
/// The spec's `NO_CONTROLLER`: no background task runtime is loaded, so a background
/// dispatch has nothing to hand the command to. It is spelled exactly as the job tools
/// spell it, so the model sees one message for one condition.
const E_BACKGROUND_UNAVAILABLE: &str = "background jobs unavailable: load background task runtime controller";
/// The turn was aborted before the job could be registered (spec §7).
const E_TOOL_ABORTED: &str = "tool call aborted";

// --- Managed environment sanitization (spec §7) -----------------------------

/// Ambient env-var name fragments that mark a variable as a host credential to
/// strip before spawning (spec §7.1). Matched case-insensitively as a substring.
const SECRET_FRAGMENTS: [&str; 8] =
    ["API", "TOKEN", "SECRET", "AUTH", "PASSWORD", "KEY", "CREDENTIAL", "PWD"];

/// The trusted system variables injected into every subprocess (spec §7.2).
fn reserved_system_env(session_id: &str, workspace_root: &str) -> Vec<(String, String)> {
    let system_home = std::env::var_os("HOME").map(|v| v.into_string().unwrap_or_default()).unwrap_or_default();
    vec![
        ("SYSTEM_SHELL".to_string(), "1".to_string()),
        ("SYSTEM_HOME".to_string(), system_home),
        ("SYSTEM_SESSION_ID".to_string(), session_id.to_string()),
        ("SYSTEM_WORKSPACE_ROOT".to_string(), workspace_root.to_string()),
    ]
}

/// True when `name` looks like a host credential (spec §7.1): its uppercase form
/// contains any [`SECRET_FRAGMENTS`] fragment.
pub fn is_secret_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_FRAGMENTS.iter().any(|frag| upper.contains(frag))
}

/// The package managers' caches, redirected into the workspace.
///
/// The set is the one an agent's `npm install`/`cargo build`/`pip install` reaches for:
/// `npm_config_cache`, `CARGO_HOME`, `PIP_CACHE_DIR`, and `XDG_CACHE_HOME`/`XDG_DATA_HOME` for
/// everything that follows the XDG convention (pnpm's store, yarn's cache, Go's build and module
/// caches). `HOME` itself is **not** moved: a workspace still reads the operator's `~/.gitconfig` and
/// `~/.ssh`, which is what makes `git` work; only what must be *written* is redirected.
fn package_cache_env(workspace_root: &str) -> Vec<(String, String)> {
    let cache = std::path::Path::new(workspace_root).join(".cache");
    let path = |part: &str| cache.join(part).to_string_lossy().into_owned();
    vec![
        ("XDG_CACHE_HOME".to_string(), cache.to_string_lossy().into_owned()),
        ("XDG_DATA_HOME".to_string(), path("data")),
        ("npm_config_cache".to_string(), path("npm")),
        ("CARGO_HOME".to_string(), path("cargo")),
        ("PIP_CACHE_DIR".to_string(), path("pip")),
        ("YARN_CACHE_FOLDER".to_string(), path("yarn")),
        ("GOCACHE".to_string(), path("go-build")),
        ("GOMODCACHE".to_string(), path("go/pkg/mod")),
    ]
}

/// Supplies the display of the harness's own virtual screen, when one is running.
///
/// A shell that inherits the harness's ambient `DISPLAY` (a terminal inside the
/// operator's desktop session, say) puts any window its command opens on the operator's
/// **real** screen — and worse, the model *reads* that value and passes it back explicitly
/// (`env DISPLAY=:1 gnome-calculator`), so the leak is not just a default but a value the agent
/// learns. The ambient value is therefore always removed (see [`is_operator_display_env`]) and the
/// session's own screen is injected instead; `None` means the session has no screen, and the
/// command then has no display at all.
pub type DisplayResolver = Arc<dyn Fn(&str) -> Option<DisplayInfo> + Send + Sync>;

/// The names [`is_external_askpass_env`] matches exactly; `VSCODE_GIT_*` is matched by prefix, because
/// the editor's plumbing grows a variable per thing it needs to pass its helper (`_NODE`, `_MAIN`,
/// `_EXTRA_ARGS`) and the IPC socket's own name is one more of them.
const EXTERNAL_ASKPASS_ENV: [&str; 3] = ["GIT_ASKPASS", "SSH_ASKPASS", "SSH_ASKPASS_REQUIRE"];

/// Environment variables that name a display belonging to the **operator**, not to a session.
///
/// `DISPLAY`/`XAUTHORITY`/`XAUTHLOCALHOSTNAME` are X11's, `WAYLAND_DISPLAY` is a Wayland
/// compositor's — and a toolkit picks Wayland whenever that one is set, which is how a
/// "sandboxed" command's window can land on the operator's desktop even though its `DISPLAY` was
/// the session's. None of them may be inherited: a command sees the session's screen or nothing.
pub fn is_operator_display_env(name: &str) -> bool {
    matches!(name, "DISPLAY" | "XAUTHORITY" | "XAUTHLOCALHOSTNAME" | "WAYLAND_DISPLAY" | "WAYLAND_SOCKET")
}

/// The environment variables that hand git's and ssh's **credential prompt to a helper outside the
/// sandbox**: an editor's askpass (`GIT_ASKPASS` and the `VSCODE_GIT_*` plumbing that names its own
/// IPC socket), or X11's (`SSH_ASKPASS`).
///
/// They are dropped for the same reason the ambient `SSH_AUTH_SOCK` is: the helper they name lives in
/// the operator's session, and the sandbox replaces the tree it lives in. VS Code's helper is a Node
/// program that connects to `$VSCODE_GIT_IPC_HANDLE` — a socket under `/run/user/<uid>`, which the
/// sandbox's fresh `/run` holds nothing of — so the helper dies with
/// `Error: connect ENOENT /run/user/1000/vscode-git-….sock` and git reports *"Missing or invalid
/// credentials"* **before it ever asks anyone anything**. Measured live: `git clone https://…` inside
/// the sandbox never reached a prompt, so `sshpass` — which exists to answer one on the terminal — had
/// nothing to answer, which is what "sshpass is having problem creating its tty" looked like.
///
/// Dropping them makes git and ssh ask **on the terminal**, which inside the sandbox is a pty the
/// command owns (the wrapper makes one per session, devpts and all): the prompt reaches `sshpass`,
/// `sshpass` writes the password it was given, and the attempt fails for the honest reason — a 401
/// from the host — instead of inside a helper that cannot exist here.
/// Whether a variable names the **operator's own** container socket, which a command must never see.
///
/// A shell that inherited the operator's `DOCKER_HOST` would point at a daemon outside the workspace —
/// and the sandbox hides the host's `/run` anyway, so the variable could only mislead. The harness sets
/// `DOCKER_HOST` itself, once, for a workspace that has the feature on.
pub fn is_operator_container_env(name: &str) -> bool {
    name.eq_ignore_ascii_case("DOCKER_HOST")
}


pub fn is_external_askpass_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    EXTERNAL_ASKPASS_ENV.contains(&upper.as_str()) || upper.starts_with("VSCODE_GIT_")
}

/// The container API's socket for a session, when its workspace has the feature switched on.
///
/// The deployment answers this from the workspace record (`containers: true`) and the runtime root; a
/// workspace with the feature off gets `None`, which means no socket bound into its commands' `/run` and
/// no `DOCKER_HOST` — "no socket, no door", rather than a convention someone has to remember.
pub type ContainerSocketResolver =
    std::sync::Arc<dyn Fn(&str) -> Option<harness_sandbox::exec::SocketGrant> + Send + Sync>;

/// Where a session's virtual screen is, and how to authenticate to it.
///
/// The screen is **per session** (each in its own namespaces, always `:0`), so a shell must be
/// told both halves: the display name and the session's `Xauthority` file — without the cookie
/// a client would be refused by the server it belongs to (and, on a host that serves `:0`
/// itself, the cookie is also what stops it attaching to the wrong screen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// The display name to inject, e.g. `:0`.
    pub display: String,
    /// The session's X authority file, when it has one.
    pub xauthority: Option<PathBuf>,
}

/// Build the sanitized, system-injected environment for a subprocess spawn.
///
/// Ambient credentials are dropped; the reserved `SYSTEM_*` variables (spec §7.2)
/// are always present. `session_id` / `workspace_root` come from the caller's
/// [`ToolContext`] at execution time. `display` (when the desktop view is running)
/// overrides any ambient `DISPLAY`, so a window a command opens lands on the screen the
/// browser is watching.
pub fn build_shell_env(
    session_id: &str,
    workspace_root: &str,
    display: Option<&DisplayInfo>,
    workspace_env: &[(String, String)],
) -> Vec<(String, String)> {
    build_shell_env_from(std::env::vars(), session_id, workspace_root, display, workspace_env)
}

/// Whether a workspace variable's name is one the sandbox decides for itself: the harness's
/// `SYSTEM_*` namespace, and the display.
///
/// The rule (and the refusal to *store* such a name) lives with the workspace record
/// (`harness_database::is_reserved_env_name`), and the resolver hands this function values that have
/// already been checked. It is repeated here as the last line of defence: a caller with a hand-written
/// list must not be able to take the session's screen or the harness's own reporting away from a
/// command, whatever the source of the list.
fn is_reserved_workspace_env(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "DISPLAY" | "XAUTHORITY" | "XAUTHLOCALHOSTNAME" | "WAYLAND_DISPLAY" | "WAYLAND_SOCKET"
    ) || name.to_ascii_uppercase().starts_with("SYSTEM_")
}

/// Set (or clear) `DOCKER_HOST` for a command.
///
/// The socket is bound into the command's **own** `/run` (the sandbox's `--bind-socket`), so the value
/// names the inside path: a `docker` command inside the sandbox finds the workspace's own container API
/// and nothing else. With no socket the variable is removed rather than left as it was — a workspace
/// whose switch is off has no door, and an inherited `DOCKER_HOST` would be a lie about one.
pub fn set_container_host(env: &mut Vec<(String, String)>, socket: Option<&harness_sandbox::exec::SocketGrant>) {
    env.retain(|(name, _)| !is_operator_container_env(name));
    if let Some(socket) = socket {
        env.push(("DOCKER_HOST".to_string(), format!("unix://{}", socket.inside)));
    }
}


/// [`build_shell_env`] over an explicit ambient environment, so the rule can be tested — here in the
/// unit tests, and from the integration suite that runs a real sandboxed command — without mutating
/// this process's environment (which every other test in the binary shares).
pub fn build_shell_env_from(
    ambient: impl IntoIterator<Item = (String, String)>,
    session_id: &str,
    workspace_root: &str,
    display: Option<&DisplayInfo>,
    workspace_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = ambient
        .into_iter()
        .filter(|(name, _)| !is_secret_env(name) && !is_operator_display_env(name) && !is_external_askpass_env(name)
                && !is_operator_container_env(name))
        .collect();
    /// Set one variable, **replacing** any value already there.
    ///
    /// An environment is a list of pairs and `getenv` answers the *first* match, so two entries with
    /// one name is not a tie the child can win: the ambient one would win over the harness's own. That
    /// is how a workspace's package cache silently stopped being the cache — the operator's own
    /// `CARGO_HOME` (every developer has one) sat *before* the computed `<workspace>/.cache/cargo`, and
    /// `cargo` read the operator's. The name belongs to the last writer, and the last writer is always
    /// the harness.
    fn set(env: &mut Vec<(String, String)>, name: &str, value: String) {
        env.retain(|(existing, _)| existing != name);
        env.push((name.to_string(), value));
    }
    for (name, value) in reserved_system_env(session_id, workspace_root) {
        set(&mut env, &name, value);
    }
    env.retain(|(name, _)| !is_operator_display_env(name) && !is_external_askpass_env(name));
    // The workspace's own variables, in the order the operator wrote them, **after** the sanitized
    // ambient environment (so a workspace's value wins over an inherited one) and **before** the
    // caches and the display below (so the harness's own computed values always win: a workspace
    // cannot point a package cache outside the one tree a command may write, nor a command at the
    // operator's screen). The values arrive already expanded — `${VAR}` is the harness process's own
    // variable, and that rule belongs to the workspace record — so this is only the precedence and the
    // last refusal of a reserved name.
    for (name, value) in workspace_env {
        if is_reserved_workspace_env(name) {
            continue;
        }
        set(&mut env, name, value.clone());
    }
    // **Package caches live in the workspace.** A command may write there and almost nowhere else, and
    // every package manager defaults to `$HOME`: `npm install` in a sandboxed command died with EACCES
    // on `/home/<operator>/.npm`, which npm reports as `sudo chown -R 0:0 ~/.npm` — advice nobody can
    // take inside a user namespace. Pointing the caches at the workspace is what makes "the workspace
    // can download its packages" true: the cache is the workspace's own, deleted with it, and counted
    // in its usage.
    for (name, value) in package_cache_env(workspace_root) {
        set(&mut env, &name, value);
    }
    if let Some(display) = display {
        // Exactly one DISPLAY and one XAUTHORITY, and they are the session's own. Nothing the
        // harness inherited can survive to this point: the operator's screen is not addressable
        // from a command, by default or by an explicit `DISPLAY=…` the model learned from `env`.
        set(&mut env, "DISPLAY", display.display.clone());
        if let Some(xauthority) = &display.xauthority {
            set(&mut env, "XAUTHORITY", xauthority.to_string_lossy().into_owned());
        }
    }
    env
}

/// The environment a **full-access** command runs with: the harness process's own environment,
/// verbatim (`specs/full-access-specs.md` §2.3).
///
/// Nothing here is a secret to be stripped, because there is no boundary left for a secret to cross:
/// `HOME`, `DISPLAY`, `SSH_AUTH_SOCK` and the operator's own variables are the *point* of the mode.
/// What is retained is what the harness itself reports and decides:
///
/// * the reserved `SYSTEM_*` variables, which are the harness's own reporting and which a workspace
///   may not shadow;
/// * the workspace's variables (`Workspace::env`), exactly as in the sandboxed path;
/// * `DOCKER_HOST`, which the harness sets (or clears) and an ambient value never supplies — a
///   workspace variable is the operator's decision, an inherited one is not.
pub fn build_full_access_env(
    session_id: &str,
    workspace_root: &str,
    workspace_env: &[(String, String)],
) -> Vec<(String, String)> {
    build_full_access_env_from(std::env::vars(), session_id, workspace_root, workspace_env)
}

/// [`build_full_access_env`] over an explicit ambient environment, so the rule can be tested without
/// mutating this process's environment (which every other test in the binary shares) — the same reason
/// [`build_shell_env_from`] exists beside [`build_shell_env`].
pub fn build_full_access_env_from(
    ambient: impl IntoIterator<Item = (String, String)>,
    session_id: &str,
    workspace_root: &str,
    workspace_env: &[(String, String)],
) -> Vec<(String, String)> {
    // `set` has the same meaning as in [`build_shell_env_from`]: the harness is the last writer, and
    // `getenv` answers the first match, so a name that appears twice is a name the child could read
    // wrong.
    fn set(env: &mut Vec<(String, String)>, name: &str, value: String) {
        env.retain(|(existing, _)| existing != name);
        env.push((name.to_string(), value));
    }
    let mut env: Vec<(String, String)> = ambient
        .into_iter()
        .filter(|(name, _)| !is_operator_container_env(name))
        .collect();
    for (name, value) in reserved_system_env(session_id, workspace_root) {
        set(&mut env, &name, value);
    }
    for (name, value) in workspace_env {
        if is_reserved_workspace_env(name) {
            continue;
        }
        set(&mut env, name, value.clone());
    }
    // The sandbox's own package-cache redirection is **not** applied: the operator's `CARGO_HOME` is
    // theirs again, which is the point of the mode. `DOCKER_HOST` is still the harness's to set, and a
    // full-access workspace has no socket, so the ambient value is simply gone.
    set_container_host(&mut env, None);
    env
}

// --- Output grammar (spec §5) -----------------------------------------------/// The raw outcome of running one subshell command, before formatting.
#[derive(Debug, Clone, Default)]
struct ShellRun {
    /// Captured stdout (capped in memory; full stream mirrored to disk on overflow).
    stdout: String,
    /// Captured stderr (capped in memory; full stream mirrored to disk on overflow).
    stderr: String,
    /// The process's exit code, if it exited cleanly. `None` when it was killed
    /// (timeout / abort) before reporting a code.
    exit_code: Option<i32>,
    /// The deadline in ms when the command was killed for exceeding it (spec §5.1);
    /// `None` when the process completed or was otherwise terminated. Drives the
    /// `[timed out after Nms]` marker.
    timeout_ms: Option<u64>,
    /// True when output overflowed the in-memory retention ceiling (spec §5.1).
    truncated: bool,
    /// Path to the disk spill file holding the full stream when `truncated`.
    spill_path: Option<String>,
}

impl ShellRun {
    /// Format the output envelope (spec §5) as the tool result text.
    fn render(&self) -> String {
        render_shell_result(&self.stdout, &self.stderr, self.exit_code, self.timeout_ms, self.truncated, self.spill_path.as_deref())
    }
}

/// Appended when a command's failure is one the *path policy* can account for.
///
/// Landlock answers a denied read with the kernel's `EACCES`, which the shell reports as
/// `Permission denied` — byte-for-byte the same as the file's own mode refusing the read. The
/// model (and whoever reads the transcript) cannot tell the two apart, so a deployment with a
/// path policy produces failures that look like broken host permissions: an operator blocks one
/// directory (or the agent writes outside its workspace), and the command fails with a message
/// that never mentions the policy that caused it. When that is what happened, say so and say
/// where to change it.
pub const POLICY_READ_HINT: &str = "[hint] `Permission denied` can be this deployment's path policy, not the file: the sandbox reads everywhere outside the workspace except the paths the operator blocked, and writes only inside the workspace — so a blocked path, or a write outside the workspace, is refused here. An operator can change that under Settings \u{25b8} Path restrictions.";

/// Whether `policy` could account for a `Permission denied` in a sandboxed command.
///
/// Any policy with a block or in allow-list mode can: a block removes a subtree (reads of it
/// and writes outside the workspace both fail as `Permission denied`), and allow-list mode
/// removes every outside read the base does not cover. An empty policy cannot — a denial then
/// really is the file's own mode.
fn policy_could_explain_a_denial(policy: &PathPolicy) -> bool {
    policy.allow_list_only || !policy.blocked.is_empty()
}

/// Report the kernel's Landlock ABI once per process.
///
/// A partial ABI is not a failure — the sandbox is still enforced for everything the kernel
/// knows — but it is the difference between a documented boundary and a silent hole, so it is
/// said out loud rather than left to be discovered (`specs/new-feature-fs-redirection.md` §7).
fn log_enforcement_once(isolate: bool) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        harness_log::info(
            "harness-bash-tools",
            format!(
                "sandbox: {}; process isolation {}",
                harness_sandbox::landlock::enforcement().summary(),
                if isolate {
                    "on (user/mount/PID namespaces, fresh /dev and /proc)"
                } else {
                    "off (asked for by the caller; a command on its workspace's network is \
                     isolated regardless, because the tap is configured inside the namespaces)"

                }
            ),
        );
    });
}

/// Report that a workspace's commands run **as the operator**, once per process.
///
/// The counterpart of [`log_enforcement_once`], and it exists for the same reason: the deployment's log
/// is where an operator finds out which mode a command ran in. It is a `warn` rather than an `info`
/// because an unconfined command is the thing this harness normally exists to prevent.
fn log_full_access_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        harness_log::warn(
            "harness-bash-tools",
            "full access: a workspace's commands run as the operator, with no wrapper, no Landlock and no namespaces              (specs/full-access-specs.md)",
        );
    });
}

/// Add [`POLICY_READ_HINT`] to a failed command's output when the policy could explain it.
fn with_policy_hint(rendered: String, policy: &PathPolicy, failed: bool) -> String {
    if !failed || !policy_could_explain_a_denial(policy) || !rendered.contains("Permission denied") {
        return rendered;
    }
    format!("{rendered}\n{POLICY_READ_HINT}")
}

/// Render the plain-text result envelope for one command run (spec §5).
///
/// Body = stdout (verbatim) optionally followed by the `[stderr]`-prefixed stderr
/// body; diagnostic markers appended last. Returns `(no output)` when both streams
/// are empty. The timeout marker uses `timeout_ms` (so it can name the deadline);
/// otherwise a non-zero clean exit emits `[exit code: N]`.
pub fn render_shell_result(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    timeout_ms: Option<u64>,
    truncated: bool,
    spill_path: Option<&str>,
) -> String {
    let mut body = String::new();
    if stdout.is_empty() && stderr.is_empty() {
        body.push_str(NO_OUTPUT);
    } else {
        body.push_str(stdout);
        if !stderr.is_empty() {
            if !stdout.is_empty() && !stdout.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(STDERR_HEADER);
            body.push('\n');
            body.push_str(stderr);
            if !stderr.ends_with('\n') {
                body.push('\n');
            }
        }
    }

    let mut markers: Vec<String> = Vec::new();
    if truncated {
        if let Some(path) = spill_path {
            markers.push(format!("[output truncated; full output: {path}]"));
        }
    }
    if let Some(ms) = timeout_ms {
        markers.push(format!("[timed out after {ms}ms]"));
    } else if let Some(code) = exit_code {
        if code != 0 {
            markers.push(format!("[exit code: {code}]"));
        }
    }

    if markers.is_empty() {
        return body;
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&markers.join("\n"));
    body
}

// --- Subshell execution -----------------------------------------------------

fn unique_suffix() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos}-{n}")
}

/// The spill directory for overflowing stream output. Honours `HARNESS_BASH_SPILL_DIR`
/// (project `temp/` on this machine) and otherwise falls back to the system temp dir.
fn spill_dir() -> PathBuf {
    std::env::var_os("HARNESS_BASH_SPILL_DIR").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::env::temp_dir())
}

/// Read one child stream until EOF, writing every byte to `spill` (full output) and
/// keeping only the first `cap` bytes in memory. Returns the in-memory cap.
/// Pump one of the command's output streams into `sink` (bounded) while mirroring the whole
/// stream to `spill`.
///
/// The bytes land in a **shared** buffer rather than being returned at the end, so a drain the
/// deadline cuts short still leaves the caller everything that arrived before it: what the command
/// itself printed survives even when a descendant has to be killed to end the wait.
async fn read_stream<S>(mut stream: S, mut spill: std::fs::File, cap: usize, sink: std::sync::Arc<std::sync::Mutex<Vec<u8>>>)
where
    S: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt as _;
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let _ = spill.write_all(&chunk[..n]);
                if let Ok(mut mem) = sink.lock() {
                    if mem.len() < cap {
                        let space = cap - mem.len();
                        mem.extend_from_slice(&chunk[..n.min(space)]);
                    }
                }
            }
            Err(_) => break,
        }
    }
    let _ = spill.flush();
}

/// Wait for both output readers, never polling a handle that has already completed.
///
/// A `tokio::task::JoinHandle` **panics when polled after its output has been taken**
/// (`JoinHandle polled after completion`). The drain below can be interrupted by the
/// deadline *between* one reader finishing and the other still running: the finished
/// handle was consumed by the `join!` the timeout cancelled, and polling it again in the
/// grace window panicked — an intermittent failure of
/// `timeout_kills_process_and_reports_marker`. The readers publish their bytes into a
/// shared buffer as they go, so a handle whose task has already finished has nothing left
/// to give and is simply left alone.
async fn drain_readers(read_out: &mut tokio::task::JoinHandle<()>, read_err: &mut tokio::task::JoinHandle<()>) {
    let out = async {
        if !read_out.is_finished() {
            let _ = read_out.await;
        }
    };
    let err = async {
        if !read_err.is_finished() {
            let _ = read_err.await;
        }
    };
    tokio::join!(out, err);
}

/// The spill file paths for the stdout / stderr of one command run.
struct SpillFiles {
    stdout: PathBuf,
    stderr: PathBuf,
}

fn spill_files() -> SpillFiles {
    let dir = spill_dir();
    let prefix = format!("harness-bash-spill-{}-", std::process::id());
    let tag = unique_suffix();
    SpillFiles { stdout: dir.join(format!("{prefix}out-{tag}")), stderr: dir.join(format!("{prefix}err-{tag}")) }
}

/// A command prepared for execution: the program to spawn — the sandbox wrapper, or `bash` itself
/// for a full-access workspace — with its argv and the environment it runs with.
///
/// Both modalities share this: the foreground path builds a `Command` from it, and the
/// background path turns it into a [`harness_jobs::JobSpec`], so a background job runs
/// under exactly the same ruleset and environment as a foreground one.
struct PreparedCommand {
    /// The wrapper binary, or `bash` when the workspace has full access.
    program: PathBuf,
    /// The wrapper's arguments, or `-c <command>` on the direct path.
    args: Vec<std::ffi::OsString>,
    /// The complete environment (nothing is inherited).
    env: Vec<(String, String)>,
    /// Whether output should be captured on pipes.
    command: String,
}

/// Wrap `command` in the sandbox and build its managed environment.
///
/// Fail-closed: an unavailable sandbox returns `Err`, so the caller refuses to run the
/// command rather than running it unsandboxed. The profile carries the process-side shape:
/// namespaces with a fresh `/dev`/`/proc`, and the session's redirected `/tmp` and
/// `/dev/shm` when it has them.
#[allow(clippy::too_many_arguments)]
fn prepare_subshell_with(
    command: &str,
    workdir: &Path,
    session_id: &str,
    policy: &PathPolicy,
    display: Option<&DisplayInfo>,
    profile: &crate::sandbox::SandboxProfile,
    workspace_env: &[(String, String)],
    full_access: bool,
) -> Result<PreparedCommand, ToolError> {
    // **Full access is the absence of the wrapper**, not a flag on it
    // (`specs/full-access-specs.md` §2.1, §7): there is no `SandboxProfile` meaning "no sandbox",
    // because such a profile is one somebody will pass by mistake. The program is `bash` itself and
    // the environment is the harness process's own, so nothing of the sandbox is on the path.
    if full_access {
        let env = build_full_access_env(session_id, &workdir.to_string_lossy(), workspace_env);
        return Ok(PreparedCommand {
            program: PathBuf::from("bash"),
            args: vec!["-c".into(), command.into()],
            env,
            command: command.to_string(),
        });
    }
    let (program, args) = crate::sandbox::wrap_command_with(profile, policy, workdir, "bash", &["-c", command])
        .map_err(|err| ToolError::new(BASH_TOOL_NAME, format!("sandbox unavailable, refusing to run the command: {err}")))?;
    // Sanitize + inject (spec §7): start clean so no ambient credential leaks, then
    // re-add non-secret ambient plus the reserved system variables.
    let mut env: Vec<(String, String)> = build_shell_env(session_id, &workdir.to_string_lossy(), display, workspace_env);
    // Ensure the subshell can resolve `bash` and friends even on a minimal PATH.
    if std::env::var_os("PATH").is_none() {
        env.push(("PATH".to_string(), "/usr/bin:/bin".to_string()));
    }
    Ok(PreparedCommand { program, args, env, command: command.to_string() })
}

impl PreparedCommand {
    /// The job spec for a background run: the same wrapper, the same environment, the
    /// same working directory — only the process management differs.
    fn into_job_spec(self, label: &str, workdir: &Path) -> harness_jobs::JobSpec {
        harness_jobs::JobSpec {
            kind: harness_jobs::BASH_JOB_KIND.to_string(),
            label: label.to_string(),
            command: self.command,
            program: self.program,
            args: self.args.into_iter().map(|arg| arg.to_string_lossy().into_owned()).collect(),
            cwd: workdir.to_path_buf(),
            env: self.env,
        }
    }
}

/// Kills a foreground command's whole process group when it is dropped.
///
/// The command is spawned in its own group (`process_group(0)`), and the sandbox wrapper
/// `exec`s the shell, so the group covers the shell and every child it started. Without
/// this, ending a tool call early would leave the command running: a future dropped by a
/// **Stop** (or by the execution guard's cancel race) detaches its `tokio::process::Child`
/// rather than killing it. Disarm it once the leader has been reaped, so a recycled pid is
/// never signalled.
struct KillGroupOnDrop(Option<i32>);

#[cfg(unix)]
impl KillGroupOnDrop {
    fn new(pgid: Option<i32>) -> Self {
        Self(pgid)
    }

    /// `SIGKILL` to the group (negative pid means "every process in the group").
    fn signal_group(&self) {
        if let Some(pgid) = self.0 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    /// The command is gone: never signal again.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        self.signal_group();
    }
}

/// Run `command` in a fresh `bash -c` subshell under a sanitized environment
/// (spec §4.1 / §7), capturing bounded stdout / stderr to a disk spill on overflow,
/// and reporting a non-zero exit, timeout, or signal as descriptive markers rather
/// than infrastructure errors (spec §5.1).
///
/// The command runs **under Landlock** via the `harness-sandbox-exec` wrapper: the
/// workspace is writable, the policy's read roots are readable, everything else is
/// denied. Fail-closed — an unavailable sandbox refuses to run the command.
///
/// `timeout` caps the wall-clock runtime; on expiry the whole process group is killed, and
/// so is the group if this future is dropped (a **Stop** mid-command).
#[cfg(test)]
async fn run_in_subshell(command: &str, workdir: &Path, timeout: Option<Duration>, session_id: &str, policy: &PathPolicy, display: Option<&DisplayInfo>) -> Result<ShellRun, ToolError> {
    run_in_subshell_with(
        command,
        workdir,
        timeout,
        session_id,
        policy,
        display,
        &crate::sandbox::SandboxProfile::default(),
        &[],
        // A command always joins its workspace's network: this helper is the tests' own, and every
        // deployment wires one (a command without one is refused).
        Some(test_network::for_tests()),
        false,
    )
    .await
}

/// The workspace network a test hands a command, so the invariant holds in the tests too: a real
/// `NetworkHub` behind a stub that records the attach/detach, and unique names per command.
#[cfg(test)]
pub(crate) mod test_network {
    use std::sync::{Arc, Mutex};

    /// One reserved peer on a real hub, recorded so a test can assert delivery.
    pub(crate) struct Recording {
        /// The hub the peers belong to.
        pub(crate) hub: Arc<harness_vm_network::engine::NetworkHub>,
        /// Peer ids attached, in order.
        pub(crate) attached: Mutex<Vec<String>>,
        /// Peer ids detached, in order.
        pub(crate) detached: Mutex<Vec<String>>,
    }

    impl Recording {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Recording {
                hub: harness_vm_network::engine::NetworkHub::new(
                    harness_vm_network::engine::NetworkSettings::default(),
                ),
                attached: Mutex::new(Vec::new()),
                detached: Mutex::new(Vec::new()),
            })
        }

        fn local(peer: &crate::vmnet::ReservedPeer) -> harness_vm_network::engine::LocalPeer {
            harness_vm_network::engine::LocalPeer {
                id: peer.id.clone(),
                ip: peer.ip,
                ip6: peer.ip6,
                mac: peer.mac,
                prefix: peer.prefix,
                gateway: peer.gateway,
            }
        }
    }

    impl crate::vmnet::VmNetwork for Recording {
        fn reserve(&self, _session_id: &str) -> Result<crate::vmnet::ReservedPeer, String> {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
            let name = format!("cmd-test-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let peer = self.hub.reserve_local_peer(&name)?;
            Ok(crate::vmnet::ReservedPeer {
                id: peer.id,
                ip: peer.ip,
                ip6: peer.ip6,
                mac: peer.mac,
                prefix: peer.prefix,
                gateway: peer.gateway,
                workspace: "ws-1".to_string(),
                name,
            })
        }

        fn attach(&self, peer: &crate::vmnet::ReservedPeer, tap: std::fs::File) -> Result<(), String> {
            self.attached.lock().expect("the record").push(peer.id.clone());
            self.hub
                .attach_local_peer(&Self::local(peer), &peer.workspace, &peer.name, harness_vm_network::conduit::Conduit::tap(tap))
                .map(|_| ())
        }

        fn detach(&self, peer: &crate::vmnet::ReservedPeer) {
            self.detached.lock().expect("the record").push(peer.id.clone());
            self.hub.detach_local_peer(&Self::local(peer));
        }
    }

    /// A fresh recording network, as `Box<dyn VmNetwork>`-free `Arc`.
    pub(crate) fn for_tests() -> Arc<Recording> {
        Recording::new()
    }
}

/// A command's place on the machines' network, alive for exactly as long as the command (`§4.11`).
///
/// The address is reserved *before* the wrapper runs (the wrapper has to configure the tap with it),
/// the tap comes back over the report socket once the wrapper has made it, and the guard gives the
/// address up when the command ends — however it ends, including a deadline kill or an aborted call.
struct VmNetGuard {
    peer: crate::vmnet::ReservedPeer,
    network: std::sync::Arc<dyn crate::vmnet::VmNetwork>,
    /// The harness's end of the report socket, until the tap arrives on it.
    report: Option<std::os::unix::net::UnixStream>,
    /// The **wrapper's** end, kept only until the spawn has inherited it. Dropping it at the right
    /// moment is what makes a wrapper that refuses look like end-of-file instead of a call that waits
    /// forever on a socket this process is itself holding open.
    inherited: Option<std::os::unix::net::UnixStream>,
}

impl VmNetGuard {
    /// Write the resolver the namespace needs and put the tap in the profile, for a reserved address.
    fn start(
        network: std::sync::Arc<dyn crate::vmnet::VmNetwork>,
        peer: crate::vmnet::ReservedPeer,
        workdir: &Path,
        profile: &mut crate::sandbox::SandboxProfile,
    ) -> Result<VmNetGuard, ToolError> {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(|err| {
            ToolError::new(BASH_TOOL_NAME, format!("cannot prepare the command's network: {err}"))
        })?;
        use std::os::fd::AsRawFd as _;
        crate::vmnet::clear_cloexec(theirs.as_raw_fd()).map_err(|err| ToolError::new(BASH_TOOL_NAME, err))?;
        // The namespace has no route to the host's resolvers, and the relay answers `vm-<name>`: the
        // file is written where the command can read it (its own workspace) and bound over
        // `/etc/resolv.conf` by the wrapper.
        let resolv = write_vm_resolver(workdir, peer.gateway);
        let tap = peer.tap(theirs.as_raw_fd(), resolv);
        *profile = profile.clone().with_vm_tap(tap);
        Ok(VmNetGuard { peer, network, report: Some(ours), inherited: Some(theirs) })
    }

    /// The line the tool's answer carries for a peer that **outlives the call**: where it is, by
    /// address and by name, and what it is not.
    ///
    /// `127.0.0.1` is the one thing another call cannot use: every command, container and machine has
    /// its own network namespace (a machine its own kernel), so loopback is that peer alone. The
    /// workspace's network is the subnet they share, and this is the address on it.
    fn peer_note(&self) -> String {
        format!(
            "\nthis shell is on the workspace network at {ip} (`{name}`): the other shells, containers and machines of \
             this workspace reach a service it starts at {ip}:<port>, and `127.0.0.1` is this shell alone",
            ip = self.peer.ip,
            name = self.peer.name,
        )
    }

    /// Take the tap the wrapper sent: the harness is this command's relay from here on.
    fn hand_over(&mut self) -> Result<(), ToolError> {
        // The wrapper has the descriptor now, so this process's copy of that end goes: without this,
        // a wrapper that dies before sending would leave the socket open on this side and `recv_fd`
        // would wait for a frame that is never coming.
        self.inherited = None;
        let Some(report) = self.report.take() else { return Ok(()) };
        // The wrapper creates the tap before it forks the command, so this waits milliseconds — and if
        // the wrapper refuses (no `/dev/net/tun`, no `ip`), it exits instead of sending and the socket
        // reports end-of-file rather than blocking forever.
        let (fd, _report) = crate::vmnet::recv_fd(&report).map_err(|err| {
            ToolError::new(BASH_TOOL_NAME, format!("the command's network never arrived: {err}"))
        })?;
        // `recv_fd` hands the descriptor over **owned**, so it needs no `unsafe` here: the `File` holds
        // it and closes it when the peer detaches.
        let tap = std::fs::File::from(fd);
        self.network.attach(&self.peer, tap).map_err(|err| ToolError::new(BASH_TOOL_NAME, err))
    }
}

impl Drop for VmNetGuard {
    fn drop(&mut self) {
        // The command is over (or never started): the address goes back, and with it the peer entry.
        self.network.detach(&self.peer);
    }
}

/// Write the resolver a command's namespace uses: the relay's own address, which answers `vm-<name>`
/// and forwards every other query (`§4.11`). `None` means DNS by name is unavailable — the addresses
/// still work — rather than a file the command could not read.
fn write_vm_resolver(workdir: &Path, gateway: std::net::Ipv4Addr) -> Option<PathBuf> {
    let directory = workdir.join(".harness");
    std::fs::create_dir_all(&directory).ok()?;
    // The wrapper is handed this path and mounts it *inside* the command's namespace, where the
    // process's working directory is the workspace: a relative path would name two different files.
    let directory = std::fs::canonicalize(&directory).ok()?;
    let path = directory.join("vm-resolv.conf");
    std::fs::write(&path, format!("nameserver {gateway}\n")).ok()?;
    Some(path)
}

/// [`run_in_subshell`] with the process-side profile.
#[allow(clippy::too_many_arguments)]
async fn run_in_subshell_with(
    command: &str,
    workdir: &Path,
    timeout: Option<Duration>,
    session_id: &str,
    policy: &PathPolicy,
    display: Option<&DisplayInfo>,
    profile: &crate::sandbox::SandboxProfile,
    workspace_env: &[(String, String)],
    vm_network: Option<std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
    full_access: bool,
) -> Result<ShellRun, ToolError> {
    let mut profile = profile.clone();
    // **A full-access command is on the host's network** (`§2.2`): no tap, no lease, no relay, and no
    // refusal for a deployment that wired no workspace network — the reason that network exists is the
    // sandbox this workspace does not have. This, and the wrapper, is the whole of the difference.
    let mut vm_net: Option<VmNetGuard> = None;
    if full_access {
        log_full_access_once();
    } else {
        // **The workspace's network, always** (`§4.11`): the address is reserved now, the profile
        // carries the tap, and `hand_over` gives the harness its end once the wrapper has made the
        // interface. There is no fallback: a command that cannot join its workspace's network does not
        // run, because running it on the host's network would put an element of the workspace silently
        // outside it — able to reach the operator's machine and unable to reach its own peers.
        let network = vm_network.ok_or_else(|| {
            ToolError::new(
                BASH_TOOL_NAME,
                "this deployment wired no workspace network, so a command cannot join it; a shell is refused rather than run \
                 outside the network of its workspace",
            )
        })?;
        let peer = network
            .reserve(session_id)
            .map_err(|err| ToolError::new(BASH_TOOL_NAME, err))?;
        vm_net = Some(VmNetGuard::start(network, peer, workdir, &mut profile)?);
    }
    let prepared = prepare_subshell_with(command, workdir, session_id, policy, display, &profile, workspace_env, full_access)?;
    // Pipes must be explicit: `tokio::process::Command` inherits stdout/stderr by
    // default, so capture both explicitly for bounding + spilling. (The
    // `stdout`/`stderr`/`arg` builders return `&mut Self`, so bind the command first
    // and mutate it rather than chaining into a dropped temporary.)
    let mut cmd = Command::new(&prepared.program);
    cmd.args(&prepared.args).current_dir(workdir);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.env_clear();
    for (k, v) in &prepared.env {
        cmd.env(k, v);
    }
    // Its own process group, so the whole tree can be signalled at once: the sandbox
    // wrapper `exec`s the shell, and everything the shell starts inherits the group.
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return Err(ToolError::new(BASH_TOOL_NAME, format!("failed to spawn bash: {err}"))),
    };
    // A tool call can end without its command finishing: **Stop** aborts the tool's task,
    // and the deadline path kills deliberately. Dropping a `tokio::process::Child` does
    // neither — it detaches, leaving the command and its children running — so the group
    // is killed when this guard drops, whichever path gets us out of here.
    let mut group = KillGroupOnDrop::new(child.id().map(|pid| pid as i32));
    // The wrapper has made the tap by now (it does so before forking the command), so the relay is in
    // place before the command's first packet can leave. A failure kills the tree on the way out: a
    // command that believed it was on the machines' network while nothing relayed it would be worse
    // than one that never started.
    if let Some(guard) = vm_net.as_mut() {
        if let Err(err) = guard.hand_over() {
            // The wrapper's own sentence is the useful one ("no /dev/net/tun", "cannot create the
            // tap"), and it went to the stderr this command captured: read it before returning, or the
            // operator gets a sentence about a socket instead of about their host.
            let mut said = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                use tokio::io::AsyncReadExt as _;
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text).await;
                said = text;
            }
            let said = said.trim();
            return Err(if said.is_empty() {
                err
            } else {
                ToolError::new(BASH_TOOL_NAME, format!("{}\n{said}", err.message))
            });
        }
    }

    let spill = spill_files();
    let stdout_spill = std::fs::File::create(&spill.stdout).unwrap_or_else(|_| std::fs::OpenOptions::new().create(true).append(true).open(&spill.stdout).expect("spill out"));
    let stderr_spill = std::fs::File::create(&spill.stderr).unwrap_or_else(|_| std::fs::OpenOptions::new().create(true).append(true).open(&spill.stderr).expect("spill err"));
    let out_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let err_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut read_out = tokio::spawn(read_stream(child.stdout.take().expect("stdout"), stdout_spill, MAX_OUTPUT_BYTES, std::sync::Arc::clone(&out_buf)));
    let mut read_err = tokio::spawn(read_stream(child.stderr.take().expect("stderr"), stderr_spill, MAX_OUTPUT_BYTES, std::sync::Arc::clone(&err_buf)));

    // Race the process finishing against the optional deadline (spec §5.1).
    let started = std::time::Instant::now();
    let requested_ms = timeout.map(|d| d.as_millis() as u64);
    let mut exit_code = None;
    let mut timed_out = false;
    let leader_expired = match timeout {
        Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
            Ok(Ok(status)) => {
                exit_code = status.code();
                false
            }
            Ok(Err(_)) => false,
            Err(_) => true,
        },
        None => {
            exit_code = child.wait().await.ok().and_then(|s| s.code());
            false
        }
    };
    if leader_expired {
        // Deadline exceeded: kill the whole group and reap the leader.
        timed_out = true;
        group.signal_group();
        let _ = child.wait().await;
    }

    // Drain the output **under the same deadline**. A command's descendants inherit the captured
    // stdout/stderr, so a `sleep 300 &` — or a `nohup`ed service — the *leader* leaves behind holds
    // the write end of the pipe open. Waiting for EOF there would ignore `timeoutMs` and park the
    // tool call until that descendant happened to exit: the deadline has to cover the drain, not
    // only the leader. When the budget runs out, kill what still holds the pipes and keep what
    // arrived. (A process meant to outlive the call must leave the group — `setsid` — or be started
    // as a background job; `KillGroupOnDrop` has always killed this group when the call ends early.)
    let drained = match timeout {
        Some(limit) => {
            let deadline = tokio::time::Instant::from_std(started + limit);
            let finished = tokio::time::timeout_at(deadline, async {
                drain_readers(&mut read_out, &mut read_err).await;
            })
            .await
            .is_ok();
            if finished {
                true
            } else {
                // The deadline is up and something still holds the pipes. Kill it, then give the
                // readers a short grace to take what is already buffered — this is not a second
                // deadline, it only covers bytes written before the kill.
                group.signal_group();
                if tokio::time::timeout(DRAIN_GRACE, async {
                    drain_readers(&mut read_out, &mut read_err).await;
                })
                .await
                .is_err()
                {
                    read_out.abort();
                    read_err.abort();
                }
                false
            }
        }
        None => {
            drain_readers(&mut read_out, &mut read_err).await;
            true
        }
    };
    if !drained {
        timed_out = true;
    }
    // The command is gone (exited or killed): disarm, so a recycled pid is never signalled.
    group.disarm();

    let out_bytes = out_buf.lock().map(|bytes| bytes.clone()).unwrap_or_default();
    let err_bytes = err_buf.lock().map(|bytes| bytes.clone()).unwrap_or_default();

    let stdout = String::from_utf8_lossy(&out_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    let truncated = out_bytes.len() == MAX_OUTPUT_BYTES || err_bytes.len() == MAX_OUTPUT_BYTES;
    let spill_path = if truncated { Some(spill.stdout.to_string_lossy().into_owned()) } else { None };

    Ok(ShellRun { stdout, stderr, exit_code, timeout_ms: if timed_out { requested_ms } else { None }, truncated, spill_path })
}

// --- Argument parsing -------------------------------------------------------

fn str_arg<'a>(args: &'a serde_json::Value, tool: &str, key: &str) -> Result<&'a str, ToolError> {
    args.get(key).and_then(|v| v.as_str()).ok_or_else(|| ToolError::new(tool, format!("missing required string argument \"{key}\"")))
}

/// Resolve the effective command timeout (ms) from the args, validating positivity
/// (spec §8: `INVALID_TIMEOUT`). `None` means the caller supplied none → default.
fn resolve_timeout_ms(args: &serde_json::Value) -> Result<Option<u64>, ToolError> {
    match args.get("timeoutMs") {
        None => Ok(None),
        Some(value) => {
            let n = value.as_f64().ok_or_else(|| ToolError::new(BASH_TOOL_NAME, E_INVALID_TIMEOUT))?;
            if !n.is_finite() || n < 0.0 {
                return Err(ToolError::new(BASH_TOOL_NAME, E_INVALID_TIMEOUT));
            }
            Ok(Some(n as u64))
        }
    }
}

// --- Tool -------------------------------------------------------------------

/// The base directory for a shell tool call: the session's **workspace root**, which the
/// harness sets from the workspace's `path` (created through the workspace API). There is
/// no process-global root — a session without a workspace is an error.
fn workspace_base(ctx: &harness_tools::ToolContext, tool: &str) -> Result<PathBuf, ToolError> {
    ctx.caller
        .workspace_root
        .clone()
        .ok_or_else(|| ToolError::new(tool, "no workspace is configured for this session; create a workspace through the API"))
}

/// Shared, cheaply-clonable runtime the one-shot `bash` tool captures.
#[derive(Clone)]
pub struct BashRuntime {
    /// Whether background dispatch is permitted by this deployment (spec §8:
    /// `BACKGROUND_DISABLED` when false).
    allow_background: bool,
    /// Optional background job controller: a background dispatch resolves the caller's
    /// session registry through it and hands over a [`harness_jobs::JobSpec`]
    /// (spec §4.1). `None` means no job runtime is loaded (`NO_CONTROLLER`).
    jobs: Option<harness_jobs::JobRegistryResolver>,
    /// The operator's live path policy: every command runs under a Landlock sandbox
    /// built from it. Shared so the settings API can replace it at runtime.
    policy: SharedPathPolicy,
    /// Where the harness's virtual screen is, when there is one (see [`DisplayResolver`]).
    display: Option<DisplayResolver>,
    /// The session's private `/tmp` and `/dev/shm`, when its virtual screen gave it any
    /// (see [`SessionRuntimeResolver`]). Without them a command runs isolated but with the
    /// host's `/tmp`, which is the pre-isolation behaviour.
    session_runtime: Option<SessionRuntimeResolver>,
    /// The workspace network this deployment wired (`§4.11`). Every command joins it; without one the
    /// runtime refuses to run a command rather than run it outside its workspace's network.
    vm_network: Option<std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
    /// The GPU classes each session's commands may see (see [`GpuClassesResolver`]). Without
    /// one, no command gets a GPU — which is also every workspace's default.
    gpu_classes: Option<GpuClassesResolver>,
    /// The container API's socket per session, when the workspace has the feature on
    /// (`specs/feature-sandboxed-containers.md` §6.1). Without a resolver a command gets no socket and
    /// no `DOCKER_HOST`, which is every workspace's default.
    container_socket: Option<ContainerSocketResolver>,
    /// The workspace's own environment variables, when the caller installed a resolver.
    workspace_env: Option<WorkspaceEnvResolver>,
    /// Which sessions' workspaces run **as the operator**, with no sandbox at all (see
    /// [`FullAccessResolver`]). Without a resolver nothing has full access, which is every deployment
    /// that has not opted a workspace in.
    full_access: Option<FullAccessResolver>,
    /// Whether commands run in their own namespaces with a fresh `/dev` and `/proc`.
    ///
    /// Always on for a command: the tap of its workspace's network is configured *inside* the
    /// namespaces, so the wrapper pushes `--isolate` with `--unshare-net` whether this says so or
    /// not. The field is per runtime so a test can ask for the other side and see that it changes
    /// nothing about the network; no deployment asks for it.
    isolate: bool,
}

/// The per-session directories the sandbox binds into `/tmp` and `/dev/shm`.
///
/// They belong to the session's **screen runtime**: created when its screen starts, removed when it
/// stops, so a session's temporary area exists exactly as long as its virtual screen does
/// (`specs/new-feature-fs-redirection.md` §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRuntime {
    /// Bound at `/tmp` inside the sandbox.
    pub tmp: PathBuf,
    /// Bound at `/dev/shm` inside the sandbox.
    pub shm: PathBuf,
}

/// Resolves a session's redirected directories, or `None` when it has no virtual screen up.
pub type SessionRuntimeResolver = Arc<dyn Fn(&str) -> Option<SessionRuntime> + Send + Sync>;

/// Resolves the GPU device classes a session's commands may see: its workspace's switch, capped by
/// the deployment's ceiling ([`harness_sandbox::gpu`]).
///
/// An empty list — the answer for a workspace that has not switched GPU access on, and the answer
/// from a deployment started with `--gpu-classes none` — means the command's private `/dev` has no
/// GPU node at all. There is no default resolver: a runtime that was never given one grants nothing.
pub type GpuClassesResolver = Arc<dyn Fn(&str) -> Vec<harness_sandbox::gpu::GpuClass> + Send + Sync>;

/// Resolves whether a session's workspace runs **as the operator**, with no sandbox at all
/// (`specs/full-access-specs.md`).
///
/// `true` means the command is spawned **directly**, with the harness process's own environment: full
/// access is the *absence* of the wrapper, the workspace network and the sanitized environment
/// (`§2.1`). `false` — and no resolver at all — is the sandboxed harness, byte for byte.
pub type FullAccessResolver = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The **environment variables a workspace hands its commands**, resolved from the session
/// (`specs/…`: the workspace settings' Environment tab).
///
/// The values arrive as the operator wrote them — `${VAR}` standing for a variable of the *harness
/// process* — and are expanded by [`build_shell_env`], which is the one place that knows both the
/// workspace's list and the environment the harness itself was started with. A caller that installs
/// no resolver gets none, which is what every non-workspace caller (a test, a probe) wants.
pub type WorkspaceEnvResolver = Arc<dyn Fn(&str) -> Vec<(String, String)> + Send + Sync>;

/// A session directory as the sandbox profile must carry it: absolute.
///
/// The wrapper resolves every path it is handed from **its own** working directory (the session's
/// workspace), so a relative path would name a different place to it than to us — and a path that
/// does not exist there is a refusal, not a fallback. `std::path::absolute` joins a relative path to
/// our current directory and collapses `.`/`..`; a path it cannot resolve is left as it is rather
/// than silently dropped.
fn absolute_dir(dir: &Path) -> PathBuf {
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf())
}

impl BashRuntime {
    /// Build a runtime. The background job controller is injected by `harness-core`. The
    /// path policy starts empty (read everywhere, write the workspace); the app replaces
    /// it with [`BashRuntime::with_policy`].
    pub fn new(allow_background: bool, jobs: Option<harness_jobs::JobRegistryResolver>) -> Self {
        Self {
            allow_background,
            jobs,
            policy: shared_policy(PathPolicy::new()),
            display: None,
            session_runtime: None,
            gpu_classes: None,
            container_socket: None,
            workspace_env: None,
            full_access: None,
            vm_network: None,
            isolate: true,
        }
    }

    /// Hand a session's commands the container API's socket, when its workspace has the feature on.
    ///
    /// The resolver is the deployment's: it knows the workspace's `containers` switch and the runtime
    /// root, and answers `None` for a workspace that has not opted in.
    pub fn with_container_socket(mut self, resolve: ContainerSocketResolver) -> Self {
        self.container_socket = Some(resolve);
        self
    }

    /// The socket a session's commands are given, if any.
    fn container_socket(&self, session_id: &str) -> Option<harness_sandbox::exec::SocketGrant> {
        self.container_socket.as_ref().and_then(|resolve| resolve(session_id))
    }


    /// Wire the workspace's network (`§4.11`): every command joins it, and a runtime with none
    /// refuses to run a command at all rather than run it outside the network of its workspace.
    pub fn with_vm_network(mut self, network: std::sync::Arc<dyn crate::vmnet::VmNetwork>) -> Self {
        self.vm_network = Some(network);
        self
    }

    /// Pin the process-side isolation for this runtime (tests, and a deployment that needs
    /// to run without namespaces on a host that refuses them).
    pub fn with_isolation(mut self, isolate: bool) -> Self {
        self.isolate = isolate;
        self
    }

    /// Inject the session-runtime resolver: the sandbox then binds the session's own `/tmp`
    /// and `/dev/shm`, which is what makes a per-session `DISPLAY=:0` reachable.
    /// Inject the GPU resolver: the device classes a session's workspace has been granted, capped
    /// by the deployment's ceiling. Without it, no command sees a GPU.
    pub fn with_gpu_classes(mut self, resolver: GpuClassesResolver) -> Self {
        self.gpu_classes = Some(resolver);
        self
    }

    /// Inject the resolver that answers a session's **workspace variables**
    /// ([`WorkspaceEnvResolver`]): every command of that workspace then runs with them.
    pub fn with_workspace_env(mut self, resolver: WorkspaceEnvResolver) -> Self {
        self.workspace_env = Some(resolver);
        self
    }

    /// Inject the resolver that answers whether a session's workspace runs **as the operator**
    /// ([`FullAccessResolver`]): every command, job and shell of that workspace is then spawned
    /// directly, with the harness's own environment (`specs/full-access-specs.md` §2.1).
    pub fn with_full_access(mut self, resolver: FullAccessResolver) -> Self {
        self.full_access = Some(resolver);
        self
    }

    /// Whether one session's workspace has full access, right now. No resolver means no.
    fn full_access(&self, session_id: &str) -> bool {
        self.full_access.as_ref().map(|resolve| resolve(session_id)).unwrap_or(false)
    }

    /// This session's workspace variables, resolved right now.
    fn workspace_env(&self, session_id: &str) -> Vec<(String, String)> {
        let mut env = self.workspace_env.as_ref().map(|resolve| resolve(session_id)).unwrap_or_default();
        // `DOCKER_HOST` is set (or cleared) by the harness alone: a workspace variable cannot point a
        // command at a container socket the workspace does not have, and an operator's ambient
        // `DOCKER_HOST` never reaches a command at all (`is_operator_container_env`).
        set_container_host(&mut env, self.container_socket(session_id).as_ref());
        env
    }

    pub fn with_session_runtime(mut self, resolver: SessionRuntimeResolver) -> Self {
        self.session_runtime = Some(resolver);
        self
    }

    /// Inject the display resolver: the shell then runs its commands with `DISPLAY` set to
    /// the harness's virtual screen (an app a command starts appears in the browser's
    /// desktop view). Without it, nothing is injected.
    pub fn with_display(mut self, display: DisplayResolver) -> Self {
        self.display = Some(display);
        self
    }

    /// The display to inject for one session right now, if its screen is up.
    fn display_value(&self, session_id: &str) -> Option<DisplayInfo> {
        self.display.as_ref().and_then(|resolve| resolve(session_id))
    }

    /// The process-side sandbox shape for one call: namespaces unless the deployment turned
    /// them off, plus the session's redirected directories when its screen is up.
    fn sandbox_profile(&self, session_id: &str) -> crate::sandbox::SandboxProfile {
        if !self.isolate {
            return crate::sandbox::SandboxProfile::default();
        }
        let runtime = self.session_runtime.as_ref().and_then(|resolve| resolve(session_id));
        crate::sandbox::SandboxProfile {
            isolate: true,
            // The home is covered with an empty, read-only one unless the deployment asks for the real
            // one: the wrapper binds back the programs and the grants the command needs, and nothing
            // personal (`--empty-home`, `harness_sandbox::home`).
            // The policy's own answer and the deployment's switch, together: a policy that closed the
            // homes (`private_homes`, on by default) has the sandbox hide them; the switch can only
            // narrow this, never widen it.
            empty_home: crate::sandbox::empty_home_enabled() && crate::sandbox::policy_snapshot(&self.policy).private_homes,
            tmp: runtime.as_ref().map(|dirs| absolute_dir(&dirs.tmp)),
            shm: runtime.as_ref().map(|dirs| absolute_dir(&dirs.shm)),
            // The network namespace comes with the **tap** (`with_vm_tap` sets `unshare_net`): every
            // command is a peer of its workspace's network, so there is no separate switch for it.
            unshare_net: false,
            // The machines' network is added **per call**, where the hub is: an address has to be
            // reserved before the tap exists, and `with_vm_tap` is what asks for the namespace
            // (`§4.11`). Every caller gets one — the one-shot command, the background job, the
            // persistent shell — and a caller that could not reserve is refused rather than run on
            // the host's network.
            write_roots: Vec::new(),
            // A command reads what the policy grants it and nothing else: no caller's grants here.
            read_roots: Vec::new(),
            // The container API, when this session's workspace has it on: the socket the harness serves
            // is bound into the command's own `/run` at the path `DOCKER_HOST` names.
            bind_sockets: self.container_socket(session_id).into_iter().collect(),
            vm_tap: None,
            // …and the display guard is what keeps every `connect()` to an
            // X display socket on the session's own screen (`X11_DISPLAY_GUARD`): a display name
            // resolves inside the command's own filesystem, never on the host's.
            guard_display: true,
            gpu_classes: self
                .gpu_classes
                .as_ref()
                .map(|resolve| resolve(session_id))
                .unwrap_or_default(),
            // A shell's devices are the fixed set the wrapper always binds; GPU nodes come from the
            // classes above. Named device grants and inherited descriptors are the VM manager's
            // business, not a command's.
            devices: Vec::new(),
            pass_fds: Vec::new(),
        }
    }

    /// Inject the operator's shared path policy (the global settings handle).
    pub fn with_policy(mut self, policy: SharedPathPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The policy the **sandbox** runs under: the operator's policy plus the harness's own
    /// withholdings.
    ///
    /// Today that means the operator's X credentials. A command must authenticate to the *session's*
    /// server with the session's cookie; the operator's `~/.Xauthority` (and whatever `XAUTHORITY`
    /// names) is readable under a read-everywhere policy, and with it a command that names the
    /// operator's display — a `DISPLAY=:1` baked into a script, or one a model copied out of an
    /// environment — can authenticate to the real desktop over the abstract socket, which no mount
    /// can shadow. Withholding the file is what makes that attempt fail instead.
    ///
    /// The file tools keep the operator's own policy: this is about what a *sandboxed process* may
    /// read, not about what the agent may look at.
    fn sandbox_policy(&self) -> PathPolicy {
        with_operator_credentials_withheld(self.path_policy())
    }

    /// The policy in force (cloned, so no lock guard is held across an await).
    fn path_policy(&self) -> PathPolicy {
        self.policy.read().expect("path policy lock poisoned").clone()
    }
}

/// The rule behind both runtimes' `sandbox_policy`: the operator's policy, plus the files a
/// sandboxed process may not read (today, the operator's X credentials).
fn with_operator_credentials_withheld(policy: PathPolicy) -> PathPolicy {
    with_credentials_withheld(policy, &operator_x_credentials())
}

/// [`with_operator_credentials_withheld`] with the paths handed in, so the rule is testable without
/// touching this process's environment.
fn with_credentials_withheld(mut policy: PathPolicy, paths: &[PathBuf]) -> PathPolicy {
    for path in paths {
        if !policy.blocked.contains(path) {
            policy.blocked.push(path.clone());
        }
    }
    policy
}

/// The X credentials belonging to the **operator**, which no sandboxed command may read.
///
/// `XAUTHORITY` when the harness inherited one, and the default `~/.Xauthority` beside it. Only
/// absolute paths: a relative one would be resolved against the workspace and block the wrong file.
fn operator_x_credentials() -> Vec<PathBuf> {
    operator_x_credentials_from(std::env::var_os("XAUTHORITY"), std::env::var_os("HOME"))
}

/// The paths [`operator_x_credentials`] names, from the two environment values it reads.
fn operator_x_credentials_from(xauthority: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = xauthority {
        paths.push(PathBuf::from(explicit));
    }
    if let Some(home) = home {
        paths.push(PathBuf::from(home).join(".Xauthority"));
    }
    paths.retain(|path| path.is_absolute());
    paths.dedup();
    paths
}

/// The `bash` tool. Executes a single command in a fresh `bash -c` subshell and
/// returns its bounded stdout / stderr plus descriptive status markers (spec §4.1 /
/// §5). Captures a [`BashRuntime`] once; every handler clones it.
pub fn bash_tool(runtime: BashRuntime) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["command", "description"],
        "properties": {
            "command": { "type": "string", "description": "The bash command to execute." },
            "description": { "type": "string", "description": "Clear, concise description of what this command does in active voice, 5-10 words (shown in the UI)." },
            "timeoutMs": { "type": "number", "description": "Timeout in milliseconds for foreground execution. The executor applies its configured default and cap, and kills the command on expiry. Ignored when run_in_background is true." },
            "workdir": { "type": "string", "description": "Working directory for this command. Defaults to the session workspace; a relative path is resolved against it." },
            "run_in_background": { "type": "boolean", "description": "Run in the background and return a job id immediately, together with the address this shell holds on the workspace network (`10.177.0.x`, and a name like `cmd-1a2b3c4d`): another shell, container or machine of this workspace reaches a service it starts at that address, so bind `0.0.0.0` and hand the address on. `127.0.0.1` is this shell alone — every peer has its own network namespace. No timeout applies; the job continues until it completes or is stopped with job_kill. Read its output with job_output, inspect all jobs with job_list. Start a graphical program this way: a window belongs to the process that opened it, so one opened by a foreground command dies with that command's sandbox." }
        }
    });
    let description = "Execute a bash command (bash -c) and return its stdout/stderr. Pass workdir instead of using cd. \
         Set run_in_background: true for long-running commands: the call returns a job id immediately; read its output with \
         job_output, inspect all jobs with job_list, and stop it with job_kill. Do not poll a background job in a loop and do \
         not sleep waiting for it — you are told when it finishes."
        .to_string();
    Tool::builder(BASH_TOOL_NAME, Some(description), parameters)
        .short_system_prompt(
            "use the shell only for what the other tools cannot do (builds, tests, git, pipes); it runs \
             sandboxed and its output is bounded. Each shell is a **peer of its workspace's network** \
             (`10.177.0.0/16`): it has its own address and name there, and `127.0.0.1` is that shell alone \
             — so a server another call or a container must reach is bound to `0.0.0.0` and its address \
             comes from the run's answer (a background job) or `ip -4 addr show tap0`. A window belongs to \
             the process that opened it, and a foreground command's sandbox dies with the command — so \
             start a graphical program with run_in_background: true, or its window disappears the moment \
             the command returns.",
        )
        .options(harness_tools::ToolOptions { parallel: true, ..Default::default() })
        .handler(Arc::new(move |ctx, args| {
            let runtime = runtime.clone();
            Box::pin(async move { run_bash(ctx, args, runtime).await })
        }))
}

/// Register the one-shot shell family (`bash`).
pub fn bash_tools(runtime: BashRuntime) -> Vec<Tool> {
    vec![bash_tool(runtime)]
}

/// The registered name of the persistent (`bash` PTY) tool. The spec names both the
/// one-shot and persistent modalities `bash`, but the tool registry rejects duplicate
/// names, so the persistent modality is registered under a distinct name (spec §4.2).
#[cfg(unix)]
pub const PERSISTENT_BASH_TOOL_NAME: &str = "bash_persistent";

/// Shared, cheaply-clonable runtime for the persistent `bash` tool (spec §4.2). Owns one
/// long-lived [`pty_session::PtySession`] per agent session (`CallerContext::session_id`)
/// so `cd` and exported variables survive between calls. Each session sits behind its own
/// async mutex, so commands serialize *per session* while different sessions run
/// concurrently.
#[cfg(unix)]
#[derive(Clone)]
pub struct PtyRuntime {
    /// One persistent shell per agent session id.
    sessions: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<pty_session::PtySession>>>>>,
    /// The operator's live path policy, applied when each shell (re)spawns.
    policy: SharedPathPolicy,
    /// Where the harness's virtual screen is, when there is one (see [`DisplayResolver`]).
    display: Option<DisplayResolver>,
    /// The session's private `/tmp` and `/dev/shm`, when its virtual screen gave it any
    /// (see [`SessionRuntimeResolver`]). Without them a command runs isolated but with the
    /// host's `/tmp`, which is the pre-isolation behaviour.
    session_runtime: Option<SessionRuntimeResolver>,
    /// The GPU classes each session's commands may see (see [`GpuClassesResolver`]). Without
    /// one, no command gets a GPU — which is also every workspace's default.
    gpu_classes: Option<GpuClassesResolver>,
    /// The workspace's own environment variables, when the caller installed a resolver
    /// (see [`WorkspaceEnvResolver`]).
    workspace_env: Option<WorkspaceEnvResolver>,
    /// Which sessions' workspaces run **as the operator** (see [`FullAccessResolver`]).
    full_access: Option<FullAccessResolver>,
    /// Whether a shell spawns in its own namespaces (see [`BashRuntime::with_isolation`]).
    isolate: bool,
    /// The workspace network each shell joins (`specs/qemu-vms-specs.md` §4.11). A persistent shell
    /// is an element of its workspace like any other, so it holds an address for as long as it
    /// lives; without a network wired the deployment refuses to open one.
    vm_network: Option<std::sync::Arc<dyn crate::vmnet::VmNetwork>>,
}

#[cfg(unix)]
impl PtyRuntime {
    /// Build a runtime. Each session's working directory comes from that session's
    /// workspace (its `path`, set through the workspace API). The path policy starts
    /// empty; the app replaces it with [`PtyRuntime::with_policy`].
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            policy: shared_policy(PathPolicy::new()),
            display: None,
            session_runtime: None,
            gpu_classes: None,
            workspace_env: None,
            full_access: None,
            isolate: true,
            vm_network: None,
        }
    }

    /// Inject the resolver that answers whether a session's workspace runs **as the operator**
    /// (see [`BashRuntime::with_full_access`]): the persistent shell of such a workspace is spawned
    /// directly, with the harness's own environment, like every other modality.
    pub fn with_full_access(mut self, resolver: FullAccessResolver) -> Self {
        self.full_access = Some(resolver);
        self
    }

    /// Whether one session's workspace has full access, right now. No resolver means no.
    fn full_access(&self, session_id: &str) -> bool {
        self.full_access.as_ref().map(|resolve| resolve(session_id)).unwrap_or(false)
    }

    /// Pin the process-side isolation for this runtime (see [`BashRuntime::with_isolation`]).
    pub fn with_isolation(mut self, isolate: bool) -> Self {
        self.isolate = isolate;
        self
    }

    /// Wire the workspace network each persistent shell joins (see
    /// [`BashRuntime::with_vm_network`]): the shell holds an address for its whole life, and the
    /// model is told where it is on the first command after a spawn or a reset.
    pub fn with_vm_network(mut self, network: std::sync::Arc<dyn crate::vmnet::VmNetwork>) -> Self {
        self.vm_network = Some(network);
        self
    }

    /// Inject the session-runtime resolver: the sandbox then binds the session's own `/tmp`
    /// and `/dev/shm`, which is what makes a per-session `DISPLAY=:0` reachable.
    /// Inject the GPU resolver: the device classes a session's workspace has been granted, capped
    /// by the deployment's ceiling. Without it, no command sees a GPU.
    pub fn with_gpu_classes(mut self, resolver: GpuClassesResolver) -> Self {
        self.gpu_classes = Some(resolver);
        self
    }

    /// Inject the resolver that answers a session's workspace variables
    /// (see [`PtyRuntime::with_display`]): a shell spawned for that session runs with them.
    pub fn with_workspace_env(mut self, resolver: WorkspaceEnvResolver) -> Self {
        self.workspace_env = Some(resolver);
        self
    }

    /// This session's workspace variables, resolved right now.
    pub fn workspace_env(&self, session_id: &str) -> Vec<(String, String)> {
        self.workspace_env.as_ref().map(|resolve| resolve(session_id)).unwrap_or_default()
    }

    pub fn with_session_runtime(mut self, resolver: SessionRuntimeResolver) -> Self {
        self.session_runtime = Some(resolver);
        self
    }

    /// Inject the display resolver, so a shell spawns with `DISPLAY` pointing at the
    /// harness's virtual screen (see [`BashRuntime::with_display`]). A shell that is
    /// already open keeps the display it was spawned with.
    pub fn with_display(mut self, display: DisplayResolver) -> Self {
        self.display = Some(display);
        self
    }

    /// Inject the operator's shared path policy (the global settings handle).
    pub fn with_policy(mut self, policy: SharedPathPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The process-side sandbox shape for one session's shell: the same namespaces and the
    /// same redirected directories the one-shot commands get.
    fn sandbox_profile(&self, session_id: &str) -> crate::sandbox::SandboxProfile {
        if !self.isolate {
            return crate::sandbox::SandboxProfile::default();
        }
        let runtime = self.session_runtime.as_ref().and_then(|resolve| resolve(session_id));
        crate::sandbox::SandboxProfile {
            isolate: true,
            // The home is covered with an empty, read-only one unless the deployment asks for the real
            // one: the wrapper binds back the programs and the grants the command needs, and nothing
            // personal (`--empty-home`, `harness_sandbox::home`).
            // The policy's own answer and the deployment's switch, together: a policy that closed the
            // homes (`private_homes`, on by default) has the sandbox hide them; the switch can only
            // narrow this, never widen it.
            empty_home: crate::sandbox::empty_home_enabled() && crate::sandbox::policy_snapshot(&self.policy).private_homes,
            tmp: runtime.as_ref().map(|dirs| absolute_dir(&dirs.tmp)),
            shm: runtime.as_ref().map(|dirs| absolute_dir(&dirs.shm)),
            // The network namespace comes with the **tap** (`with_vm_tap` sets `unshare_net`): every
            // command is a peer of its workspace's network, so there is no separate switch for it.
            unshare_net: false,
            // The machines' network is added **per call**, where the hub is: an address has to be
            // reserved before the tap exists, and `with_vm_tap` is what asks for the namespace
            // (`§4.11`). Every caller gets one — the one-shot command, the background job, the
            // persistent shell — and a caller that could not reserve is refused rather than run on
            // the host's network.
            write_roots: Vec::new(),
            // A command reads what the policy grants it and nothing else: no caller's grants here.
            read_roots: Vec::new(),
            bind_sockets: Vec::new(),
            vm_tap: None,
            // …and the display guard is what keeps every `connect()` to an
            // X display socket on the session's own screen (`X11_DISPLAY_GUARD`): a display name
            // resolves inside the command's own filesystem, never on the host's.
            guard_display: true,
            gpu_classes: self
                .gpu_classes
                .as_ref()
                .map(|resolve| resolve(session_id))
                .unwrap_or_default(),
            // A shell's devices are the fixed set the wrapper always binds; GPU nodes come from the
            // classes above. Named device grants and inherited descriptors are the VM manager's
            // business, not a command's.
            devices: Vec::new(),
            pass_fds: Vec::new(),
        }
    }

    /// The policy the sandbox runs under: see [`with_operator_credentials_withheld`].
    fn sandbox_policy(&self) -> PathPolicy {
        with_operator_credentials_withheld(self.path_policy())
    }

    /// The policy in force (cloned, so no lock guard is held across an await).
    fn path_policy(&self) -> PathPolicy {
        self.policy.read().expect("path policy lock poisoned").clone()
    }

    /// Resolve (or lazily open) the persistent session for `session_id`, opening a fresh
    /// shell in `workdir` (the session's workspace root). The map lock is held only for
    /// the lookup/insert, never across a command.
    async fn session(&self, session_id: &str, workdir: &std::path::Path) -> Result<Arc<tokio::sync::Mutex<pty_session::PtySession>>, String> {
        if let Some(handle) = self.sessions.lock().expect("pty session map").get(session_id).cloned() {
            return Ok(handle);
        }
        let policy = self.sandbox_policy();
        let display = self.display.as_ref().and_then(|resolve| resolve(session_id));
        let full_access = self.full_access(session_id);
        let profile = self.sandbox_profile(session_id);
        if full_access {
            log_full_access_once();
        } else {
            log_enforcement_once(profile.isolate);
        }
        let workspace_env = self.workspace_env(session_id);
        // A shell is an element of its workspace, so it joins the workspace network like every
        // command does. No network wired means no shell, not a shell on the host's network: there is
        // one mode, and running outside it is exactly what the mode exists to prevent. A full-access
        // workspace is that mode's own exception (`specs/full-access-specs.md` §2.2), not a fallback.
        let network = if full_access {
            None
        } else {
            Some(self.vm_network.clone().ok_or_else(|| {
                "this deployment wired no workspace network, so a shell is refused rather than run outside the network of its \
                 workspace"
                    .to_string()
            })?)
        };
        let session = pty_session::PtySession::open_with_profile(
            workdir,
            session_id,
            &policy,
            display,
            profile,
            workspace_env,
            network,
            full_access,
        )
        .await?;
        let mut map = self.sessions.lock().expect("pty session map");
        Ok(map.entry(session_id.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(session))).clone())
    }
}

/// The persistent `bash` tool (spec §4.2): run a command in a long-lived shell so `cd`
/// and exported variables persist between calls. Captures a [`PtyRuntime`] once.
#[cfg(unix)]
pub fn persistent_bash_tool(runtime: PtyRuntime) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["command"],
        "properties": {
            "command": { "type": "string", "description": "The bash command to run. Relative path is preferred in the command." }
        }
    });
    Tool::builder(
        PERSISTENT_BASH_TOOL_NAME,
        Some("Execute a bash command in a persistent shell; the working directory and exported variables survive between calls.".to_string()),
        parameters,
    )
    .short_system_prompt("use this shell instead of `bash` when the working directory or exported variables must survive between calls.")
    .options(harness_tools::ToolOptions { parallel: true, ..Default::default() })
    .handler(Arc::new(move |ctx, args| {
        let runtime = runtime.clone();
        Box::pin(async move { run_persistent_bash(ctx, args, runtime).await })
    }))
}

/// The persistent shell tool family (one tool: `bash_persistent`).
#[cfg(unix)]
pub fn persistent_bash_tools(runtime: PtyRuntime) -> Vec<Tool> {
    vec![persistent_bash_tool(runtime)]
}

/// The persistent `bash` handler (spec §4.2): resolve this agent's session, then run the
/// command, serialized against other commands in the same session.
#[cfg(unix)]
async fn run_persistent_bash(ctx: harness_tools::ToolContext, args: serde_json::Value, runtime: PtyRuntime) -> harness_tools::ToolResult {
    let command = str_arg(&args, PERSISTENT_BASH_TOOL_NAME, "command")?.to_string();
    if command.trim().is_empty() {
        return Err(ToolError::new(PERSISTENT_BASH_TOOL_NAME, E_INVALID_COMMAND));
    }
    if ctx.is_cancelled() {
        harness_log::warn("harness-bash-tools", "persistent bash command cancelled");
        return Err(ToolError::cancelled(&ctx.tool_name));
    }
    let workdir = workspace_base(&ctx, PERSISTENT_BASH_TOOL_NAME)?;
    let session_id = ctx.caller.session_id.clone().unwrap_or_default();
    let handle = runtime.session(&session_id, &workdir).await.map_err(|err| ToolError::new(PERSISTENT_BASH_TOOL_NAME, err))?;
    let policy = runtime.sandbox_policy();
    let mut session = handle.lock().await;
    let outcome = session.exec_command(&command).await;
    // A permission failure is only worth explaining when the command actually failed: a
    // `[shell exited…]`/I/O outcome is a failure too, and every other variant is not.
    let failed = match &outcome {
        pty_session::ExecOutcome::Completed { exit_code, .. } => *exit_code != 0,
        pty_session::ExecOutcome::TimedOut { .. } => false,
        pty_session::ExecOutcome::ShellDied { .. } | pty_session::ExecOutcome::Io(_) => true,
    };
    let mut rendered = outcome.render();
    drop(outcome);
    // A fresh shell (the first command, or the first after a reset) is on the workspace network at a
    // new address, and the model is the one who has to hand that address on: say it once, where it
    // belongs — with the command's result.
    if let Some(note) = session.take_network_note() {
        rendered.push_str(&note);
    }
    Ok(with_policy_hint(rendered, &policy, failed))
}

/// The `bash` tool handler: validates arguments, dispatches background or foreground,
/// and formats the result envelope (spec §4.1 / §5 / §8).
async fn run_bash(ctx: harness_tools::ToolContext, args: serde_json::Value, runtime: BashRuntime) -> harness_tools::ToolResult {
    let command = str_arg(&args, BASH_TOOL_NAME, "command")?.to_string();
    if command.trim().is_empty() {
        return Err(ToolError::new(BASH_TOOL_NAME, E_INVALID_COMMAND));
    }
    // One-shot requires a human-facing description (spec §4.1).
    match args.get("description").and_then(|v| v.as_str()) {
        Some(desc) if !desc.trim().is_empty() => {}
        _ => return Err(ToolError::new(BASH_TOOL_NAME, E_INVALID_DESCRIPTION)),
    }

    let timeout_ms = resolve_timeout_ms(&args)?;

    // The working directory is the session's workspace root (set through the API).
    let base = workspace_base(&ctx, BASH_TOOL_NAME)?;
    let workdir = match args.get("workdir").and_then(|v| v.as_str()) {
        Some(dir) if !dir.trim().is_empty() => base.join(dir),
        _ => base.clone(),
    };
    let session_id = ctx.caller.session_id.as_deref().unwrap_or_default();
    // Snapshot the live path policy (never hold the lock across an await). The sandbox's copy also
    // withholds the operator's X credentials (`sandbox_policy`).
    let policy = runtime.sandbox_policy();
    // …and the harness's virtual screen, if it is up: any window this command opens belongs
    // there, not on whatever display the harness itself was started from.
    let display = runtime.display_value(&session_id);

    if args.get("run_in_background").and_then(|v| v.as_bool()).unwrap_or(false) {
        // Background dispatch hands the *already sandboxed* command to the session's job
        // registry (spec §4.1): the same wrapper, the same environment, but the process
        // runs in its own group under the registry's lifecycle instead of this turn's.
        if !runtime.allow_background {
            return Err(ToolError::new(BASH_TOOL_NAME, E_BACKGROUND_DISABLED));
        }
        let resolver = match runtime.jobs.clone() {
            Some(resolver) => resolver,
            None => return Err(ToolError::new(BASH_TOOL_NAME, E_BACKGROUND_UNAVAILABLE)),
        };
        if ctx.is_cancelled() {
            return Err(ToolError::new(BASH_TOOL_NAME, E_TOOL_ABORTED));
        }
        let registry = resolver(session_id)
            .ok_or_else(|| ToolError::new(BASH_TOOL_NAME, E_BACKGROUND_UNAVAILABLE))?;
        let label = args.get("description").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        // **A background command joins the workspace's network, exactly as a foreground one does.**
        // It used to keep the host's network — a caller with no tap — which is why a service started in
        // one call could not be reached from another call in the same workspace at all: the foreground
        // call was a peer of `10.177.0.0/16` and this one was not. The address is reserved before the
        // wrapper runs (it configures the tap with it), the tap comes back over the report socket, and
        // the guard gives the address back when the **job** ends, not when this call returns.
        let full_access = runtime.full_access(session_id);
        let mut profile = runtime.sandbox_profile(session_id);
        // **The same rule as the foreground path**, from the same read of the switch (`§2.10`): a
        // background job is the same process tree under different management, so a full-access job is
        // spawned directly with the ambient environment and joins no workspace network. It must not be a
        // second implementation — that is the mistake the background-job network fix already made once.
        let mut network_guard: Option<VmNetGuard> = if full_access {
            None
        } else {
            // No fallback here either: a background job is an element of the workspace like any other,
            // so a network it cannot join is a refusal, not a job that runs outside it.
            let network = runtime.vm_network.clone().ok_or_else(|| {
                ToolError::new(
                    BASH_TOOL_NAME,
                    "this deployment wired no workspace network, so a command cannot join it; a shell is refused rather than run \
                     outside the network of its workspace",
                )
            })?;
            let peer = network
                .reserve(session_id)
                .map_err(|err| ToolError::new(BASH_TOOL_NAME, err))?;
            Some(VmNetGuard::start(network, peer, &workdir, &mut profile)?)
        };
        // Build the spec first: a sandbox that cannot be applied must refuse the command
        // *before* a job exists (fail-closed, exactly like the foreground path).
        let workspace_env = runtime.workspace_env(session_id);
        let spec = prepare_subshell_with(
            &command,
            &workdir,
            session_id,
            &policy,
            display.as_ref(),
            &profile,
            &workspace_env,
            full_access,
        )?
        .into_job_spec(&label, &workdir);
        let job_id = match registry.start(spec) {
            Ok(job_id) => job_id,
            Err(err) => {
                // The command never ran; report it with the spec's status marker rather
                // than pretending a job exists. The guard's drop gives the address back.
                return Err(ToolError::new(BASH_TOOL_NAME, harness_jobs::StatusMarker::spawn_failed(err).to_string()));
            }
        };
        let mut note = String::new();
        if let Some(mut guard) = network_guard.take() {
            // The wrapper inherited the report socket and has made the tap: taking it here is what
            // attaches this peer to the relay (and to the workspace's other peers).
            match guard.hand_over() {
                Ok(()) => {
                    note = guard.peer_note();
                    // The peer must live as long as the **job**, which outlives this call: hold the
                    // guard until the job settles, then give the address back.
                    let registry = std::sync::Arc::clone(&registry);
                    let id = job_id.clone();
                    tokio::spawn(async move {
                        if let Some(job) = registry.get(&id) {
                            loop {
                                let status = job.wait_terminal(Duration::from_secs(600)).await;
                                if status.is_terminal() {
                                    break;
                                }
                            }
                        }
                        drop(guard);
                    });
                }
                Err(err) => {
                    // The job is running either way; say what the network did rather than failing a
                    // call that already started something.
                    harness_log::warn(
                        "harness-bash-tools",
                        format!("background job {job_id} is running without the workspace network: {err}"),
                    );
                    note = format!(
                        "\n[note] this job is running without the workspace's network ({err}), so its services are reachable only from inside it"
                    );
                }
            }
        }
        return Ok(format!("started background job {job_id}{note}"));
    }

    if ctx.is_cancelled() {
        harness_log::warn("harness-bash-tools", "bash command cancelled");
        return Err(ToolError::cancelled(&ctx.tool_name));
    }

    // Apply the configured default and cap to the effective timeout.
    let requested = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS).max(1);
    let duration = Duration::from_millis(requested);

    let full_access = runtime.full_access(&session_id);
    let profile = runtime.sandbox_profile(&session_id);
    log_enforcement_once(profile.isolate);
    // The machines' network, when the deployment wired one **and** the environment asked for it: a
    // command of a session then joins the machines of that session's workspace (`§4.11`).
    // Every command joins its workspace's network; the runner refuses a deployment that wired none
    // rather than running a shell outside the network of its own workspace. A full-access workspace is
    // the documented exception, and the one the runner itself makes (`§2.2`).
    let vm_network = runtime.vm_network.clone();
    let workspace_env = runtime.workspace_env(&session_id);
    match run_in_subshell_with(
        &command,
        &workdir,
        Some(duration),
        &session_id,
        &policy,
        display.as_ref(),
        &profile,
        &workspace_env,
        vm_network,
        full_access,
    )
    .await
    {
        Ok(run) => {
            let failed = run.exit_code != Some(0);
            // No machines-network hint any more: there is no host-network mode to explain away — a
            // command that cannot join its workspace's network does not run at all.
            Ok(with_policy_hint(run.render(), &policy, failed))
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_tools::CallerContext;

    /// The runtime every test that **runs** a command uses: a workspace network is wired because a
    /// command that cannot join one is refused (there is no host-network fallback) — the invariant the
    /// deployment has, not a test convenience.
    fn runtime_root() -> BashRuntime {
        let network = test_network::for_tests();
        BashRuntime::new(true, None).with_vm_network(network)
    }

    /// A workspace for a test that does not care where it runs — a real directory of its own, never
    /// `.`. A command joins its workspace's network, and joining writes
    /// `<workspace>/.harness/vm-resolv.conf`: with `.` every one of these tests would drop a stray
    /// `.harness/` beside `Cargo.toml` (and two of them share the one directory). `target/tmp` is
    /// what `target/` holds for scratch that is never committed.
    fn scratch_workspace(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("target/tmp/bash-tools-tests")
            .join(name);
        std::fs::create_dir_all(&dir).expect("a scratch workspace");
        dir
    }

    // --- The policy hint ----------------------------------------------------

    #[test]
    fn a_permission_failure_the_path_policy_could_explain_is_annotated() {
        // Landlock's denial and the file's own mode both surface as `Permission denied`; when the
        // deployment has a policy that can deny (a block, or allow-list mode), say so — otherwise
        // the model reports a host permission problem for something this harness caused.
        let restricted = PathPolicy { blocked: vec![PathBuf::from("/secret")], allow_read: vec![], allow_list_only: false , ..Default::default() };
        let unrestricted = PathPolicy::new();
        let denied = "ls: cannot open directory '/secret': Permission denied\n[exit code: 2]".to_string();
        assert!(with_policy_hint(denied.clone(), &restricted, true).contains(POLICY_READ_HINT));
        // Not when the policy is empty (the denial really is the file's own mode)…
        assert_eq!(with_policy_hint(denied.clone(), &unrestricted, true), denied);
        // …not when the command succeeded…
        assert_eq!(with_policy_hint(denied.clone(), &restricted, false), denied);
        // …and not for a failure the policy cannot account for.
        let other = "bash: nope: command not found\n[exit code: 127]".to_string();
        assert_eq!(with_policy_hint(other.clone(), &restricted, true), other);
    }

    // --- Full access (specs/full-access-specs.md) ---------------------------

    /// The argv a full-access command is spawned with, and the argv a sandboxed one is — the pair that
    /// makes "full access is the absence of the wrapper" a fact the gate checks rather than a promise
    /// (`specs/full-access-specs.md` §2.1, §3, §8).
    #[test]
    fn full_access_spawns_the_program_directly_where_the_sandbox_wraps_it() {
        let dir = scratch_workspace("full-access-argv");
        let policy = PathPolicy::new();
        let profile = crate::sandbox::SandboxProfile::default();

        let sandboxed = prepare_subshell_with("echo hi", &dir, "sess-1", &policy, None, &profile, &[], false)
            .expect("the wrapper is built");
        assert!(
            sandboxed.program.to_string_lossy().contains("harness-sandbox-exec"),
            "the sandboxed path spawns the wrapper: {:?}",
            sandboxed.program
        );
        assert!(
            sandboxed.args.iter().any(|arg| arg.to_string_lossy() == "bash"),
            "and the program after `--`: {:?}",
            sandboxed.args
        );

        let direct = prepare_subshell_with("echo hi", &dir, "sess-1", &policy, None, &profile, &[], true)
            .expect("there is no sandbox to be unavailable");
        assert_eq!(direct.program, PathBuf::from("bash"), "bash itself, not the wrapper");
        assert_eq!(
            direct.args,
            vec![std::ffi::OsString::from("-c"), std::ffi::OsString::from("echo hi")],
            "and `-c <command>` with nothing in front of it"
        );

        // The background modality is the **same** prepared command turned into a job spec (that is the
        // point of preparing it once): a second implementation is the regression this pins.
        let spec = direct.into_job_spec("job", &dir);
        assert_eq!(spec.program, PathBuf::from("bash"));
        assert_eq!(spec.args, vec!["-c".to_string(), "echo hi".to_string()]);
    }

    /// The environment rule of `§2.3`: the operator's own environment, minus the one variable the
    /// harness always decides, plus the harness's reporting and the workspace's variables.
    #[test]
    fn full_access_keeps_the_operators_environment_where_the_sandbox_strips_it() {
        let ambient = vec![
            ("HARNESS_TEST_TOKEN".to_string(), "operator-secret".to_string()),
            ("DISPLAY".to_string(), ":1".to_string()),
            ("DOCKER_HOST".to_string(), "unix:///run/user/1000/docker.sock".to_string()),
            ("PATH".to_string(), "/operator/bin".to_string()),
        ];
        // The sandbox's copy drops the credential, the operator's screen and their docker socket.
        let sandboxed = build_shell_env_from(ambient.clone(), "sess-1", "/ws", None, &[]);
        for gone in ["HARNESS_TEST_TOKEN", "DISPLAY", "DOCKER_HOST"] {
            assert!(
                sandboxed.iter().all(|(name, _)| name != gone),
                "'{gone}' must not reach a sandboxed command"
            );
        }

        // Full access hands them over — that is what "runs as you" means — and still says who is who.
        let workspace = vec![("MY_PROJECT".to_string(), "proj".to_string())];
        let full = build_full_access_env_from(ambient, "sess-1", "/ws", &workspace);
        let value = |name: &str| full.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("HARNESS_TEST_TOKEN").as_deref(), Some("operator-secret"));
        assert_eq!(value("DISPLAY").as_deref(), Some(":1"), "the operator's own desktop");
        assert_eq!(value("PATH").as_deref(), Some("/operator/bin"));
        assert_eq!(value("MY_PROJECT").as_deref(), Some("proj"), "the workspace's variables still apply");
        assert_eq!(value("SYSTEM_SESSION_ID").as_deref(), Some("sess-1"), "the harness still reports");
        assert_eq!(value("SYSTEM_WORKSPACE_ROOT").as_deref(), Some("/ws"));
        assert_eq!(
            value("DOCKER_HOST"),
            None,
            "and DOCKER_HOST is the harness's to set: a full-access workspace has no socket"
        );
    }

    /// The workspace's own variables cannot take the harness's reporting away, in either mode.
    #[test]
    fn a_workspace_cannot_shadow_the_system_variables_in_a_full_access_command() {
        let workspace = vec![
            ("SYSTEM_SESSION_ID".to_string(), "not-the-session".to_string()),
            ("DISPLAY".to_string(), ":9".to_string()),
        ];
        let full = build_full_access_env_from(Vec::new(), "sess-1", "/ws", &workspace);
        let value = |name: &str| full.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("SYSTEM_SESSION_ID").as_deref(), Some("sess-1"));
        assert_eq!(value("DISPLAY"), None, "a workspace cannot aim a command at a screen");
    }

    /// The switch is a property of the **workspace**, resolved per session, and a runtime without a
    /// resolver has nothing with full access.
    #[test]
    fn the_runtime_resolves_full_access_per_session() {
        let runtime = BashRuntime::new(true, None).with_full_access(Arc::new(|session_id| session_id == "full"));
        assert!(runtime.full_access("full"));
        assert!(!runtime.full_access("other"), "a session of another workspace keeps its sandbox");
        assert!(!BashRuntime::new(true, None).full_access("full"), "no resolver means no full access");
    }

    /// A full-access command runs with **no workspace network wired at all** and in the harness's own
    /// PID namespace (`§2.2`, `§2.9`) — the live half of the rule, where the sandboxed path refuses
    /// for the lack of a network.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_access_command_needs_no_workspace_network_and_shares_the_harness_pid_namespace() {
        let dir = scratch_workspace("full-access-live");
        let profile = crate::sandbox::SandboxProfile::default();
        let run = run_in_subshell_with(
            "readlink /proc/self/ns/pid",
            &dir,
            Some(Duration::from_secs(30)),
            "sess-full",
            &PathPolicy::new(),
            None,
            &profile,
            &[],
            // No network: a full-access command is on the host's, and a deployment that wired none is
            // not a reason to refuse it.
            None,
            true,
        )
        .await
        .expect("a full-access command runs with no workspace network");
        assert_eq!(run.exit_code, Some(0), "{:?}", run);
        let ours = std::fs::read_link("/proc/self/ns/pid").expect("our own pid namespace");
        assert_eq!(
            run.stdout.trim(),
            ours.to_string_lossy(),
            "the command is in this process's PID namespace, not one of its own"
        );
    }

    /// The third modality: the persistent shell takes the same branch, or a second path would quietly
    /// keep the sandbox (`§2.10`).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_access_persistent_shell_is_unwrapped_too() {
        let dir = scratch_workspace("full-access-pty");
        let mut shell = pty_session::PtySession::open_with_profile(
            &dir,
            "sess-full",
            &PathPolicy::new(),
            None,
            crate::sandbox::SandboxProfile::default(),
            Vec::new(),
            None,
            true,
        )
        .await
        .expect("a full-access shell opens with no workspace network");
        let output = shell.exec_command("readlink /proc/self/ns/pid").await.render();
        let ours = std::fs::read_link("/proc/self/ns/pid").expect("our own pid namespace");
        assert!(output.contains(&ours.to_string_lossy().to_string()), "{output}");
        shell.close();
    }

    // --- The machines' network (spec §4.11) ---------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_run_through_the_runtime_joins_the_machines_network_and_gives_its_address_back() {
        // The switch and the wrapper need a host that can make the namespaces; where it cannot, the
        // wrapper refuses and the tool says so, which this test accepts as the honest outcome.
        // `CARGO_TARGET_TMPDIR` is only set for integration tests, so a unit test picks the **workspace
        // root's** `target/tmp` (never `/tmp`, which the harness's own environment wipes, and never a
        // `target/` of its own beside the crate, which is not ignored and would be committed).
        let workdir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("target/tmp/runtime-vm-network");
        // The wrapper is handed this as the command's workspace and checks it as a directory: a
        // relative path would depend on which process resolved it (production always passes an
        // absolute workspace path).
        std::fs::create_dir_all(&workdir).expect("a workspace");
        let workdir = std::fs::canonicalize(&workdir).expect("an absolute workspace");
        std::fs::create_dir_all(&workdir).expect("a workspace");
        let network = test_network::for_tests();

        let runtime = BashRuntime::new(false, None).with_vm_network(network.clone());
        let profile = runtime.sandbox_profile("sess-1");
        // The profile alone is not on the machines' network: the address has to be reserved and the tap
        // exists only once the wrapper has made it, so the spawn path adds both (`with_vm_tap` brings
        // the namespace with it). What proves the join is the run below.
        assert!(profile.vm_tap.is_none(), "no address yet, no tap yet: {profile:?}");
        let policy = PathPolicy::new();
        let gateway = "10.177.0.1";
        let run = run_in_subshell_with(
            &format!("ping -c1 -W3 {gateway}"),
            &workdir,
            Some(Duration::from_secs(30)),
            "sess-1",
            &policy,
            None,
            &profile,
            &[],
            Some(network.clone()),
            // The sandboxed path: full access is off for every test that is not explicitly
            // about it.
            false,
        )
        .await;
        let run = match run {
            Ok(run) => run,
            // A host can have `/dev/net/tun` and still refuse `TUNSETIFF` (a container that allows the
            // node but not creating the interface): the wrapper says *"cannot create the tap: Operation
            // not permitted"* and never runs the command. That is the same "this host cannot" a missing
            // node is, and the deployment refuses to start on it (`check_workspace_network`) — so the
            // test skips rather than failing the harness for its host. A real harness failure to bring
            // up a network it *can* make is still caught by every other assertion here.
            Err(err)
                if err.message.contains("cannot create the tap")
                    || err.message.contains("the command's network never arrived") =>
            {
                // There is no fallback: a host that cannot make the tap cannot run a command at all
                // (the deployment refuses at startup — `check_workspace_network`). What this pins is
                // that the tool refuses rather than falling back, and that the address it had already
                // reserved goes back with the refusal instead of leaking.
                eprintln!("this host cannot create a tap: {}", err.message);
                assert!(network.attached.lock().expect("the record").is_empty(), "no tap was made");
                assert!(
                    !network.detached.lock().expect("the record").is_empty(),
                    "the reservation made on the way was given back"
                );
                return;
            }
            Err(err) => panic!("the command ran: {err:?}"),
        };
        let seen = format!("{}{}", run.stdout, run.stderr);
        assert!(
            crate::vmnet::tap_available(),
            "a command ran on a host with no {}: there is no host-network fallback",
            crate::vmnet::TAP_DEVICE
        );
        if seen.contains("refusing to run")
            || seen.contains("Operation not permitted")
            || (seen.is_empty() && run.exit_code != Some(0))
        {
            eprintln!("skipping the reachability half: the sandbox did not bring the network up: {seen:?} (exit {:?})", run.exit_code);
        } else {
            assert!(
                seen.contains("1 received") || seen.contains("1 packets received"),
                "the command reached the relay through the runtime: {seen}"
            );
        }
        assert!(!network.attached.lock().expect("the record").is_empty(), "the tap was handed to the harness");
        assert!(
            !network.detached.lock().expect("the record").is_empty(),
            "and the address went back when the command ended"
        );
    }

    /// A host with no tap device cannot run a command, and the deployment says so **at startup**.
    ///
    /// This is the reported failure — *"the command's network never arrived: the wrapper closed before
    /// sending its tap"* — which hit every `bash` call because the tap is what the workspace network
    /// is made from. The fallback that used to answer it (run the command on the host's network) is
    /// gone: there is one mode, so the honest outcome is a refusal naming the device. The check is
    /// `vmnet::check_workspace_network`, one sentence at boot instead of every shell failing.
    ///
    /// Only meaningful where the node is absent, so it skips on a host that has one — where the
    /// command's own reachability test (`a_command_run_through_the_runtime_...`) carries the proof.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_without_the_tap_device_refuses_to_start_instead_of_running_commands_elsewhere() {
        if crate::vmnet::tap_available() {
            eprintln!("this host has {}: the other direction is not provable here", crate::vmnet::TAP_DEVICE);
            return;
        }
        let reason = crate::vmnet::check_workspace_network()
            .expect_err("a host with no tap cannot give a command the workspace network");
        assert!(
            reason.contains(crate::vmnet::TAP_DEVICE),
            "the refusal names the device: {reason}"
        );
        assert!(
            reason.contains("workspace network"),
            "and the mode it cannot provide: {reason}"
        );
    }

    /// A network whose reservation **fails**: there is no "declined" any more, so this must refuse the
    /// command rather than run it outside the workspace's network.
    struct FailingVmNetwork;

    impl crate::vmnet::VmNetwork for FailingVmNetwork {
        fn reserve(&self, _session_id: &str) -> Result<crate::vmnet::ReservedPeer, String> {
            Err("no address left in the workspace's network".to_string())
        }
        fn attach(&self, _peer: &crate::vmnet::ReservedPeer, _tap: std::fs::File) -> Result<(), String> {
            Err("nothing to attach: the reservation failed".to_string())
        }
        fn detach(&self, _peer: &crate::vmnet::ReservedPeer) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_whose_reservation_fails_is_refused_rather_than_run_outside_the_network() {
        // There is no host-network fallback: an element of a workspace is on that workspace's network or
        // it does not run. The sentence is the deployment's own.
        let workdir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("target/tmp/refused-network");
        std::fs::create_dir_all(&workdir).expect("a workspace");
        let profile = crate::sandbox::SandboxProfile::isolated();
        let run = run_in_subshell_with(
            "echo must-not-run",
            &workdir,
            Some(Duration::from_secs(30)),
            "sess-1",
            &PathPolicy::new(),
            None,
            &profile,
            &[],
            Some(std::sync::Arc::new(FailingVmNetwork)),
            // The sandboxed path: full access is off for every test that is not explicitly
            // about it.
            false,
        )
        .await;
        let err = run.expect_err("the command is refused");
        assert!(err.message.contains("no address left"), "{:?}", err.message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_without_a_wired_network_is_refused() {
        // A deployment that wired none cannot run commands at all: silently running them on the host's
        // network is exactly the fallback this mode does not have.
        let workdir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("target/tmp/no-network");
        std::fs::create_dir_all(&workdir).expect("a workspace");
        let profile = crate::sandbox::SandboxProfile::isolated();
        let run = run_in_subshell_with(
            "echo must-not-run",
            &workdir,
            Some(Duration::from_secs(30)),
            "sess-1",
            &PathPolicy::new(),
            None,
            &profile,
            &[],
            None,
            // The sandboxed path: full access is off for every test that is not explicitly
            // about it.
            false,
        )
        .await;
        let err = run.expect_err("the command is refused");
        assert!(err.message.contains("wired no workspace network"), "{:?}", err.message);
    }

    #[test]
    fn the_package_caches_are_inside_the_workspace() {
        // The sandbox writes only in the workspace, so a package manager that caches in `$HOME` cannot
        // install anything: npm's own advice was `sudo chown -R 0:0 ~/.npm`. Every cache a workspace's
        // build reaches for is therefore redirected, and HOME is deliberately left alone.
        let env = build_shell_env_from(Vec::new(), "sess-1", "/ws", None, &[]);
        let value = |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        for name in ["XDG_CACHE_HOME", "XDG_DATA_HOME", "npm_config_cache", "CARGO_HOME", "PIP_CACHE_DIR", "YARN_CACHE_FOLDER", "GOCACHE", "GOMODCACHE"] {
            let path = value(name).unwrap_or_else(|| panic!("{name} is set"));
            assert!(path.starts_with("/ws/"), "{name} points into the workspace: {path}");
        }
        assert_eq!(value("npm_config_cache").as_deref(), Some("/ws/.cache/npm"));
        assert!(!env.iter().any(|(key, _)| key == "HOME"), "HOME is the operator's, for reading git and ssh config");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sandboxed_command_installs_a_package_from_the_internet() {
        // The whole point of the machines' network keeping the internet, end to end: a real package
        // manager, in a real sandbox, downloading a real package. It needs both halves — the network
        // (through the relay) and a cache it may write (the workspace's own) — which is why it is a
        // test and not a claim. Skipped, with a word, on a host without the internet to lend it.
        if std::net::TcpStream::connect_timeout(&"1.1.1.1:443".parse().expect("an address"), Duration::from_secs(4)).is_err() {
            eprintln!("skipping: this host has no internet to lend the command");
            return;
        }
        let workdir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("target/tmp/install-package");
        let _ = std::fs::remove_dir_all(&workdir);
        std::fs::create_dir_all(&workdir).expect("a workspace");
        let workdir = std::fs::canonicalize(&workdir).expect("an absolute workspace");
        let run = run_in_subshell_with(
            "npm install --no-audit --no-fund --loglevel=error left-pad && ls node_modules",
            &workdir,
            Some(Duration::from_secs(180)),
            "sess-1",
            &PathPolicy::new(),
            None,
            // The profile a **command** gets, empty home and all: with the policy closing every home,
            // the toolchain this test runs (`npm`, which lives under one on a development host) is
            // reachable because the cover keeps the programs `PATH` names — the pairing that makes both
            // rules live together.
            &crate::sandbox::SandboxProfile::isolated().with_empty_home(),
            &[],
            // No machines are needed to prove the internet, and the relay is what carries it: the
            // engine's own hub, with no machine attached at all.
            Some(std::sync::Arc::new(ReservedOnlyVmNetwork::new())),
            // The sandboxed path: full access is off for every test that is not explicitly
            // about it.
            false,
        )
        .await;
        let run = run.expect("the command ran");
        let seen = format!("{}{}", run.stdout, run.stderr);
        if seen.contains("refusing to run") || seen.contains("Operation not permitted") {
            eprintln!("skipping: this host refused the sandbox: {seen}");
            return;
        }
        assert!(run.stdout.contains("left-pad"), "the package installed: {seen}");
        assert!(workdir.join("node_modules/left-pad/package.json").is_file(), "and it is in the workspace");
        assert!(workdir.join(".cache/npm").is_dir(), "with its cache in the workspace, not in $HOME");
    }

    /// A place on the machines' network with nothing else on it: enough for the internet.
    struct ReservedOnlyVmNetwork {
        hub: std::sync::Arc<harness_vm_network::engine::NetworkHub>,
    }

    impl ReservedOnlyVmNetwork {
        fn new() -> Self {
            Self { hub: harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings::default()) }
        }
        fn local(peer: &crate::vmnet::ReservedPeer) -> harness_vm_network::engine::LocalPeer {
            harness_vm_network::engine::LocalPeer {
                id: peer.id.clone(),
                ip: peer.ip,
                ip6: peer.ip6,
                mac: peer.mac,
                prefix: peer.prefix,
                gateway: peer.gateway,
            }
        }
    }

    impl crate::vmnet::VmNetwork for ReservedOnlyVmNetwork {
        fn reserve(&self, _session_id: &str) -> Result<crate::vmnet::ReservedPeer, String> {
            let peer = self.hub.reserve_local_peer("cmd-test")?;
            Ok(crate::vmnet::ReservedPeer {
                id: peer.id,
                ip: peer.ip,
                ip6: peer.ip6,
                mac: peer.mac,
                prefix: peer.prefix,
                gateway: peer.gateway,
                workspace: "ws-1".to_string(),
                name: "cmd-test".to_string(),
            })
        }
        fn attach(&self, peer: &crate::vmnet::ReservedPeer, tap: std::fs::File) -> Result<(), String> {
            self.hub
                .attach_local_peer(&Self::local(peer), &peer.workspace, &peer.name, harness_vm_network::conduit::Conduit::tap(tap))
                .map(|_| ())
        }
        fn detach(&self, peer: &crate::vmnet::ReservedPeer) {
            self.hub.detach_local_peer(&Self::local(peer));
        }
    }

    // --- Output grammar (spec §5) -------------------------------------------

    #[test]
    fn render_success_stdout_only_has_no_markers() {
        let out = render_shell_result("build/\ndist/\n", "", Some(0), None, false, None);
        assert_eq!(out, "build/\ndist/\n", "clean exit emits no marker");
    }

    #[test]
    fn render_stderr_and_nonzero_exit_appends_markers() {
        let out = render_shell_result("running\naborting\n", "error: connection refused", Some(1), None, false, None);
        let expected = "running\naborting\n[stderr]\nerror: connection refused\n[exit code: 1]";
        assert_eq!(out, expected);
    }

    #[test]
    fn render_stderr_without_trailing_newline_is_separated() {
        let out = render_shell_result("out\n", "boom", Some(2), None, false, None);
        assert_eq!(out, "out\n[stderr]\nboom\n[exit code: 2]");
    }

    #[test]
    fn render_no_output_fallback() {
        let out = render_shell_result("", "", Some(0), None, false, None);
        assert_eq!(out, NO_OUTPUT);
    }

    #[test]
    fn render_timeout_marker_names_deadline() {
        let out = render_shell_result("partial\n", "", None, Some(150), false, None);
        assert_eq!(out, "partial\n[timed out after 150ms]");
    }

    #[test]
    fn render_truncation_reports_spill_path() {
        let out = render_shell_result("x", "", Some(0), None, true, Some("/tmp/spill.txt"));
        assert!(out.contains("[output truncated; full output: /tmp/spill.txt]"));
    }

    // --- Managed environment (spec §7) --------------------------------------

    #[test]
    fn is_secret_env_matches_credential_fragments() {
        assert!(is_secret_env("GITHUB_API_TOKEN"));
        assert!(is_secret_env("AWS_SECRET_ACCESS_KEY"));
        assert!(is_secret_env("AUTH_HEADER"));
        assert!(!is_secret_env("PATH"));
        assert!(!is_secret_env("HOME"));
        assert!(!is_secret_env("TERM"));
    }

    #[test]
    fn docker_host_is_the_harness_to_set_and_is_absent_when_the_workspace_has_no_socket() {
        // A workspace whose switch is on: the variable names the path **inside** the sandbox, because
        // that is where the socket is bound (`--bind-socket`), and the harness is the one that sets it.
        let grant = harness_sandbox::exec::SocketGrant {
            host: PathBuf::from("/db/runtime/containers/ws-1/docker.sock"),
            inside: "/run/harness-containers.sock".to_string(),
        };
        let mut env = build_shell_env_from(
            vec![("DOCKER_HOST".to_string(), "unix:///run/user/1000/docker.sock".to_string())],
            "sess-1",
            "/ws",
            None,
            &[],
        );
        // The operator's own value never reaches the command.
        assert!(
            !env.iter().any(|(name, _)| name == "DOCKER_HOST"),
            "an inherited DOCKER_HOST is stripped: {env:?}"
        );
        set_container_host(&mut env, Some(&grant));
        let values: Vec<&String> = env.iter().filter(|(name, _)| name == "DOCKER_HOST").map(|(_, value)| value).collect();
        assert_eq!(values, vec![&"unix:///run/harness-containers.sock".to_string()]);
        // And it is set exactly once, whatever was there before: `getenv` answers the first match, so a
        // second entry would be a value the command never sees.
        set_container_host(&mut env, Some(&grant));
        assert_eq!(env.iter().filter(|(name, _)| name == "DOCKER_HOST").count(), 1);

        // A workspace with the feature off has no door, and saying nothing is the honest answer: setting
        // it last also removes anything a workspace variable put there.
        env.push(("DOCKER_HOST".to_string(), "unix:///somewhere/else.sock".to_string()));
        set_container_host(&mut env, None);
        assert!(!env.iter().any(|(name, _)| name == "DOCKER_HOST"), "{env:?}");
    }

    #[test]
    fn build_shell_env_injects_system_vars_and_strips_secrets() {
        // Seed a fake credential into the ambient environment, then read it back.
        // (`set_var`/`remove_var` are unsafe on unstable Rust — the value is fixed.)
        unsafe {
            std::env::set_var("MY_CUSTOM_SECRET_TOKEN", "leak");
        }
        let env = build_shell_env("sess-1", "/ws", None, &[]);
        let by_name: std::collections::HashMap<_, _> = env.into_iter().collect();
        assert_eq!(by_name.get("SYSTEM_SHELL").map(String::as_str), Some("1"));
        assert_eq!(by_name.get("SYSTEM_SESSION_ID").map(String::as_str), Some("sess-1"));
        assert_eq!(by_name.get("SYSTEM_WORKSPACE_ROOT").map(String::as_str), Some("/ws"));
        assert!(!by_name.keys().any(|k| k.contains("SECRET_TOKEN")), "secrets are stripped");
        unsafe {
            std::env::remove_var("MY_CUSTOM_SECRET_TOKEN");
        }
    }

    /// Every entry named `DISPLAY`, in order (there must never be more than one).
    fn display_entries(env: &[(String, String)]) -> Vec<String> {
        env.iter().filter(|(name, _)| name == "DISPLAY").map(|(_, value)| value.clone()).collect()
    }

    /// An ambient environment like the one a harness started from the operator's desktop has.
    fn operator_desktop_env() -> Vec<(String, String)> {
        vec![
            ("DISPLAY".to_string(), ":1".to_string()),
            ("WAYLAND_DISPLAY".to_string(), "wayland-0".to_string()),
            ("XAUTHORITY".to_string(), "/home/operator/.Xauthority".to_string()),
            ("XAUTHLOCALHOSTNAME".to_string(), "operator-host".to_string()),
            ("PATH".to_string(), "/usr/bin".to_string()),
        ]
    }

    fn env_entries(env: &[(String, String)], name: &str) -> Vec<String> {
        env.iter().filter(|(key, _)| key == name).map(|(_, value)| value.clone()).collect()
    }

    #[test]
    fn the_operators_x_credentials_are_withheld_from_the_sandbox() {
        // The operator's cookie is what authenticates a client to the *operator's* X server. A
        // command must present the session's cookie instead, so the operator's file has to be
        // outside every read grant — Landlock is allow-only, so "not granted" is the only way to
        // deny it, and a rule that merely adds nothing to a path already covered by a parent grant
        // would leave it readable.
        let paths = operator_x_credentials_from(
            Some("/run/user/1000/gdm/Xauthority".into()),
            Some("/home/operator".into()),
        );
        assert_eq!(
            paths,
            vec![PathBuf::from("/run/user/1000/gdm/Xauthority"), PathBuf::from("/home/operator/.Xauthority")]
        );
        // A relative `XAUTHORITY` cannot be one of these: it would be resolved against the
        // workspace, and blocking there would be wrong.
        let relative = operator_x_credentials_from(Some("authfile".into()), None);
        assert!(relative.is_empty(), "{relative:?}");

        let policy = with_credentials_withheld(PathPolicy::new(), &paths);
        let roots = policy.effective_read_roots();
        for path in &paths {
            assert!(
                !roots.iter().any(|root| path.starts_with(root)),
                "{path:?} is still covered by a read grant: {roots:?}"
            );
        }
        // …and with the homes closed (`private_homes`) *nothing* of the home is granted, not even the
        // siblings of the credential: the block is the tree, not one file in it.
        assert!(
            !roots.iter().any(|root| root.starts_with("/home") || root.starts_with("/root")),
            "no home is readable: {roots:?}"
        );
        // The rest of the *filesystem* is still there (this is a subtraction, not allow-list mode), so a
        // shell can reach its tools and the system base.
        assert!(roots.iter().any(|root| root == Path::new("/usr") || root.starts_with("/usr")), "{roots:?}");
        assert!(!policy.allow_list_only());
    }

    #[test]
    fn build_shell_env_injects_the_desktop_display_exactly_once() {
        let env = build_shell_env_from(
            operator_desktop_env(),
            "sess-1",
            "/ws",
            Some(&DisplayInfo { display: ":0".to_string(), xauthority: Some(PathBuf::from("/rt/tmp/.Xauthority")) }),
            &[],
        );
        // Exactly one DISPLAY and one XAUTHORITY, and they are the session's — the operator's are
        // gone even though they were in the ambient environment.
        assert_eq!(display_entries(&env), vec![":0".to_string()], "display override is unique and ours");
        assert_eq!(env_entries(&env, "XAUTHORITY"), vec!["/rt/tmp/.Xauthority".to_string()]);
        assert!(env_entries(&env, "WAYLAND_DISPLAY").is_empty(), "a Wayland compositor is not a session screen");
        assert!(env_entries(&env, "XAUTHLOCALHOSTNAME").is_empty());
        assert_eq!(env_entries(&env, "PATH"), vec!["/usr/bin".to_string()], "everything else still passes through");
    }

    #[test]
    fn build_shell_env_never_hands_a_command_the_operators_display() {
        // Reported live: the agent ran `env DISPLAY=:1 gnome-calculator` — it had read `:1` out of
        // a command's own environment, because the harness (started from the operator's desktop)
        // passed its `DISPLAY` through whenever the session had no screen. The window opened on the
        // operator's real desktop. No display variable may be inherited, whichever backend is
        // serving the session and whether or not a screen is up.
        let env = build_shell_env_from(operator_desktop_env(), "sess-1", "/ws", None, &[]);
        assert!(display_entries(&env).is_empty(), "no DISPLAY without a session screen: {env:?}");
        assert!(env_entries(&env, "XAUTHORITY").is_empty(), "and no cookie for somebody else's display");
        assert!(env_entries(&env, "WAYLAND_DISPLAY").is_empty(), "and no compositor");
        assert!(env_entries(&env, "XAUTHLOCALHOSTNAME").is_empty());

        // The filter is the rule, so it is pinned on its own too.
        for name in ["DISPLAY", "XAUTHORITY", "XAUTHLOCALHOSTNAME", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"] {
            assert!(is_operator_display_env(name), "{name} is the operator's");
        }
        for name in ["PATH", "HOME", "XDG_RUNTIME_DIR", "TERM"] {
            assert!(!is_operator_display_env(name), "{name} is a command's own");
        }
    }

    #[test]
    fn build_shell_env_drops_the_editors_credential_plumbing() {
        // Reported live: `sshpass -p … git clone https://…` inside the sandbox never reached a
        // prompt — git handed the credential request to **VS Code's** askpass, whose IPC socket is
        // under `/run/user/<uid>`, a tree the sandbox replaces. The helper died with
        // `connect ENOENT /run/user/1000/vscode-git-….sock` and git said "Missing or invalid
        // credentials", so nothing was ever asked and `sshpass` had no prompt to answer.
        let ambient = vec![
            ("GIT_ASKPASS".to_string(), "/usr/share/code/askpass.sh".to_string()),
            ("VSCODE_GIT_IPC_HANDLE".to_string(), "/run/user/1000/vscode-git-5d91c122f8.sock".to_string()),
            ("VSCODE_GIT_ASKPASS_NODE".to_string(), "/usr/share/code/node".to_string()),
            ("VSCODE_GIT_ASKPASS_MAIN".to_string(), "/usr/share/code/askpass-main.js".to_string()),
            ("VSCODE_GIT_ASKPASS_EXTRA_ARGS".to_string(), "--ms-enable-electron-run-as-node".to_string()),
            ("SSH_ASKPASS".to_string(), "/usr/lib/ssh/x11-ssh-askpass".to_string()),
            ("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string()),
            // What a command keeps: its own identity, its PATH, and the editor's other variables.
            ("PATH".to_string(), "/usr/bin".to_string()),
            // (`GIT_AUTHOR_NAME` is *already* gone before this rule looks at it: the `AUTH` fragment
            // of `SECRET_FRAGMENTS` strips the identity too. `GIT_PAGER` is what a command keeps.)
            ("GIT_PAGER".to_string(), "less".to_string()),
            ("VSCODE_PYTHON_AUTOACTIVATE_GUARD".to_string(), "1".to_string()),
        ];
        let env = build_shell_env_from(ambient, "sess-1", "/ws", None, &[]);
        for name in [
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "SSH_ASKPASS_REQUIRE",
            "VSCODE_GIT_IPC_HANDLE",
            "VSCODE_GIT_ASKPASS_NODE",
            "VSCODE_GIT_ASKPASS_MAIN",
            "VSCODE_GIT_ASKPASS_EXTRA_ARGS",
        ] {
            assert!(env_entries(&env, name).is_empty(), "{name} must not reach a sandboxed command: {env:?}");
        }
        // What is not plumbing still passes through, git's own included.
        assert_eq!(env_entries(&env, "GIT_PAGER"), vec!["less".to_string()]);
        assert_eq!(env_entries(&env, "PATH"), vec!["/usr/bin".to_string()]);
        assert_eq!(env_entries(&env, "VSCODE_PYTHON_AUTOACTIVATE_GUARD"), vec!["1".to_string()]);

        // The filter is the rule, so it is pinned on its own too: git's and ssh's askpass names, and
        // the editor's whole plumbing prefix, are the operator's; a command's own variables are not.
        for name in ["GIT_ASKPASS", "git_askpass", "SSH_ASKPASS", "SSH_ASKPASS_REQUIRE", "VSCODE_GIT_IPC_HANDLE", "vscode_git_askpass_node"] {
            assert!(is_external_askpass_env(name), "{name} names a helper outside the sandbox");
        }
        for name in ["PATH", "HOME", "GIT_PAGER", "GIT_TERMINAL_PROMPT", "VSCODE_PYTHON_AUTOACTIVATE_GUARD", "ASKPASS"] {
            assert!(!is_external_askpass_env(name), "{name} is a command's own");
        }
    }

    #[test]
    fn the_workspaces_variables_reach_a_command_and_lose_to_the_harness() {
        // The workspace's Environment tab: the values the operator wrote, handed to every command of
        // that workspace — after the sanitized ambient environment (a workspace's value wins over an
        // inherited one), and before the harness's own computed values (a workspace cannot point a
        // package cache outside the workspace, nor a command at the operator's screen).
        let ambient = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HTTP_PROXY".to_string(), "http://from-the-harness:3128".to_string()),
            ("CARGO_HOME".to_string(), "/home/operator/.cargo".to_string()),
            ("DISPLAY".to_string(), ":1".to_string()),
        ];
        let workspace = vec![
            ("HTTP_PROXY".to_string(), "http://from-the-workspace:8080".to_string()),
            ("REGISTRY".to_string(), "registry.internal".to_string()),
            // A reserved name is skipped, not honoured (the database refuses to store one; a
            // hand-written list must not take the session's screen away either).
            ("DISPLAY".to_string(), ":99".to_string()),
            ("SYSTEM_HOME".to_string(), "/somewhere-else".to_string()),
        ];
        let env = build_shell_env_from(ambient, "sess-env", "/ws", None, &workspace);
        assert_eq!(env_entries(&env, "HTTP_PROXY"), vec!["http://from-the-workspace:8080".to_string()], "the workspace wins");
        assert_eq!(env_entries(&env, "REGISTRY"), vec!["registry.internal".to_string()]);
        let harness_home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(env_entries(&env, "SYSTEM_HOME"), vec![harness_home], "SYSTEM_* is the harness's");
        assert!(display_entries(&env).is_empty(), "no display without a session screen: {env:?}");
        // …and the caches the harness computed are still the harness's, not the workspace's.
        let cache = env_entries(&env, "CARGO_HOME");
        assert_eq!(cache.len(), 1);
        assert!(cache[0].starts_with("/ws/.cache/cargo"), "the cache stays in the workspace: {cache:?}");

        // With a screen, the display is the session's own — a workspace's DISPLAY never reaches it.
        let with_screen = build_shell_env_from(
            Vec::new(),
            "sess-env",
            "/ws",
            Some(&DisplayInfo { display: ":0".to_string(), xauthority: None }),
            &workspace,
        );
        assert_eq!(display_entries(&with_screen), vec![":0".to_string()]);
    }

    #[tokio::test]
    async fn desktop_display_reaches_the_subshell_environment() {
        // With a resolver that reports a running desktop, `echo $DISPLAY` sees it.
        let runtime = BashRuntime::new(false, None)
            .with_display(Arc::new(|_session: &str| {
                Some(DisplayInfo { display: ":100".to_string(), xauthority: None })
            }))
            .with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-dpy").with_workspace_root(Some(std::env::temp_dir()));
        let result = tool.spawn("call-1".to_string(), serde_json::json!({ "command": "echo $DISPLAY", "description": "print the display" }), caller).await;
        let text = result.expect("the command runs");
        assert_eq!(text.trim(), ":100", "the desktop display reaches the shell: {text}");
    }

    #[tokio::test]
    async fn no_desktop_means_no_injected_display() {
        // Same command without a resolver: nothing injects `:100`.
        let runtime = BashRuntime::new(false, None).with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-nodpy").with_workspace_root(Some(std::env::temp_dir()));
        let result = tool.spawn("call-2".to_string(), serde_json::json!({ "command": "echo \"[$DISPLAY]\"", "description": "print the display" }), caller).await;
        let text = result.expect("the command runs");
        assert!(!text.contains(":100"), "no display is invented: {text}");
    }

    // --- One-shot execution (spec §4.1 / §5) --------------------------------

    #[tokio::test]
    async fn runs_a_simple_command_and_reports_exit_zero() {
        let run = run_in_subshell("echo hello; echo oops >&2", &scratch_workspace("simple"), None, "s", &PathPolicy::new(), None).await.unwrap();
        assert!(run.stdout.contains("hello"), "stdout captured: {}", run.stdout);
        assert!(run.stderr.contains("oops"), "stderr captured: {}", run.stderr);
        assert_eq!(run.exit_code, Some(0));
        assert!(run.timeout_ms.is_none() && !run.truncated);
        assert_eq!(run.render(), "hello\n[stderr]\noops\n");
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported_as_marker_not_error() {
        let run = run_in_subshell("exit 3", &scratch_workspace("nonzero-exit"), None, "s", &PathPolicy::new(), None).await.unwrap();
        assert_eq!(run.exit_code, Some(3));
        assert!(run.render().contains("[exit code: 3]"));
    }

    #[tokio::test]
    async fn injected_system_env_is_visible_in_subshell() {
        let workdir = scratch_workspace("system-env");
        let run = run_in_subshell("echo $SYSTEM_SHELL $SYSTEM_SESSION_ID $SYSTEM_WORKSPACE_ROOT", &workdir, None, "sess-xyz", &PathPolicy::new(), None).await.unwrap();
        // Token 4 is the resolved working dir (the workspace this call was given), verifying all three vars.
        let out = run.stdout.trim();
        let tokens: Vec<&str> = out.split_whitespace().collect();
        assert_eq!(tokens, vec!["1", "sess-xyz", workdir.to_str().unwrap()], "system vars injected (spec §7.2): {out:?}");
    }

    #[tokio::test]
    async fn a_workspaces_variables_reach_a_real_sandboxed_command() {
        // The whole path the Environment tab relies on, end to end: a runtime with a workspace-env
        // resolver runs a real command through the real wrapper (`isolate` on, empty home and all),
        // and the command sees the workspace's variables — including one that a `$${` escape kept
        // literal, because the escape is applied where the value is turned into an environment
        // (`harness_database::interpolate`, called by the resolver in production).
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("target/tmp/workspace-env");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("workspace");
        let resolver: WorkspaceEnvResolver = Arc::new(|_session: &str| {
            vec![
                ("REGISTRY".to_string(), "registry.internal".to_string()),
                ("PROXY".to_string(), "http://registry.internal:3128".to_string()),
                ("TEMPLATE".to_string(), "${NOT_EXPANDED}".to_string()),
            ]
        });
        let runtime = BashRuntime::new(false, None).with_workspace_env(resolver).with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-ws-env").with_workspace_root(Some(dir.clone()));
        let result = tool
            .spawn(
                "call-1".to_string(),
                serde_json::json!({ "command": "echo $REGISTRY $PROXY $TEMPLATE; echo HOME=[$(test -e \"$HOME/.ssh\" && echo VISIBLE || echo absent)]", "description": "print the workspace variables" }),
                caller,
            )
            .await
            .expect("the command runs");
        assert!(
            result.contains("registry.internal http://registry.internal:3128 ${NOT_EXPANDED}"),
            "the workspace's variables, and the escaped template they handed over: {result}"
        );
        // …and the same run is the one that proves the two features meet: the command whose variables
        // the workspace set is a command whose home the sandbox emptied.
        assert!(result.contains("HOME=[absent]"), "the home is covered in the runtime's own path: {result}");
        // …and the same runtime's **default** is an empty list: a caller that installs no resolver (a
        // probe, a test, a non-workspace path) gets no variables of anybody's.
        let bare = bash_tool(BashRuntime::new(false, None).with_vm_network(test_network::for_tests()));
        let caller = CallerContext::human_session("sess-ws-env").with_workspace_root(Some(dir.clone()));
        let plain = bare
            .spawn("call-2".to_string(), serde_json::json!({ "command": "echo [$REGISTRY]", "description": "print an unset variable" }), caller)
            .await
            .expect("the command runs");
        // The *variables* are what this half is about: the tool's rendering may also carry a note from
        // the sandbox itself (the loader's line about the display guard, say), which is not a variable.
        assert!(plain.contains("[]"), "a caller with no resolver hands a command no variables: {plain}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn timeout_kills_process_and_reports_marker() {
        let start = std::time::Instant::now();
        let run = run_in_subshell("sleep 5", &scratch_workspace("timeout"), Some(Duration::from_millis(120)), "s", &PathPolicy::new(), None).await.unwrap();
        assert!(run.timeout_ms.is_some(), "the command should have been killed");
        assert_eq!(run.exit_code, None, "a killed process reports no clean code");
        assert!(run.render().contains("[timed out after"), "timeout marker present: {}", run.render());
        assert!(start.elapsed() < Duration::from_secs(3), "did not actually wait out the sleep");
    }

    #[tokio::test]
    async fn the_deadline_covers_the_output_drain_not_only_the_leader() {
        // Regression: the deadline wrapped only `child.wait()`. A command's descendants inherit the
        // captured stdout/stderr, so one the **leader** leaves behind (`sleep 5 &`) holds the write
        // end of the pipe open. Draining to EOF then parked the tool call until that descendant
        // exited, and `timeoutMs` was silently ignored — the reported symptom was a one-shot
        // `nohup … &` service launch that never returned despite a 90-second timeout.
        let start = std::time::Instant::now();
        let run = run_in_subshell(
            "sleep 5 & echo leader-done",
            &scratch_workspace("drain-deadline"),
            Some(Duration::from_millis(200)),
            "s",
            &PathPolicy::new(),
            None,
        )
        .await
        .unwrap();
        assert!(run.stdout.contains("leader-done"), "what the leader printed is kept: {:?}", run.stdout);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the deadline must cover the drain, not only the leader: took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn the_drain_does_not_poll_a_reader_that_already_finished() {
        // Regression: the deadline can interrupt the drain **between** the two readers.
        // Here the inner shell closes its own stdout at once (the stdout reader reaches
        // EOF and completes) while a descendant keeps the stderr pipe open past the
        // deadline. The cancelled drain had already taken the stdout handle's output, and
        // the grace window then polled it a second time — `JoinHandle polled after
        // completion` — which is how `timeout_kills_process_and_reports_marker`
        // intermittently panicked.
        let start = std::time::Instant::now();
        let run = run_in_subshell(
            // The leader prints, closes stdout (that reader reaches EOF and finishes) and then keeps
            // stderr open past the deadline. It cannot be a *descendant* that holds the pipe: joining
            // the workspace network implies `--isolate`, so the namespace ends with the command.
            "sh -c 'echo leader-done; exec 1>&-; sleep 30'",
            &scratch_workspace("drain-finished-reader"),
            // Long enough that the **leader** gets to print after the sandbox has made the command's
            // namespace and tap (that setup is part of every call now), and short enough that the
            // descendant still holds the pipe past the deadline — which is what the drain is about.
            Some(Duration::from_millis(1500)),
            "s",
            &PathPolicy::new(),
            None,
        )
        .await
        .expect("an interrupted drain is not a panic");
        assert!(run.stdout.contains("leader-done"), "what arrived is kept: {:?}", run.stdout);
        assert!(run.timeout_ms.is_some(), "the command that held the pipe open was killed");
        assert!(start.elapsed() < Duration::from_secs(4), "the deadline still ends the call: took {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn a_killed_command_keeps_the_output_it_printed() {
        // The deadline path signals the group and then abandons the readers, so the bytes already in
        // the pipe buffer must be taken first: a timed-out command's last lines are exactly what the
        // model needs to see.
        let run = run_in_subshell(
            "echo before-the-hang; sleep 30",
            &scratch_workspace("killed-keeps-output"),
            Some(Duration::from_millis(300)),
            "s",
            &PathPolicy::new(),
            None,
        )
        .await
        .unwrap();
        assert!(run.timeout_ms.is_some(), "it was killed at the deadline");
        assert!(
            run.stdout.contains("before-the-hang"),
            "output printed before the deadline survives: {:?}",
            run.stdout
        );
    }

    #[tokio::test]
    async fn a_command_with_isolation_asked_off_still_ends_its_descendants() {
        // The reported symptom, one layer up: a one-shot command that leaves a descendant holding
        // the captured output (`sleep 30 &`, the shape of a `nohup`ed service launch) must not park
        // the call until that descendant exits.
        //
        // This test used to run with `with_isolation(false)` and assert the *opposite* — that the
        // call was held to its deadline, because nothing ended the descendant. There is no such
        // mode any more: joining the workspace network passes `--unshare-net`, and the wrapper
        // pushes `--isolate` with it (there is nothing to bind the tap into without the
        // namespaces), so the descendant dies with the command whether the setting asked for
        // isolation or not. Asking it off cannot buy an un-networked, un-isolated command.
        let runtime = BashRuntime::new(false, None).with_isolation(false).with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-timeout").with_workspace_root(Some(std::env::temp_dir()));
        let start = std::time::Instant::now();
        let text = tool
            .spawn(
                "call-timeout".to_string(),
                serde_json::json!({
                    "command": "sleep 30 & echo launched",
                    "description": "leave a descendant behind",
                    // Long enough that returning before it is not a matter of a tight deadline.
                    "timeoutMs": 10000,
                }),
                caller,
            )
            .await
            .expect("the tool returns");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "the namespace ended the descendant, so the call did not wait for its deadline: took {:?}",
            start.elapsed()
        );
        assert!(text.contains("launched"), "the output is reported: {text}");
        assert!(
            !text.contains("[timed out after"),
            "nothing was left holding the pipe, so the deadline was never hit: {text}"
        );
    }

    #[tokio::test]
    async fn isolation_ends_a_descendant_when_the_command_does() {
        // The other side of the previous test, and the point of the PID namespace: under
        // `--isolate` the command runs as PID 2 with our reaper as init, so when the command
        // exits the namespace goes with it. A `sleep 30 &` therefore cannot hold the captured
        // pipe — nor outlive the call — the way it does on the host.
        let runtime = BashRuntime::new(false, None).with_isolation(true).with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-isolated").with_workspace_root(Some(std::env::temp_dir()));
        let start = std::time::Instant::now();
        let text = match tool
            .spawn(
                "call-isolated".to_string(),
                serde_json::json!({
                    "command": "sleep 30 & echo launched",
                    "description": "leave a descendant behind",
                    "timeoutMs": 3000,
                }),
                caller,
            )
            .await
        {
            Ok(text) => text,
            Err(err) => {
                // A host that refuses user namespaces (Ubuntu 24.04 without the wrapper's
                // AppArmor profile) fails closed; the integration tests skip for the same
                // reason. Say so rather than pretending the case passed.
                let message = err.as_content();
                assert!(
                    message.contains("user namespace") || message.contains("refusing to run"),
                    "an unexpected sandbox failure: {message}"
                );
                eprintln!("skipping: this host refuses unprivileged user namespaces");
                return;
            }
        };
        assert!(start.elapsed() < Duration::from_secs(6), "the call returns at once, not at the deadline");
        assert!(text.contains("launched"), "the output is reported: {text}");
        assert!(
            !text.contains("[timed out after"),
            "the command had already finished — the namespace ended its descendant: {text}"
        );
    }

    #[tokio::test]
    async fn a_session_directory_that_arrives_relative_is_still_bound() {
        // Reported live, from a conversation: the harness was started with
        // `--database-dir temp/harness-db`, and a session whose screen was up could not run
        // *anything*:
        //
        //   harness-sandbox-exec: refusing to run 'bash': the session directory
        //   temp/harness-db/runtime/<id>/tmp does not exist        [exit code: 125]
        //
        // The directory existed — relative to the harness's working directory. The wrapper resolves
        // the paths it is handed from the **workspace** the command runs in, so the session's `/tmp`
        // named a different place to the child than to us, and the wrapper (fail-closed) refused.
        // The profile now carries absolute directories whatever the resolver returned.
        let dir = pty_scratch_dir("relative-session-dir");
        let (workspace, tmp, shm) = (dir.join("ws"), dir.join("tmp"), dir.join("shm"));
        for d in [&workspace, &tmp, &shm] {
            std::fs::create_dir_all(d).expect("scratch dirs");
        }
        std::fs::write(tmp.join("marker"), "the session's own /tmp").expect("the marker the command reads");

        // Relative on purpose: exactly what a relative database root produced, and still resolvable
        // from here (that is the trap — it looks fine to us and is missing for the child).
        let (rel_tmp, rel_shm) = (relative_to_cwd(&tmp), relative_to_cwd(&shm));
        assert!(rel_tmp.is_relative() && rel_shm.is_relative(), "{rel_tmp:?} {rel_shm:?}");

        let runtime = BashRuntime::new(false, None).with_vm_network(test_network::for_tests())
            .with_isolation(true)
            .with_session_runtime(Arc::new({
                let (t, s) = (rel_tmp.clone(), rel_shm.clone());
                move |_session: &str| Some(SessionRuntime { tmp: t.clone(), shm: s.clone() })
            }));

        // The invariant, first without running anything: whatever the resolver said, the profile
        // the wrapper sees is absolute.
        let profile = runtime.sandbox_profile("sess-relative");
        assert!(profile.tmp.as_deref().is_some_and(Path::is_absolute), "{:?}", profile.tmp);
        assert!(profile.shm.as_deref().is_some_and(Path::is_absolute), "{:?}", profile.shm);

        // …and end to end: the command runs, and `/tmp` inside it is the session's own directory.
        let tool = bash_tool(runtime);
        let caller = CallerContext::human_session("sess-relative").with_workspace_root(Some(workspace.clone()));
        let text = match tool
            .spawn(
                "call-relative-session".to_string(),
                serde_json::json!({
                    "command": "cat /tmp/marker && echo bound",
                    "description": "read the session's own /tmp",
                }),
                caller,
            )
            .await
        {
            Ok(text) => text,
            Err(err) => {
                let message = err.as_content();
                if message.contains("user namespace") || message.contains("Landlock is not available") {
                    eprintln!("skipping: this host refuses unprivileged user namespaces");
                    return;
                }
                panic!("the command must run with a relative session directory: {message}");
            }
        };
        assert!(
            text.contains("the session's own /tmp"),
            "the session's /tmp is bound, not the host's: {text}"
        );
        assert!(text.contains("bound"), "and the command ran: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `path` expressed relative to the test's working directory, walking up as needed.
    fn relative_to_cwd(path: &Path) -> PathBuf {
        let cwd = std::env::current_dir().expect("a working directory");
        let mut up = PathBuf::new();
        let mut base = cwd.as_path();
        while !path.starts_with(base) {
            up.push("..");
            match base.parent() {
                Some(parent) => base = parent,
                None => return path.to_path_buf(),
            }
        }
        up.join(path.strip_prefix(base).expect("checked above"))
    }

    #[tokio::test]
    async fn large_output_is_spilled_and_flagged() {
        // Emit far more than the in-memory ceiling.
        let run = run_in_subshell("yes abcdefghijkl | head -c 2000000", &scratch_workspace("large-output"), None, "s", &PathPolicy::new(), None).await.unwrap();
        assert!(run.truncated, "overflow must be flagged");
        assert!(run.spill_path.is_some(), "spill path must be reported");
        assert!(run.render().contains("[output truncated; full output:"));
        // The in-memory capture is capped, but the spill file holds the full stream.
        let spill = std::fs::read_to_string(run.spill_path.unwrap()).unwrap();
        assert!(spill.len() > MAX_OUTPUT_BYTES, "spill holds the full stream: {}", spill.len());
    }

    #[tokio::test]
    async fn aborting_the_tool_kills_the_command_it_was_running() {
        // Regression: **Stop** aborts the tool's task, which drops the runner future — and
        // dropping a `tokio::process::Child` detaches rather than kills. The command (and
        // everything it had started) kept running after the turn was stopped. The runner
        // now spawns the command in its own process group and kills that group when the
        // guard drops, so "stop" means the work is gone, not just unwatched.
        let dir = std::env::temp_dir().join(format!("harness-fg-abort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let beat = dir.join("heartbeat");
        // A long loop that keeps writing: if the process survives the abort, the file
        // keeps growing.
        let command = format!("for i in $(seq 1 600); do echo tick >> {}; sleep 0.05; done", beat.display());
        let workdir = dir.clone();
        let task = tokio::spawn(async move {
            let _ = run_in_subshell(&command, &workdir, None, "s", &PathPolicy::new(), None).await;
        });

        let ticks = |path: &Path| std::fs::read_to_string(path).map(|text| text.lines().count()).unwrap_or(0);
        let mut started = 0;
        for _ in 0..100 {
            started = ticks(&beat);
            if started >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(started >= 2, "the command never started ticking (saw {started})");

        // Exactly what a Stop does to a running tool call.
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let after = ticks(&beat);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(after, ticks(&beat), "the command outlived the tool call that started it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Handler argument invariants (spec §4.1 / §8) -----------------------
    async fn run_handler(runtime: BashRuntime, args: serde_json::Value) -> harness_tools::ToolResult {
        let tool = bash_tool(runtime);
        let managed = tool.spawn("call_bash".to_string(), args, CallerContext::human_session("s1").with_workspace_root(Some(scratch_workspace("handler"))));
        managed.await
    }

    #[tokio::test]
    async fn handler_rejects_empty_command() {
        let result = run_handler(runtime_root(), serde_json::json!({ "command": "   ", "description": "does nothing" })).await;
        assert!(result.unwrap_err().as_content().contains(E_INVALID_COMMAND));
    }

    #[tokio::test]
    async fn handler_rejects_missing_description() {
        let result = run_handler(runtime_root(), serde_json::json!({ "command": "echo hi" })).await;
        assert!(result.unwrap_err().as_content().contains(E_INVALID_DESCRIPTION));
    }

    #[tokio::test]
    async fn the_tool_offers_no_way_to_ask_for_a_wider_sandbox() {
        // The operator's decision: `sandbox_permissions` and its `justification` are **gone** —
        // there is no approver and no front end to grant a wider mode, so a parameter that could
        // only ever fail is a trap for the model. A command runs under the workspace's path policy
        // (`workspace-write`) and nothing else, so the schema must not advertise a tier, and a call
        // that passes the old arguments anyway must be ignored rather than gated: the command runs.
        let tool = bash_tool(runtime_root());
        let properties = &tool.parameters()["properties"];
        assert!(properties.get("sandbox_permissions").is_none(), "the parameter is gone: {properties}");
        assert!(properties.get("justification").is_none(), "and so is its companion: {properties}");

        let legacy = run_handler(
            runtime_root(),
            serde_json::json!({
                "command": "echo legacy-tier-ignored",
                "description": "x",
                "sandbox_permissions": "danger-full-access",
                "justification": "because",
            }),
        )
        .await
        .expect("an argument the tool no longer knows is ignored, not an escalation");
        assert!(legacy.contains("legacy-tier-ignored"), "{legacy}");
    }

    #[tokio::test]
    async fn handler_rejects_bad_timeout() {
        let negative = run_handler(runtime_root(), serde_json::json!({ "command": "echo hi", "description": "x", "timeoutMs": -5 })).await;
        assert!(negative.unwrap_err().as_content().contains(E_INVALID_TIMEOUT));
        let non_numeric = run_handler(runtime_root(), serde_json::json!({ "command": "echo hi", "description": "x", "timeoutMs": "soon" })).await;
        assert!(non_numeric.unwrap_err().as_content().contains(E_INVALID_TIMEOUT));
    }

    #[tokio::test]
    async fn handler_reports_background_disabled_or_unavailable() {
        let disabled = BashRuntime { allow_background: false, ..runtime_root() };
        let r1 = run_handler(disabled, serde_json::json!({ "command": "echo hi", "description": "x", "run_in_background": true })).await;
        assert!(r1.unwrap_err().as_content().contains(E_BACKGROUND_DISABLED));

        let runtime = runtime_root(); // allow_background true, but no job runtime loaded
        let r2 = run_handler(runtime, serde_json::json!({ "command": "echo hi", "description": "x", "run_in_background": true })).await;
        assert!(r2.unwrap_err().as_content().contains(E_BACKGROUND_UNAVAILABLE));
    }

    #[tokio::test]
    async fn handler_dispatches_background_when_job_runtime_present() {
        // A real registry, so this exercises the whole dispatch: the sandbox-wrapped
        // command is handed over, the call returns the job handle immediately, and the
        // job really runs (in its own process group, under the same Landlock ruleset).
        let dir = std::env::temp_dir().join(format!("harness-bash-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let registry = Arc::new(harness_jobs::JobRegistry::new(harness_jobs::SpillDir::at(&dir), None));
        let resolver: harness_jobs::JobRegistryResolver = {
            let registry = Arc::clone(&registry);
            Arc::new(move |session: &str| (session == "s1").then(|| Arc::clone(&registry)))
        };
        let runtime = BashRuntime::new(true, Some(resolver))
            .with_policy(shared_policy(PathPolicy::new()))
            .with_vm_network(test_network::for_tests());

        let tool = bash_tool(runtime);
        let result = tool
            .spawn(
                "call_bash".to_string(),
                serde_json::json!({ "command": "echo background-hi", "description": "say hi later", "run_in_background": true }),
                CallerContext::human_session("s1").with_workspace_root(Some(dir.clone())),
            )
            .await
            .expect("background dispatch");
        // The handle names the job; the answer also tells the model where this shell sits on the
        // workspace network, because every command joins it (there is no un-networked fallback).
        assert!(
            result.starts_with("started background job bash-1\n"),
            "the answer opens with the job handle: {result}"
        );
        assert!(result.contains("workspace network"), "and names the peer: {result}");

        // The job is registered under the caller's session, with its label.
        let views = registry.views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, "bash-1");
        assert_eq!(views[0].kind, harness_jobs::BASH_JOB_KIND);
        assert_eq!(views[0].label, "say hi later");

        // …and it produces output independently of the (already returned) tool call.
        let job = registry.get("bash-1").expect("job");
        let status = job.wait_terminal(Duration::from_secs(30)).await;
        assert_eq!(status, harness_jobs::JobStatus::Completed { exit_code: Some(0) }, "the wrapped command ran");
        let read = registry.read("bash-1", false, Duration::ZERO).await.expect("read");
        assert!(read.chunk.text.contains("background-hi"), "{:?}", read.chunk.text);

        registry.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_background_command_joins_the_workspaces_network_and_its_answer_names_it() {
        // The operator's own case: a service started in a **background** command must be reachable from
        // another call in the same workspace. It used to keep the host's network — a caller with no tap —
        // so the two calls could not see each other at all, and the address the tool reported now is the
        // one the workspace's other peers dial. `127.0.0.1` is deliberately not that address: each peer
        // has its own network namespace.
        let dir = std::env::temp_dir().join(format!("harness-bash-bgnet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let registry = Arc::new(harness_jobs::JobRegistry::new(harness_jobs::SpillDir::at(&dir), None));
        let resolver: harness_jobs::JobRegistryResolver = {
            let registry = Arc::clone(&registry);
            Arc::new(move |_: &str| Some(Arc::clone(&registry)))
        };
        let network = test_network::for_tests();
        let runtime = BashRuntime::new(true, Some(resolver))
            .with_policy(shared_policy(PathPolicy::new()))
            .with_vm_network(network.clone());
        // Spawned with the scratch directory as the workspace root: the network's resolver file is
        // written into the command's workspace (`<workspace>/.harness/resolv.conf`), and a test must not
        // leave that in the crate's own directory.
        let tool = bash_tool(runtime);
        let result = tool
            .spawn(
                "call_bash".to_string(),
                serde_json::json!({ "command": "sleep 30", "description": "a server", "run_in_background": true }),
                CallerContext::human_session("s1").with_workspace_root(Some(dir.clone())),
            )
            .await;

        let text = result.expect("background dispatch");
        assert!(text.starts_with("started background job bash-1"), "{text}");
        let attached = network.attached.lock().expect("the record").clone();
        // A host that cannot make a tap has no fallback: the dispatch is refused (and the address it
        // had reserved goes back), rather than a job running outside its workspace's network.
        assert!(!attached.is_empty(), "the job joined the workspace network: {attached:?}");
        assert!(
            text.contains("this shell is on the workspace network at 10.177.0."),
            "the answer names the address: {text}"
        );
        assert!(text.contains("`cmd-"), "and the shell's own name: {text}");
        assert!(text.contains("`127.0.0.1` is this shell alone"), "and what loopback is not: {text}");
        assert_eq!(attached.len(), 1, "the peer was attached to the relay: {attached:?}");

        // The address is given back when the **job** ends, not when the call returns.
        registry.kill("bash-1", "the test is done with it").expect("the kill");
        let job = registry.get("bash-1").expect("job");
        let _ = job.wait_terminal(Duration::from_secs(10)).await;
        for _ in 0..100 {
            if !network.detached.lock().expect("the record").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let detached = network.detached.lock().expect("the record").clone();
        assert_eq!(detached, attached, "the peer is gone once the job is: {detached:?}");

        registry.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_background_spawn_registers_no_job() {
        // A background dispatch that cannot even spawn the sandbox wrapper must report
        // the failure to the model (spec §7 `PROCESS_SPAWN_FAILED`) and register no job,
        // rather than handing back a handle to nothing.
        //
        // The spawn is made to fail without touching process-global state: the working
        // directory does not exist, and `current_dir` is applied by the parent, so
        // `spawn()` fails before the wrapper is ever exec'd.
        let dir = std::env::temp_dir().join(format!("harness-bash-bg-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        // A workspace root that is a **file**: joining the network writes `<workspace>/.harness/`
        // (the resolver the wrapper binds over `/etc/resolv.conf`), so a *missing* directory would be
        // created by the join and the spawn would then succeed. A file cannot become a directory.
        let missing = dir.join("no-such-workspace");
        std::fs::write(&missing, b"not a directory").expect("a file where a workspace should be");
        let registry = Arc::new(harness_jobs::JobRegistry::new(harness_jobs::SpillDir::at(&dir), None));
        let resolver: harness_jobs::JobRegistryResolver = {
            let registry = Arc::clone(&registry);
            Arc::new(move |_: &str| Some(Arc::clone(&registry)))
        };
        let runtime = BashRuntime::new(true, Some(resolver))
            .with_policy(shared_policy(PathPolicy::new()))
            .with_vm_network(test_network::for_tests());
        let tool = bash_tool(runtime);
        let result = tool
            .spawn(
                "call_bash".to_string(),
                serde_json::json!({ "command": "echo nope", "description": "x", "run_in_background": true }),
                CallerContext::human_session("s1").with_workspace_root(Some(missing)),
            )
            .await;
        let err = result.expect_err("the spawn fails");
        assert!(err.message.contains("[status: failed, spawn failed:"), "{}", err.message);
        assert!(registry.is_empty(), "no job is registered for a command that never ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Persistent PTY tool (spec §4.2 / §4.4) -----------------------------

    #[cfg(unix)]
    fn pty_scratch_dir(name: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp/pty-tool-test");
        let dir = base.join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[cfg(unix)]
    async fn run_persistent(runtime: PtyRuntime, dir: &Path, session: &str, command: &str) -> harness_tools::ToolResult {
        let tool = persistent_bash_tool(runtime);
        let caller = CallerContext::human_session(session).with_workspace_root(Some(dir.to_path_buf()));
        tool.spawn("call_pbash".to_string(), serde_json::json!({ "command": command }), caller).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_tool_keeps_cwd_and_env_per_session() {
        let dir = pty_scratch_dir("per-session");
        std::fs::create_dir_all(dir.join("child_marker_dir")).expect("child dir");
        let runtime = PtyRuntime::new().with_vm_network(test_network::for_tests());

        // Session A changes directory and exports a variable.
        run_persistent(runtime.clone(), &dir, "sess-A", "cd child_marker_dir && export MARK=kept").await.expect("first persistent call");

        // Session A again: both survive (the point of the persistent modality).
        let second = run_persistent(runtime.clone(), &dir, "sess-A", "pwd; echo \"MARK=$MARK\"").await.expect("second persistent call");
        assert!(second.contains("child_marker_dir"), "cwd persisted across calls: {second}");
        assert!(second.contains("MARK=kept"), "exported env persisted across calls: {second}");

        // Session B is a separate shell: no leaked cwd/env.
        let other = run_persistent(runtime, &dir, "sess-B", "pwd; echo \"MARK=$MARK\"").await.expect("other session");
        assert!(!other.contains("child_marker_dir"), "session B has its own cwd: {other}");
        assert!(!other.contains("MARK=kept"), "session B has its own env: {other}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_persistent_shell_joins_the_workspaces_network_and_says_where_it_is() {
        // The persistent shell is an element of its workspace like a one-shot command is: it holds
        // an address for its whole life, and the model is told once so it can hand it to a peer.
        let dir = pty_scratch_dir("persistent-network");
        let runtime = PtyRuntime::new().with_vm_network(test_network::for_tests());
        let first = run_persistent(runtime.clone(), &dir, "sess-net", "echo here").await.expect("shell opens");
        assert!(first.contains("here"), "the command ran: {first}");
        assert!(
            first.contains("workspace network") && first.contains("10.177."),
            "the shell's address is reported with the first command: {first}"
        );
        // Said once per shell, not once per command.
        let second = run_persistent(runtime, &dir, "sess-net", "echo again").await.expect("same shell");
        assert!(second.contains("again"), "{second}");
        assert!(!second.contains("workspace network"), "the note is not repeated: {second}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_persistent_shell_without_a_wired_network_is_refused() {
        // The same rule the one-shot tool states: no network wired, no shell — never a shell on the
        // host's network, which is the thing the one mode exists to prevent.
        let err = run_persistent(PtyRuntime::new(), Path::new("."), "sess", "echo hi")
            .await
            .expect_err("a shell with no network is refused");
        assert!(
            err.as_content().contains("no workspace network"),
            "the refusal names the reason: {}",
            err.as_content()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_tool_rejects_empty_command() {
        // Validation happens before a session is resolved, so this spawns no shell.
        let result = run_persistent(
            PtyRuntime::new().with_vm_network(test_network::for_tests()),
            Path::new("."),
            "sess",
            "   ",
        )
        .await;
        assert!(result.unwrap_err().as_content().contains(E_INVALID_COMMAND));
    }
}
