//! # harness-config
//!
//! The single source of truth for the harness configuration. It abstracts the
//! on-disk YAML config (`temp/config.yml`) so that **no other crate reads or
//! writes that file directly** — everyone goes through this crate. It owns
//! *every* configured value the harness needs:
//!
//! - **front-end bind settings** — the `ip`/`port` `harness-httpd` serves on;
//! - the **tool root** the locally-registered tools resolve their paths against;
//! - the **system prompt** injected into every conversation;
//! - the **log level** the harness logger prints at.
//!
//! The **providers** the agent talks to are deliberately *not* here: they are an operator
//! setting edited from the UI, and they live in `models-settings.yml` (`harness-database`)
//! alongside the per-model settings they belong to. This crate owns only what a restart has
//! to change.
//!
//! Consolidating all of these in one reader is the point of the architecture:
//! `harness-config` is the only component that knows *where* a value came from;
//! everyone else only reads the resolved value.
//!
//! ## Resolution order
//!
//! Each configuration value is resolved with a fixed precedence, highest first:
//!
//! 1. **Command-line argument** — e.g. `--port 9000`.
//! 2. **Environment variable** — the same name, upper-cased and prefixed with
//!    `RDH_`. For the `port` field that is `RDH_PORT`; and so on.
//! 3. **The YAML config file** — the value persisted on disk.
//!
//! When none of the three supply a value, the crate-level default is used.
//!
//! The configuration is **read-only**: the harness never writes the config file.
//! The operator writes it manually (or sets the environment / passes the args),
//! and the effective value at startup is what matters.
//!
//! ## Usage
//!
//! [`ConfigArgs`] is the [`clap`] parser for the CLI flags. [`Config::from_args`]
//! parses them, loads the YAML file (read-only) and produces a [`Config`] reader.
//! The [`Config`] reader is what the consuming libraries use — for example
//! `harness-httpd` reads the bind `ip`/`port` from it.
//!
//! ```
//! use harness_config::{Config, ConfigArgs};
//!
//! let config = Config::from_args(ConfigArgs {
//!     config_path: "temp/config.yml".to_string(),
//!     ..ConfigArgs::default()
//! })
//! .expect("valid configuration");
//!
//! assert_eq!(config.addr(), "127.0.0.1:8080");
//! ```

use clap::Parser;
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};

/// Environment-variable prefix for every resolved value, e.g. `RDH_IP`, `RDH_PORT`.
pub const ENV_PREFIX: &str = "RDH_";

/// Default bind IP when nothing else supplies one.
pub const DEFAULT_IP: &str = "127.0.0.1";

/// Default bind port when nothing else supplies one.
pub const DEFAULT_PORT: u16 = 8080;

/// Default log level when nothing else supplies one (`trace`, `debug`, `info`,
/// `warning`, `error` — the names `harness-log` recognizes).
pub const DEFAULT_LOG_LEVEL: &str = "info";

/// Default byte budget for one rendered workspace-instruction (`AGENTS.md`)
/// message: 64 KiB. Wide enough for a repository's instruction files, small enough
/// never to starve the context window.
pub const DEFAULT_INSTRUCTIONS_MAX_BYTES: usize = 65_536;

/// Default location of the persistence database (`workspace_*.yaml` + per
/// workspace session files). This is only the *storage* location; the harness
/// config file itself is never written here. Set to `temp/harness-db` during
/// development.
pub const DEFAULT_DATABASE_DIR: &str = "temp/harness-db";

/// The GPU device classes a workspace's `gpu` switch may reach, out of the box.
///
/// This is the deployment's **ceiling**; the workspace's switch is a boolean that can only ever reach
/// what this list allows ([`harness_sandbox::gpu`] names the classes and what each grants). `none`
/// turns the feature off deployment-wide, and a workspace switch then has nothing to reach.
pub const DEFAULT_GPU_CLASSES: &str = "render,nvidia,kfd";

/// The uid range a **container** maps by default: the whole `100000:65536` block a stock Ubuntu
/// install gives the operator, so a real image works the way it does under rootless Docker — apt
/// drops to `_apt`, a `USER app` account exists, `chown $USER` and `useradd -u 1000` mean something.
///
/// It costs the `uidmap` package (`newuidmap`/`newgidmap`) and an `/etc/subuid` + `/etc/subgid`
/// block, because the kernel lets an unprivileged process write exactly one line of its own id map
/// and a range is a second (`specs/feature-sandboxed-containers.md` §7.2). A host without either
/// turns it off with `--container-uid-range 0`, which maps the operator's own uid as root and needs
/// no tools — and which is also what a deployment that wants every file written by a container user
/// to stay the operator's own should ask for.
pub const DEFAULT_CONTAINER_UID_RANGE: u32 = 65_536;

/// The accelerator machines default to: KVM when `/dev/kvm` can be opened, TCG otherwise.
pub const DEFAULT_VM_ACCEL: &str = "auto";

/// What happens to running machines when the harness exits: they stop with it.
pub const DEFAULT_VM_SHUTDOWN: &str = "stop";

/// The machines' internal subnet: private space that never exists on a host interface.
pub const DEFAULT_VM_SUBNET: &str = "10.177.0.0/16";

/// The machines' internal IPv6 subnet: unique-local space that exists on no interface either.
pub const DEFAULT_VM_SUBNET6: &str = "fd10:177::/64";

/// Who may reach whom between machines: only the machines of one workspace.
pub const DEFAULT_VM_ISOLATION: &str = "per-workspace";

/// The subdirectory of the database directory the HTTPS pair lives in by default.
pub const DEFAULT_TLS_DIR: &str = "tls";
/// The server certificate's file name inside [`DEFAULT_TLS_DIR`].
pub const DEFAULT_TLS_CERT_FILE: &str = "cert.pem";
/// The private key's file name inside [`DEFAULT_TLS_DIR`].
pub const DEFAULT_TLS_KEY_FILE: &str = "key.pem";

/// The built-in system prompt, used when nothing overrides it.
///
/// This is what the settings modal's **Reset to default** restores, and what the
/// `--system-prompt` flag / `SYSTEM_PROMPT` env / config file fall back to.
///
/// It deliberately says **nothing about tools**. The harness already appends one line per
/// registered tool, each written by the tool itself (`harness_tools::Tool::short_system_prompt`,
/// under `harness_tools::TOOL_PROMPT_PREFIX`), so guidance like "`read` a file instead of `cat`"
/// reaches the model from the tool that provides it. Restating it here was a second copy that could
/// only drift: it named tools a deployment may not have registered at all (`--no-fetch` leaves
/// `web_fetch` out, background jobs can be off), and an older prompt that named `read_file` — a tool
/// that no longer exists — is exactly how models were pushed to `cat`, `echo` and `sed` instead of
/// the harness's own tools.
///
/// What is left is the part no tool can say: who the agent is, and how to answer. *Where* it works
/// is appended separately (`harness-core`'s `compose_system_prompt` names the session workspace and
/// its path), because only that layer knows the session.
pub fn default_system_prompt() -> &'static str {
    "You are a helpful assistant running inside the harness. Keep answers concise."
}

/// Command-line flags managed by `harness-config`.
///
/// Parsed with [`clap`]; [`Config::from_args`] drives the resolution. This is the
/// one set of flags for the whole harness: front-end bind settings **and** the
/// agent connection settings.
#[derive(Parser, Debug, Clone, Default)]
#[command(
    name = "harness-config",
    about = "Resolves bind settings, RDH_* env vars, and config.yml (read-only)."
)]
pub struct ConfigArgs {
    // --- Front-end bind settings (what harness-httpd serves on) ---
    /// IP address to bind the front-end server to. Overrides the environment and the config file.
    #[arg(long)]
    pub ip: Option<String>,

    /// Port to bind the front-end server to. Overrides the environment and the config file.
    #[arg(long)]
    pub port: Option<u16>,

    /// The **container admin port**: a second listener that speaks the Docker API and nothing else,
    /// mutual-TLS with a client certificate minted from the harness's own CA
    /// (`specs/feature-sandboxed-containers.md` §6.1). Off by default, and never the front-end
    /// API's port: exposing one must never expose the other.
    #[arg(long = "docker-port")]
    pub docker_port: Option<u16>,
    /// How many extra uids a **container** maps, from the operator's `/etc/subuid` range
    /// ([`DEFAULT_CONTAINER_UID_RANGE`], the whole 65536-id block, by default). A range is what lets
    /// a program that drops privileges — apt's `_apt` user is the one that asked for this — work
    /// inside a container, and it needs the `uidmap` package on the host (`newuidmap`/`newgidmap`),
    /// because the kernel lets an unprivileged process write exactly one line of its own id map.
    /// `--container-uid-range 0` keeps the one-uid mapping (the operator's own), which needs neither.
    #[arg(long = "container-uid-range")]
    pub container_uid_range: Option<u32>,

    /// Turn **off** the real BuildKit builder (`specs/buildkit-support.md`). It is the deployment's
    /// default build path: `/_ping` advertises `Builder-Version: 2` and a plain `docker build` is served
    /// by the workspace's own per-workspace rootless `buildkitd` (an image-administrator can also start
    /// it and drive it with `docker buildx --driver remote`). With this off, `/_ping` answers
    /// `Builder-Version: 1` — so buildx falls back to the builder container this harness never runs —
    /// and the BuildKit routes refuse with a sentence saying to turn it back on.
    #[arg(long = "no-buildkit", action = clap::ArgAction::SetTrue)]
    pub no_buildkit: Option<bool>,

    /// Make a build's **base images** come only from the harness store. Either way a build's `FROM`
    /// resolves against the workspace's store first; with this off, an image the store does not hold is
    /// an error rather than a download (`specs/buildkit-support.md` §5.5). On by default, so a build may
    /// pull what the store lacks through the workspace's own slirp sandbox.
    #[arg(long = "no-buildkit-pull-through", action = clap::ArgAction::SetTrue)]
    pub no_buildkit_pull_through: Option<bool>,

    /// PEM certificate (chain) the HTTPS server presents. The harness has no plaintext mode, so this
    /// and `--tls-key` must point at a usable pair — `handyman-cert` makes one.
    #[arg(long)]
    pub tls_cert: Option<String>,

    /// PEM private key that goes with `--tls-cert`.
    #[arg(long)]
    pub tls_key: Option<String>,

    /// The GPU device classes a workspace's `gpu` switch may reach: a comma-separated list of
    /// `render`, `nvidia`, `kfd`, or `all`/`none`. The workspace switch grants nothing beyond this.
    #[arg(long = "gpu-classes")]
    pub gpu_classes: Option<String>,

    /// A directory to look for `qemu-system-<arch>` in, before `PATH`. The harness refuses a
    /// workspace's machines with a sentence when the binary an image's architecture needs is missing.
    #[arg(long = "qemu-dir")]
    pub qemu_dir: Option<String>,

    /// The accelerator a machine may use: `auto` (KVM when `/dev/kvm` opens, TCG otherwise), `kvm`
    /// (a host without it is a refusal) or `tcg` (never try KVM).
    #[arg(long = "vm-accel")]
    pub vm_accel: Option<String>,

    /// What happens to running machines when the harness exits: `stop` (the default) or `leave`
    /// (deliberately detached guests — the status says so).
    #[arg(long = "vm-shutdown")]
    pub vm_shutdown: Option<String>,

    /// The internal subnet the machines live in, as CIDR (`10.177.0.0/16`). It never exists on a host
    /// interface: it lives only inside `harness-vm-network`'s relay.
    #[arg(long = "vm-subnet")]
    pub vm_subnet: Option<String>,

    /// The machines' internal **IPv6** subnet, as CIDR (`fd10:177::/64`). Unique-local addresses that
    /// exist on no interface; the guests' ULA lives only inside the relay.
    #[arg(long = "vm-subnet6")]
    pub vm_subnet6: Option<String>,

    /// Who may reach whom between machines: `none`, `per-workspace` (the default) or `all` (no machine
    /// reaches any other).
    #[arg(long = "vm-isolation")]
    pub vm_isolation: Option<String>,
    // --- Todo list concurrency discipline ---
    /// Whether several todos may be `in_progress` at the same time. `true` suits
    /// parallel subagents/workflows; the default (strict) keeps at most one active
    /// task. Adapts the `todo_write` tool's description and its runtime check.
    #[arg(long = "allow-parallel-in-progress", action = clap::ArgAction::SetTrue)]
    pub allow_parallel_in_progress: Option<bool>,

    // --- Background jobs ---
    /// Turn **off** background execution: `bash(run_in_background: true)` is then
    /// rejected with `BACKGROUND_DISABLED`. Background jobs are enabled by default.
    #[arg(long = "no-background-jobs", action = clap::ArgAction::SetTrue)]
    pub no_background_jobs: Option<bool>,

    /// How many consecutive autonomous turns the harness may open to deliver
    /// background-job completion notices while the user is away. `0` disables the
    /// automatic wakeups entirely (notices wait for the next user message).
    #[arg(long = "max-consecutive-wakes")]
    pub max_consecutive_wakes: Option<u32>,

    // --- Web fetch (`web_fetch`) ---
    /// Turn **off** the `web_fetch` tool: it is then not registered at all, and the model
    /// never sees it. Enabled by default.
    #[arg(long = "no-fetch", action = clap::ArgAction::SetTrue)]
    pub no_fetch: Option<bool>,

    /// The `web_fetch` tool-call budget, in milliseconds. The harness aborts a fetch that
    /// outlasts it (the deadline covers DNS, redirects and the body read).
    #[arg(long = "fetch-timeout-ms")]
    pub fetch_timeout_ms: Option<u64>,

    /// Hard cap on the characters of one `web_fetch` result (citation, banner, body and any
    /// truncation footer together).
    #[arg(long = "fetch-max-output-chars")]
    pub fetch_max_output_chars: Option<usize>,

    /// Cap on the raw response body a `web_fetch` will read, in bytes.
    #[arg(long = "fetch-max-response-bytes")]
    pub fetch_max_response_bytes: Option<usize>,

    /// Cap on the decoded body of a `web_fetch`, in characters, before markdown conversion.
    #[arg(long = "fetch-max-body-chars")]
    pub fetch_max_body_chars: Option<usize>,

    /// How many same-origin redirect hops a `web_fetch` may follow.
    #[arg(long = "fetch-max-redirects")]
    pub fetch_max_redirects: Option<usize>,

    /// The `User-Agent` a `web_fetch` sends (the fetch is otherwise anonymous).
    #[arg(long = "fetch-user-agent")]
    pub fetch_user_agent: Option<String>,

    // --- Context window override ---
    /// Force **every** session/model to use this context window (in tokens)
    /// instead of the built-in default. Intended for tests that need compaction
    /// to fire quickly, e.g. `--force-ctx-size 4096`. Unset (the default) keeps
    /// the built-in window; `0` is ignored.
    #[arg(long = "force-ctx-size")]
    pub force_ctx_size: Option<u64>,

    // --- Workspace instructions (`AGENTS.md`) ---
    /// Byte budget for one rendered workspace-instruction message (the
    /// `AGENTS.md`/`CLAUDE.md` baseline and its deltas). Broader files are omitted
    /// whole before the most specific one is truncated. Defaults to 65536.
    #[arg(long = "instructions-max-bytes")]
    pub instructions_max_bytes: Option<usize>,

    // --- Persistence ---
    /// Directory the harness database lives in (workspace + session files).
    /// Overrides the environment and the config file.
    #[arg(long = "database-dir")]
    pub database_dir: Option<String>,

    // --- System prompt ---
    /// System prompt injected into every conversation. Overrides the config file.
    #[arg(long = "system-prompt")]
    pub system_prompt: Option<String>,

    // --- Log level ---
    /// Log level for the harness logger: one of `trace`, `debug`, `info`,
    /// `warning`, `error`. Overrides the config file.
    #[arg(long)]
    pub log_level: Option<String>,

    /// Path to the (read-only) YAML config file to read from.
    #[arg(long = "config-path", visible_alias = "config", default_value = "temp/config.yml")]
    pub config_path: String,
}

/// Errors that can occur while initializing a [`Config`].
#[derive(Debug)]
pub enum ConfigError {
    /// The config file could not be read.
    Io(std::io::Error),

    /// The config file could not be parsed as YAML.
    Yaml(serde_yaml::Error),

    /// Two resolved values contradict each other — a deployment that would not mean what it says.
    /// The container admin port being the front-end API's own is the first of these: the spec makes
    /// the two listeners separate on purpose (§6.1), and a harness that quietly served both on one
    /// port would expose full container control to whatever can already reach the API.
    Conflict(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config file error: {e}"),
            ConfigError::Yaml(e) => write!(f, "config parse error: {e}"),
            ConfigError::Conflict(sentence) => write!(f, "{sentence}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Io(e) => Some(e),
            ConfigError::Yaml(e) => Some(e),
            // A contradiction is our own sentence, whole: there is nothing underneath it to walk to.
            ConfigError::Conflict(_) => None,
        }
    }
}

impl From<std::io::Error> for ConfigError {
    fn from(value: std::io::Error) -> Self {
        ConfigError::Io(value)
    }
}

impl From<serde_yaml::Error> for ConfigError {
    fn from(value: serde_yaml::Error) -> Self {
        ConfigError::Yaml(value)
    }
}

/// The on-disk shape of a config file, e.g. a top-level `ip`/`port`, and then
/// `system_prompt`, `log_level` and the deployment switches:
///
/// ```yaml
/// ip: "..."
/// port: 8080
/// system_prompt: "..."
/// log_level: "debug"
/// force_ctx_size: 4096
/// instructions_max_bytes: 65536
/// ```
///
/// Missing keys deserialize to `None` (so a partial file only overrides the keys
/// it actually contains).
#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    docker_port: Option<u16>,
    #[serde(default)]
    container_uid_range: Option<u32>,
    #[serde(default)]
    buildkit: Option<bool>,
    /// Whether a build may pull a base image the store does not hold (`--no-buildkit-pull-through`).
    buildkit_pull_through: Option<bool>,
    #[serde(default)]
    tls_cert: Option<String>,
    #[serde(default)]
    tls_key: Option<String>,
    #[serde(default)]
    gpu_classes: Option<String>,
    #[serde(default)]
    qemu_dir: Option<String>,
    #[serde(default)]
    vm_accel: Option<String>,
    #[serde(default)]
    vm_shutdown: Option<String>,
    #[serde(default)]
    vm_subnet: Option<String>,
    #[serde(default)]
    vm_subnet6: Option<String>,
    #[serde(default)]
    vm_isolation: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    log_level: Option<String>,
    #[serde(default)]
    force_ctx_size: Option<u64>,
    #[serde(default)]
    allow_parallel_in_progress: Option<bool>,
    #[serde(default)]
    background_jobs: Option<bool>,
    #[serde(default)]
    max_consecutive_wakes: Option<u32>,
    #[serde(default)]
    instructions_max_bytes: Option<usize>,
    #[serde(default)]
    fetch: Option<bool>,
    #[serde(default)]
    fetch_timeout_ms: Option<u64>,
    #[serde(default)]
    fetch_max_output_chars: Option<usize>,
    #[serde(default)]
    fetch_max_response_bytes: Option<usize>,
    #[serde(default)]
    fetch_max_body_chars: Option<usize>,
    #[serde(default)]
    fetch_max_redirects: Option<usize>,
    #[serde(default)]
    fetch_user_agent: Option<String>,
}

/// A resolved, read-only configuration reader.
///
/// Build one with [`Config::from_args`], then hand it to the libraries that need
/// it. This is the only way to read the configuration — the YAML file itself is
/// never touched directly by any other crate.
#[derive(Debug, Clone)]
pub struct Config {
    ip: String,
    port: u16,
    /// The container admin port (§6.1), when the operator asked for one. `None` is the default: the
    /// admin surface is a second door onto full container control, so it is closed unless named.
    docker_port: Option<u16>,
    /// How many extra uids a container maps from the operator's `/etc/subuid` range
    /// ([`DEFAULT_CONTAINER_UID_RANGE`] unless the operator changed it; 0 for the one-uid mapping).
    container_uid_range: u32,
    /// Whether the real BuildKit builder is served (`specs/buildkit-support.md`). **On by default**:
    /// an image-administrator workspace can start its own rootless daemon. `--no-buildkit` turns the
    /// endpoint off, leaving the legacy Dockerfile engine.
    buildkit: bool,
    /// Whether a build may pull a base image the **store does not hold**: the store is the first source
    /// either way, and this decides what happens on a miss — the configured upstream registries, or a
    /// sentence. **On by default**; `--no-buildkit-pull-through` makes the store the only source.
    buildkit_pull_through: bool,
    /// The certificate chain the HTTPS server presents.
    tls_cert: PathBuf,
    /// The private key that goes with it.
    tls_key: PathBuf,
    /// The GPU device classes a workspace switch may reach (`render,nvidia,kfd`, or `none`).
    /// Kept as the operator wrote it; `harness-sandbox` parses and validates it at startup.
    gpu_classes: String,
    /// Where to look for QEMU binaries, before `PATH`.
    qemu_dir: Option<PathBuf>,
    /// The accelerator ceiling for machines (`auto`, `kvm`, `tcg`).
    vm_accel: String,
    /// What happens to machines when the harness exits (`stop`, `leave`).
    vm_shutdown: String,
    /// The machines' internal subnet, as CIDR.
    vm_subnet: String,
    /// The machines' internal IPv6 subnet, as CIDR.
    vm_subnet6: String,
    /// Who may reach whom between machines.
    vm_isolation: String,
    system_prompt: String,
    log_level: String,
    config_path: PathBuf,
    database_dir: PathBuf,
    /// Forced context window for every session/model, when the operator set one.
    force_ctx_size: Option<u64>,
    /// Whether several todos may be `in_progress` concurrently (the `todo_write`
    /// deployment discipline). Strict (`false`) by default.
    allow_parallel_in_progress: bool,
    /// Whether `bash(run_in_background: true)` is allowed at all. Enabled by default.
    background_jobs: bool,
    fetch: bool,
    fetch_timeout_ms: u64,
    fetch_max_output_chars: usize,
    fetch_max_response_bytes: usize,
    fetch_max_body_chars: usize,
    fetch_max_redirects: usize,
    fetch_user_agent: String,
    /// The consecutive autonomous-wake budget for background-job notices (spec §4.5).
    max_consecutive_wakes: u32,
    /// Byte budget for one rendered workspace-instruction message.
    instructions_max_bytes: usize,
}

impl Config {
    /// The resolved bind IP, e.g. `"127.0.0.1"`.
    pub fn ip(&self) -> &str {
        &self.ip
    }

    /// The resolved bind port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The container admin port (`--docker-port` / `RDH_DOCKER_PORT`), when the deployment serves the
    /// Docker admin surface (`specs/feature-sandboxed-containers.md` §6.1).
    ///
    /// `None` — the default — means the admin surface is not served at all, which is a different thing
    /// from serving it and refusing everyone: nothing listens, so nothing can be probed.
    pub fn docker_port(&self) -> Option<u16> {
        self.docker_port
    }

    /// How many extra uids a container maps from the operator's `/etc/subuid` range
    /// ([`DEFAULT_CONTAINER_UID_RANGE`] unless the operator changed it; 0 = one uid).
    pub fn container_uid_range(&self) -> u32 {
        self.container_uid_range
    }

    /// Whether the real BuildKit builder is served (`specs/buildkit-support.md`). On unless
    /// `--no-buildkit` / `RDH_BUILDKIT=false` / `buildkit: false` turned it off.
    pub fn buildkit(&self) -> bool {
        self.buildkit
    }

    /// Whether a build may pull a base image the store does not hold. On unless
    /// `--no-buildkit-pull-through` / `RDH_BUILDKIT_PULL_THROUGH=false` / `buildkit_pull_through: false`
    /// turned it off — in which case the store is the only source and a miss answers `not found`.
    pub fn buildkit_pull_through(&self) -> bool {
        self.buildkit_pull_through
    }

    /// The fully-qualified address string the front-end binds to, e.g. `"127.0.0.1:8080"`.
    pub fn addr(&self) -> String {
        format!("{}:{}", self.ip, self.port)
    }

    /// The `https://host:port` URL the front end is reached at (what the operator opens).
    pub fn url(&self) -> String {
        format!("https://{}:{}", self.ip, self.port)
    }

    /// The PEM certificate (chain) the HTTPS server presents.
    pub fn tls_cert_path(&self) -> &Path {
        &self.tls_cert
    }

    /// The PEM private key that goes with [`tls_cert_path`](Self::tls_cert_path).
    pub fn tls_key_path(&self) -> &Path {
        &self.tls_key
    }

    /// The GPU device classes a workspace's switch may reach, as the operator wrote them.
    pub fn gpu_classes(&self) -> &str {
        &self.gpu_classes
    }

    /// A directory to find QEMU binaries in, before `PATH`.
    pub fn qemu_dir(&self) -> Option<&Path> {
        self.qemu_dir.as_deref()
    }

    /// The accelerator ceiling for machines, as the operator wrote it.
    pub fn vm_accel(&self) -> &str {
        &self.vm_accel
    }

    /// What happens to machines when the harness exits, as the operator wrote it.
    pub fn vm_shutdown(&self) -> &str {
        &self.vm_shutdown
    }

    /// The machines' internal subnet, as CIDR (`10.177.0.0/16`), as the operator wrote it.
    pub fn vm_subnet(&self) -> &str {
        &self.vm_subnet
    }

    /// The machines' internal IPv6 subnet, as CIDR (`fd10:177::/64`), as the operator wrote it.
    pub fn vm_subnet6(&self) -> &str {
        &self.vm_subnet6
    }

    /// Who may reach whom between machines, as the operator wrote it.
    pub fn vm_isolation(&self) -> &str {
        &self.vm_isolation
    }

    /// Whether several todos may be `in_progress` concurrently.
    pub fn allow_parallel_in_progress(&self) -> bool {
        self.allow_parallel_in_progress
    }

    /// Whether background execution is enabled (`bash(run_in_background: true)`).
    pub fn background_jobs(&self) -> bool {
        self.background_jobs
    }

    /// How many consecutive autonomous turns may be opened to deliver background-job
    /// completion notices (spec §4.5).
    pub fn max_consecutive_wakes(&self) -> u32 {
        self.max_consecutive_wakes
    }

    /// Whether the `web_fetch` tool is registered for this deployment.
    pub fn webfetch(&self) -> bool {
        self.fetch
    }

    /// The `web_fetch` tool-call budget, in milliseconds.
    pub fn fetch_timeout_ms(&self) -> u64 {
        self.fetch_timeout_ms
    }

    /// The cap on the characters of one `web_fetch` result.
    pub fn fetch_max_output_chars(&self) -> usize {
        self.fetch_max_output_chars
    }

    /// The cap on a `web_fetch` response body, in bytes.
    pub fn fetch_max_response_bytes(&self) -> usize {
        self.fetch_max_response_bytes
    }

    /// The cap on a decoded `web_fetch` body, in characters.
    pub fn fetch_max_body_chars(&self) -> usize {
        self.fetch_max_body_chars
    }

    /// How many same-origin redirect hops a `web_fetch` may follow.
    pub fn fetch_max_redirects(&self) -> usize {
        self.fetch_max_redirects
    }

    /// The `User-Agent` a `web_fetch` sends.
    pub fn fetch_user_agent(&self) -> &str {
        &self.fetch_user_agent
    }

    /// The byte budget for one rendered workspace-instruction message.
    pub fn instructions_max_bytes(&self) -> usize {
        self.instructions_max_bytes
    }

    /// The directory the harness database (workspace + session files) lives in.
    pub fn database_dir(&self) -> &Path {
        &self.database_dir
    }

    /// The system prompt injected into every conversation.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// The resolved log level string (`trace`, `debug`, `info`, `warning`,
    /// `error`). Consumed by `harness-log`, which parses it into a level.
    pub fn log_level(&self) -> &str {
        &self.log_level
    }

    /// The path the values were resolved against (informational; never written).
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The operator-forced context window (tokens), or `None` to use the built-in
    /// default. When set, every session/model reports this window instead — the
    /// test hook that makes compaction fire with a small `--force-ctx-size`.
    pub fn force_ctx_size(&self) -> Option<u64> {
        self.force_ctx_size
    }

    /// Resolve the configuration from parsed CLI [`ConfigArgs`].
    ///
    /// Precedence per value: argument → `RDH_*` environment variable → the YAML
    /// file → the crate default. The file is read only; it is never written.
    pub fn from_args(args: ConfigArgs) -> Result<Self, ConfigError> {
        let config_path = PathBuf::from(&args.config_path);
        let file = load_file_config(&config_path)?;

        let ip = args
            .ip
            .or_else(|| env_string(&format!("{ENV_PREFIX}IP")))
            .or_else(|| file.ip.clone())
            .unwrap_or_else(|| DEFAULT_IP.to_string());

        let port = args
            .port
            .or_else(|| env_u16(&format!("{ENV_PREFIX}PORT")))
            .or(file.port)
            .unwrap_or(DEFAULT_PORT);

        // The container admin port. Off unless the operator names one, and never the front-end API's
        // port: two doors onto the same machine, so that exposing one never exposes the other.
        let docker_port = args
            .docker_port
            .or_else(|| env_u16(&format!("{ENV_PREFIX}DOCKER_PORT")))
            .or(file.docker_port)
            .filter(|port| *port != 0);
        // The container uid range: arg → `RDH_CONTAINER_UID_RANGE` → the file → the recommended block
        // (65536, the whole `/etc/subuid` allocation). An explicit 0 maps the operator's one uid, which
        // is what a host without `uidmap` or without a subuid block wants.
        let container_uid_range = args
            .container_uid_range
            .or_else(|| env_u32(&format!("{ENV_PREFIX}CONTAINER_UID_RANGE")))
            .or(file.container_uid_range)
            .unwrap_or(DEFAULT_CONTAINER_UID_RANGE);
        // BuildKit is the deployment's **default** build path (`specs/buildkit-support.md` §7):
        // `--no-buildkit` is the off switch, and the env/file keys are the positive form, so either
        // source can turn it back on. A host without the pinned binaries still refuses at start time
        // with the install sentence rather than half-serving it.
        let buildkit = match args.no_buildkit {
            Some(true) => false,
            _ => env_bool(&format!("{ENV_PREFIX}BUILDKIT")).or(file.buildkit).unwrap_or(true),
        };
        // On a miss, the configured upstream registries rather than a sentence: a build that cannot find
        // its base image and cannot fetch it is a dead end the operator has to work around by hand.
        let buildkit_pull_through = match args.no_buildkit_pull_through {
            Some(true) => false,
            _ => env_bool(&format!("{ENV_PREFIX}BUILDKIT_PULL_THROUGH"))
                .or(file.buildkit_pull_through)
                .unwrap_or(true),
        };
        if let Some(docker_port) = docker_port {
            if docker_port == port {
                return Err(ConfigError::Conflict(format!(
                    "--docker-port {docker_port} is the front-end API's own port: the container admin surface \
                     is a second listener on a port of its own, because exposing one must never expose the other"
                )));
            }
        }

        let database_dir = args
            .database_dir
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}DATABASE_DIR")))
            .unwrap_or_else(|| DEFAULT_DATABASE_DIR.to_string());

        // The HTTPS pair. There is no plaintext mode, so these always resolve to *something*: the
        // default sits beside the database (where `handyman-cert` writes it), and whether the files
        // are actually there is the server's business — it refuses to start with a sentence naming
        // the helper rather than serving nothing.
        let tls_default_dir = PathBuf::from(&database_dir).join(DEFAULT_TLS_DIR);
        let tls_cert = args
            .tls_cert
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}TLS_CERT")).filter(|v| !v.is_empty()))
            .or_else(|| file.tls_cert.clone().filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| tls_default_dir.join(DEFAULT_TLS_CERT_FILE));
        let tls_key = args
            .tls_key
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}TLS_KEY")).filter(|v| !v.is_empty()))
            .or_else(|| file.tls_key.clone().filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| tls_default_dir.join(DEFAULT_TLS_KEY_FILE));

        // The GPU ceiling. A string here, parsed and validated by the sandbox crate at startup: the
        // vocabulary belongs to the sandbox, and a typo must fail the boot rather than silently
        // narrowing (or widening) what a workspace switch can reach.
        let gpu_classes = args
            .gpu_classes
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}GPU_CLASSES")).filter(|v| !v.is_empty()))
            .or_else(|| file.gpu_classes.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_GPU_CLASSES.to_string());

        // The VM settings. Strings here, parsed by `harness-qemu` at startup: the vocabulary belongs
        // to the machine manager, and a typo must fail the boot rather than silently narrow what the
        // feature does (the GPU ceiling's rule).
        let qemu_dir = args
            .qemu_dir
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}QEMU_DIR")).filter(|v| !v.is_empty()))
            .or_else(|| file.qemu_dir.clone().filter(|v| !v.is_empty()))
            .map(PathBuf::from);
        let vm_accel = args
            .vm_accel
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}VM_ACCEL")).filter(|v| !v.is_empty()))
            .or_else(|| file.vm_accel.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_VM_ACCEL.to_string());
        let vm_shutdown = args
            .vm_shutdown
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}VM_SHUTDOWN")).filter(|v| !v.is_empty()))
            .or_else(|| file.vm_shutdown.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_VM_SHUTDOWN.to_string());
        let vm_subnet = args
            .vm_subnet
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}VM_SUBNET")).filter(|v| !v.is_empty()))
            .or_else(|| file.vm_subnet.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_VM_SUBNET.to_string());
        let vm_subnet6 = args
            .vm_subnet6
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}VM_SUBNET6")).filter(|v| !v.is_empty()))
            .or_else(|| file.vm_subnet6.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_VM_SUBNET6.to_string());
        let vm_isolation = args
            .vm_isolation
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}VM_ISOLATION")).filter(|v| !v.is_empty()))
            .or_else(|| file.vm_isolation.clone().filter(|v| !v.is_empty()))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| DEFAULT_VM_ISOLATION.to_string());
        let system_prompt = args
            .system_prompt
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}SYSTEM_PROMPT")).filter(|v| !v.is_empty()))
            .or_else(|| file.system_prompt.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_system_prompt().to_string());

        let log_level = args
            .log_level
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env_string(&format!("{ENV_PREFIX}LOG_LEVEL")).filter(|v| !v.is_empty()))
            .or_else(|| file.log_level.clone())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_LOG_LEVEL.to_string());

        // A forced context window is opt-in: absent everywhere it stays `None`.
        // `0` is not a usable window (it would disable metering entirely), so it is
        // treated as "unset" rather than silently hiding the status bar.
        let force_ctx_size = args
            .force_ctx_size
            .or_else(|| env_u64(&format!("{ENV_PREFIX}FORCE_CTX_SIZE")))
            .or(file.force_ctx_size)
            .filter(|value| *value > 0);

        // The todo discipline is opt-in: absent everywhere it stays strict (at most
        // one task in progress), which is the safe default for sequential work.
        let allow_parallel_in_progress = args
            .allow_parallel_in_progress
            .or_else(|| env_bool(&format!("{ENV_PREFIX}ALLOW_PARALLEL_IN_PROGRESS")))
            .or(file.allow_parallel_in_progress)
            .unwrap_or(false);

        // Background jobs are on by default; the flag is the operator's off switch and
        // the env/file keys are the positive form, so either source can set it.
        let background_jobs = match args.no_background_jobs {
            Some(true) => false,
            _ => env_bool(&format!("{ENV_PREFIX}BACKGROUND_JOBS")).or(file.background_jobs).unwrap_or(true),
        };
        // The wake budget is a small cap, not a switch: `0` is meaningful (no automatic
        // wakeups, notices wait for the user), so it is kept rather than defaulted away.
        let max_consecutive_wakes = args
            .max_consecutive_wakes
            .or_else(|| env_u32(&format!("{ENV_PREFIX}MAX_CONSECUTIVE_WAKES")))
            .or(file.max_consecutive_wakes)
            .unwrap_or(DEFAULT_MAX_CONSECUTIVE_WAKES);

        // The instruction budget is a cap, not a switch: absent everywhere it keeps
        // the built-in 64 KiB default, and `0` is ignored as unusable.
        let instructions_max_bytes = args
            .instructions_max_bytes
            .or_else(|| env_usize(&format!("{ENV_PREFIX}INSTRUCTIONS_MAX_BYTES")))
            .or(file.instructions_max_bytes)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_INSTRUCTIONS_MAX_BYTES);

        // `web_fetch` is on by default; `--no-fetch` is the operator's off switch and the
        // env/file keys are the positive form, so either source can set it.
        let fetch = match args.no_fetch {
            Some(true) => false,
            _ => env_bool(&format!("{ENV_PREFIX}FETCH")).or(file.fetch).unwrap_or(true),
        };
        // The bounds are caps, not switches: a `0` is ignored as unusable, and everything falls
        // back to the spec's documented default.
        let fetch_timeout_ms = args
            .fetch_timeout_ms
            .or_else(|| env_u64(&format!("{ENV_PREFIX}FETCH_TIMEOUT_MS")))
            .or(file.fetch_timeout_ms)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_FETCH_TIMEOUT_MS);
        let fetch_max_output_chars = args
            .fetch_max_output_chars
            .or_else(|| env_usize(&format!("{ENV_PREFIX}FETCH_MAX_OUTPUT_CHARS")))
            .or(file.fetch_max_output_chars)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_FETCH_MAX_OUTPUT_CHARS);
        let fetch_max_response_bytes = args
            .fetch_max_response_bytes
            .or_else(|| env_usize(&format!("{ENV_PREFIX}FETCH_MAX_RESPONSE_BYTES")))
            .or(file.fetch_max_response_bytes)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_FETCH_MAX_RESPONSE_BYTES);
        let fetch_max_body_chars = args
            .fetch_max_body_chars
            .or_else(|| env_usize(&format!("{ENV_PREFIX}FETCH_MAX_BODY_CHARS")))
            .or(file.fetch_max_body_chars)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_FETCH_MAX_BODY_CHARS);
        let fetch_max_redirects = args
            .fetch_max_redirects
            .or_else(|| env_usize(&format!("{ENV_PREFIX}FETCH_MAX_REDIRECTS")))
            .or(file.fetch_max_redirects)
            .unwrap_or(DEFAULT_FETCH_MAX_REDIRECTS);
        let fetch_user_agent = args
            .fetch_user_agent
            .or_else(|| env_string(&format!("{ENV_PREFIX}FETCH_USER_AGENT")))
            .or(file.fetch_user_agent)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_FETCH_USER_AGENT.to_string());

        Ok(Config {
            ip,
            port,
            docker_port,
            container_uid_range,
            buildkit,
            buildkit_pull_through,
            tls_cert,
            tls_key,
            gpu_classes,
            qemu_dir,
            vm_accel,
            vm_shutdown,
            vm_subnet,
            vm_subnet6,
            vm_isolation,
            system_prompt,
            log_level,
            config_path,
            database_dir: PathBuf::from(database_dir),
            force_ctx_size,
            allow_parallel_in_progress,
            background_jobs,
            max_consecutive_wakes,
            instructions_max_bytes,
            fetch,
            fetch_timeout_ms,
            fetch_max_output_chars,
            fetch_max_response_bytes,
            fetch_max_body_chars,
            fetch_max_redirects,
            fetch_user_agent,
        })
    }
}

/// Load and parse the YAML config file, returning an empty [`FileConfig`] when the
/// file does not exist. Returns an error only if the file exists but cannot be read
/// or parsed. Never writes.
fn load_file_config(path: &Path) -> Result<FileConfig, ConfigError> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    let data = std::fs::read_to_string(path)?;
    Ok(serde_yaml::from_str(&data)?)
}

/// Read an environment variable, ignoring a blank value.
fn env_string(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// Read an unsigned 16-bit integer environment variable, ignoring a blank value.
fn env_u16(name: &str) -> Option<u16> {
    env_string(name).and_then(|value| value.trim().parse().ok())
}

/// Read an unsigned 64-bit integer environment variable, ignoring a blank value.
fn env_u64(name: &str) -> Option<u64> {
    env_string(name).and_then(|value| value.trim().parse().ok())
}

/// The default consecutive-wake budget for background-job notices (spec §4.5).
pub const DEFAULT_MAX_CONSECUTIVE_WAKES: u32 = 3;

// The `web_fetch` bounds. These are the values the web-fetch spec documents, and the same table
// `harness-webfetch-tools::FetchLimits::default()` carries: config cannot depend on a capability
// crate that itself depends on `harness-config` (through `harness-client`), so the app — which
// depends on both — asserts the two agree (see `app/src/main.rs`'s tests).
/// The default `web_fetch` tool-call budget, in milliseconds.
pub const DEFAULT_FETCH_TIMEOUT_MS: u64 = 30_000;
/// The default cap on the characters of one `web_fetch` result.
pub const DEFAULT_FETCH_MAX_OUTPUT_CHARS: usize = 200_000;
/// The default cap on a `web_fetch` response body, in bytes (5 MB).
pub const DEFAULT_FETCH_MAX_RESPONSE_BYTES: usize = 5_000_000;
/// The default cap on a decoded `web_fetch` body, in characters.
pub const DEFAULT_FETCH_MAX_BODY_CHARS: usize = 100_000;
/// The default `web_fetch` redirect budget.
pub const DEFAULT_FETCH_MAX_REDIRECTS: usize = 5;
/// The default `web_fetch` `User-Agent`.
pub const DEFAULT_FETCH_USER_AGENT: &str = "Harness-WebFetch/1.0";

/// Read an unsigned `usize` environment variable, ignoring a blank value.
fn env_usize(name: &str) -> Option<usize> {
    env_string(name).and_then(|value| value.trim().parse().ok())
}

/// Read an unsigned `u32` environment variable, ignoring a blank value.
fn env_u32(name: &str) -> Option<u32> {
    env_string(name).and_then(|value| value.trim().parse().ok())
}

/// Read a boolean environment variable: `1/true/yes/on` are true, `0/false/no/off`
/// false, anything else (or blank) is treated as unset.
fn env_bool(name: &str) -> Option<bool> {
    match env_string(name)?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A process-scoped scratch file on the system temp dir so parallel tests
    /// never clash and the path resolves regardless of the test CWD.
    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("harness-config-{tag}-{}.yml", std::process::id()))
    }

    /// Write `contents` to a fresh scratch file and return its path.
    fn write_file(tag: &str, contents: &str) -> PathBuf {
        let path = temp_file(tag);
        std::fs::write(&path, contents).expect("write scratch config");
        path
    }

    /// Build `ConfigArgs` with only the bind settings set; every deployment/prompt
    /// flag is `None` so resolution falls through to env / file / defaults.
    fn args_over(path: &Path, ip: Option<String>, port: Option<u16>) -> ConfigArgs {
        ConfigArgs {
            ip,
            port,
            force_ctx_size: None,
            allow_parallel_in_progress: None,
            no_background_jobs: None,
            max_consecutive_wakes: None,
            instructions_max_bytes: None,
            system_prompt: None,
            log_level: None,
            database_dir: None,
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        }
    }

    // `std::env::set_var`/`remove_var` are `unsafe` in edition 2024.
    fn set_env(tag: &str, value: &str) {
        unsafe { std::env::set_var(tag, value) }
    }
    fn unset_env(tag: &str) {
        unsafe { std::env::remove_var(tag) }
    }

    /// Env vars are process-global mutable state, so every test that reads or sets
    /// them takes this lock and serializes — otherwise parallel tests race on them
    /// and the assertions become non-deterministic.
    fn scope() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap()
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn bind_arg_wins_over_env_and_yaml() {
        let _s = scope();
        let env = format!("RDH_ARGWINS_IP_{}", std::process::id());
        set_env(&env, "from-env");
        set_env("RDH_TEST_PORT", "7000");

        let path = write_file("arg_wins", r#"ip: 9.9.9.9
port: 1"#);
        let config = Config::from_args(args_over(
            &path,
            Some("1.2.3.4".to_string()),
            Some(5555),
        ))
        .expect("valid");

        assert_eq!(config.ip(), "1.2.3.4");
        assert_eq!(config.port(), 5555);
        assert_eq!(config.addr(), "1.2.3.4:5555");

        std::fs::remove_file(&path).ok();
        unset_env(&env);
        unset_env("RDH_TEST_PORT");
    }

    #[test]
    fn bind_env_wins_over_yaml_but_arg_beats_env() {
        let _s = scope();
        let path = write_file("env_wins", r#"ip: 9.9.9.9
port: 1"#);

        set_env("RDH_IP", "5.5.5.5");
        set_env("RDH_PORT", "8888");

        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.ip(), "5.5.5.5");
        assert_eq!(config.port(), 8888);

        let with_arg = Config::from_args(args_over(
            &path,
            Some("8.8.8.8".to_string()),
            Some(4242),
        ))
        .expect("valid");
        assert_eq!(with_arg.ip(), "8.8.8.8");
        assert_eq!(with_arg.port(), 4242);

        std::fs::remove_file(&path).ok();
        unset_env("RDH_IP");
        unset_env("RDH_PORT");
    }

    #[test]
    fn bind_yaml_used_when_no_arg_or_env() {
        let _s = scope();
        unset_env("RDH_IP");
        unset_env("RDH_PORT");

        let path = write_file("yaml_only", r#"ip: 10.0.0.7
port: 4321"#);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.ip(), "10.0.0.7");
        assert_eq!(config.port(), 4321);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn partial_yaml_overrides_only_present_keys() {
        let _s = scope();
        unset_env("RDH_IP");
        unset_env("RDH_PORT");

        let path = write_file("partial", r#"port: 6000"#);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.ip(), DEFAULT_IP);
        assert_eq!(config.port(), 6000);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_tls_pair_resolves_beside_the_database_unless_something_names_it() {
        // The harness has no plaintext mode, so these two always resolve. The default is the
        // certificate directory inside the database — exactly where `handyman-cert` writes when it
        // is run without arguments — and an operator can point them anywhere.
        let _s = scope();
        unset_env("RDH_TLS_CERT");
        unset_env("RDH_TLS_KEY");
        unset_env("RDH_DATABASE_DIR");
        let path = write_file("tls_args", "");

        let default = Config::from_args(ConfigArgs {
            database_dir: Some("/data/db".to_string()),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(default.tls_cert_path(), Path::new("/data/db/tls/cert.pem"));
        assert_eq!(default.tls_key_path(), Path::new("/data/db/tls/key.pem"));
        assert_eq!(default.url(), "https://127.0.0.1:8080", "the operator's URL is https");

        // …and with nothing set at all, the bundled development default.
        let bundled = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(
            bundled.tls_cert_path(),
            Path::new(DEFAULT_DATABASE_DIR).join(DEFAULT_TLS_DIR).join(DEFAULT_TLS_CERT_FILE),
        );

        // An argument wins over everything.
        let by_arg = Config::from_args(ConfigArgs {
            tls_cert: Some("/etc/harness/cert.pem".to_string()),
            tls_key: Some("/etc/harness/key.pem".to_string()),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.tls_cert_path(), Path::new("/etc/harness/cert.pem"));
        assert_eq!(by_arg.tls_key_path(), Path::new("/etc/harness/key.pem"));

        // Then the environment…
        set_env("RDH_TLS_CERT", "/env/cert.pem");
        set_env("RDH_TLS_KEY", "/env/key.pem");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(by_env.tls_cert_path(), Path::new("/env/cert.pem"));
        assert_eq!(by_env.tls_key_path(), Path::new("/env/key.pem"));
        unset_env("RDH_TLS_CERT");
        unset_env("RDH_TLS_KEY");

        // …then the config file.
        let file = write_file("tls_file", "tls_cert: /file/cert.pem\ntls_key: /file/key.pem\n");
        let by_file = Config::from_args(args_over(&file, None, None)).expect("valid");
        assert_eq!(by_file.tls_cert_path(), Path::new("/file/cert.pem"));
        assert_eq!(by_file.tls_key_path(), Path::new("/file/key.pem"));

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn the_vm_settings_resolve_and_default_to_something_workable() {
        // The machine manager's deployment knobs (specs/qemu-vms-specs.md §0.2, §3.1): where QEMU is,
        // which accelerator may be used, which network, and what happens to machines at exit. Strings
        // here, parsed by `harness-qemu` at startup so a typo fails the boot.
        let _s = scope();
        for name in ["RDH_QEMU_DIR", "RDH_VM_ACCEL", "RDH_VM_SUBNET", "RDH_VM_ISOLATION", "RDH_VM_SHUTDOWN"] {
            unset_env(name);
        }
        let path = write_file("vm_settings", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(default.qemu_dir(), None, "QEMU is found on PATH unless an operator says otherwise");
        assert_eq!(default.vm_accel(), "auto");
        assert_eq!(default.vm_shutdown(), "stop", "machines stop with the harness by default");

        let by_arg = Config::from_args(ConfigArgs {
            qemu_dir: Some("/opt/qemu/bin".to_string()),
            vm_accel: Some("tcg".to_string()),
            vm_shutdown: Some("leave".to_string()),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.qemu_dir(), Some(Path::new("/opt/qemu/bin")));
        assert_eq!(by_arg.vm_accel(), "tcg");
        assert_eq!(by_arg.vm_shutdown(), "leave");

        assert_eq!(default.vm_subnet(), "10.177.0.0/16");
        assert_eq!(default.vm_subnet6(), "fd10:177::/64");
        assert_eq!(default.vm_isolation(), "per-workspace");
        // A command's network is not a setting: every command joins its workspace's network
        // (`specs/qemu-vms-specs.md` §4.11), with the internet through the relay and no route to this
        // host — there is no mode to ask for and no fallback to ask out of.

        set_env("RDH_VM_ACCEL", "kvm");
        set_env("RDH_VM_SUBNET", "10.44.0.0/24");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(by_env.vm_accel(), "kvm");
        assert_eq!(by_env.vm_subnet(), "10.44.0.0/24");
        unset_env("RDH_VM_ACCEL");
        unset_env("RDH_VM_SUBNET");

        let by_arg = Config::from_args(ConfigArgs {
            vm_isolation: Some("none".to_string()),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.vm_isolation(), "none");

        let file = write_file("vm_settings_file", "qemu_dir: /usr/libexec/qemu\nvm_subnet: 10.44.0.0/24\n");
        let by_file = Config::from_args(args_over(&file, None, None)).expect("valid");
        assert_eq!(by_file.qemu_dir(), Some(Path::new("/usr/libexec/qemu")));
        assert_eq!(by_file.vm_subnet(), "10.44.0.0/24");

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&file).ok();
    }

    /// The container uid range (`--container-uid-range` / `RDH_CONTAINER_UID_RANGE`): the recommended
    /// **65536** by default — the whole block a stock `/etc/subuid` gives the operator, which is what a
    /// build that needs apt (its `_apt` user drops privileges) runs with — and resolvable from every
    /// source. An explicit `0` keeps the one-uid mapping, for a host without `uidmap` or a subuid block.
    #[test]
    fn the_container_uid_range_defaults_to_the_recommended_block() {
        let _s = scope();
        unset_env("RDH_CONTAINER_UID_RANGE");
        let path = write_file("container_uid_range", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(
            default.container_uid_range(),
            DEFAULT_CONTAINER_UID_RANGE,
            "the stock block out of the box"
        );
        assert_eq!(default.container_uid_range(), 65_536, "the recommended value is the whole block");

        let by_arg = Config::from_args(ConfigArgs {
            container_uid_range: Some(65536),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.container_uid_range(), 65536, "the flag wins");

        set_env("RDH_CONTAINER_UID_RANGE", "4096");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(by_env.container_uid_range(), 4096, "the environment is next");
        unset_env("RDH_CONTAINER_UID_RANGE");

        let off = Config::from_args(ConfigArgs {
            container_uid_range: Some(0),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(off.container_uid_range(), 0, "an explicit 0 is the one-uid escape hatch");

        let from_file = write_file("container_uid_range_set", "container_uid_range: 2048\n");
        let by_file = Config::from_args(args_over(&from_file, None, None)).expect("valid");
        assert_eq!(by_file.container_uid_range(), 2048, "and the file is read");
    }

    /// A build's base image: the store first, then the registries the operator configured. On out of the
    /// box, so a build that cannot find its base image can still fetch it; `--no-buildkit-pull-through`,
    /// `RDH_BUILDKIT_PULL_THROUGH=false` or `buildkit_pull_through: false` makes the store the only
    /// source, and a miss answers `not found` (`specs/buildkit-support.md` §5.5).
    #[test]
    fn base_image_pull_through_is_the_default_and_can_be_turned_off_from_every_source() {
        let _s = scope();
        unset_env("RDH_BUILDKIT_PULL_THROUGH");
        let path = write_file("buildkit-pull", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(default.buildkit_pull_through(), "a build may pull a base image the store lacks");

        let by_flag = Config::from_args(ConfigArgs {
            no_buildkit_pull_through: Some(true),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert!(!by_flag.buildkit_pull_through(), "--no-buildkit-pull-through makes the store the only source");

        set_env("RDH_BUILDKIT_PULL_THROUGH", "false");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(!by_env.buildkit_pull_through(), "the environment can turn it off");
        unset_env("RDH_BUILDKIT_PULL_THROUGH");
    }

    /// BuildKit is the deployment's **default** build path (`specs/buildkit-support.md`): on out of the
    /// box, turnable off by `--no-buildkit`, `RDH_BUILDKIT=false` or `buildkit: false`, and turnable
    /// back on by either positive source.
    #[test]
    fn buildkit_is_the_default_and_can_be_turned_off_from_every_source() {
        let _s = scope();
        unset_env("RDH_BUILDKIT");
        let path = write_file("buildkit", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(default.buildkit(), "the real BuildKit builder is the default build path");

        let by_flag = Config::from_args(ConfigArgs {
            no_buildkit: Some(true),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert!(!by_flag.buildkit(), "--no-buildkit turns it off");

        set_env("RDH_BUILDKIT", "false");
        let by_env_off = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(!by_env_off.buildkit(), "the environment can turn it off");
        unset_env("RDH_BUILDKIT");

        let from_file = write_file("buildkit_off", "buildkit: false\n");
        let by_file_off = Config::from_args(args_over(&from_file, None, None)).expect("valid");
        assert!(!by_file_off.buildkit(), "and the file can");

        // The positive env form wins over a file that turns it off, and `--no-buildkit` wins over a
        // file that turns it on: the flag is the operator's strongest word.
        set_env("RDH_BUILDKIT", "true");
        let env_on = Config::from_args(args_over(&from_file, None, None)).expect("valid");
        assert!(env_on.buildkit(), "a positive env value wins over the file");
        unset_env("RDH_BUILDKIT");

        let from_file_on = write_file("buildkit_on", "buildkit: true\n");
        let flag_off = Config::from_args(ConfigArgs {
            no_buildkit: Some(true),
            config_path: from_file_on.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert!(!flag_off.buildkit(), "the off flag wins over the file");
    }

    #[test]
    fn the_container_admin_port_is_off_unless_the_operator_names_one() {
        // `--docker-port` is a second door onto full container control
        // (`specs/feature-sandboxed-containers.md` §6.1), so "not asked for" must mean nothing listens
        // — and the resolution has to honour the flag, the environment and the file the way every other
        // value does.
        let _s = scope();
        unset_env("RDH_DOCKER_PORT");
        let path = write_file("docker_port", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(default.docker_port(), None, "the admin surface is closed out of the box");

        let by_arg = Config::from_args(ConfigArgs {
            docker_port: Some(2376),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.docker_port(), Some(2376));

        set_env("RDH_DOCKER_PORT", "2377");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(by_env.docker_port(), Some(2377));
        unset_env("RDH_DOCKER_PORT");

        let file = write_file("docker_port_file", "docker_port: 2378\n");
        let by_file = Config::from_args(args_over(&file, None, None)).expect("valid");
        assert_eq!(by_file.docker_port(), Some(2378));

        // `0` is not a port anybody meant: it resolves to "off" rather than to "some port the kernel
        // picks", which an operator could not point a client at anyway.
        let zero = Config::from_args(ConfigArgs {
            docker_port: Some(0),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(zero.docker_port(), None);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn the_container_admin_port_may_not_be_the_front_end_ap_is_own() {
        // The two listeners are separate on purpose (§6.1): the front-end API is reachable by
        // everything that can reach the harness, and the admin surface is full container control. A
        // deployment that named one port for both would expose the second through the first, so it is
        // refused at resolution — with a sentence naming both, not a silent renumbering.
        let _s = scope();
        unset_env("RDH_DOCKER_PORT");
        let path = write_file("docker_port_conflict", "");
        let err = Config::from_args(ConfigArgs {
            port: Some(8443),
            docker_port: Some(8443),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect_err("one port cannot be both doors");
        let sentence = err.to_string();
        assert!(sentence.contains("8443"), "the refusal names the port: {sentence}");
        assert!(sentence.contains("--docker-port"), "and the flag that caused it: {sentence}");
        assert!(
            sentence.contains("exposing one must never expose the other"),
            "and why it matters: {sentence}"
        );
        // The same number through the environment is refused the same way: the rule is about the
        // resolved values, not about which door the operator used to say it.
        set_env("RDH_DOCKER_PORT", "8443");
        let from_env = Config::from_args(ConfigArgs {
            port: Some(8443),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        });
        assert!(from_env.is_err(), "the resolved pair is what is checked");
        unset_env("RDH_DOCKER_PORT");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_gpu_ceiling_resolves_and_defaults_to_every_class() {
        // The deployment's ceiling, not the workspace's switch: the switch is a boolean that can only
        // reach what this allows, and `none` turns the feature off deployment-wide.
        let _s = scope();
        unset_env("RDH_GPU_CLASSES");
        let path = write_file("gpu_classes", "");

        let default = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(default.gpu_classes(), "render,nvidia,kfd", "every class is reachable out of the box");

        let by_arg = Config::from_args(ConfigArgs {
            gpu_classes: Some("render".to_string()),
            config_path: path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(by_arg.gpu_classes(), "render");

        set_env("RDH_GPU_CLASSES", "none");
        let by_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(by_env.gpu_classes(), "none");
        unset_env("RDH_GPU_CLASSES");

        let file = write_file("gpu_classes_file", "gpu_classes: kfd\n");
        let by_file = Config::from_args(args_over(&file, None, None)).expect("valid");
        assert_eq!(by_file.gpu_classes(), "kfd");

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn defaults_when_no_file_no_arg_no_env() {
        let _s = scope();
        unset_env("RDH_IP");
        unset_env("RDH_PORT");

        let path = temp_file("defaults");
        let _ = std::fs::remove_file(&path);
        assert!(!path.exists());

        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.ip(), DEFAULT_IP);
        assert_eq!(config.port(), DEFAULT_PORT);
        assert_eq!(config.addr(), "127.0.0.1:8080");
        assert_eq!(config.system_prompt().len() > 0, true);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn missing_config_file_is_ok() {
        let _s = scope();
        unset_env("RDH_IP");
        unset_env("RDH_PORT");

        let path = temp_file("missing");
        let _ = std::fs::remove_file(&path);
        let config = Config::from_args(args_over(&path, None, Some(3000))).expect("valid");
        assert_eq!(config.port(), 3000);
        assert_eq!(config.ip(), DEFAULT_IP);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_leftover_agent_block_is_ignored() {
        // Providers are an operator setting in `models-settings.yml` now, so the old
        // `config.yml` `agent:` block has no reader. An existing file that still carries one
        // must keep loading — the key is simply not understood any more.
        let _s = scope();
        let path = write_file(
            "agent_gone",
            r#"ip: 10.0.0.9
agent:
  host: 10.1.2.3
  port: 9090
  model: gpt-4o"#,
        );
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.ip(), "10.0.0.9", "the rest of the file still applies");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_builtin_prompt_leaves_tool_guidance_to_the_tools() {
        // Every registered tool declares its own line for the composed prompt
        // (`Tool::short_system_prompt`), so the built-in prompt must not restate it. A second copy
        // drifts in two ways that both end with the model reaching for the shell: it names tools a
        // deployment never registered (`--no-fetch`, background jobs off), and it goes stale (the
        // prompt that said "use `read_file`" outlived the tool).
        let prompt = default_system_prompt();
        for tool in [
            "`read`", "`write`", "`edit`", "`glob`", "`grep`", "`bash`", "`bash_persistent`",
            "`todo_write`", "`ask_user_question`", "`job_output`", "`job_list`", "`job_kill`",
            "run_in_background", "cat", "echo", "sed",
        ] {
            assert!(!prompt.contains(tool), "the built-in prompt must not name {tool}: {prompt}");
        }
        // What it does say is the part no tool can: who the agent is, and how to answer.
        assert!(prompt.contains("helpful assistant"), "{prompt}");
        assert!(prompt.contains("concise"), "{prompt}");
    }

    #[test]
    fn system_prompt_resolves() {
        let _s = scope();
        let path = write_file("system_prompt", "system_prompt: be nice");
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.system_prompt(), "be nice");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn empty_files_use_default_prompt() {
        let _s = scope();
        unset_env("RDH_SYSTEM_PROMPT");

        let path = write_file("empty", r#"{}"#);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(!config.system_prompt().is_empty());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn log_level_resolves_from_file_env_and_arg() {
        let _s = scope();
        unset_env("RDH_LOG_LEVEL");

        // File supplies it.
        let path = write_file("log_level", r#"log_level: debug"#);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.log_level(), "debug");
        std::fs::remove_file(&path).ok();

        // Env beats file.
        set_env("RDH_LOG_LEVEL", "error");
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.log_level(), "error");

        // Arg beats env.
        let arg_path = write_file("log_level_arg", r#"log_level: trace"#);
        let config = Config::from_args(ConfigArgs {
            ip: None,
            port: None,
            force_ctx_size: None,
            allow_parallel_in_progress: None,
            no_background_jobs: None,
            max_consecutive_wakes: None,
            instructions_max_bytes: None,
            system_prompt: None,
            log_level: Some("warning".to_string()),
            database_dir: None,
            config_path: arg_path.to_string_lossy().into_owned(),
            ..ConfigArgs::default()
        })
        .expect("valid");
        assert_eq!(config.log_level(), "warning");

        std::fs::remove_file(&arg_path).ok();
        unset_env("RDH_LOG_LEVEL");
    }

    #[test]
    fn log_level_defaults_to_info() {
        let _s = scope();
        unset_env("RDH_LOG_LEVEL");

        let path = temp_file("log_level_default");
        let _ = std::fs::remove_file(&path);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.log_level(), DEFAULT_LOG_LEVEL);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn force_ctx_size_defaults_to_none_and_resolves_file_env_arg() {
        let _s = scope();
        unset_env("RDH_FORCE_CTX_SIZE");

        // Absent everywhere: no override.
        let path = temp_file("force_ctx_default");
        let _ = std::fs::remove_file(&path);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.force_ctx_size(), None);

        // File supplies it.
        let file_path = write_file("force_ctx_file", r#"force_ctx_size: 4096"#);
        let config = Config::from_args(args_over(&file_path, None, None)).expect("valid");
        assert_eq!(config.force_ctx_size(), Some(4096));
        std::fs::remove_file(&file_path).ok();

        // Env beats file.
        set_env("RDH_FORCE_CTX_SIZE", "8192");
        let file_path = write_file("force_ctx_env", r#"force_ctx_size: 4096"#);
        let config = Config::from_args(args_over(&file_path, None, None)).expect("valid");
        assert_eq!(config.force_ctx_size(), Some(8192));
        std::fs::remove_file(&file_path).ok();

        // Arg beats env, and a nonsensical 0 is ignored (it would disable metering
        // and hide the status bar) rather than becoming the window.
        let arg_path = write_file("force_ctx_arg", r#"force_ctx_size: 4096"#);
        let config = Config::from_args(ConfigArgs {
            force_ctx_size: Some(2048),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(config.force_ctx_size(), Some(2048));

        let zero = Config::from_args(ConfigArgs {
            force_ctx_size: Some(0),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(zero.force_ctx_size(), None, "0 falls through to unset");

        std::fs::remove_file(&arg_path).ok();
        unset_env("RDH_FORCE_CTX_SIZE");
    }

    #[test]
    fn instructions_max_bytes_defaults_and_resolves_file_env_arg() {
        let _s = scope();
        unset_env("RDH_INSTRUCTIONS_MAX_BYTES");

        // Absent everywhere: the built-in 64 KiB budget.
        let path = temp_file("instructions_default");
        let _ = std::fs::remove_file(&path);
        let config = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert_eq!(config.instructions_max_bytes(), DEFAULT_INSTRUCTIONS_MAX_BYTES);

        // File supplies it.
        let file_path = write_file("instructions_file", r#"instructions_max_bytes: 4096"#);
        let config = Config::from_args(args_over(&file_path, None, None)).expect("valid");
        assert_eq!(config.instructions_max_bytes(), 4096);
        std::fs::remove_file(&file_path).ok();

        // Env beats file; the arg beats the env.
        set_env("RDH_INSTRUCTIONS_MAX_BYTES", "8192");
        let file_path = write_file("instructions_env", r#"instructions_max_bytes: 4096"#);
        let config = Config::from_args(args_over(&file_path, None, None)).expect("valid");
        assert_eq!(config.instructions_max_bytes(), 8192);
        std::fs::remove_file(&file_path).ok();

        let arg_path = write_file("instructions_arg", r#"instructions_max_bytes: 4096"#);
        let config = Config::from_args(ConfigArgs {
            instructions_max_bytes: Some(2048),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(config.instructions_max_bytes(), 2048);

        // A nonsensical 0 is ignored (an instruction message that can hold no
        // content would be worse than the default budget).
        let zero = Config::from_args(ConfigArgs {
            instructions_max_bytes: Some(0),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(zero.instructions_max_bytes(), DEFAULT_INSTRUCTIONS_MAX_BYTES);

        std::fs::remove_file(&arg_path).ok();
        unset_env("RDH_INSTRUCTIONS_MAX_BYTES");
    }

    #[test]
    fn background_jobs_default_on_and_the_flag_env_and_file_can_turn_them_off() {
        let _s = scope();
        unset_env("RDH_BACKGROUND_JOBS");

        // Enabled by default: the flag is an *off* switch.
        let path = temp_file("background_default");
        let _ = std::fs::remove_file(&path);
        assert!(Config::from_args(args_over(&path, None, None)).expect("valid").background_jobs());

        // The CLI switch wins.
        let off = Config::from_args(ConfigArgs {
            no_background_jobs: Some(true),
            ..args_over(&path, None, None)
        })
        .expect("valid");
        assert!(!off.background_jobs());

        // …as does the env, when no flag is given.
        set_env("RDH_BACKGROUND_JOBS", "off");
        assert!(!Config::from_args(args_over(&path, None, None)).expect("valid").background_jobs());
        unset_env("RDH_BACKGROUND_JOBS");

        // …and the file, when neither is given.
        let file_path = write_file("background_file", "background_jobs: false");
        assert!(!Config::from_args(args_over(&file_path, None, None)).expect("valid").background_jobs());
        std::fs::remove_file(&file_path).ok();
    }

    #[test]
    fn web_fetch_is_on_by_default_and_resolves_its_bounds() {
        let _s = scope();
        for key in [
            "RDH_FETCH",
            "RDH_FETCH_TIMEOUT_MS",
            "RDH_FETCH_MAX_OUTPUT_CHARS",
            "RDH_FETCH_MAX_RESPONSE_BYTES",
            "RDH_FETCH_MAX_BODY_CHARS",
            "RDH_FETCH_MAX_REDIRECTS",
            "RDH_FETCH_USER_AGENT",
        ] {
            unset_env(key);
        }

        // Registered by default, with the spec's documented bounds.
        let path = temp_file("fetch_default");
        let _ = std::fs::remove_file(&path);
        let defaults = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(defaults.webfetch());
        assert_eq!(defaults.fetch_timeout_ms(), DEFAULT_FETCH_TIMEOUT_MS);
        assert_eq!(defaults.fetch_max_output_chars(), DEFAULT_FETCH_MAX_OUTPUT_CHARS);
        assert_eq!(defaults.fetch_max_response_bytes(), DEFAULT_FETCH_MAX_RESPONSE_BYTES);
        assert_eq!(defaults.fetch_max_body_chars(), DEFAULT_FETCH_MAX_BODY_CHARS);
        assert_eq!(defaults.fetch_max_redirects(), DEFAULT_FETCH_MAX_REDIRECTS);
        assert_eq!(defaults.fetch_user_agent(), DEFAULT_FETCH_USER_AGENT);

        // `--no-fetch` is the off switch, and it wins over everything.
        let off = Config::from_args(ConfigArgs { no_fetch: Some(true), ..args_over(&path, None, None) }).expect("valid");
        assert!(!off.webfetch());

        // The environment can turn it off and set the bounds…
        set_env("RDH_FETCH", "off");
        set_env("RDH_FETCH_TIMEOUT_MS", "1234");
        set_env("RDH_FETCH_MAX_REDIRECTS", "2");
        set_env("RDH_FETCH_USER_AGENT", "Test-Agent/9");
        let from_env = Config::from_args(args_over(&path, None, None)).expect("valid");
        assert!(!from_env.webfetch());
        assert_eq!(from_env.fetch_timeout_ms(), 1234);
        assert_eq!(from_env.fetch_max_redirects(), 2);
        assert_eq!(from_env.fetch_user_agent(), "Test-Agent/9");

        // …and a flag still wins over the environment.
        let explicit = Config::from_args(ConfigArgs { fetch_timeout_ms: Some(7), ..args_over(&path, None, None) }).expect("valid");
        assert_eq!(explicit.fetch_timeout_ms(), 7);
        for key in ["RDH_FETCH", "RDH_FETCH_TIMEOUT_MS", "RDH_FETCH_MAX_REDIRECTS", "RDH_FETCH_USER_AGENT"] {
            unset_env(key);
        }

        // The config file sets them when nothing else does, and `0` is ignored as unusable.
        let file_path = write_file(
            "fetch_file",
            "fetch: false\nfetch_timeout_ms: 5000\nfetch_max_output_chars: 0\nfetch_max_body_chars: 2048\nfetch_max_redirects: 1\nfetch_user_agent: File-Agent/1",
        );
        let from_file = Config::from_args(args_over(&file_path, None, None)).expect("valid");
        assert!(!from_file.webfetch());
        assert_eq!(from_file.fetch_timeout_ms(), 5000);
        assert_eq!(from_file.fetch_max_output_chars(), DEFAULT_FETCH_MAX_OUTPUT_CHARS, "0 is not a usable cap");
        assert_eq!(from_file.fetch_max_body_chars(), 2048);
        assert_eq!(from_file.fetch_max_redirects(), 1);
        assert_eq!(from_file.fetch_user_agent(), "File-Agent/1");
        std::fs::remove_file(&file_path).ok();
    }

    #[test]
    fn max_consecutive_wakes_defaults_and_resolves_file_env_arg() {
        let _s = scope();
        unset_env("RDH_MAX_CONSECUTIVE_WAKES");

        // Absent everywhere: the spec's default budget of 3.
        let path = temp_file("wakes_default");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            Config::from_args(args_over(&path, None, None)).expect("valid").max_consecutive_wakes(),
            DEFAULT_MAX_CONSECUTIVE_WAKES,
        );

        // File, then env over file, then arg over env.
        let file_path = write_file("wakes_file", "max_consecutive_wakes: 5");
        assert_eq!(Config::from_args(args_over(&file_path, None, None)).expect("valid").max_consecutive_wakes(), 5);
        std::fs::remove_file(&file_path).ok();

        set_env("RDH_MAX_CONSECUTIVE_WAKES", "7");
        let file_path = write_file("wakes_env", "max_consecutive_wakes: 5");
        assert_eq!(Config::from_args(args_over(&file_path, None, None)).expect("valid").max_consecutive_wakes(), 7);
        std::fs::remove_file(&file_path).ok();

        let arg_path = write_file("wakes_arg", "max_consecutive_wakes: 5");
        let config = Config::from_args(ConfigArgs {
            max_consecutive_wakes: Some(1),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(config.max_consecutive_wakes(), 1);

        // `0` is meaningful (no autonomous wakeups), not "unset".
        let zero = Config::from_args(ConfigArgs {
            max_consecutive_wakes: Some(0),
            ..args_over(&arg_path, None, None)
        })
        .expect("valid");
        assert_eq!(zero.max_consecutive_wakes(), 0);

        std::fs::remove_file(&arg_path).ok();
        unset_env("RDH_MAX_CONSECUTIVE_WAKES");
    }
}
