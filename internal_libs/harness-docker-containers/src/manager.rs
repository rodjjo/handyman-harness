//! The **manager**: every container's life, from create to remove, and the two sweeps that make
//! requirement 4 true.
//!
//! Three lifetimes meet here and the layout says which is which:
//!
//! * `<db>/container-images/unpacked/sha256/<hex>/` — an image's flattened tree, unpacked once and
//!   shared by every container of that image (`harness-docker-images`, §4.3);
//! * `<db>/runtime/containers/<workspace>/<container>/` — everything a container owns: its overlay
//!   upper and work, its `rootfs` mount point, its OCI `config.json`, our `plan.yml`, its
//!   `container.yml` record, its log. **The bundle is the container**: deleting it is deleting the
//!   container, which is why the start-up sweep can delete the whole tree and leave nothing naming
//!   something gone;
//! * `<ws>/.harness/containers/volumes/<name>/` — the one place a container writes that outlives it.
//!
//! The **workspace is the scope** of everything: `list`, `get`, `stop` and `remove` all take one and
//! refuse to see anything outside it (requirement 10), and the volume root is derived from it
//! (requirement 9).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_docker_images::{ImageDocument, ImageStore};

use crate::network::SharedNetwork;
use crate::rootfs::unpack_image;
use crate::runtime::{ExecOutput, ExecProcess, Runtime, Spawned};
use crate::spec::{build, ContainerSpec, CreateRequest, Plan};
use crate::state::{
    Change, ChangeKind, ContainerEvent, ContainerRecord, Exit, Health, HealthCheck, HealthStatus,
    HEALTH_LOG_LIMIT,
};

// The manager's parts, one per reason to change: a bundle's layout, the health runner, the lifecycle
// transitions and sweeps, reading, the volumes, the workspace network's ports and addresses, the
// process table and the overlay diff. Each child of this module reads the same private fields, so the
// split needs no accessor methods.
mod bundle;
mod changes;
mod health;
mod lifecycle;
mod ports;
mod processes;
mod reading;
mod volumes;

// Re-exported so the crate root, the sibling modules and the tests below name these items through
// `manager`, exactly as they did when they were defined in this file. The health runner, the lifecycle
// transitions, the ports and the reading methods are inherent methods, so their modules need no
// re-export.
pub use bundle::*;
pub use changes::*;
pub use processes::*;
pub use volumes::*;

/// How many events a subscriber may fall behind by. A client slower than this loses the oldest events
/// rather than stalling the manager: an event is news, not a queue of work.
const EVENT_BACKLOG: usize = 256;

/// How long a stop waits between SIGTERM and SIGKILL when the caller does not say.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(10);

/// The workspace a container belongs to: its id (the scope) and its root (where volumes live).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRef {
    /// The workspace uuid, which is what every record carries and every call checks.
    pub id: String,
    /// The workspace's directory on disk.
    pub root: PathBuf,
}

/// What a sweep did, which the front end reports as a line rather than as ghosts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Containers found (and, at shutdown, stopped).
    pub containers: usize,
    /// Workspaces they belonged to.
    pub workspaces: usize,
}

/// The live stdio of a running container that asked for one (`docker run -i`/`-it`): the **write** half
/// of its terminal master, or of the pipe behind a non-terminal stdin — plus whether it is a terminal,
/// which is what decides how an attach frames the container's output.
pub struct ContainerStdio {
    /// Whether the container's own stdio is a pty (raw bytes) rather than a pipe (`-i` without `-t`).
    pub tty: bool,
    /// Writing here is writing the container's stdin.
    pub input: std::fs::File,
}

/// The container manager: one per deployment, like `harness-qemu`'s machine manager.
pub struct ContainerManager {
    /// `<db>/runtime/containers`.
    root: PathBuf,
    /// The image store, for unpacking a tree and for the record's image digest.
    store: ImageStore,
    /// The kernel half. One implementation today, and the seam that keeps §13.3 open.
    runtime: Arc<dyn Runtime>,
    /// Where a container's place on the workspace's network comes from, when this deployment has one.
    network: Option<SharedNetwork>,
    /// How many extra uids a container maps from the operator's `/etc/subuid` range (0 = the one mapping).
    uid_range: u32,
    /// The live stdio of each **running** container that asked for one, by container id. Registered when
    /// the container starts and dropped when it stops: an `attach` that wants to write looks it up here,
    /// and a container that never asked for stdin has no entry (so the write is refused by name).
    stdio: Mutex<BTreeMap<String, Arc<Mutex<ContainerStdio>>>>,
    /// What has happened to containers while somebody was listening — `docker events`. The bus is **live**
    /// and bounded: a slow client loses the oldest events rather than stalling a container's start, and
    /// nothing is kept for a client that was not there (requirement 4 means there is no history to keep).
    events: tokio::sync::broadcast::Sender<ContainerEvent>,
}

impl ContainerManager {
    /// A manager rooted at `root` (`<db>/runtime/containers`), reading images from `store`.
    pub fn new(root: impl Into<PathBuf>, store: ImageStore, runtime: Arc<dyn Runtime>) -> ContainerManager {
        ContainerManager {
            root: root.into(),
            store,
            runtime,
            network: None,
            uid_range: 0,
            stdio: Mutex::new(BTreeMap::new()),
            events: tokio::sync::broadcast::channel(EVENT_BACKLOG).0,
        }
    }

    /// Listen to what happens to containers (`docker events`). Live only: what a client with no
    /// subscription missed is not kept.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ContainerEvent> {
        self.events.subscribe()
    }

    /// Tell whoever is listening that something happened.
    fn announce(&self, action: &str, record: &ContainerRecord, exit: Option<i32>) {
        // A send with nobody listening is not an error: the bus exists whether or not a client is there.
        let _ = self.events.send(ContainerEvent {
            action: action.to_string(),
            id: record.id.clone(),
            name: record.name.clone(),
            workspace: record.workspace.clone(),
            exit,
            time: chrono::Utc::now().to_rfc3339(),
        });
    }

    /// The same manager, with a **uid range** for its containers: `count` extra uids are mapped from the
    /// operator's `/etc/subuid` range, which is what lets a program that drops privileges (apt's `_apt`)
    /// work inside a container. `0` — the default — keeps the single mapping, and its property that
    /// everything a container writes on the host is the operator's own file (§7.2).
    pub fn with_uid_range(mut self, count: u32) -> ContainerManager {
        self.uid_range = count;
        self
    }

    /// The same manager, with the workspace's network behind it: a created container is leased an
    /// address, and its tap is attached to the relay when it starts.
    pub fn with_network(mut self, network: SharedNetwork) -> ContainerManager {
        self.network = Some(network);
        self
    }

    /// The manager's root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The image store it reads from.
    pub fn store(&self) -> &ImageStore {
        &self.store
    }

    /// The optional uid range configured for containers managed by this deployment.
    pub fn uid_range(&self) -> u32 {
        self.uid_range
    }

    // ------------------------------------------------------------------ internals

    /// `<root>/<key>/<id>`, where the key is [`crate::workspace_key`] and not the id itself — see that
    /// function for why (the workspace's Docker socket shares the directory and an `AF_UNIX` path is
    /// capped at `SUN_LEN`).
    fn bundle_path(&self, workspace: &str, id: &str) -> PathBuf {
        self.root.join(crate::workspace_key(workspace)).join(id)
    }

    /// `<db>/container-images/unpacked/sha256/<hex>` — the flattened tree, shared by every container of
    /// the image. The layout is the store's own ([`ImageStore::unpacked_tree`]), so it is named in one
    /// place: the build unpacks an intermediate stage's tree with the same call.
    fn image_tree_path(&self, image: &ImageDocument) -> PathBuf {
        self.store.unpacked_tree(image)
    }

    /// The workspace directories under the root.
    fn workspaces(&self) -> Result<Vec<String>, String> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.root.display())),
        };
        Ok(entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .collect())
    }

    /// How many containers (and workspaces) are on disk, for a sweep to report.
    fn count(&self) -> Result<Sweep, String> {
        let mut sweep = Sweep::default();
        for workspace in self.workspaces()? {
            sweep.containers += self.list_in(&self.root.join(&workspace))?.len();
            sweep.workspaces += 1;
        }
        Ok(sweep)
    }

    /// Keep the running container's stdio handle, so an attached client can write to its stdin.
    pub(crate) fn register_stdio(&self, id: &str, input: std::fs::File, tty: bool) {
        self.stdio
            .lock()
            .expect("the container stdio")
            .insert(id.to_string(), Arc::new(Mutex::new(ContainerStdio { tty, input })));
    }

    /// Drop a container's stdio handle: it is no longer a container anything can write to.
    pub(crate) fn forget_stdio(&self, id: &str) {
        self.stdio.lock().expect("the container stdio").remove(id);
    }

    /// The live stdio of one container of a workspace, if it has one **now**. `None` is the honest answer
    /// for a container that never asked for stdin *and* for one that has not started yet — the caller
    /// (`docker run -i` attaches before it starts) waits and asks again.
    pub fn stdio_input(
        &self,
        workspace: &WorkspaceRef,
        id_or_name: &str,
    ) -> Result<Option<Arc<Mutex<ContainerStdio>>>, String> {
        let record = self.get(workspace, id_or_name)?;
        Ok(self.stdio.lock().expect("the container stdio").get(&record.id).cloned())
    }

    /// Apply a new terminal size to a running container's pty (`POST /containers/{id}/resize`). Answers
    /// whether the container had a terminal at all: a container with `-i` and no `-t` has a pipe, and a
    /// resize of a pipe is a no-op rather than an error.
    pub fn resize(&self, workspace: &WorkspaceRef, id_or_name: &str, rows: u16, columns: u16) -> Result<bool, String> {
        let record = self.get(workspace, id_or_name)?;
        let handle = self.stdio.lock().expect("the container stdio").get(&record.id).cloned();
        let Some(handle) = handle else { return Ok(false) };
        let guard = handle.lock().expect("the container stdio");
        if !guard.tty {
            return Ok(false);
        }
        use std::os::fd::AsRawFd as _;
        let size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
        // A pty master's size: the kernel applies it to the terminal, which is the whole of what a
        // resize means. A failure is the container's terminal having gone, not the request's.
        Ok(unsafe { libc::ioctl(guard.input.as_raw_fd(), libc::TIOCSWINSZ, &size) } == 0)
    }
}

/// The process table's own machinery, against **this** process: the facts it reads are the host's, and
/// they are the same facts a container's would be (a namespace pid, a parent, a command line), so this
/// is the mechanism tested without a container in the way.
#[test]
fn the_process_table_reads_this_process_the_way_it_reads_a_containers() {
    let me = std::process::id();
    assert_eq!(namespace_pid(me), Some(me), "a process outside any extra namespace keeps its own pid");
    let stat = read_stat(me).expect("this process's own stat");
    assert_eq!(stat.ppid, unsafe { libc::getppid() } as u32, "its parent is the one the kernel says");
    assert!(stat.starttime > 0, "it started at some point after boot");
    assert!(!command_line(me).is_empty(), "and it has a command line");
    let tree = descendants(me);
    assert!(tree.contains(&me), "the walk starts from the process itself: {tree:?}");
    assert_eq!(clock(0), "0:00:00");
    assert_eq!(clock(3661), "1:01:01");
    assert_eq!(ProcessRow::titles().len(), 8, "the columns `docker top` prints");
    assert_eq!(boot_time() > 1_600_000_000, true, "the host's boot time is a real timestamp");
    assert!(ticks_per_second() > 0);
}

#[cfg(test)]
mod tests {
    use super::lifecycle::stop_signal_number;
    use super::*;
    use crate::state::Status;
    use harness_docker_images::{Digest, ImageConfig, ImageStore, Layer, Platform};
    use std::sync::Mutex;

    /// A runtime that records what it was asked to do, and answers what a test tells it to.
    struct FakeRuntime {
        calls: Mutex<Vec<String>>,
        fail_create: bool,
        /// What a wait answers: `None` means "still running".
        exit: Mutex<Option<Option<Exit>>>,
        /// The pid a spawn reports. A test that reads `/proc` or a **cgroup** points this at a real
        /// process (its own), so the reading is exercised against real kernel files.
        pid: u32,
        /// What `exec` answers, in order — the exit codes the health runner's checks see. The last one
        /// repeats once the list is exhausted, and an empty list answers success.
        exec_codes: Mutex<Vec<i32>>,
        /// An optional gate a test arms so a check **stays open** until it is released: the only way to
        /// land a stop inside the runner's read-check-write window every time instead of once in a
        /// hundred runs.
        exec_gate: Mutex<Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>>,
    }

    impl Default for FakeRuntime {
        fn default() -> FakeRuntime {
            FakeRuntime {
                calls: Mutex::new(Vec::new()),
                fail_create: false,
                exit: Mutex::new(None),
                pid: 4242,
                exec_codes: Mutex::new(Vec::new()),
                exec_gate: Mutex::new(None),
            }
        }
    }

    impl FakeRuntime {
        /// The same double, reporting `pid` rather than the default 4242.
        fn at(pid: u32) -> FakeRuntime {
            FakeRuntime { pid, ..FakeRuntime::default() }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("the calls").clone()
        }

        fn answers(&self, exit: Option<Exit>) {
            *self.exit.lock().expect("the exit") = Some(exit);
        }

        /// What the next `exec`s answer, in order: the checks a health runner runs.
        fn answers_exec(&self, codes: &[i32]) {
            *self.exec_codes.lock().expect("the exec codes") = codes.to_vec();
        }

        /// Hold every `exec` open until [`FakeRuntime::release_exec`].
        fn hold_exec(&self) {
            *self.exec_gate.lock().expect("the gate") =
                Some(Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())));
        }

        /// Release the checks [`FakeRuntime::hold_exec`] is holding.
        fn release_exec(&self) {
            let gate = self.exec_gate.lock().expect("the gate").clone();
            if let Some(gate) = gate {
                let (open, wake) = &*gate;
                *open.lock().expect("the gate lock") = true;
                wake.notify_all();
            }
        }
    }

    impl Runtime for FakeRuntime {
        /// The double runs nothing: a streaming exec is refused the way a runtime without the capability
        /// would refuse it.
        fn exec_stream(
            &self,
            _spec: &ContainerSpec,
            _pid: u32,
            _command: &[String],
            _tty: bool,
            _env: &[String],
        ) -> Result<crate::ExecProcess, String> {
            Err("this runtime cannot run an interactive command".to_string())
        }

        /// The double runs nothing, so `exec` answers what a runtime that cannot join a process would:
        /// the manager's own tests are about the lifecycle, and the mechanism has its own live test.
        fn exec(
            &self,
            _spec: &ContainerSpec,
            _pid: u32,
            _command: &[String],
            _env: &[String],
        ) -> Result<crate::ExecOutput, String> {
            self.calls.lock().expect("the calls").push("exec".to_string());
            // A test may hold this check open (`hold_exec`) to land a stop inside the runner's window.
            let gate = self.exec_gate.lock().expect("the gate").clone();
            if let Some(gate) = gate {
                let (open, wake) = &*gate;
                let mut open = open.lock().expect("the gate lock");
                while !*open {
                    open = wake.wait(open).expect("the gate wait");
                }
            }
            let code = {
                let mut codes = self.exec_codes.lock().expect("the exec codes");
                match codes.len() {
                    0 => 0,
                    1 => codes[0],
                    _ => codes.remove(0),
                }
            };
            Ok(crate::ExecOutput {
                stdout: format!("check answered {code}\n"),
                stderr: String::new(),
                exit: crate::Exit::code(code),
            })
        }

        fn create(&self, _spec: &ContainerSpec) -> Result<(), String> {
            self.calls.lock().expect("the calls").push("create".to_string());
            if self.fail_create {
                return Err("the kernel said no".to_string());
            }
            Ok(())
        }

        fn spawn(&self, _spec: &ContainerSpec) -> Result<Spawned, String> {
            self.calls.lock().expect("the calls").push("spawn".to_string());
            Ok(Spawned { pid: self.pid, init_pid: self.pid, tap: None, stdio: None })
        }

        fn signal(&self, _spec: &ContainerSpec, _pid: u32, signal: i32) -> Result<(), String> {
            self.calls.lock().expect("the calls").push(format!("signal {signal}"));
            Ok(())
        }

        fn wait(&self, _spec: &ContainerSpec, _pid: u32, _timeout: Option<Duration>) -> Result<Option<Exit>, String> {
            self.calls.lock().expect("the calls").push("wait".to_string());
            Ok(self.exit.lock().expect("the exit").clone().flatten())
        }

        fn destroy(&self, _spec: &ContainerSpec) -> Result<(), String> {
            self.calls.lock().expect("the calls").push("destroy".to_string());
            Ok(())
        }
    }

    /// An image in the store with one layer that unpacks to a directory and a file.
    fn an_image(store: &ImageStore, marker: &str) -> ImageDocument {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "etc/motd", &b"hello"[..]).expect("an entry");
        let tar = builder.into_inner().expect("the archive");
        let layer = store.put_blob_bytes(&tar).expect("the layer");
        let config = store.put_blob_bytes(format!("config {marker}").as_bytes()).expect("the config");
        ImageDocument::new(
            Digest::of_bytes(format!("manifest {marker}").as_bytes()),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            config,
            ImageConfig { cmd: vec!["/bin/true".to_string()], ..ImageConfig::default() },
            vec![Layer { digest: layer, size: tar.len() as u64, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }],
            "docker.io",
        )
    }

    /// A network that hands out addresses and keeps a **real** `GatewayPorts` table, so the workspace's
    /// port rules (one number each, the holder named, released on stop) are the production ones.
    struct FakeNetwork {
        ports: harness_vm_network::gateway::GatewayPorts,
        published: Mutex<Vec<(String, u16, u16)>>,
        /// The leases this network has handed out and not yet been given back, by reservation id — the
        /// part of the hub a restart depends on: an attach with a lease that is gone is refused, exactly
        /// as the real hub refuses it.
        leases: Mutex<std::collections::BTreeMap<String, String>>,
        handed_out: std::sync::atomic::AtomicU32,
    }

    impl FakeNetwork {
        fn new() -> FakeNetwork {
            FakeNetwork {
                ports: harness_vm_network::gateway::GatewayPorts::new(),
                published: Mutex::new(Vec::new()),
                leases: Mutex::new(std::collections::BTreeMap::new()),
                handed_out: std::sync::atomic::AtomicU32::new(0),
            }
        }

        /// What the workspace's gateway holds: `(holder, gateway port, container port)`.
        fn held(&self) -> Vec<(String, u16, u16)> {
            let mut held: Vec<(String, u16, u16)> = self
                .ports
                .of("ws-1")
                .into_iter()
                .map(|port| (port.holder, port.gateway_port, port.peer_port))
                .collect();
            held.sort();
            held
        }
    }

    impl crate::network::ContainerNetwork for FakeNetwork {
        fn reserve(&self, workspace: &str, name: &str) -> Result<crate::network::Reservation, String> {
            // A **fresh** lease each time, with an address that follows the counter: a start that re-used a
            // released reservation would be caught by the `attach` below rather than passing by accident.
            let n = self.handed_out.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 7;
            let reservation = crate::network::Reservation {
                id: format!("reservation-{name}-{n}"),
                workspace: workspace.to_string(),
                cidr: format!("10.177.0.{n}/16"),
                gateway: "10.177.0.1".to_string(),
                mac: format!("52:54:00:00:00:{n:02x}"),
                name: name.to_string(),
            };
            self.leases
                .lock()
                .expect("the leases")
                .insert(reservation.id.clone(), reservation.cidr.clone());
            Ok(reservation)
        }

        fn attach(&self, reservation: &crate::network::Reservation, _tap: std::fs::File) -> Result<(), String> {
            if !self.is_outstanding(reservation) {
                return Err(format!("no reservation '{}' is outstanding", reservation.id));
            }
            Ok(())
        }

        fn is_outstanding(&self, reservation: &crate::network::Reservation) -> bool {
            self.leases.lock().expect("the leases").contains_key(&reservation.id)
        }

        fn publish(
            &self,
            reservation: &crate::network::Reservation,
            ports: &[crate::network::PortMapping],
        ) -> Result<(), String> {
            for port in ports {
                self.ports.publish(
                    &reservation.workspace,
                    harness_vm_network::gateway::PublishedPort {
                        gateway_port: port.gateway_port,
                        peer: "10.177.0.7".parse().expect("an address"),
                        peer_port: port.container_port,
                        holder: reservation.name.clone(),
                    },
                )?;
                self.published
                    .lock()
                    .expect("the published ports")
                    .push((reservation.name.clone(), port.gateway_port, port.container_port));
            }
            Ok(())
        }

        fn unpublish(&self, reservation: &crate::network::Reservation) {
            self.ports.unpublish(&reservation.workspace, &reservation.name);
        }

        fn release(&self, reservation: &crate::network::Reservation) {
            self.unpublish(reservation);
            self.leases.lock().expect("the leases").remove(&reservation.id);
        }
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

    /// A manager over a scratch database, with its runtime and store handed back for assertions.
    fn a_manager(tag: &str, runtime: Arc<FakeRuntime>) -> (ContainerManager, ImageStore, PathBuf) {
        let root = crate::scratch(tag);
        let store = ImageStore::new(root.join("container-images"));
        let manager = ContainerManager::new(root.join("runtime/containers"), store.clone(), runtime);
        (manager, store, root)
    }

    /// The uid-range switch reaches the **plan** the helper reads: that is the whole wiring, and a
    /// container's mapping is decided in the helper from this document.
    #[test]
    fn a_uid_range_in_the_switch_is_written_into_the_plan() {
        let (manager, store, root) = a_manager("uid-range-plan", Arc::new(FakeRuntime::default()));
        let manager = manager.with_uid_range(4096);
        let image = an_image(&store, "marker");
        let workspace = a_workspace(&root, "ws-1");
        let record = manager.create(&workspace, &image, &a_request("mapped")).expect("the container");
        let plan = std::fs::read_to_string(record.bundle.join("plan.yml")).expect("the plan");
        assert!(plan.contains("uid_range: 4096"), "the plan carries the range the helper maps: {plan}");
        // …and a manager nobody configured keeps the library's neutral one-uid mapping; the product's
        // own default (the whole subuid block) comes from `harness-config` through `with_uid_range`.
        let plain = a_manager("uid-range-default", Arc::new(FakeRuntime::default()));
        let image = an_image(&plain.1, "marker");
        let workspace = a_workspace(&plain.2, "ws-1");
        let record = plain.0.create(&workspace, &image, &a_request("plain")).expect("the container");
        let plan = std::fs::read_to_string(record.bundle.join("plan.yml")).expect("the plan");
        assert!(plan.contains("uid_range: 0"), "an unconfigured manager maps one uid: {plan}");
    }

    /// The volume verbs: a volume is a directory of the workspace, its name cannot climb out of the
    /// volumes directory, and removing one under a container that mounts it is refused unless forced.
    /// A bind's source is made when it is not there (Docker does the same for a `-v` host path), and a
    /// source that **is** there is left exactly as it is — a file bind stays the file it is.
    #[test]
    fn a_bind_source_that_is_not_there_is_created_and_a_file_is_left_alone() {
        let (manager, store, root) = a_manager("bind-source", Arc::new(FakeRuntime::default()));
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "marker");
        std::fs::write(workspace.root.join("keep.txt"), b"the operator's own").expect("a file");

        let mut request = a_request("binder");
        request.binds = vec![
            crate::spec::PathBind::checked(&workspace.root, "./fresh/dir", "/fresh", false, false)
                .expect("a source that is not there yet"),
            crate::spec::PathBind::checked(&workspace.root, "./keep.txt", "/keep", true, false).expect("a file"),
        ];
        manager.create(&workspace, &image, &request).expect("the create");

        assert!(workspace.root.join("fresh/dir").is_dir(), "the missing source was created");
        assert_eq!(
            std::fs::read(workspace.root.join("keep.txt")).expect("the file"),
            b"the operator's own",
            "a file bind is left as it is"
        );
    }

    #[test]
    fn a_volume_is_created_listed_and_removed_and_its_name_cannot_climb_out() {
        let (manager, store, root) = a_manager("volumes", Arc::new(FakeRuntime::default()));
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "marker");

        assert!(manager.volumes(&workspace).expect("the listing").is_empty(), "nothing yet");
        let created = manager.create_named_volume(&workspace, "data").expect("the volume");
        assert!(created.mountpoint.ends_with("volumes/data"), "{}", created.mountpoint);
        assert!(std::path::Path::new(&created.mountpoint).is_dir());
        let listed = manager.volumes(&workspace).expect("the listing");
        assert_eq!(listed.iter().map(|volume| volume.name.as_str()).collect::<Vec<_>>(), vec!["data"]);
        assert_eq!(manager.volume(&workspace, "data").expect("the volume").name, "data");

        // A name that could climb out of the volumes directory is refused before anything is created.
        for bad in ["../escape", "/absolute", ".hidden", "..", ""] {
            assert!(manager.create_named_volume(&workspace, bad).is_err(), "'{bad}' must be refused");
            assert!(manager.volume(&workspace, bad).is_err(), "'{bad}' must not resolve");
        }
        assert!(!root.join("escape").exists(), "and nothing was written outside");

        // A container that mounts it makes the removal a refusal, naming the container; `force` removes it
        // anyway, which is what `docker volume rm -f` means.
        let mut with_volume = a_request("user");
        with_volume.volumes = vec![crate::spec::VolumeMount {
            name: "data".to_string(),
            path: "/data".to_string(),
            copy_image_contents: false,
        }];
        manager.create(&workspace, &image, &with_volume).expect("the container");
        let refused = manager.remove_named_volume(&workspace, "data", false).expect_err("in use");
        assert!(refused.contains("in use by container"), "{refused}");
        assert!(refused.contains("user"), "the sentence names it: {refused}");
        manager.remove_named_volume(&workspace, "data", true).expect("forced");
        assert!(manager.volumes(&workspace).expect("the listing").is_empty());
        assert!(manager.remove_named_volume(&workspace, "data", false).is_err(), "and it is gone");
    }

    /// `docker stats` reads the container's **own cgroup v2**. The runtime double makes the container
    /// this test process, whose cgroup is a real one — so the numbers are real, which is the point: the
    /// reading is what is under test, not a fixture of it.
    #[test]
    fn stats_read_the_containers_own_cgroup() {
        // The container *is* this test process: its cgroup is a real one and the numbers are real.
        let (manager, store, root) = a_manager("stats", Arc::new(FakeRuntime::at(std::process::id())));
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "marker");
        let record = manager.create(&workspace, &image, &a_request("measured")).expect("the container");
        let refused = manager.stats(&workspace, &record.id).expect_err("a created container has no numbers");
        assert!(refused.contains("nothing to measure"), "{refused}");
        manager.start(&workspace, &record.id).expect("it starts");

        let stats = manager.stats(&workspace, &record.id).expect("the sample");
        assert_eq!(stats.name, "measured");
        assert_eq!(stats.id, record.id);
        assert!(stats.memory_usage > 0, "this process is using memory: {stats:?}");
        assert!(stats.memory_limit >= stats.memory_usage, "{stats:?}");
        assert!(stats.pids >= 1, "{stats:?}");
        assert!(stats.online_cpus >= 1, "{stats:?}");
        assert!(stats.system_cpu_ns > 0, "the host has used CPU: {stats:?}");
        assert!(!stats.read.is_empty(), "the sample is stamped: {stats:?}");
    }

    /// `docker events` is fed by the manager's own bus: every change announces itself, with the action
    /// Docker uses for the same moment and the container it happened to.
    #[test]
    fn every_change_is_announced_on_the_bus() {
        let runtime = Arc::new(FakeRuntime::default());
        // A wait that answers an exit, so the stop takes the gentle branch and announces `stop`.
        runtime.answers(Some(Exit::code(0)));
        let (manager, store, root) = a_manager("events", Arc::clone(&runtime));
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "marker");

        let mut listener = manager.subscribe();
        let record = manager.create(&workspace, &image, &a_request("watched")).expect("the container");
        manager.start(&workspace, &record.id).expect("it starts");
        manager.stop(&workspace, &record.id, Duration::from_secs(1)).expect("it stops");
        manager.remove(&workspace, &record.id, false).expect("it is gone");

        let mut actions = Vec::new();
        while let Ok(event) = listener.try_recv() {
            assert_eq!(event.name, "watched", "{event:?}");
            assert_eq!(event.workspace, "ws-1", "{event:?}");
            assert!(!event.time.is_empty(), "{event:?}");
            actions.push(event.action.clone());
        }
        assert_eq!(actions, vec!["create", "start", "stop", "destroy"], "{actions:?}");
        // A second listener sees nothing that happened before it subscribed: the bus is live, and a
        // container does not survive the harness (requirement 4), so there is no history to replay.
        let mut late = manager.subscribe();
        assert!(late.try_recv().is_err(), "nothing is kept for a client that was not there");
    }

    fn a_workspace(root: &Path, id: &str) -> WorkspaceRef {
        let dir = root.join("workspace");
        std::fs::create_dir_all(&dir).expect("the workspace");
        WorkspaceRef { id: id.to_string(), root: dir }
    }

    #[test]
    fn creating_a_container_unpacks_the_image_lays_out_the_bundle_and_asks_the_runtime() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("create", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let record = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        assert_eq!(record.name, "web");
        assert_eq!(record.status, Status::Created);
        assert_eq!(record.image, image.id.to_string());
        assert_eq!(record.workspace, "ws-1");
        assert_eq!(record.command, vec!["/bin/true"]);
        assert_eq!(record.id.len(), 64);
        assert_eq!(runtime.calls(), vec!["create"]);

        // The bundle is everything a container owns, and the OCI document in it is the spec the runtime
        // will read back.
        let bundle = &record.bundle;
        for file in ["config.json", "plan.yml", "container.yml", "hostname", "hosts", "resolv.conf", "log"] {
            assert!(bundle.join(file).is_file(), "{file} is in the bundle");
        }
        for directory in ["rootfs", "upper", "work"] {
            assert!(bundle.join(directory).is_dir(), "{directory} is in the bundle");
        }
        let spec = load_spec(bundle).expect("the spec");
        assert_eq!(spec.plan.name, "web");
        assert_eq!(spec.oci["process"]["args"], serde_json::json!(["/bin/true"]));
        assert_eq!(spec.oci["root"]["path"], serde_json::json!(bundle.join("rootfs").to_string_lossy()));

        // The image tree is unpacked beside the store and shared, not inside the container.
        let tree = store.root().join("unpacked/sha256").join(image.id.hex());
        assert!(tree.join("etc/motd").is_file());
        assert_ne!(tree, *bundle, "the container does not own the image's tree");

        // And the container is exactly one, in its workspace, findable by name and by id prefix.
        assert_eq!(manager.list(&workspace).expect("the listing").len(), 1);
        assert_eq!(manager.get(&workspace, "web").expect("by name").id, record.id);
        assert_eq!(manager.get(&workspace, &record.id[..12]).expect("by prefix").id, record.id);
    }

    #[test]
    fn a_name_that_is_not_a_dns_label_is_refused() {
        for name in ["", "  ", "a b", "web/1", "web:1", ".web", "-web", "a".repeat(64).as_str()] {
            assert!(normalize_name(name).is_err(), "'{name}' is not a container name");
        }
        assert_eq!(normalize_name(" web ").expect("a name"), "web");
        assert_eq!(normalize_name("a-b_c.d1").expect("a name"), "a-b_c.d1");
        assert!(normalize_name(&"a".repeat(63)).is_ok(), "63 characters is a DNS label");
    }

    #[test]
    fn one_workspace_cannot_hold_two_containers_of_the_same_name_but_two_workspaces_can() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("names", runtime);
        let first = a_workspace(&root, "ws-1");
        let second = WorkspaceRef { id: "ws-2".to_string(), root: first.root.clone() };
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let created = manager.create(&first, &image, &a_request("web")).expect("the first");
        let refused = manager.create(&first, &image, &a_request("web")).expect_err("the duplicate");
        assert!(refused.contains("already exists in this workspace"), "{refused}");
        assert!(refused.contains(&created.id), "the refusal names the container that holds the name");
        // Another workspace is another namespace: the same name is free there, and the two are separate.
        let other = manager.create(&second, &image, &a_request("web")).expect("the second workspace");
        assert_ne!(other.id, created.id);
        assert_eq!(manager.list(&first).expect("the listing").len(), 1);
        assert_eq!(manager.list(&second).expect("the listing").len(), 1);
    }

    #[test]
    fn a_create_the_runtime_refuses_leaves_no_bundle_and_no_container() {
        let runtime = Arc::new(FakeRuntime { fail_create: true, ..FakeRuntime::default() });
        let (manager, store, root) = a_manager("create-failed", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let refused = manager.create(&workspace, &image, &a_request("web")).expect_err("the runtime said no");
        assert_eq!(refused, "the kernel said no");
        assert_eq!(manager.list(&workspace).expect("the listing"), Vec::new(), "no container exists");
        assert_eq!(
            std::fs::read_dir(manager.root().join(crate::workspace_key("ws-1")))
                .expect("the workspace directory")
                .count(),
            0,
            "and no bundle is left behind"
        );
        // The runtime was told to undo what it made, and the shared image tree stayed.
        assert_eq!(runtime.calls(), vec!["create", "destroy"]);
        assert!(store.root().join("unpacked/sha256").join(image.id.hex()).is_dir());
    }

    #[test]
    fn starting_records_the_pid_and_a_wait_records_how_it_ended() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("start-stop", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let created = manager.create(&workspace, &image, &a_request("web")).expect("the create");

        let running = manager.start(&workspace, "web").expect("the start");
        assert_eq!(running.status, Status::Running);
        assert_eq!(running.pid, Some(4242));
        assert_eq!(running.status_line(), "Running");
        assert!(running.started_at.is_some());
        assert_eq!(manager.list(&workspace).expect("the listing")[0].pid, Some(4242), "the pid is on disk, not in memory");

        // A wait with a timeout that expires answers "still running" and changes nothing.
        runtime.answers(None);
        let still = manager.wait_for(&workspace, &created.id, Some(Duration::from_millis(1))).expect("the wait");
        assert_eq!(still.status, Status::Running);

        runtime.answers(Some(Exit::code(0)));
        let exited = manager.wait_for(&workspace, &created.id, None).expect("the wait");
        assert_eq!(exited.status, Status::Exited);
        assert_eq!(exited.exit.as_ref().map(|exit| exit.code), Some(0));
        assert_eq!(exited.pid, None);
        assert_eq!(exited.status_line(), "Exited");
        // Waiting on something already finished is not an error and does not wait again.
        let calls = runtime.calls().len();
        manager.wait_for(&workspace, "web", None).expect("the second wait");
        assert_eq!(runtime.calls().len(), calls, "nothing was asked of the runtime again");
    }

    #[test]
    fn stopping_is_a_gentle_signal_then_a_kill_then_a_recorded_status() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("stop", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.start(&workspace, "web").expect("the start");

        // It goes on SIGTERM: the grace period is never reached, and the wait sees it exit.
        runtime.answers(Some(Exit::code(0)));
        let stopped = manager.stop(&workspace, "web", Duration::from_secs(1)).expect("the stop");
        assert_eq!(stopped.status, Status::Exited);
        assert_eq!(runtime.calls(), vec!["create", "spawn", "signal 15", "wait"]);

        // It does not go: SIGKILL, and a wait that saw nothing is recorded as a kill.
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("stop-hard", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.start(&workspace, "web").expect("the start");
        runtime.answers(None);
        let stopped = manager.stop(&workspace, "web", Duration::from_millis(1)).expect("the stop");
        assert_eq!(stopped.exit.as_ref().map(|exit| exit.code), Some(137), "128 + SIGKILL");
        assert_eq!(runtime.calls(), vec!["create", "spawn", "signal 15", "wait", "signal 9", "wait"]);

        // Stopping what is not running is a no-op that answers success, which a shutdown needs.
        let calls = runtime.calls().len();
        let again = manager.stop(&workspace, "web", Duration::from_millis(1)).expect("the second stop");
        assert_eq!(again.status, Status::Exited);
        assert_eq!(runtime.calls().len(), calls);
    }

    #[test]
    fn an_image_that_names_a_stop_signal_gets_it_and_an_unknown_one_still_stops() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("stop-signal", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let mut image = an_image(&store, "quit");
        image.config_body.stop_signal = Some("SIGQUIT".to_string());
        store.put_image(&image).expect("the image");

        let created = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        assert_eq!(created.stop_signal.as_deref(), Some("SIGQUIT"), "the record remembers what the image asked for");
        manager.start(&workspace, "web").expect("the start");
        runtime.answers(Some(Exit::code(0)));
        manager.stop(&workspace, "web", Duration::from_secs(1)).expect("the stop");
        assert_eq!(runtime.calls(), vec!["create", "spawn", "signal 3", "wait"], "SIGQUIT goes first, not SIGTERM");

        // The spellings of a signal are all the same signal, and what is not a signal at all is `None`.
        assert_eq!(stop_signal_number("SIGTERM"), Some(libc::SIGTERM));
        assert_eq!(stop_signal_number(" term "), Some(libc::SIGTERM));
        assert_eq!(stop_signal_number("15"), Some(15));
        assert_eq!(stop_signal_number("NOTASIGNAL"), None);
        assert_eq!(stop_signal_number("0"), None, "signal 0 asks a question rather than stopping anything");
        assert_eq!(stop_signal_number("99"), None, "there is no signal 99 to send");

        // An image naming a signal we do not know is still stoppable: `SIGTERM` and a warning.
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("stop-signal-unknown", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let mut image = an_image(&store, "odd");
        image.config_body.stop_signal = Some("SIGWHATEVER".to_string());
        store.put_image(&image).expect("the image");
        manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.start(&workspace, "web").expect("the start");
        runtime.answers(Some(Exit::code(0)));
        let stopped = manager.stop(&workspace, "web", Duration::from_secs(1)).expect("the stop");
        assert_eq!(stopped.status, Status::Exited);
        assert_eq!(runtime.calls(), vec!["create", "spawn", "signal 15", "wait"]);
    }

    #[test]
    fn a_healthcheck_runner_records_what_the_checks_say_and_says_when_it_changes() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("health", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        // The check fails twice and then succeeds, with a fast interval so the test is quick: `--retries=2`
        // means the second failure is what makes the container **unhealthy**, and the success clears it.
        let mut request = a_request("checked");
        request.healthcheck = Some(harness_docker_images::Healthcheck {
            test: vec!["CMD".to_string(), "/bin/check".to_string()],
            interval_ns: 20_000_000,
            timeout_ns: 1_000_000_000,
            start_period_ns: 0,
            retries: 2,
        });
        runtime.answers_exec(&[1, 1, 0]);
        let mut events = manager.subscribe();
        manager.create(&workspace, &image, &request).expect("the create");
        manager.start(&workspace, "checked").expect("the start");

        // Wait for the runner to have run the three checks.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let record = loop {
            let record = manager.get(&workspace, "checked").expect("the record");
            if record.health.as_ref().map(|health| health.log.len()).unwrap_or(0) >= 3 {
                break record;
            }
            assert!(std::time::Instant::now() < deadline, "the runner never ran three checks: {:?}", record.health);
            std::thread::sleep(Duration::from_millis(20));
        };
        let health = record.health.clone().expect("the record carries the health");
        assert_eq!(
            health.log.iter().map(|check| check.exit_code).collect::<Vec<_>>(),
            vec![1, 1, 0],
            "every check is in the log, in order"
        );
        assert_eq!(health.status, HealthStatus::Healthy, "the success cleared the failures");
        assert_eq!(health.failing_streak, 0);
        assert!(health.log[0].output.contains("check answered 1"), "{:?}", health.log[0]);

        // The transitions were announced on the live bus, which is what `docker events` reads.
        let mut actions = Vec::new();
        while let Ok(event) = events.try_recv() {
            actions.push(event.action);
        }
        assert!(actions.contains(&"health_status: unhealthy".to_string()), "{actions:?}");
        assert!(actions.contains(&"health_status: healthy".to_string()), "{actions:?}");

        // A stop ends the runner: its next look at the record finds the container gone.
        runtime.answers(Some(Exit::code(0)));
        manager.stop(&workspace, "checked", Duration::from_secs(1)).expect("the stop");
        let stopped = manager.get(&workspace, "checked").expect("the stopped record");
        assert_eq!(stopped.status, Status::Exited);
        assert!(
            stopped.health.clone().expect("the last verdict stays for `inspect`").log.len() >= 3,
            "the last verdict is kept, as Docker keeps it"
        );
    }

    #[test]
    fn a_stop_inside_a_health_check_is_not_undone_by_the_runner() {
        // Reported by the full workspace gate — twice, in two different runs of
        // `a_healthcheck_runner_records_...`: `stop` returned and the record still said `Running`. The
        // runner reads the record, runs the check (**which takes time**), then writes the record back,
        // so a stop landing inside the check was overwritten by the runner's stale copy: a container
        // that is gone looks running again, holding ports and a lease the stop had already released.
        // The check is held open here, so the stop lands in that window every time.
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("health-race", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let mut request = a_request("checked");
        request.healthcheck = Some(harness_docker_images::Healthcheck {
            test: vec!["CMD".to_string(), "/bin/check".to_string()],
            interval_ns: 5_000_000,
            timeout_ns: 1_000_000_000,
            start_period_ns: 0,
            retries: 1,
        });
        runtime.answers_exec(&[0]);
        runtime.answers(Some(Exit::code(0)));
        manager.create(&workspace, &image, &request).expect("the create");
        runtime.hold_exec();
        manager.start(&workspace, "checked").expect("the start");

        // The runner has read the record and is inside its check.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !runtime.calls().iter().any(|call| call == "exec") {
            assert!(std::time::Instant::now() < deadline, "the runner never started a check");
            std::thread::sleep(Duration::from_millis(5));
        }

        // The stop lands while it is open: the machine is gone, its ports released, the record Exited.
        let stopped = manager.stop(&workspace, "checked", Duration::from_secs(1)).expect("the stop");
        assert_eq!(stopped.status, Status::Exited);

        // …and the check finishes afterwards. Its verdict must not resurrect the container.
        runtime.release_exec();
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        loop {
            let record = manager.get(&workspace, "checked").expect("the record");
            if record.health.as_ref().map(|health| health.log.len()).unwrap_or(0) > 0 {
                panic!("the runner recorded a check for a container that was stopped: {record:?}");
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            manager.get(&workspace, "checked").expect("the record").status,
            Status::Exited,
            "the runner must not write its stale copy over the stop",
        );
    }

    #[test]
    fn a_published_port_belongs_to_the_workspace_and_comes_back_when_the_container_stops() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("ports", runtime.clone());
        let network = Arc::new(FakeNetwork::new());
        let manager = manager.with_network(network.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let mut request = a_request("web");
        request.ports = vec![crate::network::PortMapping {
            protocol: "tcp".to_string(),
            gateway_port: 8080,
            container_port: 80,
        }];
        let record = manager.create(&workspace, &image, &request).expect("the create");
        assert_eq!(record.ports.len(), 1, "the mapping is in the record, where `docker port` reads it");
        assert_eq!(network.held(), vec![("web".to_string(), 8080, 80)]);

        // A second container asking for the same number is refused, **naming the holder** — the operator's
        // rule: a workspace's gateway has one port number each.
        let mut second = a_request("api");
        second.ports = request.ports.clone();
        let refused = manager.create(&workspace, &image, &second).expect_err("the duplicate");
        assert!(refused.contains("8080"), "{refused}");
        assert!(refused.contains("'web'"), "the refusal names the container that holds it: {refused}");
        // …and the failure left nothing behind: no bundle, and no second reservation.
        assert_eq!(network.held(), vec![("web".to_string(), 8080, 80)]);

        // Running and stopping it gives the number back; starting it again takes it, which is what makes a
        // restart work.
        manager.start(&workspace, "web").expect("the start");
        runtime.answers(Some(Exit::code(0)));
        manager.stop(&workspace, "web", Duration::from_secs(1)).expect("the stop");
        assert_eq!(network.held(), Vec::new(), "a stopped container does not hold a gateway port");
        manager.create(&workspace, &image, &second).expect("the number is free now");
        assert_eq!(network.held(), vec![("api".to_string(), 8080, 80)]);

        // A container with no network cannot publish: the create is refused by name rather than quietly
        // answering nothing.
        let (bare, store, root) = a_manager("ports-no-network", Arc::new(FakeRuntime::default()));
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let refused = bare.create(&workspace, &image, &request).expect_err("no network");
        assert!(refused.contains("no network"), "{refused}");
    }

    #[test]
    fn a_restart_leases_a_fresh_address_because_a_stop_gives_the_last_one_back() {
        // Measured live: `docker stop` then `docker start` answered *"no reservation 'cmd-ctr-…' is
        // outstanding"* and the container stayed down, because the stop had released the address and the
        // start attached with it again. The address, its prefix and the MAC are **in the plan the helper
        // reads**, so the restart has to lease again *and* rewrite that plan.
        use crate::network::ContainerNetwork as _;
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("restart-address", runtime.clone());
        let network = Arc::new(FakeNetwork::new());
        let manager = manager.with_network(network.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");

        let created = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        let first = created.network.clone().expect("the create leases an address");
        // The **first** start keeps the lease the create took: it is still outstanding.
        let started = manager.start(&workspace, "web").expect("the first start");
        assert_eq!(started.network.as_ref().map(|lease| lease.id.clone()), Some(first.id.clone()));
        runtime.answers(Some(Exit::code(0)));
        manager.stop(&workspace, "web", Duration::from_secs(1)).expect("the stop");
        assert!(!network.is_outstanding(&first), "a stop gives the address back to the workspace's pool");

        // The restart leases a fresh one, holds it, and the plan the helper reads names **its** address.
        let restarted = manager.start(&workspace, "web").expect("the restart");
        let second = restarted.network.clone().expect("the restart leases again");
        assert_ne!(second.id, first.id, "a fresh lease, not the released one");
        assert!(network.is_outstanding(&second), "the restart holds a lease the network knows");
        assert!(!network.is_outstanding(&first), "the restart did not leak the old lease");
        let plan = std::fs::read_to_string(restarted.bundle.join("plan.yml")).expect("the plan");
        let address = second.cidr.split('/').next().expect("an address");
        assert!(plan.contains(address), "the plan the helper reads carries the new lease ({address}): {plan}");
    }

    #[test]
    fn removing_a_running_container_stops_it_first_and_deletes_the_bundle() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("remove", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let created = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.start(&workspace, "web").expect("the start");
        runtime.answers(Some(Exit::code(0)));

        manager.remove(&workspace, "web", false).expect("the removal");
        assert_eq!(manager.list(&workspace).expect("the listing"), Vec::new());
        assert!(!created.bundle.exists(), "the bundle is gone");
        assert!(
            runtime.calls().ends_with(&["destroy".to_string()]),
            "the kernel state was torn down: {:?}",
            runtime.calls()
        );
        // Removing something that is not there is a refusal a caller can act on.
        assert!(manager.remove(&workspace, "web", false).expect_err("it is gone").contains("no container 'web'"));
    }

    #[test]
    fn a_containers_volumes_are_kept_unless_the_removal_asked_for_them() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("volumes", runtime);
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let mut request = a_request("web");
        request.volumes = vec![crate::spec::VolumeMount {
            name: "data".to_string(),
            // The image has `/etc/motd`, so a volume mounted at `/etc` inherits it — which is what
            // `docker run -v name:/etc` does when the volume is new and empty.
            path: "/etc".to_string(),
            copy_image_contents: true,
        }];
        let record = manager.create(&workspace, &image, &request).expect("the create");
        assert_eq!(record.volumes, vec!["data".to_string()]);
        let volume = crate::spec::volume_root(&workspace.root).join("data");
        assert!(volume.is_dir());
        assert_eq!(std::fs::read(volume.join("motd")).expect("the copied file"), b"hello");

        // A removal without the flag leaves the volume alone: the data outlives the container.
        manager.remove(&workspace, "web", false).expect("the removal");
        assert!(volume.is_dir(), "the volume is the operator's data");

        // And one with the flag takes it.
        let record = manager.create(&workspace, &image, &request).expect("the second create");
        manager.remove(&workspace, &record.id, true).expect("the removal with volumes");
        assert!(!volume.exists(), "the removal asked for the volume");
    }

    #[test]
    fn another_workspaces_container_is_invisible_and_untouchable() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("scope", runtime);
        let first = a_workspace(&root, "ws-1");
        let second = WorkspaceRef { id: "ws-2".to_string(), root: first.root.clone() };
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let mine = manager.create(&first, &image, &a_request("web")).expect("the create");

        // Requirement 10 in code: the other workspace does not see it, cannot name it, and every verb
        // that takes a workspace refuses it as "not here" rather than as "not allowed".
        assert_eq!(manager.list(&second).expect("the listing"), Vec::new());
        for outcome in [
            manager.get(&second, &mine.id).err(),
            manager.get(&second, "web").err(),
            manager.start(&second, &mine.id).err(),
            manager.stop(&second, &mine.id, Duration::from_millis(1)).err(),
            manager.logs(&second, &mine.id, None).err(),
        ] {
            let refusal = outcome.expect("every verb refuses");
            assert!(refusal.contains("no container"), "{refusal}");
        }
        assert!(manager.remove(&second, &mine.id, false).is_err());
        assert_eq!(manager.list(&first).expect("the listing").len(), 1, "and its own workspace still has it");
    }

    #[test]
    fn the_start_up_sweep_removes_every_container_a_previous_run_left() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("sweep-start", runtime);
        let workspace = a_workspace(&root, "ws-1");
        let other = WorkspaceRef { id: "ws-2".to_string(), root: workspace.root.clone() };
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.create(&other, &image, &a_request("db")).expect("the create");
        let mut volume_request = a_request("cache");
        volume_request.volumes = vec![crate::spec::VolumeMount {
            name: "cache".to_string(),
            path: "/cache".to_string(),
            copy_image_contents: false,
        }];
        manager.create(&workspace, &image, &volume_request).expect("the create");
        let volume = crate::spec::volume_root(&workspace.root).join("cache");
        assert!(volume.is_dir());

        let sweep = manager.sweep_at_start_up().expect("the sweep");
        assert_eq!(sweep.containers, 3);
        assert_eq!(sweep.workspaces, 2);
        assert!(!manager.root().exists(), "the whole runtime tree is gone");
        assert_eq!(manager.list(&workspace).expect("the listing"), Vec::new());
        // The two things that outlive a container are untouched: the images and the operator's volumes.
        assert!(store.has_image(&image.id));
        assert!(volume.is_dir(), "a volume belongs to the workspace, not to the runtime folder");
        // Sweeping an empty tree is not an error.
        assert_eq!(manager.sweep_at_start_up().expect("the second sweep"), Sweep::default());
    }

    #[test]
    fn the_shutdown_sweep_stops_what_is_running_and_deletes_the_tree() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("sweep-stop", runtime.clone());
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        manager.create(&workspace, &image, &a_request("web")).expect("the create");
        manager.start(&workspace, "web").expect("the start");
        manager.create(&workspace, &image, &a_request("db")).expect("a container that never started");
        runtime.answers(Some(Exit::code(0)));

        let sweep = manager.sweep_at_shutdown().expect("the sweep");
        assert_eq!(sweep.containers, 2);
        assert_eq!(sweep.workspaces, 1);
        assert!(!manager.root().exists());
        // The running one was told to stop before anything was deleted, and its kernel state was torn
        // down: a clean shutdown leaves the next start nothing to clean.
        let calls = runtime.calls();
        assert!(calls.contains(&"signal 15".to_string()), "{calls:?}");
        assert!(calls.contains(&"destroy".to_string()), "{calls:?}");
    }

    #[test]
    fn logs_come_from_the_containers_own_file_and_a_tail_keeps_the_end() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("logs", runtime);
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let record = manager.create(&workspace, &image, &a_request("web")).expect("the create");

        assert_eq!(manager.logs(&workspace, "web", None).expect("the log"), "", "a new container has an empty log");
        std::fs::write(record.bundle.join("log"), "one\ntwo\nthree\n").expect("the log");
        assert_eq!(manager.logs(&workspace, "web", None).expect("the log"), "one\ntwo\nthree\n");
        assert_eq!(manager.logs(&workspace, "web", Some(2)).expect("the tail"), "two\nthree\n");
        assert_eq!(manager.logs(&workspace, "web", Some(99)).expect("a tail past the end"), "one\ntwo\nthree\n");
    }

    #[test]
    fn the_record_pins_the_image_by_digest_so_a_moved_tag_cannot_change_it() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("pinned", runtime);
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let record = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        assert_eq!(record.image, image.id.to_string());

        // The tag moves to a different image: the container's record still names the bytes it was made
        // from, which is why a running container is never affected by a pull.
        let other = an_image(&store, "two");
        store.put_image(&other).expect("the other image");
        let spec = load_spec(&record.bundle).expect("the spec");
        assert_eq!(spec.oci["annotations"]["io.harness.container.image"], serde_json::json!(image.id.to_string()));
        assert_eq!(manager.get(&workspace, "web").expect("the record").image, record.image);
    }

    #[test]
    fn the_annotations_carry_what_a_client_wants_to_read_back() {
        let runtime = Arc::new(FakeRuntime::default());
        let (manager, store, root) = a_manager("annotations", runtime);
        let workspace = a_workspace(&root, "ws-1");
        let image = an_image(&store, "one");
        store.put_image(&image).expect("the image");
        let record = manager.create(&workspace, &image, &a_request("web")).expect("the create");
        let spec = load_spec(&record.bundle).expect("the spec");
        let annotations = annotations(&spec);
        assert_eq!(annotations.get("io.harness.container.name").map(String::as_str), Some("web"));
        assert_eq!(annotations.get("io.harness.container.workspace").map(String::as_str), Some("ws-1"));
        assert_eq!(annotations.get("io.harness.container.image").map(String::as_str), Some(image.id.to_string().as_str()));
        assert_eq!(annotations.get("io.harness.container.session").map(String::as_str), Some("session-1"));
        let record = manager.get(&workspace, "web").expect("the record");
        assert!(!is_running(&record), "a created container is not running until it is started");
    }
}
