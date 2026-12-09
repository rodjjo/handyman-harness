//! Per-workspace supervisors for upstream rootless BuildKit daemons (`specs/buildkit-support.md` §5).
//!
//! One daemon per workspace: a host process launched under RootlessKit with a private `slirp4netns`
//! network, its own content store and cache under `<state_root>/<workspace key>`, and a Unix socket
//! that only that workspace's endpoint names. The socket is `0600` inside a `0700` directory, and no
//! TCP listener or certificate is involved: this is a single-operator service, not a BuildKit cluster.
//!
//! Two things are deliberately **not** done here. BuildKit does not run inside the harness container —
//! its runtime does not expose the cgroup mount BuildKit's `RUN` workers need, measured as
//! `runc run failed: no cgroup mount found in mountinfo` — so the worker is rootless under RootlessKit
//! instead of the container boundary being weakened. And the daemon's network is `slirp4netns`, **not**
//! the workspace tap: a build reaches the Internet but neither the host's loopback nor a workspace
//! peer. The store bridge **is** here (§5.5): with a [`BuildKitBridge`] the **launcher** runs a
//! read-only registry over the workspace's allowed images beside the daemon and blocks the upstream
//! registries, so a `FROM` resolves from the harness's `ImageStore` or fails.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use harness_docker_images::{AllowList, ImageStore};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// The daemon configuration that **answers a build's host-network request with this deployment's own
/// sandbox network** instead of refusing it.
///
/// BuildKit treats `network.host` as an *insecure entitlement*, off unless the daemon grants it, so a
/// `docker build --network=host` (or a `RUN --network=host`) is otherwise refused with
/// `granting entitlement network.host is not allowed by build daemon configuration` — and the request
/// cannot be filtered on the way in: the Dockerfile frontend sets `NetMode=HOST` on the LLB op **inside**
/// the daemon, so the Docker API proxy never sees it (measured).
///
/// Granting it is not a way out of the sandbox, because of **where this daemon runs**: `buildkitd` is a
/// RootlessKit child started with `--net=slirp4netns --disable-host-loopback`, so the "host" network a
/// step asks for is the daemon's own namespace — the workspace's private slirp sandbox. It reaches the
/// Internet through slirp and the store bridge on that namespace's loopback, and **not** the operator's
/// host loopback, the workspace tap/relay, or another workspace. The `FROM` resolution that the store
/// bridge governs happens in the daemon, which keeps its own `/etc/hosts` block: what a host-mode step
/// loses is that per-container hosts file, so its own DNS is the sandbox resolver again.
///
/// Written by whoever generates the daemon's config: the launcher when the store bridge is on, and the
/// supervisor when it is not (`specs/buildkit-support.md` §5).
pub const DAEMON_ENTITLEMENTS: &str =
    "# A build's `--network=host` is served by this daemon's own network namespace, which is the\n\
     # RootlessKit slirp sandbox (`--disable-host-loopback`): never the operator's host network.\n\
     insecure-entitlements = [\"network.host\"]\n";

const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_GRACE_PERIOD: Duration = Duration::from_secs(2);
const UNIX_SOCKET_PATH_MAX: usize = 107;
const SOCKET_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The store bridge (`specs/buildkit-support.md` §5.5): the workspace's own images, served to its
/// daemon by a read-only registry the launcher runs beside it.
///
/// The allow list is a snapshot taken when the daemon starts, which is why any change to a
/// workspace's switches or allowed images stops its daemon: the next build starts a daemon whose
/// registry answers the new list.
#[derive(Debug, Clone)]
pub struct BuildKitBridge {
    /// The deployment's image store.
    pub store: ImageStore,
    /// The images this workspace may pull.
    pub allow: AllowList,
    /// Whether a build may pull a base image the **store does not hold**. The store is the daemon's
    /// registry mirror either way, so it is the first source; with this on a miss falls through to the
    /// registries the operator configured, and with it off the daemon's `/etc/hosts` points those hosts
    /// at `127.0.0.1` so the fallback cannot leave the machine at all (fail-closed,
    /// `specs/buildkit-support.md` §5.5).
    pub pull_through: bool,
}

/// The document the launcher reads: what to serve, and what must be unreachable.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BridgeFile {
    /// The store the registry serves from.
    pub store_root: PathBuf,
    /// The images the workspace may pull.
    pub allow: AllowList,
    /// The registry hosts the daemon is given a mirror for.
    pub mirrors: Vec<String>,
    /// The same hosts (plus Docker Hub's aliases), pointed at `127.0.0.1` so a fallback cannot reach
    /// the Internet: a mirror is a preference in BuildKit, not a boundary.
    pub blocked_hosts: Vec<String>,
}

/// A BuildKit endpoint and the paths/configuration associated with its workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildKitEndpoint {
    /// Stable SHA-256-derived workspace directory key.
    pub workspace_key: String,
    /// Filesystem path to BuildKit's protected Unix socket.
    pub socket_path: PathBuf,
    /// Buildx-compatible endpoint (`unix:///...`).
    pub endpoint: String,
    /// The buildx builder name this endpoint is created under (`harness-<workspace key>`), so a
    /// `docker build --builder <name>` line can be printed whole.
    pub builder_name: String,
    /// A shell-quoted `docker buildx create` command using the remote driver.
    pub buildx_create_command: String,
    /// Persistent BuildKit state and cache directory for this workspace.
    pub state_dir: PathBuf,
    /// Combined stdout/stderr log for RootlessKit and BuildKit.
    pub log_path: PathBuf,
    /// Whether the store bridge is serving this workspace's images (§5.5).
    pub store_bridge: bool,
}

/// Owns the child processes for rootless BuildKit daemons it started.
///
/// The root and BuildKit cache are retained when a daemon is stopped, so a
/// later start for the same workspace can reuse them. `remove_workspace`
/// explicitly removes that persistent state as well.
pub struct RootlessBuildKitSupervisor {
    state_root: PathBuf,
    rootlesskit: PathBuf,
    buildkitd: PathBuf,
    /// `buildctl`, for a cache prune (`specs/buildkit-support.md` §5.6): it comes from the same pinned
    /// release as `buildkitd`, so it is looked up on `PATH` the same way.
    buildctl: PathBuf,
    launcher: PathBuf,
    start_timeout: Duration,
    daemons: Mutex<HashMap<String, RunningDaemon>>,
}

struct RunningDaemon {
    child: Child,
    endpoint: BuildKitEndpoint,
}

/// The lifecycle surface the HTTP API needs for a workspace's BuildKit endpoint.
pub trait BuildKitSupervisor: Send + Sync {
    /// Start (or reuse) a workspace's daemon. `bridge` is the store bridge to run beside it
    /// (`specs/buildkit-support.md` §5.5); `None` starts a daemon that resolves images from the
    /// network, which is what `harness-config`'s opt-out means.
    fn start_workspace(&self, workspace: &Path, bridge: Option<&BuildKitBridge>) -> Result<BuildKitEndpoint, String>;
    fn stop_workspace(&self, workspace: &Path) -> Result<bool, String>;
    fn remove_workspace(&self, workspace: &Path) -> Result<bool, String>;
    /// Prune a workspace's BuildKit cache (`buildctl prune`). `keep_storage` is a byte floor to keep
    /// (`buildctl --keep-storage`); `None` prunes every cache record nothing references. A workspace
    /// whose daemon is not running cannot be pruned — the sentence says to start it.
    fn prune_workspace(&self, _workspace: &Path, _keep_storage: Option<u64>) -> Result<String, String> {
        Err("this deployment's BuildKit supervisor cannot prune a workspace cache".to_string())
    }
}

impl BuildKitSupervisor for RootlessBuildKitSupervisor {
    fn start_workspace(&self, workspace: &Path, bridge: Option<&BuildKitBridge>) -> Result<BuildKitEndpoint, String> {
        RootlessBuildKitSupervisor::start_workspace(self, workspace, bridge)
    }

    fn stop_workspace(&self, workspace: &Path) -> Result<bool, String> {
        RootlessBuildKitSupervisor::stop_workspace(self, workspace)
    }

    fn remove_workspace(&self, workspace: &Path) -> Result<bool, String> {
        RootlessBuildKitSupervisor::remove_workspace(self, workspace)
    }

    fn prune_workspace(&self, workspace: &Path, keep_storage: Option<u64>) -> Result<String, String> {
        RootlessBuildKitSupervisor::prune_workspace(self, workspace, keep_storage)
    }
}

impl RootlessBuildKitSupervisor {
    /// Create a supervisor using `rootlesskit` and `buildkitd` resolved through PATH.
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self::with_executables(state_root, "rootlesskit", "buildkitd")
    }
    /// Create a supervisor with explicit executable paths (also useful for tests).
    pub fn with_executables(
        state_root: impl Into<PathBuf>,
        rootlesskit: impl Into<PathBuf>,
        buildkitd: impl Into<PathBuf>,
    ) -> Self {
        Self {
            state_root: state_root.into(),
            rootlesskit: rootlesskit.into(),
            buildkitd: buildkitd.into(),
            buildctl: PathBuf::from("buildctl"),
            launcher: default_launcher(),
            start_timeout: DEFAULT_START_TIMEOUT,
            daemons: Mutex::new(HashMap::new()),
        }
    }

    /// Use a specific `buildctl` (its sibling binary in an installed deployment, or a fixture in a
    /// test), instead of the one on `PATH`.
    pub fn with_buildctl(mut self, buildctl: impl Into<PathBuf>) -> Self {
        self.buildctl = buildctl.into();
        self
    }

    /// Use a specific launcher executable (its sibling binary in an installed deployment, or the one
    /// `cargo test` built).
    pub fn with_launcher(mut self, launcher: impl Into<PathBuf>) -> Self {
        self.launcher = launcher.into();
        self
    }

    /// Set the maximum time to wait for a newly started daemon's socket.
    ///
    /// Primarily useful for bounded integration tests; a zero duration still
    /// checks once for an already-created socket.
    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    /// Start one daemon per workspace, returning its Buildx remote endpoint.
    /// Repeated starts for a running workspace return the same endpoint.
    ///
    /// A running daemon is reused **whatever bridge it was started with**: a workspace whose allow
    /// list changed has its daemon stopped by the caller (`configure_workspace`), so reaching here
    /// with a different bridge means the old daemon is still the right one.
    pub fn start_workspace(&self, workspace: impl AsRef<Path>, bridge: Option<&BuildKitBridge>) -> Result<BuildKitEndpoint, String> {
        let key = workspace_key(workspace.as_ref());
        let mut daemons = self
            .daemons
            .lock()
            .map_err(|_| "BuildKit supervisor lock is poisoned".to_owned())?;
        if let Some(daemon) = daemons.get_mut(&key) {
            let child_is_alive = daemon
                .child
                .try_wait()
                .map_err(|error| format!("checking BuildKit for workspace {key}: {error}"))?
                .is_none();
            if child_is_alive && socket_is_connectable(&daemon.endpoint.socket_path) {
                return Ok(daemon.endpoint.clone());
            }
            // The child exited or its endpoint stopped accepting connections. Reap the process group,
            // drop the stale socket, and clear RootlessKit's own state directory: its `api.sock` and
            // pid file describe a daemon that is gone, and RootlessKit refuses to reuse them.
            terminate_child(&mut daemon.child);
            let _ = fs::remove_file(&daemon.endpoint.socket_path);
            let _ = remove_tree_with_retry(&rootlesskit_state_under(&self.state_root, &key));
            daemons.remove(&key);
        }

        ensure_private_dir(&self.state_root).map_err(|error| {
            format!(
                "creating BuildKit state root {}: {error}",
                self.state_root.display()
            )
        })?;
        let state_dir = self.state_root.join(&key);
        ensure_private_dir(&state_dir).map_err(|error| {
            format!(
                "creating BuildKit workspace state {}: {error}",
                state_dir.display()
            )
        })?;
        // Linux limits AF_UNIX paths to 107 bytes, and **two** of them live here: the daemon's own
        // socket and RootlessKit's `api.sock`. Both therefore get a short name of their own rather
        // than the 64-character state key, and a root too deep for either is refused once, with the
        // actionable advice the Docker socket already gives.
        let socket_path = socket_path_under(&self.state_root, &key);
        let rootlesskit_state = rootlesskit_state_under(&self.state_root, &key);
        let rootlesskit_api = rootlesskit_state.join("api.sock");
        for (what, path) in [("BuildKit socket", &socket_path), ("RootlessKit socket", &rootlesskit_api)] {
            let length = path.as_os_str().as_encoded_bytes().len();
            if length > UNIX_SOCKET_PATH_MAX {
                return Err(format!(
                    "the {what} path is {length} bytes and a Unix socket path may be at most \
                     {UNIX_SOCKET_PATH_MAX}: '{}'. A short database directory (--database-dir) is what makes room for it",
                    path.display()
                ));
            }
        }
        if let Some(parent) = socket_path.parent() {
            ensure_private_dir(parent).map_err(|error| {
                format!("creating the BuildKit socket directory {}: {error}", parent.display())
            })?;
        }
        // A daemon started by a **previous** harness process is not in `daemons`, and if that process was
        // killed — or stopped without its sweep — the leftover still holds RootlessKit's lock for this
        // workspace. RootlessKit then refuses to start at all (`failed to lock …/lock, another RootlessKit
        // is running with the same state directory?`), and that reaches the client as buildx "booting a
        // buildx builder container": a sentence about the wrong thing, with the cause only in the daemon's
        // log. Nothing of ours is running here, so reap whatever is left; the cache under `<key>/root` —
        // and therefore every build step the workspace already paid for — is kept.
        reap_leftover_daemon(&self.state_root, &key);
        remove_stale_socket(&socket_path).map_err(|error| {
            format!(
                "removing stale BuildKit socket {}: {error}",
                socket_path.display()
            )
        })?;
        ensure_private_dir(&rootlesskit_state).map_err(|error| {
            format!(
                "creating RootlessKit state {}: {error}",
                rootlesskit_state.display()
            )
        })?;
        let buildkit_root = state_dir.join("root");
        ensure_private_dir(&buildkit_root).map_err(|error| {
            format!(
                "creating BuildKit root {}: {error}",
                buildkit_root.display()
            )
        })?;

        let log_path = state_dir.join("buildkitd.log");
        let log = open_private_log(&log_path)
            .map_err(|error| format!("opening BuildKit log {}: {error}", log_path.display()))?;
        let stderr = log
            .try_clone()
            .map_err(|error| format!("cloning BuildKit log handle: {error}"))?;
        // `default-load=true`: a build through this builder puts the result in the harness's store
        // without the operator adding `--load` every time, which is what makes a plain
        // `docker build --builder <name> -f <Dockerfile> .` land in `docker images`.
        let builder_name = format!("harness-{}", &key[..24]);
        let endpoint = BuildKitEndpoint {
            workspace_key: key.clone(),
            endpoint: endpoint_uri(&socket_path),
            builder_name: builder_name.clone(),
            buildx_create_command: format!(
                "docker buildx create --name {builder_name} --driver remote --driver-opt default-load=true {}",
                shell_quote(&endpoint_uri(&socket_path))
            ),
            socket_path: socket_path.clone(),
            state_dir: state_dir.clone(),
            log_path: log_path.clone(),
            store_bridge: bridge.is_some(),
        };

        // With the store bridge, the **launcher** runs the registry beside the daemon and writes the
        // daemon's configuration (the mirror address is only known once its socket is bound), so the
        // daemon is started as the launcher's child; without it, the daemon is RootlessKit's child.
        let buildkitd_arguments = |command: &mut Command| {
            command
                .arg(format!("--root={}", buildkit_root.display()))
                .arg(format!("--addr=unix://{}", socket_path.display()))
                .arg("--rootless")
                .arg("--oci-worker-rootless")
                .arg("--oci-worker-snapshotter=overlayfs");
        };
        let mut command = Command::new(&self.rootlesskit);
        command
            .arg("--net=slirp4netns")
            .arg("--disable-host-loopback")
            .arg("--copy-up=/etc")
            .arg(format!("--state-dir={}", rootlesskit_state.display()));
        match bridge {
            Some(bridge) => {
                let bridge_path = state_dir.join("bridge.json");
                let document = BridgeFile {
                    store_root: bridge.store.root().to_path_buf(),
                    allow: bridge.allow.clone(),
                    mirrors: bridge_mirrors(&bridge.store),
                    // Empty means "do not block anything": the daemon keeps the store as its mirror and
                    // falls through to the configured upstream registries when the store does not hold
                    // what a build asked for.
                    blocked_hosts: blocked_registry_hosts(&bridge.store, bridge.pull_through),
                };
                let bytes = serde_json::to_vec_pretty(&document)
                    .map_err(|error| format!("cannot write the bridge document: {error}"))?;
                fs::write(&bridge_path, bytes).map_err(|error| {
                    format!("cannot write the bridge document {}: {error}", bridge_path.display())
                })?;
                let daemon_config = state_dir.join("buildkitd.toml");
                command
                    .arg(&self.launcher)
                    .arg("--bridge")
                    .arg(&bridge_path)
                    .arg("--config")
                    .arg(&daemon_config)
                    .arg("--")
                    .arg(&self.buildkitd);
                buildkitd_arguments(&mut command);
            }
            None => {
                // Without the bridge the daemon is RootlessKit's child and would read no config at
                // all, so the entitlements are written here; the launcher writes its own file in the
                // other branch, because the mirror address is only known once its socket is bound.
                let daemon_config = state_dir.join("buildkitd.toml");
                fs::write(&daemon_config, DAEMON_ENTITLEMENTS)
                    .map_err(|error| format!("cannot write {}: {error}", daemon_config.display()))?;
                command.arg(&self.buildkitd).arg("--config").arg(&daemon_config);
                buildkitd_arguments(&mut command);
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| {
            format!(
                "starting RootlessKit executable {} for workspace {key}: {error}",
                self.rootlesskit.display()
            )
        })?;
        match wait_for_socket(&mut child, &socket_path, self.start_timeout) {
            Ok(()) => {
                if let Err(error) = protect_socket(&socket_path) {
                    terminate_child(&mut child);
                    let _ = fs::remove_file(&socket_path);
                    return Err(format!(
                        "protecting BuildKit socket {} with mode 0600: {error}",
                        socket_path.display()
                    ));
                }
                daemons.insert(
                    key,
                    RunningDaemon {
                        child,
                        endpoint: endpoint.clone(),
                    },
                );
                Ok(endpoint)
            }
            Err(reason) => {
                terminate_child(&mut child);
                let _ = fs::remove_file(&socket_path);
                Err(format!(
                    "BuildKit for workspace {} did not become ready: {reason}; see {}",
                    endpoint.workspace_key,
                    log_path.display()
                ))
            }
        }
    }

    /// Stop a workspace daemon while preserving its state/cache for a later restart.
    /// Returns `true` if a daemon was registered for the workspace.
    pub fn stop_workspace(&self, workspace: impl AsRef<Path>) -> Result<bool, String> {
        let key = workspace_key(workspace.as_ref());
        let daemon = self
            .daemons
            .lock()
            .map_err(|_| "BuildKit supervisor lock is poisoned".to_owned())?
            .remove(&key);
        let stopped = if let Some(mut daemon) = daemon {
            terminate_child(&mut daemon.child);
            true
        } else {
            false
        };
        let socket_path = socket_path_under(&self.state_root, &key);
        remove_stale_socket(&socket_path).map_err(|error| {
            format!("removing BuildKit socket {}: {error}", socket_path.display())
        })?;
        // The daemon's cache under the state key survives a stop on purpose, but RootlessKit's own
        // state directory does not: it names a process that is gone, and the next start would refuse
        // to reuse it.
        let _ = remove_tree_with_retry(&rootlesskit_state_under(&self.state_root, &key));
        Ok(stopped)
    }

    /// Stop a workspace daemon and remove its isolated persistent state/cache.
    pub fn remove_workspace(&self, workspace: impl AsRef<Path>) -> Result<bool, String> {
        let key = workspace_key(workspace.as_ref());
        let stopped = self.stop_workspace(workspace)?;
        // The state key's directory holds the daemon's root, cache and log; the socket directory holds
        // this workspace's short-named socket and RootlessKit state. Both go.
        for path in [self.state_root.join(&key), rootlesskit_state_under(&self.state_root, &key)] {
            if path.exists() {
                remove_tree_with_retry(&path).map_err(|error| {
                    format!(
                        "removing BuildKit workspace state {}: {error} (a file the rootless worker left may \
                         belong to the operator's subuid range; remove the directory by hand, or with \
                         `rootlesskit rm -rf '{}'`)",
                        path.display(),
                        path.display()
                    )
                })?;
            }
        }
        Ok(stopped)
    }

    /// Prune one workspace's BuildKit cache with the pinned `buildctl` (`specs/buildkit-support.md`
    /// §5.6): the BuildKit counterpart of `build prune`. The daemon must be running — the endpoint
    /// action starts it — and its socket is the only address used, exactly as a build's is.
    pub fn prune_workspace(&self, workspace: impl AsRef<Path>, keep_storage: Option<u64>) -> Result<String, String> {
        let key = workspace_key(workspace.as_ref());
        let socket_path = socket_path_under(&self.state_root, &key);
        if !socket_is_connectable(&socket_path) {
            return Err(format!(
                "BuildKit for workspace {key} is not running, so its cache cannot be pruned: start the \
                 daemon first (`POST /api/workspaces/<id>/buildkit`)"
            ));
        }
        let mut command = Command::new(&self.buildctl);
        command.arg(format!("--addr={}", endpoint_uri(&socket_path))).arg("prune");
        if let Some(keep) = keep_storage {
            command.arg(format!("--keep-storage={keep}"));
        }
        let output = command
            .output()
            .map_err(|error| format!("cannot run buildctl ({}): {error}", self.buildctl.display()))?;
        if !output.status.success() {
            let sentence = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "buildctl prune failed: {}",
                sentence.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Stop all daemons, retaining their per-workspace persistent state.
    pub fn shutdown(&self) {
        let mut daemons = self
            .daemons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, mut daemon) in daemons.drain() {
            terminate_child(&mut daemon.child);
            let _ = fs::remove_file(&daemon.endpoint.socket_path);
        }
    }
}

impl Drop for RootlessBuildKitSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Hash a workspace path into a filesystem-safe, fixed-length state directory key.
pub fn workspace_key(workspace: &Path) -> String {
    let mut hash = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hash.update(workspace.as_os_str().as_bytes());
    }
    #[cfg(not(unix))]
    hash.update(workspace.as_os_str().to_string_lossy().as_bytes());
    format!("{:x}", hash.finalize())
}

/// Where a workspace's daemon listens: `<state_root>/s/<16 hex>.sock`.
///
/// The short name is deliberate — an `AF_UNIX` path is capped at [`UNIX_SOCKET_PATH_MAX`] bytes, and
/// the state key that names a workspace's directory is 64 characters. The parent directory is created
/// by the start, not here, so a removal that finds nothing still answers honestly.
fn socket_path_under(state_root: &Path, key: &str) -> PathBuf {
    state_root.join("s").join(format!("{}.sock", &key[..16]))
}

/// RootlessKit's own state directory, kept short for the same reason: it binds `api.sock` inside it.
fn rootlesskit_state_under(state_root: &Path, key: &str) -> PathBuf {
    state_root.join("s").join(format!("rk-{}", &key[..16]))
}

/// Where the launcher is: **beside this executable** when it is there (`make build` puts both in
/// `target/debug`, and a deployment installs both together), else looked up on `PATH`.
fn default_launcher() -> PathBuf {
    if let Ok(current) = std::env::current_exe() {
        if let Some(sibling) = current.parent().map(|directory| directory.join("harness-buildkit-launcher")) {
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("harness-buildkit-launcher")
}

/// The registry namespaces the store can serve: Docker Hub always — that is what a bare `FROM` means —
/// plus every registry the store's own images came from.
fn bridge_mirrors(store: &ImageStore) -> Vec<String> {
    let mut hosts = std::collections::BTreeSet::new();
    hosts.insert("docker.io".to_string());
    for image in store.list_images().unwrap_or_default() {
        let registry = image.source_registry.trim();
        if !registry.is_empty() {
            hosts.insert(registry.to_string());
        }
    }
    hosts.into_iter().collect()
}

/// The hostnames a build must not reach: every mirrored registry, plus Docker Hub's own aliases
/// (BuildKit rewrites `docker.io` to `registry-1.docker.io` and asks `auth.docker.io` for a token).
/// The hosts a workspace daemon must **not** reach, given what a build may do with a base image the
/// store does not hold (`specs/buildkit-support.md` §5.5).
///
/// The store is the daemon's registry mirror either way, so it is always the first source. When a build
/// may pull what it lacks, nothing is blocked and the daemon falls through to the registries the operator
/// configured; when it may not, every registry the store mirrors — and Docker Hub's own names — is
/// pointed at `127.0.0.1` so the fallback cannot leave the machine at all.
pub fn blocked_registry_hosts(store: &ImageStore, pull_through: bool) -> Vec<String> {
    if pull_through {
        Vec::new()
    } else {
        bridge_blocked_hosts(store)
    }
}

fn bridge_blocked_hosts(store: &ImageStore) -> Vec<String> {
    bridge_mirrors(store)
        .into_iter()
        .chain(
            ["registry-1.docker.io", "index.docker.io", "auth.docker.io", "registry.docker.io"]
                .into_iter()
                .map(str::to_string),
        )
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Kill anything still holding a workspace's BuildKit state from a **previous** harness process.
///
/// The guard is the command line: a process only matches when it names **this workspace's** state
/// directory, so a recycled pid — or the container runtime of any other workspace — never does. Once the
/// victims are gone the RootlessKit state directory is removed, so the next RootlessKit starts on a clean
/// one, and `remove_stale_socket` (the caller) clears the socket.
fn reap_leftover_daemon(state_root: &Path, key: &str) {
    let rootlesskit_state = rootlesskit_state_under(state_root, key);
    let workspace_state = state_root.join(key);
    if !rootlesskit_state.exists() && !socket_path_under(state_root, key).exists() {
        return;
    }
    let rootlesskit_state_text = rootlesskit_state.to_string_lossy().into_owned();
    let workspace_state_text = workspace_state.to_string_lossy().into_owned();
    let mut victims: Vec<i32> = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else { continue };
            let cmdline = String::from_utf8_lossy(&cmdline);
            let names_ours = cmdline.contains(&rootlesskit_state_text) || cmdline.contains(&workspace_state_text);
            let is_daemon = cmdline.contains("rootlesskit")
                || cmdline.contains("buildkitd")
                || cmdline.contains("harness-buildkit-launcher");
            if names_ours && is_daemon {
                victims.push(pid);
            }
        }
    }
    if victims.is_empty() {
        return;
    }
    harness_log::warn(
        "harness-docker-build",
        format!(
            "a previous harness left {} BuildKit process(es) running for workspace {key}; stopping them so its daemon can start",
            victims.len()
        ),
    );
    for pid in &victims {
        unsafe { libc::kill(*pid, libc::SIGTERM) };
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && victims.iter().any(|pid| process_is_alive(*pid)) {
        thread::sleep(Duration::from_millis(50));
    }
    for pid in &victims {
        if process_is_alive(*pid) {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
    }
    let _ = remove_tree_with_retry(&rootlesskit_state);
}

/// Whether a pid is still in the process table.
fn process_is_alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Remove a tree, retrying briefly: a daemon that was just killed still has its mount namespace
/// tearing down, and an overlay's files cannot be unlinked until it has.
fn remove_tree_with_retry(path: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match remove_tree(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Remove a file or a directory tree, **restoring owner permissions on the way down**.
///
/// BuildKit's rootless overlay snapshotter leaves `<snapshot>/work/work` directories mode `000`, and
/// `fs::remove_dir_all` cannot even list one (it gets `EACCES` and gives up). The operator owns them,
/// so `chmod` is allowed; doing it while walking is what makes a workspace's cache removable at all.
/// Entries the mapping put in the operator's **subuid** range are still refused, and the caller says
/// so with the by-hand sentence rather than pretending.
fn remove_tree(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return fs::remove_file(path);
    }
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode() & 0o7777;
        if mode & 0o700 != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
        }
    }
    for entry in fs::read_dir(path)? {
        remove_tree(&entry?.path())?;
    }
    fs::remove_dir(path)
}

fn endpoint_uri(socket_path: &Path) -> String {
    format!("unix://{}", socket_path.display())
}

#[cfg(unix)]
fn socket_is_connectable(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

#[cfg(not(unix))]
fn socket_is_connectable(_socket: &Path) -> bool {
    false
}

fn wait_for_socket(child: &mut Child, socket: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Err(format!("RootlessKit exited early with {status}")),
            Err(error) => return Err(format!("checking RootlessKit child: {error}")),
            Ok(None) => {}
        }
        if socket_is_connectable(socket) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for connectable Unix socket {}",
                socket.display()
            ));
        }
        thread::sleep(SOCKET_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn open_private_log(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(unix)]
fn protect_socket(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn protect_socket(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "path exists but is not a Unix socket",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn remove_stale_socket(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "rootless BuildKit uses a Unix socket and is available only on Unix hosts",
    ))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn terminate_child(child: &mut Child) {
    let process_group = -(child.id() as i32);
    // The child was started in its own process group, so terminate RootlessKit
    // and any daemon descendants without targeting unrelated processes.
    unsafe {
        libc::kill(process_group, libc::SIGTERM);
    }
    let deadline = Instant::now() + STOP_GRACE_PERIOD;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => break,
        }
    }
    // Kill any descendants still in the private process group, even if the
    // RootlessKit leader exited first. wait() reaps the direct child.
    unsafe {
        libc::kill(process_group, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(unix))]
fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        // Linux limits pathname Unix sockets to a short sun_path, so keep the
        // test state root short; this tree is used only during the test process.
        let _ = label;
        PathBuf::from(format!("/tmp/bk{}{id}", std::process::id()))
    }

    #[test]
    fn fake_buildkitd_child() {
        if let Some(socket) = std::env::var_os("HARNESS_FAKE_BUILDKIT_SOCKET") {
            let listener = UnixListener::bind(socket).expect("fake BuildKit socket");
            // Keep accepting readiness probes until the supervisor kills this
            // test process group. There is no TCP or external network involved.
            loop {
                let _ = listener.accept();
            }
        }
    }

    fn fake_rootlesskit(root: &Path) -> PathBuf {
        let path = root.join("fake-rootlesskit.sh");
        let exe = std::env::current_exe().expect("test executable");
        let script = format!(
            "#!/bin/sh\nfor arg do\n  case \"$arg\" in --addr=unix://*) HARNESS_FAKE_BUILDKIT_SOCKET=${{arg#--addr=unix://}} ;; esac\ndone\nexport HARNESS_FAKE_BUILDKIT_SOCKET\nexec {} --exact buildkit::tests::fake_buildkitd_child --nocapture\n",
            shell_quote(&exe.display().to_string()),
        );
        fs::write(&path, script).expect("fake RootlessKit script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("executable script");
        path
    }

    #[test]
    fn workspace_keys_isolate_paths_and_are_fixed_length() {
        let first = workspace_key(Path::new("/workspaces/one"));
        let second = workspace_key(Path::new("/workspaces/two"));
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        assert_eq!(first, workspace_key(Path::new("/workspaces/one")));
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn endpoint_formats_unix_socket_for_buildx_remote_driver() {
        let root = temp_root("endpoint");
        fs::create_dir_all(&root).expect("test root");
        let supervisor = RootlessBuildKitSupervisor::with_executables(
            &root,
            "/missing/rootlesskit",
            "buildkitd",
        );
        let error = supervisor
            .start_workspace("/workspace/a b", None)
            .expect_err("missing executable");
        assert!(error.contains("/missing/rootlesskit"), "{error}");
        let key = workspace_key(Path::new("/workspace/a b"));
        let socket_path = socket_path_under(&root, &key);
        assert_eq!(socket_path.file_name().unwrap().to_string_lossy().len(), 21, "16 hex + .sock");
        let endpoint = endpoint_uri(&socket_path);
        assert!(endpoint.starts_with("unix:///"), "{endpoint}");
        assert_eq!(endpoint, format!("unix://{}", socket_path.display()));
        let command = format!(
            "docker buildx create --driver remote {}",
            shell_quote(&endpoint)
        );
        assert!(command.contains("--driver remote"));
        assert!(command.contains(&endpoint));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn long_socket_paths_fail_with_short_database_dir_advice() {
        let root = PathBuf::from(format!("/tmp/{}", "x".repeat(120)));
        let supervisor = RootlessBuildKitSupervisor::with_executables(
            &root,
            "/missing/rootlesskit",
            "buildkitd",
        );
        let error = supervisor
            .start_workspace("/workspace/long-path", None)
            .expect_err("an overlong Unix socket path is refused before spawning");
        assert!(error.contains("short database directory (--database-dir)"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fake_daemon_can_be_stopped_removed_and_drop_shuts_down() {
        let root = temp_root("shutdown");
        fs::create_dir_all(&root).expect("test root");
        let state_root = root.join("state");
        let workspace = root.join("workspace");
        let rootlesskit = fake_rootlesskit(&root);
        let supervisor = RootlessBuildKitSupervisor::with_executables(
            &state_root,
            rootlesskit,
            "unused-buildkitd",
        )
        .with_start_timeout(Duration::from_secs(3));
        let endpoint = supervisor
            .start_workspace(&workspace, None)
            .expect("fake daemon ready");
        assert!(UnixStream::connect(&endpoint.socket_path).is_ok());
        assert_eq!(
            fs::metadata(&endpoint.socket_path)
                .expect("socket metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&endpoint.state_dir)
                .expect("state metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(supervisor.stop_workspace(&workspace).expect("stop"));
        assert!(!endpoint.socket_path.exists(), "the socket is cleaned up");
        assert!(
            endpoint.state_dir.exists(),
            "stopping preserves cache/state"
        );
        let restarted = supervisor
            .start_workspace(&workspace, None)
            .expect("restart fake daemon");
        assert_eq!(endpoint.socket_path, restarted.socket_path);
        assert!(
            supervisor
                .remove_workspace(&workspace)
                .expect("remove daemon")
        );
        assert!(
            !endpoint.state_dir.exists(),
            "removal deletes isolated state"
        );

        let dropped_endpoint = supervisor
            .start_workspace(root.join("drop-workspace"), None)
            .expect("second daemon");
        drop(supervisor);
        assert!(
            !dropped_endpoint.socket_path.exists(),
            "Drop removes the socket"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_cache_prune_runs_buildctl_against_the_running_daemon() {
        // The BuildKit counterpart of `build prune` (§5.6): `buildctl prune` against the workspace's own
        // socket, with the optional byte floor, and a sentence when no daemon is up.
        let root = temp_root("prune");
        fs::create_dir_all(&root).expect("test root");
        let state_root = root.join("state");
        fs::create_dir_all(state_root.join("s")).expect("socket dir");
        let workspace = root.join("workspace");
        let key = workspace_key(&workspace);
        let socket_path = socket_path_under(&state_root, &key);
        let _listener = UnixListener::bind(&socket_path).expect("a listening socket");
        let buildctl = root.join("fake-buildctl.sh");
        fs::write(&buildctl, "#!/bin/sh\necho \"$@\"\n").expect("fake buildctl");
        fs::set_permissions(&buildctl, fs::Permissions::from_mode(0o700)).expect("executable");
        let supervisor = RootlessBuildKitSupervisor::with_executables(
            &state_root,
            "/missing/rootlesskit",
            "buildkitd",
        )
        .with_buildctl(&buildctl);

        let output = supervisor.prune_workspace(&workspace, Some(4096)).expect("prune");
        assert!(output.contains("prune"), "{output}");
        assert!(output.contains("--keep-storage=4096"), "the byte floor is passed: {output}");
        assert!(output.contains(&endpoint_uri(&socket_path)), "the workspace's own socket: {output}");

        // No running daemon: a sentence naming the endpoint action, not a buildctl call against a
        // socket that is not there.
        let absent = supervisor
            .prune_workspace(root.join("absent"), None)
            .expect_err("no daemon is running");
        assert!(absent.contains("is not running"), "{absent}");
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod daemon_config_tests {
    use super::DAEMON_ENTITLEMENTS;

    /// A build's `--network=host` is answered with the workspace's sandbox network, which the daemon has
    /// to be told to allow: BuildKit refuses the entitlement otherwise, and the request cannot be
    /// filtered on the way in (the frontend sets `NetMode=HOST` on the op inside the daemon).
    #[test]
    fn the_daemon_entitlements_allow_host_networking_and_say_what_that_means() {
        assert!(
            DAEMON_ENTITLEMENTS.contains("insecure-entitlements = [\"network.host\"]"),
            "{DAEMON_ENTITLEMENTS}"
        );
        assert!(
            DAEMON_ENTITLEMENTS.contains("slirp sandbox") && DAEMON_ENTITLEMENTS.contains("--disable-host-loopback"),
            "the file records that this is the sandbox, not the operator's host network: {DAEMON_ENTITLEMENTS}"
        );
    }
}

#[cfg(test)]
mod blocked_hosts_tests {
    use super::blocked_registry_hosts;

    /// With pull-through on, nothing is blocked: the store stays the daemon's mirror (so it is still the
    /// first source) and a miss reaches the registries the operator configured. With it off, Docker Hub
    /// and every mirrored registry are pointed at `127.0.0.1`, which is what makes a miss fail instead
    /// of downloading.
    #[test]
    fn host_networking_is_blocked_only_when_a_build_may_not_pull_what_the_store_lacks() {
        let directory = std::env::temp_dir().join(format!("blocked-hosts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let store = harness_docker_images::ImageStore::new(&directory);

        assert!(
            blocked_registry_hosts(&store, true).is_empty(),
            "a build may pull a base image the store does not hold"
        );
        let blocked = blocked_registry_hosts(&store, false);
        for host in ["registry-1.docker.io", "index.docker.io", "auth.docker.io"] {
            assert!(blocked.iter().any(|blocked| blocked == host), "{host} in {blocked:?}");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }
}
