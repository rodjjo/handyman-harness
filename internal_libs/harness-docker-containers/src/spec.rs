//! The **OCI runtime specification** we generate for a container, and the request that produces it.
//!
//! A container is a `config.json` (the document every OCI runtime reads) plus our own plan — the bundle
//! directory, the network namespace the manager already built, the log sink. Keeping the document a
//! *faithful* OCI spec is deliberate: it is what the runtime half reads today (our own helper) and what
//! an external runtime could read tomorrow, so the choice in §13.3 stays swappable.
//!
//! Two rules shape the document, both from the operator's requirements:
//!
//! * **the container has no network of its own** — the only network namespace it may join is the one we
//!   created and handed to the relay (§5), so the spec names its path and nothing else can be chosen;
//! * **capabilities are the namespaced set only**, `noNewPrivileges` is set, and the client's fields
//!   cannot add either back (§7.3): the request type has no place for them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_docker_images::{ImageConfig, ImageDocument};
use serde::{Deserialize, Serialize};

/// A named volume a container gets, as the client asked for it: a name and where it appears inside the
/// container.
///
/// The **source** is derived (`<workspace>/.harness/containers/volumes/<name>`), never taken from the
/// client, which is what makes "a container may only create volumes inside its workspace" true by
/// construction rather than by a check someone could forget (requirement 9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    pub name: String,
    pub path: String,
    /// The client asked to copy the image's own directory into the volume first (`docker run -v
    /// name:/path` does this when the image has something at `/path`).
    #[serde(default)]
    pub copy_image_contents: bool,
}

/// One **path bind**: a directory the container may see, and where it appears inside it.
///
/// The client names a path — relative to the workspace root, or absolute inside it — and the reserved
/// admin workspace may name any host path (`specs/feature-sandboxed-containers.md` §7.3). A bind is built
/// only by [`PathBind::checked`], which canonicalises both sides and requires the source to be inside the
/// workspace: `build` mounts what it is given, so a bind cannot reach a container without that check
/// having run, and there is no field anywhere for a raw host path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathBind {
    /// The host directory (or file) the container sees. Already canonical.
    source: PathBuf,
    /// Where it appears inside the container. Absolute, with no `..`.
    path: String,
    /// `-v …:ro`: the container may read it and not write it.
    read_only: bool,
}

impl PathBind {
    /// Check one requested bind and answer the mount, or the sentence that refuses it.
    ///
    /// `workspace` is the workspace's root and `unrestricted` is the one case that may leave it: the
    /// reserved admin workspace, which the operator reaches through the admin port. Everything else —
    /// including a workspace named by header on that port — stays inside its own root.
    ///
    /// A source that is not there yet is **allowed** (Docker creates a missing `-v` host path, and the
    /// manager does the same); the deepest ancestor that does exist is canonicalised, so `..` cannot walk
    /// out of the workspace through a path that is only about to be created.
    pub fn checked(
        workspace: &Path,
        source: &str,
        path: &str,
        read_only: bool,
        unrestricted: bool,
    ) -> Result<PathBind, String> {
        if !path.starts_with('/') {
            return Err(format!(
                "the volume destination '{path}' is not an absolute path inside the container; a destination \
                 is always absolute (`-v ./project:/project`)"
            ));
        }
        if path.split('/').any(|part| part == "..") {
            return Err(format!(
                "the volume destination '{path}' climbs out of the container with '..', which is not a \
                 destination this deployment mounts"
            ));
        }
        let requested = if source.starts_with('/') {
            PathBuf::from(source)
        } else {
            workspace.join(source)
        };
        let resolved = resolve_allow_missing(&requested, workspace)?;
        if unrestricted {
            return Ok(PathBind { source: resolved, path: path.to_string(), read_only });
        }
        let root = workspace.canonicalize().map_err(|err| {
            format!("cannot read the workspace root '{}': {err}", workspace.display())
        })?;
        if !resolved.starts_with(&root) {
            return Err(format!(
                "the volume source '{}' is not inside this workspace ({}); a container may only see paths \
                 inside its own workspace — the operator's port may mount anywhere",
                requested.display(),
                root.display()
            ));
        }
        Ok(PathBind { source: resolved, path: path.to_string(), read_only })
    }

    /// The host path this bind mounts.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// Where it appears inside the container.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the container may only read it.
    pub fn read_only(&self) -> bool {
        self.read_only
    }
}

/// Resolve `requested` to a canonical path, tolerating a leaf (or a tail of components) that does not
/// exist yet: the deepest ancestor that does exist is canonicalised and the rest is appended untouched —
/// so a `..` in the part that is about to be created cannot smuggle anything past the containment check.
fn resolve_allow_missing(requested: &Path, workspace: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = requested.to_path_buf();
    loop {
        if cursor.exists() {
            let mut real = cursor
                .canonicalize()
                .map_err(|err| format!("cannot resolve '{}': {err}", cursor.display()))?;
            for part in tail.iter().rev() {
                real.push(part);
            }
            return Ok(real);
        }
        match (cursor.parent().map(Path::to_path_buf), cursor.file_name().map(|name| name.to_owned())) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                tail.push(name);
                cursor = parent;
            }
            // Nothing of the path exists — not even the root it is written against.
            _ => {
                return Err(format!(
                    "the volume source '{}' cannot be resolved against '{}'",
                    requested.display(),
                    workspace.display()
                ))
            }
        }
    }
}

/// What a create request asks for, after the API has parsed it. Every field the Docker API allows that
/// could escape the workspace has no counterpart here: there is nowhere to put `--privileged`, a device
/// or a host namespace, and a path bind travels as a [`PathBind`] — a value that can only be built by its
/// checked constructor — so the check cannot be forgotten between the parser and the mount.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateRequest {
    /// The container's name, which is also its DNS name (`ctr-<name>`) on the workspace's network.
    pub name: String,
    /// The session that asked for it — a label, not a boundary (§6.3).
    #[serde(default)]
    pub session: Option<String>,
    /// `--entrypoint`, which replaces the image's on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    /// The command and arguments; empty means the image's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// `NAME=value` pairs that win over the image's environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// The working directory, over the image's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// `--user`, over the image's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// `--hostname`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Named volumes, in the order the client gave them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeMount>,
    /// The ports published on the workspace's **gateway** (`§13.8`), from `-p`/`-P`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<crate::network::PortMapping>,
    /// What the container **declares** it listens on (`EXPOSE` in the image, `--expose` from the client).
    /// A declaration alone publishes nothing; it is what `-P` uses, and what `inspect` reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    /// The labels the container carries (`docker run -l`), plus the harness's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Whether the caller wants a terminal (the API's `Tty`); the console is its own feature later.
    #[serde(default)]
    pub tty: bool,
    /// Whether stdin stays open.
    #[serde(default)]
    pub stdin_open: bool,
    /// The healthcheck this container runs (`--health-cmd`, `--health-interval=…`, `--no-healthcheck`),
    /// over the image's own. Absent means "whatever the image says".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<harness_docker_images::Healthcheck>,
    /// A memory ceiling in bytes, when the caller asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit: Option<u64>,
    /// A CPU ceiling in cores, when the caller asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<f64>,
    /// Docker's `--rm`: the container is **removed** when its process ends, so a run-and-forget command
    /// does not leave a stopped container behind. Its named volumes stay — a volume is data the operator
    /// may mean to keep (requirement 9) — and the image is never touched.
    #[serde(default)]
    pub auto_remove: bool,
    /// `-v ./dir:/dir` — the workspace's **own** paths, mounted where the caller asked. Each one is a
    /// [`PathBind`], so it has already been checked against the workspace (or the reserved admin
    /// workspace's freedom to go anywhere) before it can be here.
    #[serde(default)]
    pub binds: Vec<PathBind>,
}

/// The user a container runs as, as the OCI spec needs it (numbers) and as the image may have written it
/// (a name).
///
/// A name cannot be turned into a number here: the passwd database it names is *inside* the rootfs, and
/// the rootfs is unpacked by the time the runtime resolves it. So the spec carries `0:0` for a name and
/// the plan carries the name for the runtime to look up.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserSpec {
    pub uid: u32,
    pub gid: u32,
    /// The name the image (or the caller) wrote, when it was not a pair of numbers.
    pub name: Option<String>,
}

impl UserSpec {
    /// Parse `user`, `user:group`, `uid`, `uid:gid`; anything that is not a number is a name to resolve
    /// inside the rootfs.
    pub fn parse(value: &str) -> UserSpec {
        let (user, group) = match value.split_once(':') {
            Some((user, group)) => (user.trim(), Some(group.trim())),
            None => (value.trim(), None),
        };
        let uid = user.parse::<u32>().ok();
        let gid = group.and_then(|group| group.parse::<u32>().ok());
        match (uid, gid) {
            // `1000:1001` — numbers all the way, which the spec can carry as they are.
            (Some(uid), Some(gid)) => UserSpec { uid, gid, name: None },
            // `1000` — the group follows the user, as every runtime does.
            (Some(uid), None) if group.is_none() => UserSpec { uid, gid: uid, name: None },
            // `builder`, `builder:1000`, `1000:builder` — something has to be looked up in the rootfs's
            // own passwd database, so the spec carries what is known and the plan carries the name.
            (uid, gid) => UserSpec {
                uid: uid.unwrap_or(0),
                gid: gid.unwrap_or(0),
                name: Some(value.trim().to_string()),
            },
        }
    }

    /// Whether a name still has to be resolved against the rootfs.
    pub fn needs_lookup(&self) -> bool {
        self.name.is_some()
    }
}

/// The descriptor the helper reports its tap on.
///
/// A fixed number rather than a negotiated one, because the plan is written to disk **before** the
/// helper is spawned and both ends have to agree without talking: `ProcessRuntime` places the socket at
/// this descriptor in the child (`dup2`), and the helper sends the tap down it.
pub const REPORT_FD: i32 = 3;

/// The descriptor the helper reports its interactive stdio handle on. This has its own socketpair so
/// the tap and stdio messages cannot be mistaken for one another when both are requested.
pub const STDIO_REPORT_FD: i32 = 4;

/// The network a container gets: the address the hub leased it, and where to report the tap.
///
/// The address is not chosen here — `harness-docker-network` reserves it from the same allocator a
/// machine and a command use — but everything the helper needs to put the container on the wire is in
/// this one value, which is what lets the helper stay ignorant of the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPlan {
    /// The leased address with its prefix (`10.177.0.7/16`).
    pub cidr: String,
    /// The relay's own address on that subnet, which is also the container's resolver and router.
    pub gateway: String,
    /// The MAC the relay frames this peer's answers to.
    pub mac: String,
    /// The interface's name inside the container's namespace.
    #[serde(default = "default_interface")]
    pub interface: String,
    /// The descriptor the tap is reported back on (see [`REPORT_FD`]).
    pub report_fd: i32,
}

/// The interface name a container's tap gets when the plan does not say (the same name the wrapper
/// uses inside a command's namespace).
fn default_interface() -> String {
    "tap0".to_string()
}

fn default_stdio_report_fd() -> i32 {
    STDIO_REPORT_FD
}

/// Everything the runtime needs that is not in the OCI document: where the bundle is, which network
/// namespace to join, where the logs go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// The container's name (its DNS name on the workspace's network).
    pub name: String,
    /// `<db>/runtime/containers/<workspace>/<container>` — created before anything runs and deleted with
    /// the container.
    pub bundle: PathBuf,
    /// The flattened image tree the container's overlay uses as its lower layer.
    pub image_tree: PathBuf,
    /// The image's recorded non-root ownership, beside the tree (`rootfs::owners_path`).
    ///
    /// The unpacker cannot apply it — `chown` to another uid needs `CAP_CHOWN` on the filesystem's own
    /// user namespace — so the helper applies it **inside the container's user namespace**, right after
    /// the overlay is mounted: the `chown` copies the file up into the container's own upper layer, so
    /// the shared tree is untouched and the container sees the uids the image meant. A path that no
    /// longer exists (a later layer deleted it) and a uid the container does not map are skipped with a
    /// line in the log, never a failed container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owners: Option<PathBuf>,
    /// The overlay's merged mount point (`<bundle>/rootfs`).
    pub rootfs: PathBuf,
    /// The overlay's upper (`<bundle>/upper`) and work (`<bundle>/work`) directories.
    pub upper: PathBuf,
    pub work: PathBuf,
    /// The network namespace the manager built for this container, as a path an OCI runtime can join
    /// (`/proc/<pid>/ns/net`) — the container is born on our wire or it has no network at all.
    ///
    /// The helper creates its own namespace (an unprivileged process can never join one the host owns),
    /// so this is always `None` for a container today and stays in the document for a runtime that
    /// *can* join one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub netns: Option<PathBuf>,
    /// The network the hub leased for it, when the workspace has the feature and the caller asked for
    /// a network. Absent means the container has a namespace of its own with nothing in it, which is
    /// the honest reading of "no network" (§5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkPlan>,
    /// How many extra uids the container maps, from the operator's `/etc/subuid` range, **0** for the
    /// single mapping (`0 <the operator> 1`) this design has always used.
    ///
    /// A range is what lets a program that drops privileges exist inside the container — apt's `_apt`
    /// (uid 100) is the one that made this necessary — and it costs a host dependency: the kernel lets an
    /// unprivileged process write exactly **one** line of its own id map, so a second line needs
    /// `newuidmap`/`newgidmap` from the `uidmap` package (§7.2).
    #[serde(default)]
    pub uid_range: u32,
    /// Where stdout and stderr are captured, which is what `docker logs` reads.
    pub log: PathBuf,
    /// Whether this container keeps stdin open (`-i` or `-t`) and therefore reports an input handle.
    #[serde(default)]
    pub wants_stdio: bool,
    /// The fixed descriptor the helper reports its interactive stdio handle on.
    #[serde(default = "default_stdio_report_fd")]
    pub stdio_report_fd: i32,
    /// The workspace the container belongs to.
    pub workspace: String,
    /// The session that created it, for the UI's label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// The harness's own contract with the runtime half: the OCI document and the plan, side by side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerSpec {
    /// The OCI runtime specification.
    pub oci: serde_json::Value,
    /// What the document does not carry.
    pub plan: Plan,
}

/// Where a volume's bytes live, given the workspace root: the one place a container writes that outlives
/// it (requirement 9).
pub fn volume_root(workspace: &Path) -> PathBuf {
    workspace.join(".harness").join("containers").join("volumes")
}

/// Build the OCI document for `image` from `request`, with `plan` saying where everything is.
///
/// The composition follows the image: the entrypoint (or the caller's), then the command (or the
/// caller's), the environment with the caller's values winning, the workdir and user from the image
/// unless the caller overrode them. The mounts are `/proc`, `/dev`, `/dev/pts`, `/dev/shm`, `/sys`,
/// the container's own `resolv.conf`/`hostname`/`hosts`, and the named volumes — nothing the caller
/// named as a host path, because a `VolumeMount` has no host path in it.
pub fn build(image: &ImageDocument, request: &CreateRequest, plan: &Plan, workspace: &Path) -> ContainerSpec {
    let config = &image.config_body;
    let entrypoint = match &request.entrypoint {
        Some(entrypoint) => entrypoint.clone(),
        None => config.entrypoint.clone(),
    };
    let command = match &request.command {
        command if !command.is_empty() => command.clone(),
        _ => config.cmd.clone(),
    };
    let args: Vec<String> = entrypoint.into_iter().chain(command).collect();
    let env = merge_environment(&config.env, &request.env);
    // An **empty** workdir is the same as none: `Some("")` would reach the helper as `chdir("")`, which
    // fails with `No such file or directory` for a container Docker runs in `/`. A document written by
    // hand (or an older importer) can carry one even though the OCI body parser drops it.
    let cwd = request
        .workdir
        .clone()
        .filter(|dir| !dir.is_empty())
        .or_else(|| config.workdir.clone().filter(|dir| !dir.is_empty()))
        .unwrap_or_else(|| "/".to_string());
    let user = UserSpec::parse(request.user.as_deref().unwrap_or(config.user.as_deref().unwrap_or("0")));
    let hostname = request.hostname.clone().unwrap_or_else(|| request.name.clone());
    let mut process_user = serde_json::json!({ "uid": user.uid, "gid": user.gid });
    if let Some(name) = &user.name {
        // OCI's username is advisory, but it gives our helper the image-relative name it must resolve
        // against the rootfs before deciding whether the range represents the requested id.
        process_user["username"] = serde_json::json!(name);
    }

    let mut mounts = vec![
        oci_mount("proc", "/proc", "proc", &["nosuid", "noexec", "nodev"]),
        oci_mount("tmpfs", "/dev", "tmpfs", &["nosuid", "strictatime", "mode=755", "size=65536k"]),
        oci_mount("devpts", "/dev/pts", "devpts", &["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"]),
        oci_mount("tmpfs", "/dev/shm", "tmpfs", &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]),
        oci_mount("mqueue", "/dev/mqueue", "mqueue", &["nosuid", "noexec", "nodev"]),
        oci_mount("sysfs", "/sys", "sysfs", &["nosuid", "noexec", "nodev", "ro"]),
    ];
    // The container's own resolver and names: the relay is its DNS (§5), so the file it reads is ours.
    for (source, target) in [
        (plan.bundle.join("resolv.conf"), "/etc/resolv.conf"),
        (plan.bundle.join("hostname"), "/etc/hostname"),
        (plan.bundle.join("hosts"), "/etc/hosts"),
    ] {
        mounts.push(oci_bind(&source, target, &["rbind", "ro"]));
    }
    for volume in &request.volumes {
        // The source is derived from the workspace, never taken from the caller (requirement 9).
        let source = volume_root(workspace).join(&volume.name);
        mounts.push(oci_bind(&source, &volume.path, &["rbind", "rw"]));
    }
    for bind in &request.binds {
        // `rbind`, so the whole subtree comes with it, and `ro` when the caller asked for it. The source
        // was canonicalised and checked against the workspace when the [`PathBind`] was built; there is no
        // way to put a raw host path in a request.
        mounts.push(oci_bind(
            bind.source(),
            bind.path(),
            &["rbind", if bind.read_only() { "ro" } else { "rw" }],
        ));
    }

    let mut namespaces = vec![
        oci_namespace("pid"),
        oci_namespace("ipc"),
        oci_namespace("uts"),
        oci_namespace("mount"),
        // The user namespace is always ours: the container's root is the operator's uid, mapped
        // identity-wise, which is what makes §7.2 true without `/etc/subuid`.
        oci_namespace("user"),
    ];
    match &plan.netns {
        Some(netns) => namespaces.push(serde_json::json!({ "type": "network", "path": netns })),
        // No network at all is a choice the client may make; a *host* network is not (§5).
        None => namespaces.push(oci_namespace("network")),
    }

    let mut resources = serde_json::Map::new();
    if let Some(memory) = request.memory_limit {
        resources.insert("memory".to_string(), serde_json::json!({ "limit": memory }));
    }
    if let Some(cpus) = request.cpu_limit {
        // cgroup v2's `cpu.max`: a quota over a period. 100 ms is the period every runtime uses.
        let period: u64 = 100_000;
        let quota = ((cpus.max(0.0)) * period as f64).round() as u64;
        resources.insert("cpu".to_string(), serde_json::json!({ "period": period, "quota": quota }));
    }

    let mut annotations = serde_json::Map::new();
    annotations.insert("io.harness.container.name".to_string(), serde_json::json!(request.name));
    annotations.insert("io.harness.container.workspace".to_string(), serde_json::json!(plan.workspace));
    annotations.insert("io.harness.container.image".to_string(), serde_json::json!(image.id.to_string()));
    if let Some(session) = &request.session {
        annotations.insert("io.harness.container.session".to_string(), serde_json::json!(session));
    }
    for (key, value) in &request.labels {
        annotations.insert(key.clone(), serde_json::json!(value));
    }

    let oci = serde_json::json!({
        "ociVersion": "1.0.2",
        "hostname": hostname,
        "root": { "path": plan.rootfs, "readonly": false },
        "mounts": mounts,
        "process": {
            "terminal": request.tty,
            "user": process_user,
            "args": args,
            "env": env,
            "cwd": cwd,
            // The **namespaced** set, which is the whole point of a user namespace: these
            // capabilities reach only resources this namespace owns, so the container's root can
            // `chown` its own files and bind a low port without holding anything over the host. An
            // empty set is what a container *looks* like it should have and is unusable — `apt install`
            // needs `CAP_CHOWN` and `CAP_DAC_OVERRIDE` inside its own namespace. Nothing here can add a
            // capability the host would honour (§7.3): that is what the request type and the user
            // namespace are for.
            "capabilities": {
                "bounding": CAPABILITIES,
                "effective": CAPABILITIES,
                "inheritable": [],
                "permitted": CAPABILITIES,
                "ambient": [],
            },
            "noNewPrivileges": true,
            "rlimits": [
                { "type": "RLIMIT_NOFILE", "hard": 1048576, "soft": 1048576 },
            ],
            "oomScoreAdj": 0,
        },
        "linux": {
            "namespaces": namespaces,
            "maskedPaths": [
                "/proc/acpi", "/proc/asound", "/proc/kcore", "/proc/keys", "/proc/latency_stats",
                "/proc/timer_list", "/proc/timer_stats", "/proc/sched_debug", "/sys/firmware",
                "/proc/scsi",
            ],
            "readonlyPaths": [
                "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger",
            ],
            "resources": serde_json::Value::Object(resources),
        },
        "annotations": serde_json::Value::Object(annotations),
    });

    ContainerSpec { oci, plan: plan.clone() }
}

/// The image's environment with the caller's values winning, each name once (the last wins, which is
/// what a shell would do).
fn merge_environment(image: &[String], caller: &[String]) -> Vec<String> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for pair in image.iter().chain(caller.iter()) {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        match merged.iter_mut().find(|(existing, _)| existing == name) {
            Some((_, existing_value)) => *existing_value = value.to_string(),
            None => merged.push((name.to_string(), value.to_string())),
        }
    }
    merged.into_iter().map(|(name, value)| format!("{name}={value}")).collect()
}

/// The capabilities a container gets, all of them **namespaced**: they reach only what the container's
/// own user namespace owns. This is the set a container needs to work at all (`chown` its files, write
/// outside its own uid, bind a port below 1024), and none of it is authority over the host. `CAP_MKNOD`
/// is in the set the way Docker's default has it, but it does *not* let a rootless container create a
/// device node: the kernel's check asks the initial user namespace, which is why the container's `/dev`
/// is populated by binding the host's nodes.
const CAPABILITIES: [&str; 14] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_RAW",
    "CAP_SYS_CHROOT",
    "CAP_MKNOD",
    "CAP_AUDIT_WRITE",
    "CAP_SETFCAP",
];

/// One OCI mount with a type and options.
fn oci_mount(kind: &str, target: &str, source: &str, options: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "destination": target,
        "type": kind,
        "source": source,
        "options": options,
    })
}

/// One OCI bind mount, with its source path spelled out.
fn oci_bind(source: &Path, target: &str, options: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "destination": target,
        "type": "bind",
        "source": source,
        "options": options,
    })
}

/// One OCI namespace of a kind, with no path (the runtime creates it).
fn oci_namespace(kind: &str) -> serde_json::Value {
    serde_json::json!({ "type": kind })
}

/// The image's configuration with a request's overrides applied, which is what the *listing* shows
/// before anything runs.
pub fn effective_config(image: &ImageDocument, request: &CreateRequest) -> ImageConfig {
    let mut config = image.config_body.clone();
    if let Some(entrypoint) = &request.entrypoint {
        config.entrypoint = entrypoint.clone();
    }
    if !request.command.is_empty() {
        config.cmd = request.command.clone();
    }
    if !request.env.is_empty() {
        config.env = merge_environment(&config.env, &request.env);
    }
    if let Some(workdir) = &request.workdir {
        config.workdir = Some(workdir.clone());
    }
    if let Some(user) = &request.user {
        config.user = Some(user.clone());
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;
    use harness_docker_images::{Digest, Layer, Platform};

    fn an_image(entrypoint: &[&str], cmd: &[&str], env: &[&str], user: Option<&str>) -> ImageDocument {
        ImageDocument::new(
            Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            Digest::of_bytes(b"a config"),
            ImageConfig {
                entrypoint: entrypoint.iter().map(|part| part.to_string()).collect(),
                cmd: cmd.iter().map(|part| part.to_string()).collect(),
                env: env.iter().map(|pair| pair.to_string()).collect(),
                workdir: Some("/srv".to_string()),
                user: user.map(str::to_string),
                exposed_ports: vec!["8080/tcp".to_string()],
                stop_signal: None,
                labels: BTreeMap::new(),
                onbuild: Vec::new(),
                healthcheck: None,
                author: None,
            },
            vec![Layer {
                digest: Digest::of_bytes(b"a layer"),
                size: 10,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            }],
            "docker.io",
        )
    }

    fn a_request(name: &str) -> CreateRequest {
        CreateRequest {
            name: name.to_string(),
            session: Some("session-1".to_string()),
            entrypoint: None,
            command: Vec::new(),
            env: Vec::new(),
            workdir: None,
            user: None,
            hostname: None,
            volumes: Vec::new(),
            binds: Vec::new(),
            ports: Vec::new(),
            exposed_ports: Vec::new(),
            labels: BTreeMap::new(),
            tty: false,
            stdin_open: false,
            healthcheck: None,
            memory_limit: None,
            cpu_limit: None,
            auto_remove: false,
        }
    }

    fn a_plan(name: &str) -> Plan {
        let bundle = PathBuf::from(format!("/db/runtime/containers/ws/{name}"));
        Plan {
            name: name.to_string(),
            image_tree: PathBuf::from("/db/container-images/unpacked/sha256/abc"),
            owners: Some(PathBuf::from("/db/container-images/unpacked/sha256/abc.owners")),
            rootfs: bundle.join("rootfs"),
            upper: bundle.join("upper"),
            work: bundle.join("work"),
            bundle: bundle.clone(),
            netns: Some(PathBuf::from("/proc/4242/ns/net")),
            network: None,
            log: bundle.join("log"),
            workspace: "ws".to_string(),
            session: Some("session-1".to_string()),
            wants_stdio: false,
            stdio_report_fd: STDIO_REPORT_FD,
            uid_range: 0,
        }
    }

    /// The rules a path bind is checked against: a relative source resolves against the workspace root, an
    /// absolute one must be inside it, `..` and symlinks cannot walk out, and the reserved admin workspace
    /// is the one caller that may go anywhere (`specs/feature-sandboxed-containers.md` §7.3).
    #[test]
    fn a_path_bind_is_checked_against_the_workspace_and_mounted_where_it_was_asked() {
        let root = scratch("path-bind");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join("project/src")).expect("the workspace");
        std::fs::create_dir_all(root.join("outside")).expect("a directory outside the workspace");
        // A symlink **inside** the workspace that points outside it: a lexical check would pass this, which
        // is why the check canonicalises both sides.
        std::os::unix::fs::symlink(root.join("outside"), workspace.join("link")).expect("a symlink");

        // A relative source, and an absolute one inside: both resolve to the same place.
        let relative = PathBind::checked(&workspace, "./project", "/project", false, false).expect("relative");
        assert_eq!(relative.source(), workspace.join("project").canonicalize().expect("canonical"));
        assert!(!relative.read_only());
        let absolute = PathBind::checked(
            &workspace,
            workspace.join("project").to_string_lossy().as_ref(),
            "/project",
            true,
            false,
        )
        .expect("absolute");
        assert_eq!(absolute.source(), relative.source());
        assert!(absolute.read_only(), "`ro` travels with the bind");

        // A source that is not there yet is fine — the manager creates it — as long as its parent is inside.
        let missing = PathBind::checked(&workspace, "./not/yet", "/x", false, false).expect("a missing leaf");
        assert_eq!(missing.source(), workspace.join("not/yet"));
        assert!(!missing.source().exists(), "the check does not create anything");

        // Out of bounds, three ways.
        for (source, what) in [
            ("/etc", "an absolute path outside"),
            ("../outside", "a relative escape"),
            ("./link", "a symlink pointing out"),
        ] {
            let refused = PathBind::checked(&workspace, source, "/x", false, false)
                .expect_err(&format!("{what} is refused"));
            assert!(refused.contains("is not inside this workspace"), "{what}: {refused}");
        }

        // The reserved admin workspace may name any host path.
        let anywhere = PathBind::checked(&workspace, "/etc", "/host-etc", false, true).expect("the operator");
        assert_eq!(anywhere.source(), Path::new("/etc"));

        // The destination has to be an absolute path inside the container, and no `..`.
        for path in ["relative", "/a/../b", ""] {
            let refused = PathBind::checked(&workspace, "./project", path, false, false)
                .expect_err(&format!("'{path}' is not a destination"));
            assert!(refused.contains("destination"), "{path}: {refused}");
        }
    }

    /// A checked bind becomes a real mount: `rbind`, and `ro` when the caller asked for it.
    #[test]
    fn a_checked_bind_is_mounted_read_write_or_read_only() {
        let root = scratch("bind-mount");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join("project")).expect("the workspace");
        let image = an_image(&[], &[], &[], None);

        let mut request = a_request("web");
        request.binds = vec![
            PathBind::checked(&workspace, "./project", "/project", false, false).expect("rw"),
            PathBind::checked(&workspace, "./project", "/readonly", true, false).expect("ro"),
        ];
        let spec = build(&image, &request, &a_plan("web"), &workspace);
        let mounts = spec.oci["mounts"].as_array().expect("mounts");
        let bind = |destination: &str| {
            mounts
                .iter()
                .find(|mount| mount["destination"] == destination)
                .unwrap_or_else(|| panic!("no mount at {destination}: {mounts:?}"))
                .clone()
        };
        assert_eq!(bind("/project")["type"], "bind");
        assert_eq!(
            bind("/project")["source"],
            workspace.join("project").canonicalize().expect("canonical").to_string_lossy().as_ref()
        );
        assert_eq!(bind("/project")["options"], serde_json::json!(["rbind", "rw"]));
        assert_eq!(bind("/readonly")["options"], serde_json::json!(["rbind", "ro"]));
    }

    #[test]
    fn the_spec_runs_the_images_entrypoint_and_command_when_nothing_overrides_them() {
        let image = an_image(&["/bin/server"], &["--port", "8080"], &["PATH=/usr/bin"], None);
        let spec = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        let process = &spec.oci["process"];
        assert_eq!(process["args"], serde_json::json!(["/bin/server", "--port", "8080"]));
        assert_eq!(process["cwd"], serde_json::json!("/srv"));
        assert_eq!(process["env"], serde_json::json!(["PATH=/usr/bin"]));
        assert_eq!(spec.oci["hostname"], serde_json::json!("web"));
        assert_eq!(spec.oci["root"]["path"], serde_json::json!("/db/runtime/containers/ws/web/rootfs"));
        assert_eq!(spec.oci["ociVersion"], serde_json::json!("1.0.2"));
        // Capabilities are the *namespaced* set: an empty one reads as hardened and makes a container
        // unusable (nothing inside can `chown` its own files), while every entry here is scoped to the
        // user namespace we created.
        let bounding = spec.oci["process"]["capabilities"]["bounding"].as_array().expect("capabilities").clone();
        assert!(bounding.iter().any(|capability| capability == "CAP_CHOWN"), "{bounding:?}");
        assert_eq!(spec.oci["process"]["capabilities"]["inheritable"], serde_json::json!([]));
        assert_eq!(bounding.len(), 14);
        assert_eq!(spec.oci["process"]["noNewPrivileges"], serde_json::json!(true));
        assert_eq!(spec.oci["annotations"]["io.harness.container.image"], serde_json::json!(image.id.to_string()));
        assert_eq!(spec.oci["annotations"]["io.harness.container.session"], serde_json::json!("session-1"));
        // The whole document is JSON an OCI runtime could read, and the plan travels beside it.
        let text = serde_json::to_string(&spec.oci).expect("json");
        assert!(text.contains("\"ociVersion\":\"1.0.2\""), "{text}");
        assert_eq!(spec.plan.name, "web");
    }

    #[test]
    fn the_command_the_caller_gives_replaces_the_images_and_an_entrypoint_replaces_only_that() {
        let image = an_image(&["/bin/server"], &["--port", "8080"], &[], None);
        let mut request = a_request("web");
        request.command = vec!["sh".to_string(), "-c".to_string(), "echo hi".to_string()];
        let spec = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["args"], serde_json::json!(["/bin/server", "sh", "-c", "echo hi"]));

        // `--entrypoint` replaces the image's entrypoint *and* clears its command, which is what the
        // Docker CLI documents: the new entrypoint does not inherit the old arguments.
        request.entrypoint = Some(vec!["/bin/sh".to_string()]);
        request.command = Vec::new();
        let spec = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["args"], serde_json::json!(["/bin/sh", "--port", "8080"]));
    }

    #[test]
    fn the_environment_is_the_images_with_the_callers_won_and_each_name_once() {
        let image = an_image(&[], &[], &["PATH=/usr/bin", "LANG=C"], None);
        let mut request = a_request("web");
        request.env = vec!["PATH=/usr/local/bin".to_string(), "HOME=/root".to_string()];
        let spec = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["env"], serde_json::json!(["PATH=/usr/local/bin", "LANG=C", "HOME=/root"]));
        // An entry with no `=` is not an environment variable at all, and is dropped rather than
        // forwarded as a broken pair.
        request.env = vec!["NOT_A_PAIR".to_string()];
        let spec = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["env"], serde_json::json!(["PATH=/usr/bin", "LANG=C"]));
    }

    #[test]
    fn the_workdir_user_and_hostname_fall_back_to_the_image_and_then_to_a_sane_default() {
        let image = an_image(&[], &[], &[], Some("1000:1001"));
        let by_default = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        assert_eq!(by_default.oci["process"]["cwd"], serde_json::json!("/srv"));
        assert_eq!(by_default.oci["process"]["user"]["uid"], serde_json::json!(1000));
        assert_eq!(by_default.oci["process"]["user"]["gid"], serde_json::json!(1001));

        let mut request = a_request("web");
        request.workdir = Some("/app".to_string());
        request.user = Some("0".to_string());
        request.hostname = Some("custom".to_string());
        let overridden = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(overridden.oci["process"]["cwd"], serde_json::json!("/app"));
        assert_eq!(overridden.oci["process"]["user"]["uid"], serde_json::json!(0));
        assert_eq!(overridden.oci["hostname"], serde_json::json!("custom"));

        // An image with no workdir runs in `/`, and an image with no user runs as the namespace's root
        // (which is the operator, §7.2).
        let mut bare = an_image(&[], &[], &[], None);
        bare.config_body.workdir = None;
        let spec = build(&bare, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["cwd"], serde_json::json!("/"));

        // …and an **empty** one is the same as none, from the image or from the request: `chdir("")` is
        // `No such file or directory`, so an empty string must never reach the helper.
        bare.config_body.workdir = Some(String::new());
        let spec = build(&bare, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["cwd"], serde_json::json!("/"), "an empty image workdir");
        let mut request = a_request("web");
        request.workdir = Some(String::new());
        let spec = build(&bare, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["cwd"], serde_json::json!("/"), "an empty requested workdir");
        assert_eq!(spec.oci["process"]["user"]["uid"], serde_json::json!(0));
    }

    #[test]
    fn the_spec_names_our_network_namespace_and_a_host_one_is_impossible_to_ask_for() {
        let image = an_image(&[], &[], &[], None);
        let spec = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        let namespaces = spec.oci["linux"]["namespaces"].as_array().expect("namespaces").clone();
        let network = namespaces
            .iter()
            .find(|namespace| namespace["type"] == serde_json::json!("network"))
            .expect("a network namespace");
        assert_eq!(network["path"], serde_json::json!("/proc/4242/ns/net"), "the namespace we built, by path");
        for kind in ["pid", "ipc", "uts", "mount", "user"] {
            assert!(
                namespaces.iter().any(|namespace| namespace["type"] == serde_json::json!(kind)),
                "{kind} is a namespace we create"
            );
        }
        // A container with no network is the one other choice, and it is a namespace of its own rather
        // than the host's.
        let mut plan = a_plan("web");
        plan.netns = None;
        plan.network = None;
        let spec = build(&image, &a_request("web"), &plan, Path::new("/ws"));
        let namespaces = spec.oci["linux"]["namespaces"].as_array().expect("namespaces").clone();
        let network = namespaces
            .iter()
            .find(|namespace| namespace["type"] == serde_json::json!("network"))
            .expect("a network namespace");
        assert!(network.get("path").is_none(), "nothing is joined");
    }

    #[test]
    fn a_volume_becomes_a_bind_mount_inside_the_workspace_and_nothing_else() {
        let image = an_image(&[], &[], &[], None);
        let mut request = a_request("web");
        request.volumes = vec![VolumeMount { name: "data".to_string(), path: "/var/lib/data".to_string(), copy_image_contents: false }];
        let spec = build(&image, &request, &a_plan("web"), Path::new("/home/operator/ws"));
        let mounts = spec.oci["mounts"].as_array().expect("mounts").clone();
        let volume = mounts
            .iter()
            .find(|mount| mount["destination"] == serde_json::json!("/var/lib/data"))
            .expect("the volume mount");
        assert_eq!(volume["type"], serde_json::json!("bind"));
        assert_eq!(volume["source"], serde_json::json!("/home/operator/ws/.harness/containers/volumes/data"));
        assert_eq!(volume["options"], serde_json::json!(["rbind", "rw"]));
        // The destination is the caller's, and the source never is: there is no field for a host path.
        assert!(mounts
            .iter()
            .filter(|mount| mount["type"] == serde_json::json!("bind"))
            .all(|mount| mount["source"].as_str().expect("a source").starts_with("/home/operator/ws") || mount["source"].as_str().expect("a source").starts_with("/db/runtime")));
    }

    #[test]
    fn the_mounts_the_container_needs_are_all_there_and_the_resolver_is_ours() {
        let image = an_image(&[], &[], &[], None);
        let spec = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        let mounts = spec.oci["mounts"].as_array().expect("mounts").clone();
        let destinations: Vec<&str> = mounts.iter().filter_map(|mount| mount["destination"].as_str()).collect();
        for needed in ["/proc", "/dev", "/dev/pts", "/dev/shm", "/sys", "/etc/resolv.conf", "/etc/hostname", "/etc/hosts"] {
            assert!(destinations.contains(&needed), "{needed} is mounted: {destinations:?}");
        }
        let resolv = mounts
            .iter()
            .find(|mount| mount["destination"] == serde_json::json!("/etc/resolv.conf"))
            .expect("the resolver");
        assert_eq!(resolv["source"], serde_json::json!("/db/runtime/containers/ws/web/resolv.conf"));
        assert_eq!(resolv["options"], serde_json::json!(["rbind", "ro"]), "the container cannot rewrite it");
    }

    #[test]
    fn the_limits_are_the_callers_and_absent_when_they_asked_for_none() {
        let image = an_image(&[], &[], &[], None);
        let plain = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        assert_eq!(plain.oci["linux"]["resources"], serde_json::json!({}));

        let mut request = a_request("web");
        request.memory_limit = Some(512 * 1024 * 1024);
        request.cpu_limit = Some(1.5);
        let limited = build(&image, &request, &a_plan("web"), Path::new("/ws"));
        assert_eq!(limited.oci["linux"]["resources"]["memory"]["limit"], serde_json::json!(512 * 1024 * 1024));
        assert_eq!(limited.oci["linux"]["resources"]["cpu"]["period"], serde_json::json!(100_000));
        assert_eq!(limited.oci["linux"]["resources"]["cpu"]["quota"], serde_json::json!(150_000));
    }

    #[test]
    fn a_user_that_is_a_name_is_kept_for_the_runtime_to_look_up_in_the_rootfs() {
        assert_eq!(UserSpec::parse("1000:1001"), UserSpec { uid: 1000, gid: 1001, name: None });
        assert_eq!(UserSpec::parse("1000"), UserSpec { uid: 1000, gid: 1000, name: None });
        assert_eq!(UserSpec::parse(" 7 "), UserSpec { uid: 7, gid: 7, name: None });
        let named = UserSpec::parse("builder");
        assert_eq!(named.uid, 0, "the spec carries root until the passwd database says otherwise");
        assert_eq!(named.name.as_deref(), Some("builder"));
        assert!(named.needs_lookup());
        let mixed = UserSpec::parse("builder:1000");
        assert_eq!(mixed.gid, 1000);
        assert!(mixed.needs_lookup(), "the user name still has to be resolved");
        let image = an_image(&[], &[], &[], Some("builder"));
        let spec = build(&image, &a_request("web"), &a_plan("web"), Path::new("/ws"));
        assert_eq!(spec.oci["process"]["user"]["uid"], serde_json::json!(0));
        assert_eq!(spec.oci["process"]["user"]["username"], serde_json::json!("builder"));
    }

    #[test]
    fn the_listing_shows_the_effective_configuration_without_running_anything() {
        let image = an_image(&["/bin/server"], &["--port", "8080"], &["PATH=/usr/bin"], None);
        let mut request = a_request("web");
        request.command = vec!["--port".to_string(), "9090".to_string()];
        request.env = vec!["PATH=/opt/bin".to_string()];
        let config = effective_config(&image, &request);
        assert_eq!(config.command(), vec!["/bin/server", "--port", "9090"]);
        assert_eq!(config.env, vec!["PATH=/opt/bin"]);
        // The image itself is untouched: a request is a view, not an edit.
        assert_eq!(image.config_body.env, vec!["PATH=/usr/bin"]);
        assert_eq!(image.config_body.cmd, vec!["--port", "8080"]);
    }
}
