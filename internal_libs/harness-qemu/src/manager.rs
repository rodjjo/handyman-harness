//! The manager: discovery, definitions, disks, processes, and the console.
//!
//! Everything a workspace's machines need goes through [`QemuManager`]
//! (`specs/qemu-vms-specs.md` §3):
//!
//! - **discovery** (`§3.1`): which `qemu-system-*` binaries exist, whether `/dev/kvm` can be opened,
//!   and which accelerator each machine therefore gets;
//! - **creation** (`§3.3`): three doors (a base image, an installation image, a recipe), the target
//!   disk, and the install phase;
//! - **lifecycle** (`§3.4`, `§3.5`): one process per machine, spawned through `harness-sandbox-exec`
//!   with exactly the devices it needs, observed rather than assumed, and stopped gracefully;
//! - **the console** (`§5`): the serial socket, with a cursor per reader.
//!
//! The manager is deliberately honest about what this host cannot do: no QEMU is a sentence with the
//! package to install, no `/dev/kvm` is `tcg` (emulated, slow, and the status says so), and the tap
//! network of §4 is not implemented yet — the fallback QEMU's own user-mode networking is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::argv::{self, FirmwarePlan, LaunchPlan, LaunchRequest, NetworkPlan};
use harness_vm_network::conduit::Framing;
use crate::console::{
    ConsoleAnswer, ConsoleHub, ConsoleLink, ConsoleRequest, ConsoleSlice, ConsoleView, ConsoleWait, Enter,
    ReadMode,
};
use crate::definition::{
    vm_dir, FirmwareRef, PortMapping, VmDefinition, VmDisplay, VmStatus, VmStore,
};
use crate::disk::DiskTool;
use crate::images::{MediaItem, MediaKind, MediaLibrary};
use crate::platform::{self, Platform};
use crate::recipes::RecipeStore;

/// How long a wait sleeps before looking at the console again (`§6.1`). The socket is pumped by the
/// readers, so a wait is a bounded poll; a machine another reader is pumping is woken instead.
const WAIT_POLL: Duration = Duration::from_millis(100);

/// Which accelerator a machine may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccelChoice {
    /// `/dev/kvm` when it is usable, `tcg` otherwise (the default).
    Auto,
    /// KVM or a refusal: a deployment that requires hardware virtualization.
    Kvm,
    /// Never try KVM.
    Tcg,
}

impl AccelChoice {
    /// Parse the deployment's flag.
    pub fn parse(value: &str) -> Result<AccelChoice, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(AccelChoice::Auto),
            "kvm" => Ok(AccelChoice::Kvm),
            "tcg" | "emulated" => Ok(AccelChoice::Tcg),
            other => Err(format!("'{other}' is not an accelerator (auto, kvm, tcg)")),
        }
    }

    /// The word for a log line or a status.
    pub fn as_str(self) -> &'static str {
        match self {
            AccelChoice::Auto => "auto",
            AccelChoice::Kvm => "kvm",
            AccelChoice::Tcg => "tcg",
        }
    }
}

/// What happens to running machines when the harness goes away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownChoice {
    /// Stop them (the default): a guest that outlives the harness holds its workspace's disk.
    Stop,
    /// Leave them running, deliberately detached.
    Leave,
}

impl ShutdownChoice {
    /// Parse the deployment's flag.
    pub fn parse(value: &str) -> Result<ShutdownChoice, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stop" => Ok(ShutdownChoice::Stop),
            "leave" => Ok(ShutdownChoice::Leave),
            other => Err(format!("'{other}' is not a shutdown mode (stop, leave)")),
        }
    }
}

/// How a machine's process is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    /// Through `harness-sandbox-exec` (production): namespaces, a private `/dev`, Landlock.
    Sandboxed,
    /// Straight from the harness (tests, and a host that cannot sandbox at all): the wrapper is the
    /// one thing that fails closed, so this is never the production default.
    Direct,
}

/// The deployment's QEMU settings.
#[derive(Debug, Clone)]
pub struct QemuSettings {
    /// The harness database root: media, recipes, definitions and runtime state all live under it.
    pub db_root: PathBuf,
    /// Where the media library is (`<db>/vm-images`).
    pub media_root: PathBuf,
    /// Where the recipes are (`<db>/vm-recipes`).
    pub recipes_dir: PathBuf,
    /// An operator's own QEMU directory, searched before `PATH`.
    pub qemu_dir: Option<PathBuf>,
    /// Whether `PATH` is searched as well (the documented behaviour of `--qemu-dir`: *before* `PATH`).
    ///
    /// A caller that must be hermetic — a test asserting what the manager reports, or an embedder that
    /// wants exactly one directory — turns it off, so a QEMU installed on the host cannot change the
    /// answer. The deployment keeps it on.
    pub path_lookup: bool,
    /// The accelerator ceiling.
    pub accel: AccelChoice,
    /// The network's own settings: the subnet, the isolation policy, the lease time and the host's
    /// resolvers (`harness-vm-network`).
    pub network_settings: harness_vm_network::engine::NetworkSettings,
    /// What happens to machines when the harness exits.
    pub shutdown: ShutdownChoice,
    /// The `qemu-img` binary.
    pub disk_tool: PathBuf,
    /// How machines are started.
    pub launch: LaunchMode,
    /// How long `start` waits for a machine to prove it is alive.
    pub start_timeout: Duration,
    /// How long `stop` waits for a guest to shut down before it is killed.
    pub stop_timeout: Duration,
}

impl QemuSettings {
    /// The defaults for a database root: `auto` acceleration, `auto` networking, `qemu-img` from
    /// `PATH`, sandboxed launches, and a database layout that matches the spec.
    ///
    /// The root is made **absolute** on the way in, whatever the caller passed. Everything derived
    /// from it — the media library, the recipes, the per-machine runtime directory and the `-drive`
    /// paths built from them — is handed to **QEMU**, which runs sandboxed with the *workspace* as its
    /// working directory, so a relative root names one place to the harness and nowhere to the
    /// machine. That is not hypothetical: with the default `--database-dir temp/harness-db`, a machine
    /// died with `-drive file=temp/harness-db/vm-images/<id>/media.iso,media=cdrom,…: Could not open
    /// '…': No such file or directory` — QEMU's own words, in the machine's own log, which the status
    /// and the modal show. The database root and a session's runtime directories are absolutized the
    /// same way, for the same reason.
    pub fn new(db_root: impl Into<PathBuf>) -> Self {
        let db_root = db_root.into();
        let db_root = std::path::absolute(&db_root).unwrap_or(db_root);
        QemuSettings {
            media_root: db_root.join("vm-images"),
            recipes_dir: db_root.join("vm-recipes"),
            db_root,
            qemu_dir: None,
            path_lookup: true,
            accel: AccelChoice::Auto,
            network_settings: harness_vm_network::engine::NetworkSettings::default(),
            shutdown: ShutdownChoice::Stop,
            disk_tool: PathBuf::from("qemu-img"),
            launch: LaunchMode::Sandboxed,
            start_timeout: Duration::from_millis(750),
            stop_timeout: Duration::from_secs(10),
        }
    }
}

/// One QEMU binary this host has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BinaryInfo {
    /// The architecture it runs.
    pub arch: String,
    /// Its file name.
    pub binary: String,
    /// Where it was found.
    pub path: String,
}

/// What this host can actually do (`§3.1`), reported so "why can't I start anything" has one answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    /// Every `qemu-system-*` binary that exists.
    pub qemu: Vec<BinaryInfo>,
    /// Whether `/dev/kvm` can be opened read-write by the harness's user.
    pub kvm: bool,
    /// Why KVM is unavailable, when it is.
    pub kvm_reason: String,
    /// Whether this host's KVM has **nested virtualization** on: with it, a KVM-accelerated guest is
    /// handed the virtualization extensions by `-cpu host` and can run machines of its own.
    pub nested: bool,
    /// Why a guest cannot nest here, when it cannot.
    pub nested_reason: String,
    /// Whether `qemu-img` exists (a machine's disk is created with it).
    pub disk_tool: bool,
    /// Whether `swtpm` exists (a machine with `tpm: true` is emulated by it, `§3.7`).
    pub tpm: bool,
    /// Where `swtpm` was found, when it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swtpm: Option<String>,
    /// Why a TPM cannot be attached here, when it cannot.
    pub tpm_reason: String,
    /// How the deployment pinned the accelerator.
    pub accel: String,
    /// The netdev backends this QEMU lists (`-netdev help`): `dgram`, `stream`, `user`, …
    pub netdev: Vec<String>,
}

impl Capabilities {
    /// The QEMU binaries that exist, as names (what [`platform::binary_for`] takes).
    pub fn present_binaries(&self) -> Vec<String> {
        self.qemu.iter().map(|binary| binary.binary.clone()).collect()
    }

    /// Whether any QEMU exists at all.
    pub fn any_qemu(&self) -> bool {
        !self.qemu.is_empty()
    }

    /// The socket conduit's backend this QEMU has, in order of preference (`§4.0`, `§4.5`):
    /// `dgram` (one datagram per frame), then `stream` (QEMU 7.2's own length framing), then the
    /// legacy `socket` (every QEMU, including the distribution builds that predate both).
    pub fn socket_netdev(&self) -> Option<&'static str> {
        if self.netdev.iter().any(|backend| backend == "dgram") {
            return Some("dgram");
        }
        if self.netdev.iter().any(|backend| backend == "stream") {
            return Some("stream");
        }
        if self.netdev.iter().any(|backend| backend == "socket") {
            return Some("socket");
        }
        None
    }
}

/// Why a path chosen **inside a workspace** was refused.
///
/// The arithmetic is the same whatever an operator names there — a shared folder (`§3.8`) and an
/// installation image (`§1.4`) are both "a path inside the machine's workspace and nowhere else" — and
/// only the sentence belongs to the caller, so the risky part lives in one place.
#[derive(Debug, PartialEq, Eq)]
enum InsideError {
    /// An absolute path was named; only paths *inside* the workspace may be.
    Absolute,
    /// A `..` component: refused rather than resolved.
    Climbs,
    /// A component that is not a plain name.
    NotUsable(String),
    /// Nothing at all.
    Empty,
    /// A symlink (or the workspace itself) leads out of the workspace.
    Outside(PathBuf),
}

/// Normalize a path that must stay inside a workspace, or say why it does not (`§1.4`, `§3.8`).
///
/// 1. **Relative**, or refused: the workspace is the boundary, so an absolute path adds reach the
///    workspace did not already have.
/// 2. **No `..`**, refused rather than resolved — the check has to be readable, not clever.
/// 3. **No symlink out**: the longest *existing* prefix of the target is canonicalized and compared
///    with the canonical workspace, so a link cannot point elsewhere. The target itself need not exist
///    (a shared folder is created at start), which is why the prefix is what is resolved.
fn normalize_inside(workspace_path: &Path, requested: &str) -> Result<PathBuf, InsideError> {
    if requested.starts_with('/') {
        return Err(InsideError::Absolute);
    }
    let mut normalized = PathBuf::new();
    for component in Path::new(requested).components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return Err(InsideError::Climbs),
            other => return Err(InsideError::NotUsable(format!("{other:?}"))),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(InsideError::Empty);
    }
    let workspace = std::fs::canonicalize(workspace_path)
        .map_err(|_| InsideError::Outside(workspace_path.to_path_buf()))?;
    let target = workspace.join(&normalized);
    let existing = harness_sandbox::resolve_existing_prefix(&target);
    let existing = std::fs::canonicalize(&existing).unwrap_or(existing);
    if !existing.starts_with(&workspace) {
        return Err(InsideError::Outside(existing));
    }
    Ok(normalized)
}

/// What a caller asks for when creating a machine: any field left `None` comes from the image, the
/// recipe, or the built-in default.
#[derive(Debug, Clone, Default)]
pub struct CreateRequest {
    /// The display name (`None` uses the image's or the recipe's name).
    pub name: Option<String>,
    /// A ready base image to overlay the disk from.
    pub image_id: Option<String>,
    /// An installation image the first boot runs.
    pub installer_id: Option<String>,
    /// An **installation image inside the machine's workspace** (`§1.4`), relative to it
    /// (`isos/autoinstall.iso`), which wins over `installer_id` and over the recipe's medium when it is
    /// set. This is how an agent installs from a medium it downloaded or generated itself.
    pub installer_path: Option<String>,
    /// A recipe whose defaults fill in what the caller left open.
    pub recipe: Option<String>,
    /// Memory in MiB.
    pub memory_mb: Option<u32>,
    /// Virtual CPUs.
    pub cpus: Option<u16>,
    /// Target disk size in GiB.
    pub disk_gb: Option<u32>,
    /// Host-to-guest port mappings.
    pub ports: Vec<PortMapping>,
    /// The firmware to boot.
    pub firmware: Option<FirmwareRef>,
    /// The architecture, when no media names one.
    pub arch: Option<String>,
    /// The machine type.
    pub machine: Option<String>,
    /// A note for the operator.
    pub notes: Option<String>,
    /// Whether the machine starts with the harness.
    pub autostart: bool,
    /// How its screen is presented (`serial`, the default, or `vnc`, §6.2).
    pub display: Option<String>,
    /// Whether the machine has a TPM 2.0 emulator (`§3.7`).
    pub tpm: bool,
    /// The folder to share with the guest (`§3.8`), as the operator or the agent named it: **inside the
    /// machine's workspace**, relative to it (`share`, `shared/data`). Empty means no share.
    pub share: Option<String>,
    /// The keyboard layout the **guest** runs (`§3.6.1`), a QEMU keymap name (`en-us`, `pt-br`). Absent
    /// means `en-us`; an unknown name is refused by name rather than silently ignored.
    pub keyboard: Option<String>,
}

/// A running machine, as the manager holds it.
///
/// The accelerator and the network mode are on the **definition** (written when the machine starts),
/// so a status can report them without holding this lock.
struct RunningVm {
    workspace: String,
    workspace_path: PathBuf,
    child: Child,
    link: ConsoleLink,
    /// The TPM emulator, when this machine has one (`§3.7`): a process of its own, which QEMU talks to
    /// over the chardev. It is killed with the machine, and it also exits by itself when QEMU
    /// disconnects (`--terminate`), so neither a stop nor a crash can leave it holding the state.
    tpm: Option<Child>,
}

/// The manager.
pub struct QemuManager {
    settings: QemuSettings,
    library: MediaLibrary,
    recipes: RecipeStore,
    disks: DiskTool,
    /// The machines' networks: one address book, one DHCP server, one conduit per machine
    /// (`harness-vm-network`). Built once, from the deployment's settings.
    network: Arc<harness_vm_network::engine::NetworkHub>,
    console: ConsoleHub,
    /// Every graphical machine's screen connection, opened on demand by the display tools and the
    /// screenshot route (`§6.2`).
    screen: crate::screen::ScreenHub,
    capabilities: Mutex<Option<Capabilities>>,
    running: Mutex<HashMap<String, RunningVm>>,
    /// The last failure per machine, so a status can say why it is not running. Shared with the QMP
    /// event watcher, which is what can tell a clean `poweroff` from a crash (`§5.3`).
    failures: Arc<Mutex<HashMap<String, String>>>,
    /// The machines whose **guest** asked to end the session (`SHUTDOWN`/`POWERDOWN` on QMP): an exit
    /// after one of those is a stopped machine, not a failure (§5.3).
    powered_off: Arc<Mutex<HashMap<String, String>>>,
    /// `-machine help` per architecture, kept for the life of the process: the answer is a property of
    /// the installed QEMU binary, and the recipe dialog asks for it whenever the architecture picker
    /// moves, so asking QEMU each time would be a process spawn per glance.
    machines: Mutex<HashMap<String, Vec<String>>>,
    /// The keyboard layouts already loaded, by name: the viewer's keys are translated per keystroke, and
    /// re-reading and re-parsing QEMU's keymap file for every one of them was pure latency on the
    /// typing path (the file cannot change under a running process in any way that matters).
    layouts: Mutex<HashMap<String, Arc<harness_vm_display::keys::Layout>>>,
    /// **One QMP client per machine.** QEMU's control chardev serves one connection at a time, so two
    /// injectors (two viewers, or a viewer and the agent's `vm_keyboard`) used to race for it: the loser
    /// waited out the 500 ms read timeout and its keystroke was dropped, which is a keyboard that
    /// "sticks" while anything else touches the machine. This serializes them instead.
    input_gates: Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>,
}

impl QemuManager {
    /// A manager for a database root, with the deployment's defaults.
    pub fn new(db_root: impl Into<PathBuf>) -> Self {
        QemuManager::with_settings(QemuSettings::new(db_root))
    }

    /// A manager with explicit settings.
    pub fn with_settings(mut settings: QemuSettings) -> Self {
        let library = MediaLibrary::new(&settings.media_root);
        let recipes = RecipeStore::new(&settings.recipes_dir);
        let network = harness_vm_network::engine::NetworkHub::new(settings.network_settings.clone());
        // `qemu-img` is looked for **where the QEMU binaries are** (`settings.disk_tool` is a bare name
        // by default, so this is the resolution, not a change of meaning): a deployment that brings its
        // own QEMU brings its own `qemu-img`, and the two are then the same release. Measured on the
        // author's machine: without this, `qemu-img` resolved to an Android SDK's copy, because PATH is
        // searched for a *name* and the SDK's directory came first — a different build writing this
        // QEMU's disks. An explicit path in the settings is the caller's own answer and is kept.
        settings.disk_tool = resolve_disk_tool(&settings);
        let manager = QemuManager {
            disks: DiskTool::new(&settings.disk_tool),
            settings,
            library,
            recipes,
            network,
            console: ConsoleHub::default(),
            screen: crate::screen::ScreenHub::new(),
            capabilities: Mutex::new(None),
            running: Mutex::new(HashMap::new()),
            failures: Arc::new(Mutex::new(HashMap::new())),
            powered_off: Arc::new(Mutex::new(HashMap::new())),
            machines: Mutex::new(HashMap::new()),
            layouts: Mutex::new(HashMap::new()),
            input_gates: Mutex::new(HashMap::new()),
        };
        manager.warm_the_library();
        manager
    }

    /// Check the library's images **once, in the background** (`§1.5`).
    ///
    /// Verifying an image means reading it — a multi-gigabyte cloud image is a minute of I/O — and it
    /// used to happen inside the first machine created from it, on the request path. The check still
    /// happens, once, here: by the time an operator creates a machine the answer is cached, and a create
    /// never pays for it. Best-effort on purpose: an item whose hash does not match is *not* reported
    /// here (the create or the start says so, in the sentence that names the file), and a process
    /// without a runtime simply does not warm anything.
    fn warm_the_library(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let items = match self.library.list() {
            Ok(items) => items,
            Err(_) => return,
        };
        if items.is_empty() {
            return;
        }
        let library = self.library.clone();
        handle.spawn_blocking(move || {
            for item in items {
                // `verify` caches what it read, per file version: the work is done here so that the
                // create path is a cache hit, and a failure is left to the caller that needs the file.
                let _ = library.verify(&item.spec.id);
            }
        });
    }

    /// The media library.
    pub fn library(&self) -> &MediaLibrary {
        &self.library
    }

    /// The machines' screens (the RFB connections the display tools and the screenshot route use).
    pub fn screen(&self) -> &crate::screen::ScreenHub {
        &self.screen
    }

    /// The recipe store.
    pub fn recipes(&self) -> &RecipeStore {
        &self.recipes
    }

    /// The deployment's settings.
    pub fn settings(&self) -> &QemuSettings {
        &self.settings
    }

    /// The machines' networks (the leases, the conduits and the port mappings).
    pub fn network(&self) -> &Arc<harness_vm_network::engine::NetworkHub> {
        &self.network
    }

    /// The unix socket a machine's VNC server listens on, as **this process** reaches it.
    ///
    /// It exists once the machine is running with `display: vnc`; the socket itself is QEMU's
    /// (`/tmp/vnc.sock` inside the machine's sandbox, §6.2).
    pub fn vnc_socket(&self, vm: &str) -> PathBuf {
        runtime_dir(&self.settings.db_root, vm).join("tmp").join("vnc.sock")
    }

    /// The unix socket a machine's **QMP** control channel listens on, as this process reaches it.
    ///
    /// It exists once the machine is running; the socket itself is QEMU's (`/tmp/qmp.sock` inside the
    /// machine's sandbox, §3.4). This is the channel a keystroke is injected on (`inject_input`, §3.8)
    /// and the one a graceful stop asks for the power button on.
    pub fn qmp_socket(&self, vm: &str) -> PathBuf {
        runtime_dir(&self.settings.db_root, vm).join("tmp").join("qmp.sock")
    }

    /// Whether the guest is **using** its screen, and the sentence when it is not (`§6.2`).
    ///
    /// Every machine has a screen, and only the guest can say whether anything is drawn on it: a frame
    /// whose pixels are all one colour is the honest answer "nothing is using this display" — a guest
    /// that boots to a serial console, one that has not reached its bootloader yet, or one that never
    /// set a mode. The panes and the agent's display tools are gated on this, so a viewer is never
    /// offered a black rectangle and a tool call is told why instead of being handed one.
    pub async fn screen_in_use(&self, workspace_id: &str, vm: &str) -> Result<bool, String> {
        let definition = self.store(workspace_id).get(vm)?;
        let running = self.running.lock().expect("the running machines").contains_key(vm);
        // The picture is the answer, so it is asked for first: a machine that is not running has no
        // socket to ask (the connect fails at once), and that is the more useful sentence of the two.
        match self.screen.capture(vm, &self.vnc_socket(vm)).await {
            Ok(frame) => Ok(!frame.is_uniform()),
            Err(_) if !running => Err(format!(
                "'{}' is not running: a machine's screen exists only while it does",
                definition.name
            )),
            Err(err) => Err(format!("'{}' has no screen to look at: {err}", definition.name)),
        }
    }

    /// Inject keys into a machine through **QMP** (`§3.8`), answering the keysyms QEMU has no qcode for.
    ///
    /// The channel a keystroke takes when it must not depend on the VNC relay: the machine's control
    /// socket, `input-send-event`, the emulated keyboard a bootloader reads. A keysym with no qcode is
    /// **reported** rather than dropped silently, so a caller can say what it could not type.
    pub fn inject_input(
        &self,
        workspace_id: &str,
        vm: &str,
        strokes: &[harness_vm_display::keys::KeyStroke],
    ) -> Result<Vec<u32>, String> {
        // The **guest's** layout decides where a character lives (`§3.6.1`): the operator may have their
        // own keyboard on another layout — or switch it mid-session — so the character is the only thing
        // both ends agree on. A machine that declares nothing gets `en-us`, which is the static table.
        let layout = self.layout_of(workspace_id, vm);
        let (codes, unknown) = harness_vm_display::keys::qcodes(strokes, &layout);
        if !codes.is_empty() {
            // One QMP client per machine, held for exactly the connection's life: the second injector
            // waits here instead of colliding with the first (see `input_gates`).
            let gate = self.input_gate(vm);
            let _held = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            inject(&self.qmp_socket(vm), &codes)?;
        }
        Ok(unknown)
    }

    /// Whether this host has the keymap for `layout`, or the sentence refusing it (`§3.6.1`).
    ///
    /// A layout the host cannot load would leave a machine translating keystrokes through the built-in
    /// US table while its guest runs something else — a wrong character with nothing to see — so the
    /// name is checked when it is given, where the operator (or the agent) can still correct it.
    pub fn keyboard_can_attach(&self, layout: &str) -> Result<(), String> {
        let layout = layout.trim();
        if layout.is_empty() {
            return Ok(());
        }
        if self.keymap_dir().join(layout).is_file() {
            return Ok(());
        }
        Err(format!(
            "'{layout}' is not a keyboard layout this host has: QEMU's keymaps are in {} (\"en-us\", \
             \"pt-br\", …), and `-k`\'s own names are the file names there",
            self.keymap_dir().display()
        ))
    }

    /// The keyboard layout a machine's guest runs, loaded from QEMU's own keymap data (`§3.6.1`).
    ///
    /// A definition that cannot be read, or a layout this host has no keymap for, falls back to the
    /// built-in US table rather than failing the keystroke: typing is not the place to discover a typo.
    fn layout_of(&self, workspace_id: &str, vm: &str) -> Arc<harness_vm_display::keys::Layout> {
        let name = self
            .store(workspace_id)
            .get(vm)
            .map(|definition| definition.keyboard_layout().to_string())
            .unwrap_or_else(|_| "en-us".to_string());
        // **Loaded once per layout, not once per keystroke**: `inject_input` is the typing path, and a
        // file read plus a parse per stroke is latency nobody asked for (and per stroke it *is* per
        // key press and release).
        if let Some(layout) = self.layouts.lock().expect("the layout cache").get(&name) {
            return Arc::clone(layout);
        }
        let layout = Arc::new(harness_vm_display::keys::Layout::load(&name, &self.keymap_dir()));
        self.layouts.lock().expect("the layout cache").insert(name, Arc::clone(&layout));
        layout
    }

    /// The gate that lets **one** injector use a machine's QMP socket at a time (`input_gates`).
    fn input_gate(&self, vm: &str) -> Arc<std::sync::Mutex<()>> {
        let mut gates = self.input_gates.lock().expect("the input gates");
        Arc::clone(gates.entry(vm.to_string()).or_default())
    }

    /// Where QEMU keeps its keymaps: beside the QEMU binary when the operator brought their own, and the
    /// system's otherwise (`/usr/share/qemu/keymaps`, which is where the `-k` maps live).
    ///
    /// A **bundled** QEMU is the `share/` case: QEMU itself resolves its data directory relative to its
    /// own executable (`<bindir>/../share/qemu`, measured), so a bundle lays the keymaps out the same
    /// way — and reading the same directory is what keeps the viewer's layouts and the guest's `-k`
    /// map from being two different releases' files. A directory that has them right beside the
    /// binaries still wins, which is what `--qemu-dir` alone has always meant.
    fn keymap_dir(&self) -> PathBuf {
        if let Some(dir) = &self.settings.qemu_dir {
            let mut candidates = vec![dir.join("keymaps")];
            if let Some(prefix) = dir.parent() {
                candidates.push(prefix.join("share/qemu/keymaps"));
            }
            for beside in candidates {
                if beside.is_dir() {
                    return beside;
                }
            }
        }
        PathBuf::from("/usr/share/qemu/keymaps")
    }

    /// Whether the guest is **using its serial line**, i.e. whether anything has arrived on `ttyS0`.
    ///
    /// The Console pane is offered on the guest's answer, exactly as the Screen pane is: a system that
    /// boots to its display, or one that never sets `console=ttyS0`, writes nothing here, and a tab onto
    /// silence is worse than no tab. The count is the console hub's own — bytes held for this machine —
    /// and it is reset when the machine stops, so a stopped machine is not "using" anything.
    ///
    /// The console socket is drained **here**, before the count is read: nothing else reads a machine's
    /// tty until someone asks for it, so a check that did not pump would answer "not in use" for the one
    /// guest that is using it — the question would decide its own answer.
    pub fn serial_in_use(&self, vm: &str) -> bool {
        let _ = self.pump(vm);
        self.console.held(vm) > 0
    }

    /// How a machine's screen is presented: always `vnc` (`§6.2`).
    ///
    /// The definition's own field is kept only so a machine written before the choice was removed still
    /// parses; what a machine *runs* with is a screen, so this answers `Vnc` either way.
    pub fn vm_display(&self, workspace_id: &str, vm: &str) -> Result<VmDisplay, String> {
        let definition = self.store(workspace_id).get(vm)?;
        // The **definition's** answer, not a constant: it used to be `Vnc` for every machine, which was
        // true while every machine had a screen QEMU could show. A Raspberry Pi has not, and this is
        // what the screen probe and the panel's Screen pane are gated on (`§1.1`, `§13`).
        Ok(definition.display)
    }

    /// What this host can do, discovered once and cached.
    pub fn capabilities(&self) -> Capabilities {
        if let Some(cached) = self.capabilities.lock().expect("the capability cache").clone() {
            return cached;
        }
        let found = self.discover();
        *self.capabilities.lock().expect("the capability cache") = Some(found.clone());
        found
    }

    /// Forget the cache and look again (an operator installed QEMU while the harness ran).
    pub fn refresh_capabilities(&self) -> Capabilities {
        let found = self.discover();
        *self.capabilities.lock().expect("the capability cache") = Some(found.clone());
        self.machines.lock().expect("the machine-type cache").clear();
        found
    }

    /// The machine types this host's QEMU for `arch` offers (`§1.1`), from `-machine help`.
    ///
    /// The recipe dialog's Machine type field offers these, so an operator picks `q35`, `virt` or
    /// `raspi3b` instead of typing a board name QEMU would refuse at the first start. It is the
    /// **binary's** answer, not a list this harness keeps: a host with a newer QEMU gets its boards for
    /// free, and a host with none is refused by name here rather than at the start.
    ///
    /// Cached per architecture for the life of the process (`refresh_capabilities` clears it): the list
    /// changes only when the binary does, and the asker is a picker.
    pub fn machine_types(&self, arch: &str) -> Result<Vec<String>, String> {
        let arch = platform::normalize_arch(arch);
        // An architecture we do not know is a sentence, before any binary is looked for.
        platform::platform_for(&arch)?;
        if let Some(cached) = self.machines.lock().expect("the machine-type cache").get(&arch) {
            return Ok(cached.clone());
        }
        let capabilities = self.capabilities();
        let binary = capabilities
            .qemu
            .iter()
            .find(|candidate| candidate.arch == arch)
            .map(|candidate| candidate.path.clone())
            .ok_or_else(|| format!("this host has no QEMU for {arch} (the {} binary is missing)", platform::platform_for(&arch).map(|p| p.binary).unwrap_or("qemu-system-*")))?;
        let types = platform::machine_types(std::path::Path::new(&binary))?;
        self.machines.lock().expect("the machine-type cache").insert(arch, types.clone());
        Ok(types)
    }

    /// Look at the host.
    fn discover(&self) -> Capabilities {
        let qemu: Vec<BinaryInfo> = platform::ALL
            .iter()
            .filter_map(|platform| {
                let path = find_binary(platform.binary, self.settings.qemu_dir.as_deref(), self.settings.path_lookup)?;
                Some(BinaryInfo {
                    arch: platform.arch.to_string(),
                    binary: platform.binary.to_string(),
                    path: path.to_string_lossy().into_owned(),
                })
            })
            .collect();
        let (kvm, kvm_reason) = kvm_status();
        let (nested, nested_reason) = nested_status();
        // The backends the *binary* has, not the version: an operator's build may be missing `dgram`,
        // and the answer decides whether a machine gets our conduit or QEMU's own user-mode network.
        let netdev = qemu
            .first()
            .map(|binary| netdev_backends(Path::new(&binary.path)))
            .unwrap_or_default();
        // The TPM emulator is a host program of its own (`swtpm`), discovered the same way QEMU is:
        // the operator's `--qemu-dir` first, then `PATH`. A machine that asks for a TPM without it is
        // refused with this sentence rather than started without one.
        let swtpm = find_binary("swtpm", self.settings.qemu_dir.as_deref(), self.settings.path_lookup);
        let (tpm, swtpm_path, tpm_reason) = match &swtpm {
            Some(path) => (true, Some(path.to_string_lossy().into_owned()), String::new()),
            None => (
                false,
                None,
                "no `swtpm` on this host: a machine's TPM is emulated by it (install swtpm, or put it \
                 in --qemu-dir beside the QEMU binaries)"
                    .to_string(),
            ),
        };
        Capabilities {
            qemu,
            kvm,
            kvm_reason,
            nested,
            nested_reason,
            disk_tool: self.disks.available(),
            tpm,
            swtpm: swtpm_path,
            tpm_reason,
            accel: self.settings.accel.as_str().to_string(),
            netdev,
        }
    }

    /// The `swtpm` binary a TPM machine runs, or the sentence refusing one (`§3.7`).
    fn tpm_emulator(&self, capabilities: &Capabilities) -> Result<PathBuf, String> {
        capabilities
            .swtpm
            .as_ref()
            .map(PathBuf::from)
            .ok_or_else(|| capabilities.tpm_reason.clone())
    }

    /// Set — or clear — a machine's **shared folder** (`§3.8`).
    ///
    /// A stopped machine only: the share is part of how QEMU is launched, so it cannot change under a
    /// running one any more than its memory can. The path goes through [`QemuManager::resolve_share`],
    /// which is where "inside the workspace", "no `..`", "no symlink out" and "relative" are enforced,
    /// so the operator's dialog, the API and the agent's tool call all get the same answer.
    pub fn set_share(&self, workspace_id: &str, workspace_path: &Path, vm: &str, share: Option<&str>) -> Result<(), String> {
        let mut definition = self.store(workspace_id).get(vm)?;
        if self.running.lock().expect("the running machines").contains_key(vm) {
            return Err(format!(
                "'{}' is running: stop it before changing its shared folder",
                definition.name
            ));
        }
        definition.share = match share.map(str::trim).filter(|value| !value.is_empty()) {
            Some(path) => {
                crate::platform::share_support_for(&definition.machine, &definition.arch)?;
                Some(self.resolve_share(workspace_path, path)?)
            }
            None => None,
        };
        self.store(workspace_id).put(&definition)
    }

    /// Resolve and validate the folder a machine shares with its guest (`§3.8`).
    ///
    /// The rules are the whole security story, because the guest gets **write** access to whatever
    /// comes out of here:
    ///
    /// 1. **The path is relative, and it is inside the machine's workspace.** The workspace is the
    ///    boundary — the agent's own writable area — so a shared folder adds no reach the workspace did
    ///    not already have, and there is nothing for an operator to configure. An absolute path is
    ///    refused by name rather than reinterpreted.
    /// 2. **It cannot climb out.** The path is normalized component by component: `..` is refused
    ///    outright, and so is a symlink that leaves the workspace (the longest existing prefix of the
    ///    target is canonicalized and compared, so a link cannot point elsewhere).
    /// 3. **It need not exist yet.** The folder is created when the machine **starts**, which is when
    ///    the guest can first see it; defining a share on a stopped machine is not an error.
    ///
    /// The returned value is the *relative* path as it is stored (normalized); the caller resolves it
    /// against the workspace when it needs the absolute one.
    pub fn resolve_share(&self, workspace_path: &Path, requested: &str) -> Result<String, String> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err("a shared folder needs a name: a folder inside this workspace, like `share`".to_string());
        }
        match normalize_inside(workspace_path, requested) {
            Ok(normalized) => Ok(normalized.to_string_lossy().into_owned()),
            Err(InsideError::Absolute) => Err(format!(
                "'{requested}' is an absolute path: a shared folder is named **inside the machine's \
                 workspace** (relative to it, like `share` or `shared/data`), so nothing outside the \
                 workspace can be shared"
            )),
            Err(InsideError::Climbs) => Err(format!(
                "'{requested}' climbs out of the workspace: a shared folder lives inside it, and \
                 `..` is refused rather than resolved"
            )),
            Err(InsideError::NotUsable(component)) => {
                Err(format!("'{requested}' is not a usable folder name ({component} in the path)"))
            }
            Err(InsideError::Empty) => Err(format!("'{requested}' names no folder")),
            Err(InsideError::Outside(path)) => Err(format!(
                "'{requested}' leads outside the workspace (through '{}'): a shared folder lives inside it",
                path.display()
            )),
        }
    }

    /// Resolve and validate an **installation image named inside the machine's workspace** (`§1.4`).
    ///
    /// The rules are the shared folder's (`§3.8`) — relative, inside the workspace, no `..`, no symlink
    /// out, and the same arithmetic, in [`normalize_inside`] — plus the two that make it installation
    /// media:
    ///
    /// 1. **Its name has to say what QEMU is handed** (`argv::installation_format`): an `.iso`, `.img`
    ///    or `.raw` is optical/raw media, a `.qcow2` is a disk image, and anything else is refused by
    ///    name here rather than failing inside QEMU with a message nobody can act on.
    /// 2. **The file need not exist yet.** An agent fetches or generates the image into its workspace,
    ///    and defining the machine first is the order that takes; existence is required when the
    ///    machine **starts** ([`QemuManager::installer_media`]), which is when it would be attached.
    ///
    /// The returned value is the *relative* path as it is stored (normalized).
    pub fn resolve_installer_path(&self, workspace_path: &Path, requested: &str) -> Result<String, String> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(
                "an installation image needs a path: a file inside this workspace, like `isos/autoinstall.iso`"
                    .to_string(),
            );
        }
        match normalize_inside(workspace_path, requested) {
            Ok(normalized) => {
                argv::installation_format(&normalized)?;
                Ok(normalized.to_string_lossy().into_owned())
            }
            Err(InsideError::Absolute) => Err(format!(
                "'{requested}' is an absolute path: an installation image is named **inside the machine's \
                 workspace** (relative to it, like `isos/autoinstall.iso`), so nothing outside the \
                 workspace can be attached"
            )),
            Err(InsideError::Climbs) => Err(format!(
                "'{requested}' climbs out of the workspace: an installation image lives inside it, and \
                 `..` is refused rather than resolved"
            )),
            Err(InsideError::NotUsable(component)) => {
                Err(format!("'{requested}' is not a usable file name ({component} in the path)"))
            }
            Err(InsideError::Empty) => Err(format!("'{requested}' names no file")),
            Err(InsideError::Outside(path)) => Err(format!(
                "'{requested}' leads outside the workspace (through '{}'): an installation image lives inside it",
                path.display()
            )),
        }
    }

    /// Set (or clear) the **installation image a stopped machine takes from its own workspace** (`§1.4`).
    ///
    /// The same rule as the shared folder: it is part of how QEMU is launched, so it cannot change
    /// under a running machine. An empty path **clears** it, which is how a machine falls back on the
    /// medium its recipe (or the library) names — and the two may both be recorded, so the fallback is
    /// always there to fall back *to*.
    pub fn set_installer_path(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        vm: &str,
        path: Option<&str>,
    ) -> Result<(), String> {
        let mut definition = self.store(workspace_id).get(vm)?;
        if self.running.lock().expect("the running machines").contains_key(vm) {
            return Err(format!(
                "'{}' is running: stop it before changing its installation image",
                definition.name
            ));
        }
        definition.installer_path = match path.map(str::trim).filter(|value| !value.is_empty()) {
            Some(path) => Some(self.resolve_installer_path(workspace_path, path)?),
            None => None,
        };
        self.store(workspace_id).put(&definition)
    }

    /// The installation medium a machine attaches when it starts (`§1.4`), resolved to a path QEMU is
    /// handed and the drive format that path is.
    ///
    /// **The workspace file wins**: a machine that names one installs from it, and the library item its
    /// definition (or recipe) names stays recorded as the fallback. It is here that the file is
    /// required to **exist** — a machine may be defined before its image is fetched, but it cannot
    /// start before the image is there, and the sentence says which path is missing and what to do
    /// about it.
    fn installer_media(&self, definition: &VmDefinition, workspace_path: &Path) -> Result<Option<(PathBuf, String)>, String> {
        if let Some(requested) = definition.installer_path.as_deref() {
            let resolved = self.resolve_installer_path(workspace_path, requested)?;
            let absolute = workspace_path.join(&resolved);
            if !absolute.is_file() {
                return Err(format!(
                    "the installation image '{resolved}' is not there ('{}' does not exist): download or \
                     generate it inside this machine's workspace, or clear the path to fall back on the \
                     machine's own medium",
                    absolute.display()
                ));
            }
            let format = argv::installation_format(&absolute)?.to_string();
            return Ok(Some((absolute, format)));
        }
        let Some(id) = definition.installer.as_deref() else { return Ok(None) };
        let item = self.library.verify(id)?;
        if item.spec.kind != MediaKind::Installer {
            return Err(format!("'{id}' is a {} image, not an installation image", item.spec.kind.as_str()));
        }
        let path = item.file_path().ok_or_else(|| format!("the installation image '{id}' has no file"))?;
        // Read from the file, like a base image's backing format: an optical image is raw whatever the
        // library's field says, and `drive_format` is what turns the library's `iso`/`img` vocabulary
        // into QEMU's.
        let format = argv::drive_format(&item.detected_format()).to_string();
        Ok(Some((path, format)))
    }

    /// The absolute path of a machine's shared folder, created if it is not there yet (`§3.8`).
    ///
    /// Called when the machine **starts**: the folder exists from the guest's first look, and a share
    /// defined on a stopped machine is not a promise the operator has to keep by hand.
    fn prepare_share(
        &self,
        definition: &crate::definition::VmDefinition,
        workspace: &Path,
    ) -> Result<Option<PathBuf>, String> {
        let Some(relative) = definition.share.as_deref() else { return Ok(None) };
        let path = workspace.join(relative);
        std::fs::create_dir_all(&path)
            .map_err(|err| format!("the shared folder '{}' cannot be created: {err}", path.display()))?;
        Ok(Some(path))
    }

    /// Whether a TPM can be put on a machine of this architecture **here**, or the sentence refusing it
    /// (`§3.7`): both halves of the rule, for creation and for an edit.
    pub fn tpm_can_attach(&self, machine: &str, arch: &str) -> Result<(), String> {
        platform::tpm_support_for(machine, arch)?;
        self.tpm_emulator(&self.capabilities())?;
        Ok(())
    }

    /// Why no machine can run here, when that is the case (`§3.1`).
    pub fn availability(&self) -> Result<(), String> {
        let capabilities = self.capabilities();
        if capabilities.any_qemu() {
            return Ok(());
        }
        Err(format!(
            "this host has no QEMU (qemu-system-x86_64): install qemu-system-x86 (or the qemu-system \
             package for the architecture you want) or start the harness with --qemu-dir ({})",
            if capabilities.disk_tool { "qemu-img is present" } else { "qemu-img is missing too" }
        ))
    }

    /// The accelerator a machine of this architecture gets, or the sentence refusing it.
    ///
    /// The rule (`specs/qemu-vms-specs.md` §0.2): a machine whose architecture **KVM can accelerate** —
    /// the host's own, or 32-bit x86 on x86_64 / 32-bit arm on aarch64 — must run on KVM. Silently
    /// emulating the architecture the harness is itself running on is a machine tens of times slower
    /// that cannot contain a machine of its own, and `auto` is not allowed to choose that: it refuses,
    /// with the sentence naming what is missing and the one flag that asks for emulation deliberately.
    /// A machine of **another** architecture is emulated, because KVM cannot run it at all.
    fn accelerator(&self, arch: &str, capabilities: &Capabilities) -> Result<String, String> {
        platform::binary_for(arch, &capabilities.present_binaries())?;
        // KVM is the *host's* accelerator: it can only run the host's own architecture (plus 32-bit
        // x86 on an x86_64 host). `/dev/kvm` being openable says nothing about a **foreign** guest —
        // an aarch64 machine on this x86_64 host started `-accel kvm` and QEMU answered
        // `invalid accelerator kvm`. A machine of another architecture is emulated, and the status
        // says so.
        let native = kvm_can_run(arch);
        let hardware = capabilities.kvm && native;
        match self.settings.accel {
            // The operator's deliberate ceiling: emulation, and never KVM. Nothing is refused here,
            // because asking for `tcg` *is* the answer to a host without `/dev/kvm`.
            AccelChoice::Tcg => Ok("tcg".to_string()),
            AccelChoice::Auto => {
                if hardware {
                    Ok("kvm".to_string())
                } else if native {
                    Err(native_needs_kvm(arch, &capabilities.kvm_reason))
                } else {
                    Ok("tcg".to_string())
                }
            }
            AccelChoice::Kvm => {
                if hardware {
                    Ok("kvm".to_string())
                } else if capabilities.kvm {
                    Err(format!(
                        "this deployment requires KVM (--vm-accel kvm?), but KVM cannot run a {} guest on this {} host \
                         (only the host's own architecture is accelerated); use --vm-accel auto to emulate it",
                        platform::normalize_arch(arch),
                        platform::normalize_arch(std::env::consts::ARCH),
                    ))
                } else {
                    Err(format!(
                        "this deployment requires KVM (--vm-accel kvm) but {}",
                        capabilities.kvm_reason
                    ))
                }
            }
        }
    }

    /// Every machine of a workspace.
    /// Every machine's status, each one observed rather than assumed.
    ///
    /// The list is what the dialog's machine rows are drawn from, so it is **the same view as
    /// [`QemuManager::get`]** and not a cheaper one: a machine that died is noticed here (with its own
    /// last words), and the leased address, the machine's own IPv6 address, its mappings' states and
    /// the network's counters come from the network engine. It used to be built from the definitions
    /// alone, which is why a row said *"no address · no IPv6"* for a machine that had both — the
    /// definition only carries what a start once wrote down, and nothing writes a lease into it.
    pub fn list(&self, workspace_id: &str, workspace_path: &Path) -> Result<Vec<VmStatus>, String> {
        let definitions = self.store(workspace_id).list()?;
        Ok(definitions.iter().map(|definition| self.status_of(definition, workspace_path)).collect())
    }

    /// One machine's status.
    pub fn get(&self, workspace_id: &str, workspace_path: &Path, vm: &str) -> Result<VmStatus, String> {
        let definition = self.store(workspace_id).get(vm)?;
        Ok(self.status_of(&definition, workspace_path))
    }

    /// The status of one definition, observing the process rather than trusting a flag.
    fn status_of(&self, definition: &VmDefinition, workspace_path: &Path) -> VmStatus {
        // What the process says: this is the whole reason a status is not a boolean somebody wrote
        // down when the machine started.
        enum Observed {
            NotRunning,
            Alive,
            Exited(String),
        }
        let observed = {
            let mut running = self.running.lock().expect("the running machines");
            match running.get_mut(&definition.id) {
                None => Observed::NotRunning,
                Some(entry) => match entry.child.try_wait() {
                    Ok(Some(status)) => {
                        // QEMU is gone: the emulator would have followed it (`--terminate`), and this
                        // makes sure of it before the entry is dropped on the floor.
                        if let Some(emulator) = entry.tpm.as_mut() {
                            kill_machine_tree(emulator);
                        }
                        Observed::Exited(format!(
                            "the machine exited with {status}; the last output was: {}",
                            log_tail(&runtime_dir(&self.settings.db_root, &definition.id).join("qemu.log"))
                        ))
                    }
                    Ok(None) => Observed::Alive,
                    Err(err) => Observed::Exited(format!("cannot observe the machine: {err}")),
                },
            }
        };
        let state = match observed {
            Observed::Alive => "running",
            Observed::NotRunning => {
                if self.failures.lock().expect("the failure notes").contains_key(&definition.id) {
                    "failed"
                } else {
                    "stopped"
                }
            }
            Observed::Exited(note) => {
                // It exited: take it out of the running set, keep the reason — and **let go of
                // everything that was live with it**. A machine that died is not a machine that is
                // stopped: `stop` detaches its network, and without doing the same here the conduit,
                // its port mappings and its entry in the network engine outlived the process, so the
                // next start was refused with *"the machine '…' already has a network"* — the reported
                // "create a VM that starts with an error, start it again". The lease stays (a restart
                // is the same address, `§4.2`), exactly as it does through a stop.
                self.running.lock().expect("the running machines").remove(&definition.id);
                self.network.detach(&definition.id);
                self.console.reset(&definition.id);
                self.screen.forget(&definition.id);
                // A guest that **asked** to power off is a stopped machine, not a failure (§5.3): the
                // QMP event said so, and the exit status of a clean shutdown is the only thing this
                // code used to see — which is why a `poweroff` read as *"exited with exit status: 0"*.
                match self.powered_off.lock().expect("the guest's own shutdowns").remove(&definition.id) {
                    Some(sentence) => {
                        harness_log::info("harness-qemu", format!("machine {}: {sentence}", definition.name));
                        "stopped"
                    }
                    None => {
                        self.failures.lock().expect("the failure notes").insert(definition.id.clone(), note);
                        "failed"
                    }
                }
            }
        };
        let error = if state == "failed" {
            self.failures.lock().expect("the failure notes").get(&definition.id).cloned()
        } else {
            None
        };
        let mut status = VmStatus::new(definition, state, disk_bytes(definition, workspace_path), error);
        // The leased address, and the network the machine actually has, come from the network engine
        // rather than from what a start once wrote down.
        if let Some(ip) = self.network.lease_of(&definition.id) {
            status.ip = Some(ip.to_string());
        }
        if let Some(engine) = self.network.engine(&definition.id) {
            status.network = Some("socket".to_string());
            // The machine's IPv6 address: its link-local at first, and its DHCPv6 lease once the guest
            // has asked for one (`§4.10`).
            status.ip6 = Some(engine.ip6().to_string());
            // Each mapping's state comes from the engine, matched by the guest port it forwards to
            // (the definition's list and the bound table may differ by an entry that failed to parse).
            let engine_ports = engine.port_statuses();
            for port in status.ports.iter_mut() {
                if let Some(mapping) = engine_ports.iter().find(|mapping| mapping.guest_port == port.to) {
                    port.state = match &mapping.state {
                        harness_vm_network::ports::MappingState::Bound => "mapped".to_string(),
                        harness_vm_network::ports::MappingState::Failed(reason) => format!("failed: {reason}"),
                    };
                }
            }
            status.network_detail = Some(engine.snapshot());
        }
        status
    }

    /// Create a machine: the target disk and the definition (`§3.3`).
    pub fn create(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        request: CreateRequest,
    ) -> Result<VmStatus, String> {
        let capabilities = self.capabilities();
        self.availability()?;

        // The recipe fills in what the caller left open, and is *only* defaults: the same fields, one
        // door (§3.3).
        let recipe = match &request.recipe {
            Some(id) => Some(self.recipes.get(id)?),
            None => None,
        };
        let base = match request.image_id.as_deref().or_else(|| recipe.as_ref().and_then(|r| r.media.base.as_deref())) {
            Some(id) => {
                let item = self.library.verify(id)?;
                if item.spec.kind != MediaKind::Base {
                    return Err(format!("'{id}' is a {} image, not a base disk to install from", item.spec.kind.as_str()));
                }
                Some(item)
            }
            None => None,
        };
        let installer = match request
            .installer_id
            .as_deref()
            .or_else(|| recipe.as_ref().and_then(|r| r.media.installer.as_deref()))
        {
            Some(id) => {
                let item = self.library.verify(id)?;
                if item.spec.kind != MediaKind::Installer {
                    return Err(format!(
                        "'{id}' is a {} image, not an installation image",
                        item.spec.kind.as_str()
                    ));
                }
                Some(item)
            }
            None => None,
        };

        // The **installation image inside the workspace** (`§1.4`), when the caller named one: it is
        // validated as a path (inside the workspace, and a name that says what QEMU is being handed)
        // but **not** required to exist — an agent creates the machine and fetches the image next, and
        // it is the start that refuses a medium that is not there.
        let installer_path = match request.installer_path.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            Some(path) => Some(self.resolve_installer_path(workspace_path, path)?),
            None => None,
        };

        let arch = request
            .arch
            .clone()
            .or_else(|| base.as_ref().and_then(|item| item.arch().map(str::to_string)))
            .or_else(|| installer.as_ref().and_then(|item| item.arch().map(str::to_string)))
            .or_else(|| recipe.as_ref().map(|recipe| recipe.arch.clone()))
            .ok_or("a machine needs an architecture: name a base image, an installer, a recipe or arch")?;
        let arch = platform::normalize_arch(&arch);
        platform::platform_for(&arch)?;
        platform::binary_for(&arch, &capabilities.present_binaries())?;

        // The machine type: what the caller asked for, then what the media declares, then the
        // recipe's, then the platform's own default (never an invented one).
        let machine = request
            .machine
            .clone()
            .filter(|machine| !machine.trim().is_empty())
            .or_else(|| base.as_ref().and_then(|item| item.spec.machine.clone()))
            .or_else(|| installer.as_ref().and_then(|item| item.spec.machine.clone()))
            .or_else(|| recipe.as_ref().and_then(|recipe| recipe.machine.clone()))
            .unwrap_or_else(|| platform::default_machine(&arch).unwrap_or("q35").to_string());

        // The caller's field, then the recipe's (it describes the machine), then the image's own
        // defaults, then ours.
        let defaults = base.as_ref().and_then(|item| item.spec.defaults.clone()).unwrap_or_default();
        let memory_mb = request
            .memory_mb
            .or_else(|| recipe.as_ref().and_then(|recipe| recipe.memory_mb))
            .or(defaults.memory_mb)
            .unwrap_or(1024);
        let cpus = request
            .cpus
            .or_else(|| recipe.as_ref().and_then(|recipe| recipe.cpus))
            .or(defaults.cpus)
            .unwrap_or(1);
        let disk_gb = request
            .disk_gb
            .or_else(|| recipe.as_ref().and_then(|recipe| recipe.disk_gb))
            .or(defaults.disk_gb)
            .unwrap_or(8);

        let firmware = request
            .firmware
            .clone()
            .or_else(|| base.as_ref().and_then(|item| item.spec.firmware.clone().map(|files| FirmwareRef {
                source: "library".to_string(),
                code: item.spec.id.clone(),
                vars: files.vars,
            })))
            .or_else(|| recipe.as_ref().and_then(|recipe| recipe.firmware.clone()));

        let name = request
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            // A recipe names the *machine* it describes, so it wins over the media's own name.
            .or_else(|| recipe.as_ref().map(|recipe| recipe.name.clone()))
            .or_else(|| base.as_ref().map(|item| item.spec.name.clone()))
            .or_else(|| installer.as_ref().map(|item| item.spec.name.clone()))
            .unwrap_or_else(|| "machine".to_string());

        // **Every machine has a screen** (§6.2). The choice was removed: a `display: serial | vnc`
        // field, a picker in the dialog and a footer toggle were three ways to end up with a guest
        // nobody could look at, and the panes now say whether the guest is *using* its screen instead
        // of asking the operator to guess. A stored `display: serial` is read as a screen too, so a
        // definition written before this keeps working.
        // A value that is not a display mode at all is still refused by name — a typo is not a choice —
        // while `serial` and `vnc` both mean the screen every machine now has.
        if let Some(value) = request.display.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            VmDisplay::parse(value)?;
        }
        // …except where the **board** has no screen for QEMU to show (`§1.1`, `§13`): a Raspberry Pi's
        // video is the firmware's framebuffer, which QEMU's Pi machines do not model, so a Pi machine is
        // serial-only and its status says so — the panel then offers its console and no Screen pane,
        // rather than a pane whose socket was never opened.
        let display = if crate::platform::machine_profile(&machine, &arch).screen {
            VmDisplay::Vnc
        } else {
            VmDisplay::Serial
        };


        // The TPM (§3.7): a device the x86 machines have and the host emulates with `swtpm`. Both
        // halves are answered **here**, while the operator is still looking at the form, so a machine
        // that could never start is never written down: the architecture has to be one whose bus
        // carries a `tpm-tis`, and the host has to have the emulator.
        let tpm = request.tpm;
        if tpm {
            // The **board** decides, not the architecture: `tpm-tis` hangs off PCI, and a Pi board has
            // none even though its architecture's `virt` machine does.
            self.tpm_can_attach(&machine, &arch)?;
        }
        // The guest's keyboard layout (§3.6.1): refused by name when this host has no such keymap.
        if let Some(keyboard) = request.keyboard.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            self.keyboard_can_attach(keyboard)?;
        }
        // The shared folder (§3.8): resolved and validated **here**, while the operator is still
        // looking at the form, so a machine that could never start is never written down. A share is
        // refused outright where the machine has no bus for the 9p device.
        let share = match request.share.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            Some(path) => {
                // The **board's** answer, not the architecture's: a Pi is aarch64 and cannot carry a
                // share, where the architecture's `virt` machine can.
                crate::platform::share_support_for(&machine, &arch)?;
                Some(self.resolve_share(workspace_path, path)?)
            }
            None => None,
        };

        let definition = VmDefinition {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            arch,
            machine,
            image: base.as_ref().map(|item| item.spec.id.clone()),
            installer: installer.as_ref().map(|item| item.spec.id.clone()),
            installer_path,
            firmware,
            memory_mb,
            cpus,
            disk_gb,
            disk_format: "qcow2".to_string(),
            display,
            tpm,
            // The guest's keyboard layout (`§3.6.1`): unset means `en-us`, and the dialog or the agent
            // sets it when the guest runs something else.
            keyboard: request.keyboard.clone(),
            share,
            ports: request.ports,
            autostart: request.autostart,
            network: None,
            accel: None,
            ip: None,
            created: chrono::Local::now().format("%Y-%m-%d").to_string(),
            notes: request.notes,
        };

        // The target disk, and the firmware's variable store when the machine has one.
        self.provision(&definition, workspace_path, base.as_ref())?;

        self.store(workspace_id).put(&definition)?;
        harness_log::info(
            "harness-qemu",
            format!(
                "created machine '{}' ({}) for workspace {workspace_id}: {} {}",
                definition.name,
                definition.id,
                definition.arch,
                match (&definition.installer_path, &definition.installer) {
                    (Some(path), _) => format!("installing from {path} (in its workspace)"),
                    (None, Some(installer)) => format!("installing from {installer}"),
                    (None, None) => "booting its disk".to_string(),
                }
            ),
        );
        Ok(self.status_of(&definition, workspace_path))
    }

    /// The target disk's size in GiB, from the definition — **rounded up for a Pi board**.
    ///
    /// Measured in `§13`: a Raspberry Pi presents its SD card's size to the guest, and that size has to
    /// be a power of two (the same image is refused at 6.26 GiB and boots at 8; a 2 GiB card gives
    /// `mmc1: Timeout waiting for hardware interrupt` and never reaches the rootfs). The operator's
    /// `disk_gb` is therefore a **floor** on a Pi board, never a silent shrink: the definition keeps what
    /// was asked for and the disk gets the next power of two above it.
    fn target_gb(&self, definition: &VmDefinition) -> u32 {
        let profile = platform::machine_profile(&definition.machine, &definition.arch);
        if profile.sd_card {
            return platform::sd_card_size_gb(definition.disk_gb);
        }
        definition.disk_gb
    }

    /// Stage a **Pi board's own firmware** (`§13`) for one start: read the kernel, the board's device
    /// tree and the image's command line out of the FAT boot partition of the image the disk was
    /// overlaid from, and write the first two into the machine's runtime directory, where QEMU opens
    /// them as `-kernel`/`-dtb`.
    ///
    /// The **image**, not the overlay: the boot partition is inside the raw image the operator uploaded,
    /// and reading it from the overlay would mean a `qemu-img` round trip per start. The cost is that a
    /// guest which updates its own kernel keeps booting the one the image shipped — documented rather
    /// than hidden, and the same file a fresh card would boot.
    fn pi_firmware(
        &self,
        definition: &VmDefinition,
        runtime: &Path,
        profile: &platform::MachineProfile,
    ) -> Result<argv::PiFirmwarePlan, String> {
        let image = definition.image.as_deref().ok_or_else(|| {
            format!(
                "a '{}' machine boots the kernel inside its own image, and this one was defined from none: \
                 give it the Raspberry Pi image as its base disk",
                profile.machine
            )
        })?;
        let item = self.library.verify(image)?;
        let file = item.file_path().ok_or_else(|| format!("the base image '{image}' has no file"))?;
        let firmware = crate::pifirmware::extract(&file, profile.dtb_candidates)?;

        // The kernel and the device tree go into the machine's **runtime directory**: it is reset per
        // start, it is not the workspace (so a guest cannot rewrite what the next start boots), and the
        // sandbox already reads it.
        let kernel = runtime.join("kernel8.img");
        let dtb = runtime.join(&firmware.dtb_name);
        std::fs::write(&kernel, &firmware.kernel)
            .map_err(|err| format!("cannot write the machine's kernel into '{}': {err}", kernel.display()))?;
        std::fs::write(&dtb, &firmware.dtb)
            .map_err(|err| format!("cannot write the machine's device tree into '{}': {err}", dtb.display()))?;
        harness_log::info(
            "harness-qemu",
            format!(
                "machine '{}' ({}) boots {} with {} ({} bytes of kernel, {} bytes of device tree)",
                definition.name,
                definition.id,
                firmware.dtb_name,
                profile.machine,
                firmware.kernel.len(),
                firmware.dtb.len()
            ),
        );
        Ok(argv::PiFirmwarePlan { kernel, dtb, cmdline: Self::pi_cmdline(&firmware.cmdline) })
    }

    /// A Pi image's own `cmdline.txt`, with its console put where the harness can hear it (`§13`).
    ///
    /// The image asks for `console=serial0,115200` — the Pi's **mini** UART, which QEMU does not model —
    /// and `console=tty1`, which with `-display none` goes nowhere. Left alone the guest therefore boots
    /// in complete silence, which is indistinguishable from a machine that never booted at all. So every
    /// `console=`/`earlycon=` word is dropped and the PL011 QEMU *does* wire to `-serial` is named
    /// instead, with `earlycon` so the kernel speaks from its first line; everything else the image asked
    /// for (`root=`, `rootfstype=`, `fsck.repair`, `resize`, `quiet`, …) is kept exactly as it was.
    fn pi_cmdline(image_cmdline: &str) -> String {
        const WIRED: &str = "earlycon=pl011,0x3f201000 console=ttyAMA0,115200";
        let kept: Vec<&str> = image_cmdline
            .split_whitespace()
            .filter(|word| !word.starts_with("console=") && !word.starts_with("earlycon="))
            .collect();
        if kept.is_empty() {
            return WIRED.to_string();
        }
        format!("{WIRED} {}", kept.join(" "))
    }

    /// Create (or replace) the target disk, and copy a UEFI variable store per machine.
    fn provision(
        &self,
        definition: &VmDefinition,
        workspace_path: &Path,
        base: Option<&MediaItem>,
    ) -> Result<(), String> {
        let disk = definition.disk_path(workspace_path);
        if disk.exists() {
            return Ok(());
        }
        let base = match base {
            Some(item) => Some(item.clone()),
            None => match &definition.image {
                Some(id) => Some(self.library.verify(id)?),
                None => None,
            },
        };
        match &base {
            Some(item) => {
                let backing = item.file_path().ok_or_else(|| format!("the base image '{}' has no file", item.spec.id))?;
                // **The backing file's format is read from the file, not from the library's field.**
                // An item imported before that was detected (a raw `.img` recorded as `qcow2`) produced
                // an overlay QEMU refused to open — *"Image is not in qcow2 format"* — and fixing only
                // new imports would leave every library that already has one broken.
                let format = item.detected_format();
                self.disks.create_overlay(&disk, &backing, &format, self.target_gb(definition))?;
            }
            None => self.disks.create_empty(&disk, self.target_gb(definition))?,
        }
        // The per-VM copy of a UEFI variable store (§1.5): its own boot entries, no two machines
        // fighting over one store.
        if let Some(FirmwareRef { source, code, vars: Some(_) }) = &definition.firmware {
            let _ = (source, code);
            if let Some((_, Some(vars))) = self.firmware_files(definition)? {
                let target = definition.vars_path(workspace_path);
                if !target.exists() {
                    std::fs::copy(&vars, &target).map_err(|err| {
                        format!("cannot copy the firmware variables into the workspace: {err}")
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Resolve a definition's firmware into the files QEMU is given (§1.1.1, §1.5).
    ///
    /// Answers `None` when the machine names no firmware (QEMU's own default is then what runs, and
    /// that is the one case where "which BIOS?" has no answer in the definition — the schema lets a
    /// machine say nothing).
    fn firmware_files(&self, definition: &VmDefinition) -> Result<Option<(PathBuf, Option<PathBuf>)>, String> {
        let Some(reference) = &definition.firmware else { return Ok(None) };
        if reference.is_library() {
            let item = self.library.verify(&reference.code)?;
            if item.spec.kind != MediaKind::Firmware {
                return Err(format!(
                    "'{}' is a {} item, not firmware (kind: firmware)",
                    reference.code,
                    item.spec.kind.as_str()
                ));
            }
            let files = item.spec.firmware.clone().ok_or_else(|| {
                format!("the firmware item '{}' has no code file", reference.code)
            })?;
            let code = item.dir.join(&files.code);
            if !code.is_file() {
                return Err(format!("the firmware item '{}' is missing its code file {}", reference.code, files.code));
            }
            let vars = files.vars.map(|vars| item.dir.join(vars));
            return Ok(Some((code, vars)));
        }
        if reference.is_host() {
            let code = PathBuf::from(&reference.code);
            if !code.is_file() {
                return Err(format!("the firmware '{}' does not exist", code.display()));
            }
            let vars = match &reference.vars {
                Some(vars) => {
                    let vars = PathBuf::from(vars);
                    if !vars.is_file() {
                        return Err(format!("the firmware variables '{}' do not exist", vars.display()));
                    }
                    Some(vars)
                }
                None => None,
            };
            return Ok(Some((code, vars)));
        }
        Err(format!(
            "'{}' is not a firmware source (library or host)",
            reference.source
        ))
    }

    /// Start a machine (`§3.4`).
    pub fn start(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        vm: &str,
        wait_ms: Option<u64>,
    ) -> Result<VmStatus, String> {
        let capabilities = self.capabilities();
        self.availability()?;
        let mut definition = self.store(workspace_id).get(vm)?;
        if self.running.lock().expect("the running machines").contains_key(vm) {
            return Ok(self.status_of(&definition, workspace_path));
        }
        // **A start is a new usage session** (`§5.1`): whatever the console held — a machine left
        // running by `--vm-shutdown leave`, a path that did not clear — goes now, and every reader is
        // told which session it is looking at. This is the guarantee, independent of `stop`.
        self.console.reset(vm);
        self.powered_off.lock().expect("the guest's own shutdowns").remove(vm);
        let session = self.console.generation(vm);
        let accel = self.accelerator(&definition.arch, &capabilities)?;
        // The binary's **path** as discovered (`--qemu-dir`, then `PATH`), not the bare name: the
        // refusal already happened in `accelerator`, so this is the one that is there.
        let binary = capabilities
            .qemu
            .iter()
            .find(|candidate| candidate.arch == definition.arch)
            .map(|candidate| candidate.path.clone())
            .unwrap_or_else(|| platform::platform_for(&definition.arch).map(|p| p.binary.to_string()).unwrap_or_default());

        // The disk must exist: a machine definition whose disk was never created (or was deleted) is
        // provisioned here rather than failing inside QEMU.
        self.provision(&definition, workspace_path, None)?;
        let disk = definition.disk_path(workspace_path);

        // The installation medium, read-only, while the machine is installing (§1.4): the file this
        // machine names inside its own workspace, or the library item its recipe names — resolved here,
        // which is where a missing file refuses the start by name.
        let installer = self.installer_media(&definition, workspace_path)?;

        // The firmware, resolved now so a missing item refuses the start by name (§9).
        let firmware = match self.firmware_files(&definition)? {
            Some((code, Some(vars))) => {
                // The machine's own copy: created here if the machine predates it, so a moved
                // workspace still boots.
                let target = definition.vars_path(workspace_path);
                if !target.exists() {
                    std::fs::copy(&vars, &target)
                        .map_err(|err| format!("cannot copy the firmware variables into the workspace: {err}"))?;
                }
                Some(FirmwarePlan::Uefi { code, vars: target })
            }
            Some((code, None)) => Some(FirmwarePlan::Bios { code }),
            None => None,
        };

        // The network is the harness's socket conduit, always (`§4.5`): there is no QEMU user-mode
        // fallback, because a machine whose traffic the harness does not route is a machine whose
        // address, NAT and port mappings nobody can report. A binary without the backends is refused
        // here, by name, rather than started with a different network than the status claims.
        let backend = capabilities.socket_netdev().ok_or_else(|| {
            format!(
                "this QEMU ({}) has no dgram, stream or socket netdev backend: it cannot take the socket \
                 conduit the machines' network is built on (install a QEMU whose `-netdev help` lists one \
                 of them)",
                binary
            )
        })?;
        // The conduit is a file descriptor the machine inherits, so QEMU needs no capability and
        // creates no interface: the harness owns both ends of an AF_UNIX socketpair. Which *kind* of
        // socketpair follows the backend: a datagram one for `dgram`, a stream one for `stream` and
        // for the legacy `socket` (whose wire is the same stream framing, `crate::conduit`).
        let framing = if backend == "dgram" { Framing::Datagram } else { Framing::Stream };
        let attached = self.network.attach(
            vm,
            workspace_id,
            &definition.name,
            definition.mac_bytes(),
            Some(definition.name.clone()),
            framing,
        )?;
        let fd = attached.fd;
        let network_plan = match backend {
            "dgram" => NetworkPlan::Dgram { fd },
            "stream" => NetworkPlan::Stream { fd },
            _ => NetworkPlan::Socket { fd },
        };
        let network_name = "socket";
        let mut attachment = Some(attached);

        let runtime = runtime_dir(&self.settings.db_root, vm);
        socket_paths_fit(&runtime)?;
        reset_dir(&runtime)?;
        std::fs::create_dir_all(runtime.join("tmp")).map_err(|err| format!("cannot create the machine's /tmp: {err}"))?;
        std::fs::create_dir_all(runtime.join("shm")).map_err(|err| format!("cannot create the machine's /dev/shm: {err}"))?;

        // The console and QMP sockets live in the machine's **private /tmp** (`§3.4`): the sandbox
        // makes exactly one place outside the workspace writable, and inside it that place is `/tmp`.
        // So QEMU is told `/tmp/console.sock`, while the harness reaches the same socket through the
        // runtime directory.
        // The shared folder (`§3.8`): created now, so the guest finds it, and handed to the argv as
        // an absolute path (the definition keeps the relative one).
        let share = self.prepare_share(&definition, workspace_path)?;
        // The **board's own profile** (`§1.1`): a Raspberry Pi has an SD card, a USB NIC, no screen and
        // its own kernel, where every other board has the virtio devices the harness has always built.
        let profile = platform::machine_profile(&definition.machine, &definition.arch);
        // A Pi's kernel, device tree and command line, read out of its image's FAT boot partition and
        // written into the machine's runtime directory, where QEMU opens them (`§13`).
        let pi_firmware = if profile.firmware_from_disk {
            Some(self.pi_firmware(&definition, &runtime, &profile)?)
        } else {
            None
        };
        let plan = argv::build(&LaunchRequest {
            definition: &definition,
            binary: binary.clone(),
            accel: accel.clone(),
            // `-cpu host` for a KVM machine, on a board whose CPU QEMU does not pin (§0.2): the host's
            // own CPU — the fast path, and the only shape in which the guest sees `vmx`/`svm` and can
            // run machines of its own. An emulated machine keeps QEMU's default model.
            cpu: (accel == "kvm" && profile.host_cpu).then(|| "host".to_string()),
            disk,
            sd_format: profile.sd_card.then(|| definition.disk_format.clone()),
            installer,
            share: share.clone(),
            firmware,
            pi_firmware,
            network: network_plan,
            runtime_dir: runtime.clone(),
            console_socket: PathBuf::from("/tmp/console.sock"),
            qmp_socket: PathBuf::from("/tmp/qmp.sock"),
            // The second QMP monitor, which only the console's event watcher reads (`§5.3`).
            events_socket: PathBuf::from("/tmp/qmp-events.sock"),
            // The screen's VNC socket, on a board that has a screen: inside the machine's own `/tmp`
            // like the console and QMP, so nothing on the host can reach it and no TCP port is opened
            // (`§6.2`). A Pi board gets **no** screen socket: its video is the firmware's framebuffer,
            // which QEMU's Pi machines do not model (`§13`).
            vnc_socket: profile.screen.then(|| PathBuf::from("/tmp/vnc.sock")),
            // The TPM emulator's socket, beside them for the same reason (`§3.7`).
            tpm_socket: definition.tpm.then(|| PathBuf::from("/tmp/swtpm.sock")),
        })?;
        // The TPM, when this machine has one (§3.7): the emulator is started **before QEMU** — QEMU
        // connects to its socket as a client, so it has to be listening first — and the state it writes
        // belongs to the machine: it lives beside the disk in the workspace, so a restart finds the
        // same TPM. The manager creates the directory; `swtpm` creates the TPM's own state files.
        let mut tpm = if definition.tpm {
            Some(self.spawn_tpm(&definition, workspace_path, &runtime, &capabilities)?)
        } else {
            None
        };

        // What QEMU inherits: the conduit, when this machine has one.
        let pass_fds: Vec<i32> = attachment.as_ref().map(|attached| vec![attached.fd]).unwrap_or_default();
        let child = match self.spawn_with(&plan, workspace_path, &runtime, &accel, &pass_fds, share.as_deref()) {
            Ok(child) => child,
            Err(err) => {
                // QEMU never started, so nothing will ever talk to the emulator: it goes down here
                // rather than being left holding the machine's TPM state.
                if let Some(mut emulator) = tpm.take() {
                    kill_machine_tree(&mut emulator);
                }
                return Err(err);
            }
        };
        // QEMU has the descriptor now: this process must not keep a second copy open, or the conduit
        // would outlive the machine.
        if let Some(attached) = attachment.take() {
            drop(attached.keepalive);
        }

        // The machine is running: record what it runs with. There is no phase to move on — what boots
        // is the disk first and the installation medium as the fallback (`§1.4`).
        definition.accel = Some(accel.clone());
        definition.network = Some(network_name.to_string());
        definition.notes = None;
        self.store(workspace_id).put(&definition)?;
        self.failures.lock().expect("the failure notes").remove(vm);
        // The harness's view of the sockets the machine created in its own /tmp.
        let link = ConsoleLink::new(runtime.join("tmp").join("console.sock"));
        // The operator's port mappings are ours to serve (`§4.3`).
        if let Some(engine) = self.network.engine(vm) {
            if !definition.ports.is_empty() {
                let mappings = definition
                    .ports
                    .iter()
                    .filter_map(|port| {
                        harness_vm_network::ports::PortMapping::parse(&port.host, port.to, &port.proto).ok()
                    })
                    .collect();
                if let Err(err) = engine.bind_ports(mappings) {
                    harness_log::warn("harness-qemu", format!("machine '{}': {err}", definition.name));
                }
            }
        }
        self.running.lock().expect("the running machines").insert(
            vm.to_string(),
            RunningVm {
                workspace: workspace_id.to_string(),
                workspace_path: workspace_path.to_path_buf(),
                child,
                link,
                tpm,
            },
        );

        // The machine's **events** are watched from here (`§5.3`): a guest `reboot` resets the guest
        // and leaves QEMU running, so the `RESET` event on the second QMP monitor is the only signal
        // that the console session ended. The thread owns that socket for the machine's life and ends
        // when QEMU does.
        self.watch_qmp_events(vm, runtime.join("tmp").join("qmp-events.sock"), session);

        // Wait for the machine to prove it is alive: a QEMU that exits immediately (a bad argv, a
        // locked disk) must be a failure with its own output, not a machine that "started".
        let deadline = Instant::now() + Duration::from_millis(wait_ms.unwrap_or(self.settings.start_timeout.as_millis() as u64));
        loop {
            let status = self.status_of(&definition, workspace_path);
            if status.state != "running" || Instant::now() >= deadline {
                if status.state == "running" {
                    harness_log::info(
                        "harness-qemu",
                        format!("machine '{}' ({vm}) is running with accel {accel}", definition.name),
                    );
                }
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Start the machine's TPM emulator (`§3.7`).
    ///
    /// `swtpm socket` is handed the machine's own state directory and a unix socket in the private
    /// `/tmp` QEMU will look at, and it is spawned in its own process group like QEMU so a stop can
    /// take the whole thing down. `--terminate` is the other half of that guarantee: the emulator exits
    /// the moment its connection goes away, so a QEMU that dies on its own cannot leave one behind.
    fn spawn_tpm(
        &self,
        definition: &VmDefinition,
        workspace_path: &Path,
        runtime: &Path,
        capabilities: &Capabilities,
    ) -> Result<Child, String> {
        let program = self.tpm_emulator(capabilities)?;
        platform::tpm_support_for(&definition.machine, &definition.arch)?;
        let state = definition.tpm_state_path(workspace_path);
        std::fs::create_dir_all(&state).map_err(|err| {
            format!("cannot create the machine's TPM state directory '{}': {err}", state.display())
        })?;
        let socket = runtime.join("tmp").join("swtpm.sock");
        let log_path = runtime.join("swtpm.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .map_err(|err| format!("cannot open the TPM emulator's log: {err}"))?;
        let log_err = log.try_clone().map_err(|err| format!("cannot open the TPM emulator's log: {err}"))?;
        let mut command = Command::new(&program);
        command
            .arg("socket")
            // A TPM **2.0**: what Windows 11 and every current guest asks for.
            .arg("--tpm2")
            .arg("--tpmstate")
            .arg(format!("dir={}", state.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", socket.display()))
            .arg("--terminate")
            .arg("--log")
            .arg(format!("file={},level=1", log_path.display()));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        command
            .current_dir(workspace_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        let child = command.spawn().map_err(|err| {
            format!(
                "cannot start the TPM emulator '{}': {err} (the log is {})",
                program.display(),
                log_path.display()
            )
        })?;
        // QEMU connects as a client, so the emulator has to be listening first: a bounded wait for the
        // socket, after which an emulator that refused to start is a failure with its own words.
        let deadline = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < deadline {
            if socket.exists() {
                return Ok(child);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut child = child;
        kill_machine_tree(&mut child);
        Err(format!(
            "the TPM emulator '{}' did not create its socket in time; the last output was: {}",
            program.display(),
            log_tail(&log_path)
        ))
    }

    /// Spawn the machine's process, under the sandbox in production.
    fn spawn_with(
        &self,
        plan: &LaunchPlan,
        workspace: &Path,
        runtime: &Path,
        accel: &str,
        pass_fds: &[i32],
        share: Option<&Path>,
    ) -> Result<Child, String> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(runtime.join("qemu.log"))
            .map_err(|err| format!("cannot open the machine's log: {err}"))?;
        let log_err = log.try_clone().map_err(|err| format!("cannot open the machine's log: {err}"))?;
        let args: Vec<&str> = plan.args.iter().map(String::as_str).collect();
        let mut command = match self.settings.launch {
            LaunchMode::Direct => {
                let mut command = Command::new(&plan.program);
                command.args(&args);
                command
            }
            LaunchMode::Sandboxed => {
                let policy = harness_sandbox::PathPolicy::new();
                let mut profile = harness_sandbox::exec::SandboxProfile::isolated();
                profile.tmp = Some(runtime.join("tmp"));
                profile.shm = Some(runtime.join("shm"));
                // **The media this machine boots from**, read-granted explicitly: the policy closes
                // every home (a workspace's commands have no business in one) and the image library
                // lives under the harness's own database, which is under a home on plenty of hosts.
                // The machine is the one process that has to read it, and this is the grant that says
                // exactly that — never the whole database, never a home.
                profile = profile.with_read_root(self.settings.media_root.clone());
                // **QEMU's own data directory**, when the binary has one: the BIOS image, the option
                // ROMs and the keymaps live in `<bindir>/../share/qemu`, which is where QEMU resolves its
                // data directory from (relative to its own executable, measured). In an installed
                // deployment that directory is inside the bundle — under a home the policy closes — so
                // without this grant the sandbox let the binary run and then QEMU died with its own
                // words, *"could not load PC BIOS 'bios-256k.bin'"* (measured), which names the file and
                // not the policy that hid it. The grant is that one directory, never the bundle around
                // it: `bin/` and `share/qemu/`, not `database/`.
                if let Some(data) = qemu_data_dir(Path::new(&plan.program)) {
                    profile = profile.with_read_root(data);
                }
                // A machine is not a command: the display guard exists to keep a shell off the
                // operator's screen, and QEMU never talks to the harness's X server.
                profile.guard_display = false;
                // Its one host device: `/dev/kvm`, when that is the accelerator.
                if accel == "kvm" {
                    profile = profile.with_device(harness_sandbox::exec::DeviceGrant::read_write(
                        Path::new(harness_sandbox::gpu::DEV_ROOT).join("kvm"),
                    ));
                }
                // The machine's network conduit: `exec` carries the fd; the flag makes the wrapper
                // verify it before QEMU starts.
                for fd in pass_fds {
                    profile = profile.with_pass_fd(*fd);
                }
                // A shared folder is the one directory outside the workspace QEMU may write (`§3.8`):
                // it already *reads* everything (the default policy grants `/` for reading, which is
                // how the media library and the disk are reachable), so the guest's writes are what
                // needs the grant — and it is this directory, never its parent.
                if let Some(share) = share {
                    profile = profile.with_write_root(share);
                }
                let (program, wrapper_args) =
                    harness_sandbox::exec::wrap_command_with(&profile, &policy, workspace, &plan.program, &args)?;
                let mut command = Command::new(program);
                command.args(wrapper_args);
                command
            }
        };
        // Its **own process group**: the wrapper we spawn forks a namespace init, which forks QEMU, so
        // killing the child alone orphans the machine (and its disk lock) — a stop that reported
        // success while QEMU kept running, found live. Killing the group is how the whole tree goes
        // down, the same rule the shell tools use for a command's descendants (`§3.5`).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        command
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        command.spawn().map_err(|err| {
            format!(
                "cannot start '{}': {err} (the machine's log is {})",
                plan.program,
                runtime.join("qemu.log").display()
            )
        })
    }

    /// Stop a machine: the guest's own shutdown, then a kill (`§3.5`).
    pub fn stop(&self, workspace_id: &str, vm: &str, timeout_ms: Option<u64>) -> Result<VmStatus, String> {
        let definition = self.store(workspace_id).get(vm)?;
        let workspace_path = self
            .running
            .lock()
            .expect("the running machines")
            .get(vm)
            .map(|entry| entry.workspace_path.clone());
        let runtime = runtime_dir(&self.settings.db_root, vm);
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(self.settings.stop_timeout.as_millis() as u64));

        {
            let mut running = self.running.lock().expect("the running machines");
            if let Some(entry) = running.get_mut(vm) {
                // Ask the guest to shut down (an ACPI-capable guest does the right thing); if it does
                // not, the process goes away anyway after the window.
                // QMP lives in the machine's own /tmp (`§3.4`), like its console.
                let quiet = qmp_powerdown(&runtime.join("tmp").join("qmp.sock"));
                let deadline = Instant::now() + timeout;
                loop {
                    match entry.child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                        _ => {
                            kill_machine_tree(&mut entry.child);
                            break;
                        }
                    }
                }
                if quiet {
                    harness_log::info("harness-qemu", format!("machine {vm} shut down through QMP"));
                }
                // The TPM emulator goes with the machine. `--terminate` has usually taken it down
                // already (its connection died with QEMU); this is the half that always happens.
                if let Some(mut emulator) = entry.tpm.take() {
                    kill_machine_tree(&mut emulator);
                }
                running.remove(vm);
            }
        }
        // The machine's network goes with it: the conduit closes, the leases stay (a restart is the
        // same address, `§4.2`) and the port mappings stop listening.
        self.network.detach(vm);
        self.console.reset(vm);
        // Its screen goes with it: an RFB connection would be talking to a socket that is gone.
        self.screen.forget(vm);
        let _ = std::fs::remove_dir_all(&runtime);
        self.failures.lock().expect("the failure notes").remove(vm);
        let workspace_path = workspace_path.unwrap_or_else(|| PathBuf::from("."));
        Ok(self.status_of(&definition, &workspace_path))
    }

    /// Stop every machine of a workspace (the switch going off, a delete, the harness exiting).
    pub fn stop_workspace(&self, workspace_id: &str) -> usize {
        let mine: Vec<String> = self
            .running
            .lock()
            .expect("the running machines")
            .iter()
            .filter(|(_, entry)| entry.workspace == workspace_id)
            .map(|(id, _)| id.clone())
            .collect();
        let mut stopped = 0;
        for vm in mine {
            if self.stop(workspace_id, &vm, None).is_ok() {
                stopped += 1;
            }
        }
        stopped
    }

    /// Stop **every** running machine, whichever workspace it belongs to.
    ///
    /// What the harness calls when it is shutting down: a machine outliving the harness holds the
    /// target disk (`--vm-shutdown leave` is the operator asking for exactly that, and it is the
    /// manager's `Drop` that honours it).
    pub fn stop_all(&self) -> usize {
        let all: Vec<(String, String)> = self
            .running
            .lock()
            .expect("the running machines")
            .iter()
            .map(|(id, entry)| (entry.workspace.clone(), id.clone()))
            .collect();
        let mut stopped = 0;
        for (workspace, vm) in all {
            if self.stop(&workspace, &vm, None).is_ok() {
                stopped += 1;
            }
        }
        stopped
    }

    /// Reset a machine: **stop, then start again** (`§1.2`).
    ///
    /// It is a power cycle, one of the three state operations beside start and stop: the guest reboots,
    /// and **nothing on its disk is touched** — not the installed system, not the TPM the guest sealed
    /// to, not its target disk's size. (An earlier version of this deleted the target disk and
    /// re-provisioned it, which read as "reset the machine" on the button and "lose everything" in
    /// effect; a machine that should start over is deleted and created again, or its disk replaced.)
    pub fn reset(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        vm: &str,
    ) -> Result<VmStatus, String> {
        // A machine that is already stopped is simply started: "reset" is about the guest's state, and
        // a stop that has nothing to do is not an error.
        let _ = self.stop(workspace_id, vm, None);
        self.start(workspace_id, workspace_path, vm, None)
    }

    /// Create (or replace) a machine's target disk (`§1.3`).
    pub fn disk_create(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        vm: &str,
        size_gb: u32,
        base_image_id: Option<&str>,
        force: bool,
    ) -> Result<VmStatus, String> {
        if size_gb == 0 {
            return Err("a target disk needs a size in GiB".to_string());
        }
        let mut definition = self.store(workspace_id).get(vm)?;
        let running = self.running.lock().expect("the running machines").contains_key(vm);
        if running && !force {
            return Err(format!(
                "'{}' is running: stop it before replacing its disk (or pass force)",
                definition.name
            ));
        }
        if running {
            let _ = self.stop(workspace_id, vm, None);
        }
        let base = match base_image_id {
            Some(id) => Some(self.library.verify(id)?),
            None => match &definition.image {
                Some(id) => Some(self.library.verify(id)?),
                None => None,
            },
        };
        if let Some(item) = &base {
            if item.spec.kind != MediaKind::Base {
                return Err(format!("'{}' is not a base disk", item.spec.id));
            }
        }
        let disk = definition.disk_path(workspace_path);
        if disk.exists() {
            std::fs::remove_file(&disk).map_err(|err| format!("cannot remove '{}': {err}", disk.display()))?;
        }
        definition.disk_gb = size_gb;
        match &base {
            Some(item) => {
                let backing = item.file_path().ok_or_else(|| format!("'{}' has no file", item.spec.id))?;
                self.disks.create_overlay(
                    &disk,
                    &backing,
                    item.spec.format.as_deref().unwrap_or("qcow2"),
                    size_gb,
                )?;
                definition.image = Some(item.spec.id.clone());
            }
            None => {
                self.disks.create_empty(&disk, size_gb)?;
                definition.image = None;
            }
        }
        self.store(workspace_id).put(&definition)?;
        Ok(self.status_of(&definition, workspace_path))
    }

    /// Remove a machine, optionally with its disk (`§6.3`).
    pub fn remove(
        &self,
        workspace_id: &str,
        workspace_path: &Path,
        vm: &str,
        delete_disk: bool,
    ) -> Result<(), String> {
        let _ = self.stop(workspace_id, vm, None);
        // The console goes with it, and the generation is kept: a machine created again under the same
        // id is a new session, and a reader that watched the old one is told (`§5.1`, `§5.2`).
        self.console.forget_machine(vm);
        self.powered_off.lock().expect("the guest's own shutdowns").remove(vm);
        // A machine that no longer exists should not hold an address: `forget` releases the lease.
        self.network.forget(vm);
        self.store(workspace_id).remove(vm)?;
        if delete_disk {
            let dir = vm_dir(workspace_path, vm);
            if dir.exists() {
                std::fs::remove_dir_all(&dir)
                    .map_err(|err| format!("cannot remove '{}': {err}", dir.display()))?;
            }
        }
        self.failures.lock().expect("the failure notes").remove(vm);
        Ok(())
    }

    /// Read a machine's console: its tty since this reader's last read (`§5`).
    pub fn console_read(
        &self,
        workspace_id: &str,
        vm: &str,
        session: &str,
        max_bytes: usize,
    ) -> Result<ConsoleSlice, String> {
        self.console_read_at(workspace_id, vm, session, None, max_bytes)
    }

    /// Read a machine's console from an **explicit position** (`§5`).
    ///
    /// This is what the operator's terminal does: it asks from `0` when it opens — which replays the
    /// retained scrollback, so a viewer that was closed (or a page that was reloaded) comes back to the
    /// output it missed rather than to an empty pane — and then from the cursor the read answered with.
    /// The agent's tool keeps `console_read`, whose cursor belongs to its session.
    pub fn console_read_at(
        &self,
        workspace_id: &str,
        vm: &str,
        session: &str,
        from: Option<u64>,
        max_bytes: usize,
    ) -> Result<ConsoleSlice, String> {
        self.store(workspace_id).get(vm)?;
        self.pump(vm)?;
        Ok(self.console.read_at(vm, session, from, max_bytes))
    }

    /// Read a machine's console in the mode the caller asked for (`specs/vm-console-specs.md` §6.1).
    pub fn console_view(
        &self,
        workspace_id: &str,
        vm: &str,
        session: &str,
        request: &ConsoleRequest,
    ) -> Result<ConsoleView, String> {
        self.store(workspace_id).get(vm)?;
        self.pump(vm)?;
        Ok(self.console.read_view(vm, session, request))
    }

    /// Write to a machine's console: what an installer's menu needs, and what an operator types.
    ///
    /// `enter` is how the line ends — **CR** for a shell (`ICRNL`), which is what makes a typed command
    /// run at all (`§1.3`) — and `keys` are named keys from the display tools' vocabulary (`ctrl+c`,
    /// `up`, `f1`), sent **before** the text (`§7.2`).
    pub fn console_write(
        &self,
        workspace_id: &str,
        vm: &str,
        text: &str,
        enter: Enter,
        keys: &[String],
    ) -> Result<usize, String> {
        self.store(workspace_id).get(vm)?;
        let mut bytes = Vec::new();
        for key in keys {
            bytes.extend(harness_vm_display::keys::tty_bytes(key)?);
        }
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(enter.bytes());
        self.write_bytes(vm, &bytes)
    }

    /// Type bytes straight into the guest's tty: what the operator's viewer sends, keystroke by
    /// keystroke, with nothing between them and the line.
    pub fn console_write_bytes(&self, workspace_id: &str, vm: &str, bytes: &[u8]) -> Result<usize, String> {
        self.store(workspace_id).get(vm)?;
        self.write_bytes(vm, bytes)
    }

    /// Write bytes to a machine's serial line.
    fn write_bytes(&self, vm: &str, bytes: &[u8]) -> Result<usize, String> {
        let mut running = self.running.lock().expect("the running machines");
        let entry = running
            .get_mut(vm)
            .ok_or_else(|| format!("the machine '{vm}' is not running: there is no console to write to"))?;
        entry.link.write(bytes)
    }

    /// Write, then wait for and read the answer: the common interaction as one call (`§6.2`).
    pub async fn console_send(
        &self,
        workspace_id: &str,
        vm: &str,
        session: &str,
        request: &ConsoleRequest,
        text: &str,
        enter: Enter,
        keys: &[String],
        policy: &ConsoleWait,
    ) -> Result<ConsoleAnswer, String> {
        let written = self.console_write(workspace_id, vm, text, enter, keys)?;
        let mut answer = self.console_wait(workspace_id, vm, session, request, policy).await?;
        answer.written = written;
        Ok(answer)
    }

    /// Wait for a machine's console to say something, then answer (`§6.1` `wait_ms`/`until`).
    ///
    /// Nothing pumps a machine's socket on its own, so this **pumps and re-renders between waits**: a
    /// machine nobody is watching costs nothing, and the reader that is waiting is the reader that
    /// reads. The wait itself is therefore a bounded poll (100 ms) unless another reader — the
    /// operator's pane, another session — pumps the same machine and wakes it sooner.
    ///
    /// `until` matches the **rendered** text, so a pattern with escapes interleaved (`# `, `login:`)
    /// works. A `raw` answer is everything that arrived **since the call began**, not the last chunk of
    /// it, which is what makes `until` mean anything on the byte stream.
    pub async fn console_wait(
        &self,
        workspace_id: &str,
        vm: &str,
        session: &str,
        request: &ConsoleRequest,
        policy: &ConsoleWait,
    ) -> Result<ConsoleAnswer, String> {
        let deadline = tokio::time::Instant::now() + policy.wait;
        // How much the guest has written, which is the one signal every mode shares: a redraw that
        // changes no text is still output, and "did anything arrive" must not depend on the mode.
        let start = self.console.bytes_seen(vm);
        let mut last_grew = start;
        let mut quiet_since = tokio::time::Instant::now();
        let mut text = String::new();
        let mut from = request.from;
        let mut view = self.console_view(workspace_id, vm, session, request)?;
        loop {
            if request.mode == ReadMode::Raw {
                if text.len() < request.max_bytes {
                    text.push_str(&view.text);
                } else {
                    // A wait must not grow an unbounded answer: the byte cap is the answer's cap too.
                    view.more = true;
                }
                from = Some(view.cursor);
                view.text.clone_from(&text);
            }
            let seen = self.console.bytes_seen(vm);
            if seen > last_grew {
                last_grew = seen;
                quiet_since = tokio::time::Instant::now();
            }
            let matched = policy.until.as_deref().map(|pattern| view.text.contains(pattern)).unwrap_or(false);
            let arrived = seen > start;
            // With no pattern the caller asked for "the output stopped", not "the first byte
            // arrived": a command's echo and its answer are one answer (`§6.2`).
            let settled = arrived && (policy.settle.is_zero() || quiet_since.elapsed() >= policy.settle);
            if matched || (policy.until.is_none() && settled) {
                return Ok(ConsoleAnswer { view, matched, timed_out: false, written: 0 });
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(ConsoleAnswer { view, matched: false, timed_out: true, written: 0 });
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.console.wait_appended(left.min(WAIT_POLL)).await;
            // A later read is a later read: the notes of the first chunk are not repeated, and a raw
            // read follows the position this loop has reached rather than the session's original one.
            let mut next = request.clone();
            next.notes = false;
            if request.mode == ReadMode::Raw {
                next.from = from;
            }
            view = self.console_view(workspace_id, vm, session, &next)?;
        }
    }

    /// Whether a machine's console socket exists (a guest that never writes to its serial line is
    /// legitimate, and the UI says so rather than looking broken).
    pub fn console_attached(&self, vm: &str) -> bool {
        self.running
            .lock()
            .expect("the running machines")
            .get(vm)
            .map(|entry| entry.link.exists())
            .unwrap_or(false)
    }

    /// Watch a machine's **QMP events** and act on the ones that end a console session (`§5.3`).
    ///
    /// QEMU resets the guest and keeps running, so a guest `reboot` leaves no other trace: the `RESET`
    /// event on the second QMP monitor is what clears the console and starts a new generation. That
    /// monitor belongs to this thread alone — QEMU's control chardev serves **one client at a time**,
    /// and the input path keeps its own connection — and the thread ends when QEMU does (the socket
    /// reports EOF), so a stop needs no join. `session` is the console generation this run owns: an
    /// event that arrives after a newer run started is ignored rather than clearing a console it does
    /// not own.
    #[cfg(unix)]
    fn watch_qmp_events(&self, vm: &str, socket: PathBuf, session: u64) {
        let console = self.console.clone();
        let failures = Arc::clone(&self.failures);
        let powered_off = Arc::clone(&self.powered_off);
        let machine = vm.to_string();
        let spawned = std::thread::Builder::new().name(format!("qmp-events-{machine}")).spawn(move || {
            use std::io::{BufRead as _, Write as _};
            let vm = machine;
            let Some(stream) = connect_events(&socket) else {
                harness_log::warn("harness-qemu", format!("machine {vm}: its events socket never appeared"));
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let Ok(mut writer) = stream.try_clone() else { return };
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            // The greeting, then the handshake. After that this monitor carries only events.
            if reader.read_line(&mut line).is_err()
                || writer.write_all(b"{\"execute\":\"qmp_capabilities\"}\n").is_err()
                || writer.flush().is_err()
            {
                return;
            }
            line.clear();
            let _ = reader.read_line(&mut line);
            line.clear();
            loop {
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    // A read timeout is not the end of anything, and `read_line` *appends*: a line split
                    // across two reads is completed by the next one rather than lost.
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Err(_) => break,
                }
                let event = qmp_event(&line);
                line.clear();
                let Some(event) = event else { continue };
                // A newer run owns this machine's console: this thread's events are history.
                if console.generation(&vm) != session {
                    break;
                }
                match event.as_str() {
                    "RESET" => {
                        console.reset(&vm);
                        harness_log::info(
                            "harness-qemu",
                            format!("machine {vm}: the guest reset, so its console is a new session"),
                        );
                    }
                    "SHUTDOWN" | "POWERDOWN" => {
                        harness_log::info("harness-qemu", format!("machine {vm}: the guest powered off ({event})"));
                        powered_off
                            .lock()
                            .expect("the guest's own shutdowns")
                            .insert(vm.clone(), format!("the guest powered off ({event})"));
                    }
                    "GUEST_PANICKED" => {
                        failures
                            .lock()
                            .expect("the failure notes")
                            .insert(vm.clone(), "the guest panicked (QMP GUEST_PANICKED)".to_string());
                    }
                    _ => {}
                }
            }
        });
        if let Err(err) = spawned {
            harness_log::warn("harness-qemu", format!("machine {vm}: cannot watch its events: {err}"));
        }
    }

    /// No console events off unix.
    #[cfg(not(unix))]
    fn watch_qmp_events(&self, _vm: &str, _socket: PathBuf, _session: u64) {}

    /// Connect (or reconnect) to a machine's console and move what the guest wrote into the hub.
    fn pump(&self, vm: &str) -> Result<(), String> {
        let mut running = self.running.lock().expect("the running machines");
        let Some(entry) = running.get_mut(vm) else {
            return Err(format!("the machine '{vm}' is not running: there is no console to read"));
        };
        let mut bytes = Vec::new();
        entry.link.read_available(&mut bytes)?;
        drop(running);
        if !bytes.is_empty() {
            self.console.append(vm, &bytes);
        }
        Ok(())
    }

    /// Which machines use a media item, across every workspace (`§6.3`'s confirmation names them).
    pub fn in_use_by(&self, media_id: &str) -> Vec<String> {
        let mut users = Vec::new();
        for (workspace_id, store) in self.stores() {
            let Ok(definitions) = store.list() else { continue };
            for definition in definitions {
                if definition.image.as_deref() == Some(media_id) || definition.installer.as_deref() == Some(media_id) {
                    users.push(format!("{} ({workspace_id})", definition.name));
                    continue;
                }
                if let Some(FirmwareRef { code, .. }) = &definition.firmware {
                    if code == media_id {
                        users.push(format!("{} ({workspace_id})", definition.name));
                    }
                }
            }
        }
        users
    }

    /// Every machine defined in the harness, with its workspace (`/api/vms` across workspaces, and
    /// the media library's "in use by").
    pub fn all_definitions(&self) -> Vec<(String, VmDefinition)> {
        let mut all = Vec::new();
        for (workspace_id, store) in self.stores() {
            for definition in store.list().unwrap_or_default() {
                all.push((workspace_id.clone(), definition));
            }
        }
        all
    }

    /// The store of one workspace.
    pub fn store(&self, workspace_id: &str) -> VmStore {
        VmStore::new(self.settings.db_root.join(format!("workspace_{workspace_id}")).join("vms.yml"))
    }

    /// Every workspace's store, found by the `workspace_*` directories the database keeps.
    fn stores(&self) -> Vec<(String, VmStore)> {
        let mut stores = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.settings.db_root) else { return stores };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix("workspace_") else { continue };
            // `<db>/workspace_<id>/vms.yml`: only directories that have one are worth listing.
            let file = entry.path().join("vms.yml");
            if file.is_file() {
                stores.push((id.to_string(), VmStore::new(file)));
            }
        }
        stores
    }
}

impl Drop for QemuManager {
    fn drop(&mut self) {
        // `--vm-shutdown leave` is the operator asking for machines that outlive the harness; anything
        // else takes its machines down with it (the display pair's lifetime rule).
        if self.settings.shutdown == ShutdownChoice::Leave {
            return;
        }
        let mut running = self.running.lock().expect("the running machines");
        for (_, entry) in running.iter_mut() {
            kill_machine_tree(&mut entry.child);
            if let Some(emulator) = entry.tpm.as_mut() {
                kill_machine_tree(emulator);
            }
        }
        running.clear();
    }
}

/// Take one machine's whole process tree down and reap it.
///
/// The manager's child is the sandbox wrapper; the wrapper forks a PID-namespace init, which forks
/// QEMU. Killing only the wrapper leaves the init and QEMU running — with the target disk locked, so
/// the next start fails with `Failed to get "write" lock`. Every machine is spawned in its own process
/// group (`process_group(0)` below), so the group kill reaches all three.
fn kill_machine_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // A negative pid means "the process group led by this pid". SIGKILL, because this is the
        // fallback after the guest had its graceful window.
        let pid = child.id() as libc::pid_t;
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The runtime directory of one machine: `<db>/runtime/vm/<short>`, where `<short>` is a stable
/// digest of the machine id.
///
/// The id itself (a 36-character uuid) used to name this directory, and that is a bug the moment a
/// database path is anything but short: the console and QMP sockets live inside it, and a unix socket
/// path is capped by `sun_path` (108 bytes **including** the terminator). A perfectly ordinary
/// `--database-dir` plus a uuid plus `/tmp/console.sock` overruns it, and the symptom is a machine
/// that runs while nobody can open its console. A digest gives back twenty bytes and keeps the name
/// stable across a restart, which is all this directory needs (the machine id is in the owner file
/// and the definition, not in the path).
pub fn runtime_dir(db_root: &Path, vm: &str) -> PathBuf {
    // The database path is resolved first: a relative `--database-dir`, or one written with `..`, must
    // not spend part of the socket budget on segments that mean nothing (`temp/a/../b`).
    let root = std::fs::canonicalize(db_root).unwrap_or_else(|_| db_root.to_path_buf());
    root.join("runtime").join("vm").join(short_name(vm))
}

/// The name of a machine's runtime directory: 48 bits of SHA-256 of its id, hex-encoded.
///
/// Short enough that the sockets inside it fit a unix path from any sane database path, wide enough
/// that two machines of one harness colliding is not a thing that happens.
fn short_name(vm: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(vm.as_bytes());
    hasher.finalize().iter().take(6).map(|byte| format!("{byte:02x}")).collect()
}

/// The longest unix socket path, in bytes: `sun_path` is 108 and the terminator takes one (`§3.4`).
const SUN_PATH_MAX: usize = 107;

/// Whether the machine's console and QMP sockets fit in a unix path, or the sentence that says why
/// not. A machine whose console cannot be opened is worse than one that refuses to start, so the
/// manager checks before it touches the disk.
fn socket_paths_fit(runtime: &Path) -> Result<(), String> {
    // Every unix socket the machine needs, named by its role so the sentence is about the machine and
    // not about a path: the console, the control channel, and — for a graphical machine — the screen.
    for (role, name) in [("console", "console.sock"), ("control", "qmp.sock"), ("screen", "vnc.sock")] {
        let path = runtime.join("tmp").join(name);
        if path.as_os_str().len() > SUN_PATH_MAX {
            return Err(format!(
                "the machine's {role} socket path is {} bytes ('{}'), and a unix socket path may be at \
                 most {SUN_PATH_MAX}: start the harness with a shorter --database-dir",
                path.as_os_str().len(),
                path.display()
            ));
        }
    }
    Ok(())
}

/// Whether this host offers KVM at all: `/dev/kvm` opened read-write, the same question
/// [`kvm_status`] answers for the feature report and the default accelerator. Public because the
/// answer is a host fact an embedder (and a test on a KVM host *or* in a container) must assert
/// against, rather than a constant.
pub fn kvm_available() -> bool {
    kvm_status().0
}

/// Whether KVM can run a guest of `arch` on **this** host.
///
/// KVM virtualizes the host's own CPU, so only the host's architecture (and 32-bit x86 on an x86_64
/// host) can be accelerated. Everything else — an aarch64 or riscv64 machine on an x86_64 host — has to
/// be emulated with `tcg`, however openable `/dev/kvm` is.
fn kvm_can_run(arch: &str) -> bool {
    let host = platform::normalize_arch(std::env::consts::ARCH);
    let guest = platform::normalize_arch(arch);
    guest == host || (host == "x86_64" && guest == "i386") || (host == "aarch64" && guest == "arm")
}

/// The sentence for a machine of the host's own architecture on a host without a usable KVM
/// (`specs/qemu-vms-specs.md` §0.2): *why* it will not be emulated for the operator, and the one flag
/// that says "emulate it anyway".
///
/// It is one function because two callers need the same words: the start's refusal, and the note the
/// dialog shows before anyone presses Start.
pub fn native_needs_kvm(arch: &str, kvm_reason: &str) -> String {
    // A caller with no reason to give (a head that reports KVM as usable, say) still gets a sentence
    // rather than a dangling clause.
    let kvm_reason = if kvm_reason.trim().is_empty() { "KVM is not usable on this host" } else { kvm_reason };
    format!(
        "this machine is for {}, the architecture this {} host's KVM accelerates, so it must run on KVM          — {}; make KVM usable (the `kvm` module and this user's access to /dev/kvm), or start the          harness with --vm-accel tcg to emulate it deliberately (far slower, and the guest cannot run          machines of its own)",
        platform::normalize_arch(arch),
        platform::normalize_arch(std::env::consts::ARCH),
        kvm_reason,
    )
}

/// Whether this host's KVM can give a guest the virtualization extensions (`vmx`/`svm`) it needs to
/// run machines of its own, and why not when it cannot (`specs/qemu-vms-specs.md` §0.2).
///
/// `-cpu host` is what puts the flags in the guest's CPUID; the hosting KVM module decides whether
/// they mean anything there, and its `nested` parameter is the switch. Read from the module's own
/// sysfs file — one per vendor, and a host has one of them loaded.
pub fn nested_status() -> (bool, String) {
    nested_status_from(Path::new("/sys/module"))
}

/// [`nested_status`] over an explicit `/sys/module` root, so the parse can be tested without the
/// host's own modules.
pub fn nested_status_from(module_root: &Path) -> (bool, String) {
    let mut seen = Vec::new();
    for module in ["kvm_intel", "kvm_amd"] {
        let parameter = module_root.join(module).join("parameters").join("nested");
        let Ok(value) = std::fs::read_to_string(&parameter) else {
            continue;
        };
        let value = value.trim().to_ascii_lowercase();
        seen.push(format!("{} = {}", parameter.display(), value));
        if matches!(value.as_str(), "1" | "y" | "yes" | "on") {
            return (true, String::new());
        }
    }
    if seen.is_empty() {
        return (
            false,
            "this host has no kvm_intel or kvm_amd module loaded, so a guest cannot run machines of its own".to_string(),
        );
    }
    (
        false,
        format!(
            "this host's KVM has nested virtualization off ({}), so a guest cannot run machines of its              own until it is enabled (nested=1 for kvm_intel or kvm_amd)",
            seen.join(", ")
        ),
    )
}

/// Whether `/dev/kvm` can be opened read-write, and why not when it cannot.
fn kvm_status() -> (bool, String) {
    let path = Path::new(harness_sandbox::gpu::DEV_ROOT).join("kvm");
    if !path.exists() {
        return (false, format!("{} does not exist on this host", path.display()));
    }
    match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
        Ok(_) => (true, String::new()),
        Err(err) => (false, format!("{} cannot be opened read-write ({err})", path.display())),
    }
}

/// Parse the internal subnet as CIDR (`10.177.0.0/16`).
///
/// The subnet is private space that never exists on a host interface, so a bad value is a boot-time
/// sentence rather than a network that half works.
pub fn parse_subnet(text: &str) -> Result<(std::net::Ipv4Addr, u8), String> {
    let trimmed = text.trim();
    let (address, prefix) = trimmed
        .split_once('/')
        .ok_or_else(|| format!("'{trimmed}' is not a subnet: write it as CIDR, e.g. 10.177.0.0/16"))?;
    let address: std::net::Ipv4Addr = address
        .trim()
        .parse()
        .map_err(|_| format!("'{address}' is not an IPv4 address"))?;
    let prefix: u8 = prefix
        .trim()
        .parse()
        .map_err(|_| format!("'{prefix}' is not a prefix length (0-32)"))?;
    if prefix > 32 {
        return Err(format!("a prefix of /{prefix} is not a subnet (0-32)"));
    }
    // The first address of the block is what the layout uses (`.1` is the gateway).
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix as u32) };
    Ok((std::net::Ipv4Addr::from(u32::from(address) & mask), prefix))
}

/// Parse the machines' internal **IPv6** subnet as CIDR (`fd10:177::/64`).
///
/// The same rule as [`parse_subnet`]: unique-local space that never exists on an interface, so a bad
/// value is a boot-time sentence rather than a network that half works.
pub fn parse_subnet6(text: &str) -> Result<(std::net::Ipv6Addr, u8), String> {
    let trimmed = text.trim();
    let (address, prefix) = trimmed
        .split_once('/')
        .ok_or_else(|| format!("'{trimmed}' is not a subnet: write it as CIDR, e.g. fd10:177::/64"))?;
    let address: std::net::Ipv6Addr = address
        .trim()
        .parse()
        .map_err(|_| format!("'{address}' is not an IPv6 address"))?;
    let prefix: u8 = prefix
        .trim()
        .parse()
        .map_err(|_| format!("'{prefix}' is not a prefix length (0-128)"))?;
    if prefix > 128 {
        return Err(format!("a prefix of /{prefix} is not a subnet (0-128)"));
    }
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix as u32) };
    Ok((std::net::Ipv6Addr::from(u128::from(address) & mask), prefix))
}

/// The netdev backends one QEMU binary lists (`qemu-system-<arch> -netdev help`).
///
/// This is how the manager knows whether a machine can have our socket conduit (`dgram`/`stream`)
/// without guessing from a version number: a build may have been configured without them (`§4.0`). An
/// empty answer is not an error — it means "no backends known", which sends the machine to the
/// user-mode fallback (§4.6).
fn netdev_backends(binary: &Path) -> Vec<String> {
    // A **bounded** wait: a real QEMU answers `-netdev help` and exits at once, and a binary that does
    // not (a wrapper, a broken build, a test stub) must not hang a machine's start. Anything that has
    // not answered in this window is treated as "no backends", which sends the machine to §4.6.
    let mut child = match Command::new(binary)
        .arg("-netdev")
        .arg("help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Vec::new(),
    };
    let deadline = Instant::now() + Duration::from_millis(750);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }
    let mut text = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        use std::io::Read as _;
        let _ = stdout.read_to_string(&mut text);
    }
    let text = text.as_str();
    // The output is a header line (`Available netdev backend types:`) and one name per line.
    let mut backends: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(':') && !line.contains(' '))
        .map(str::to_string)
        .collect();
    backends.sort();
    backends.dedup();
    backends
}

/// The QEMU the deployment runs its own data from: `<bindir>/../share/qemu`, QEMU's own relocation rule.
///
/// `None` for a system QEMU (whose data is under the policy's roots already) and for a directory that is
/// not there — a distribution build keeps its data in `/usr/share/qemu`, which is granted anyway.
fn qemu_data_dir(program: &Path) -> Option<PathBuf> {
    let data = std::fs::canonicalize(program.parent()?.join("../share/qemu")).ok()?;
    data.is_dir().then_some(data)
}

/// Find a QEMU binary: the operator's directory first, then `PATH`.
fn find_binary(binary: &str, qemu_dir: Option<&Path>, path_lookup: bool) -> Option<PathBuf> {
    if let Some(dir) = qemu_dir {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if !path_lookup {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

/// The `qemu-img` this deployment runs: the configured path, or the same lookup the QEMU binaries get.
///
/// A setting that names a **path** (an operator's `disk_tool`, a test's stub) is returned unchanged —
/// it is an answer, not a name. A bare name (`qemu-img`, the default) is looked for in `--qemu-dir`
/// first and then on `PATH`, so a bundle's own tool is the one that writes its disks.
fn resolve_disk_tool(settings: &QemuSettings) -> PathBuf {
    let configured = &settings.disk_tool;
    if configured.is_absolute() || configured.components().count() > 1 {
        return configured.clone();
    }
    let Some(name) = configured.to_str() else {
        return configured.clone();
    };
    find_binary(name, settings.qemu_dir.as_deref(), settings.path_lookup).unwrap_or_else(|| configured.clone())
}

/// The disk file's size on the host (sparse, so this is what a guest has really written).
fn disk_bytes(definition: &VmDefinition, workspace_path: &Path) -> u64 {
    std::fs::metadata(definition.disk_path(workspace_path)).map(|meta| meta.len()).unwrap_or(0)
}

/// The last few lines QEMU printed, for a failure the operator has to read.
fn log_tail(log: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(log) else { return "nothing".to_string() };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "nothing".to_string();
    }
    let tail: Vec<&str> = trimmed.lines().rev().take(3).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join(" / ")
}

/// Create the runtime directory from scratch (a crash's leftovers are swept).
fn reset_dir(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|err| format!("cannot clear '{}': {err}", dir.display()))?;
    }
    std::fs::create_dir_all(dir).map_err(|err| format!("cannot create '{}': {err}", dir.display()))
}

/// Connect to a machine's **events** monitor, waiting for QEMU to create the socket (`§5.3`).
///
/// `None` when it never appears: the machine failed to start, and the start path is already reporting
/// that with its own output.
#[cfg(unix)]
fn connect_events(socket: &Path) -> Option<std::os::unix::net::UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(socket) {
            return Some(stream);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Which event a QMP line is, if it is one (a reply to a command is not).
#[cfg(unix)]
fn qmp_event(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    Some(value.get("event")?.as_str()?.to_string())
}

/// No events channel off unix.
#[cfg(not(unix))]
fn connect_events(_socket: &Path) -> Option<()> {
    None
}

/// Ask a guest to shut down through QMP. `false` when there is no QMP socket to ask (the caller then
/// kills the process after its window).
#[cfg(unix)]
fn qmp_powerdown(socket: &Path) -> bool {
    use std::io::{Read as _, Write as _};
    if !socket.exists() {
        return false;
    }
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let mut buffer = [0u8; 1024];
    // The greeting, then the handshake, then the request. A guest that cannot do ACPI ignores the
    // powerdown and the stop window expires — which is why the kill is there.
    let _ = stream.read(&mut buffer);
    if stream.write_all(b"{\"execute\":\"qmp_capabilities\"}\n").is_err() {
        return false;
    }
    let _ = stream.read(&mut buffer);
    stream.write_all(b"{\"execute\":\"system_powerdown\"}\n").is_ok()
}

/// Inject input through QEMU's **QMP**, not through its VNC server (`§3.8`).
///
/// *"A serial keyboard attached to the VM independently from VNC"*: the harness keeps the picture on RFB
/// and takes the *keys* off it. `input-send-event` is QEMU's own input API — the same one a monitor's
/// `sendkey` uses — so a keystroke is delivered on the machine's control channel, where nothing in the
/// RFB relay can lose it, and it lands on the emulated keyboard a bootloader reads.
///
/// Blocking by design (one connect, two lines, one command), because the caller is a small drain task
/// that owns the machine's socket and nothing else.
#[cfg(unix)]
pub fn inject(socket: &Path, events: &[(&str, bool)]) -> Result<(), String> {
    use std::io::{BufRead as _, BufReader, Write as _};
    if !socket.exists() {
        return Err(format!(
            "the machine's control socket is not there ({}): QMP is how input is injected",
            socket.display()
        ));
    }
    let stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|err| format!("cannot reach the machine's control socket: {err}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut writer = stream.try_clone().map_err(|err| format!("cannot write to QMP: {err}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|err| format!("QMP did not greet: {err}"))?;
    writer
        .write_all(b"{\"execute\":\"qmp_capabilities\"}\n")
        .and_then(|()| writer.flush())
        .map_err(|err| format!("cannot speak to QMP: {err}"))?;
    line.clear();
    reader.read_line(&mut line).map_err(|err| format!("QMP did not answer: {err}"))?;

    let events: Vec<serde_json::Value> = events
        .iter()
        .map(|(name, down)| {
            serde_json::json!({
                "type": "key",
                "data": { "down": *down, "key": { "type": "qcode", "data": name } }
            })
        })
        .collect();
    let command = serde_json::json!({ "execute": "input-send-event", "arguments": { "events": events } });
    writer
        .write_all(command.to_string().as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|err| format!("cannot inject input: {err}"))?;
    // QEMU broadcasts its events to every monitor, so an event can sit between the command and its
    // reply (`RTC_CHANGE`, `RESET`, `STOP`…). An event is **not** the reply: read until a `return` or
    // an `error`, or a refusal behind an event is taken for a keystroke that landed.
    for _ in 0..16 {
        line.clear();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            return Err("QMP closed the connection before answering the input".to_string());
        }
        if line.contains("\"error\"") {
            return Err(format!("QEMU refused the input: {}", line.trim()));
        }
        if line.contains("\"return\"") {
            return Ok(());
        }
    }
    Err("QMP answered the input with neither a result nor an error".to_string())
}

/// No QMP off unix.
#[cfg(not(unix))]
pub fn inject(_socket: &Path, _events: &[(&str, bool)]) -> Result<(), String> {
    Err("input injection needs QMP, which this build has no unix socket for".to_string())
}

/// No QMP off unix.
#[cfg(not(unix))]
fn qmp_powerdown(_socket: &Path) -> bool {
    false
}

/// The platform list, re-exported for a caller that wants to offer a picker.
pub fn platforms() -> &'static [Platform] {
    platform::ALL
}

/// A machine's definition, checked against the store (used by the API to map an id to a workspace).
pub fn definition_of(manager: &QemuManager, workspace_id: &str, vm: &str) -> Result<VmDefinition, String> {
    manager.store(workspace_id).get(vm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::{MediaFile, MediaSpec};

    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        // Under the **system** temporary directory, not `temp/qm` under the checkout, and that is a fix
        // rather than a preference: a machine's console is a unix socket, a unix socket path is capped at
        // 107 bytes, and this checkout's own path plus `temp/qm/<test-name>-<pid>-<n>/db/runtime/vm/<id>/`
        // came to 108 with a seven-digit pid — so the test failed on the machine's own refusal
        // (*"the machine's console socket path is 108 bytes … start the harness with a shorter
        // --database-dir"*) depending on how large the pid happened to be. `/tmp` is short, and a test's
        // scratch only has to outlive the test (the rule about `temp/` is about work that must survive a
        // *command*, which this does not).
        let dir = std::env::temp_dir().join("qm").join(format!("{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    /// A stub `qemu-img` that records its argv and creates the file.
    fn stub_disk_tool(root: &Path) -> PathBuf {
        let path = root.join("qemu-img");
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {argv}\nif [ \"$1\" = create ]; then last=; second=; for a in \"$@\"; do second=\"$last\"; last=\"$a\"; done; : > \"$second\"; fi\n",
                argv = root.join("qemu-img.argv").display()
            ),).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        path
    }

    /// A stub QEMU that stays alive until it is killed, so a start/stop test needs no QEMU.
    ///
    /// Every stub helper returns the **directory** it wrote the binary into, because that is what
    /// `QemuSettings::qemu_dir` means (`find_binary` joins the binary's name to it). Handing over the
    /// *file* made every lookup miss and silently ran the host's own QEMU instead — the tests are
    /// supposed to need no QEMU at all (and their argv assertions read the stub's log).
    fn stub_qemu(root: &Path, arch: &str) -> PathBuf {
        stub_qemu_listing(root, arch, &[])
    }

    /// A stub QEMU that forks a **grandchild**, which is what the real launch looks like: the manager's
    /// child is the sandbox wrapper, the wrapper forks a namespace init, and the init forks QEMU. Killing
    /// only the manager's child orphans the rest — the bug this pins.
    fn stub_qemu_with_a_grandchild(root: &Path, arch: &str) -> PathBuf {
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(platform::platform_for(arch).unwrap().binary);
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, format!(
                "#!/bin/sh\nif [ \"$1\" = -netdev ] && [ \"$2\" = help ]; then printf '%s\\n' 'Available netdev backend types:' dgram; exit 0; fi\nsleep 300 &\necho $! > \"{pid}\"\nwhile :; do sleep 1; done\n",
                pid = root.join("grandchild.pid").display(),
            ),).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        dir
    }

    #[test]
    fn a_shared_folder_is_a_folder_inside_the_workspace() {
        // §3.8, as the operator defined it: **no parameter**, the folder is inside the machine's
        // workspace and named relative to it, it need not exist yet (it is created when the machine
        // starts), and an **empty string means no share**. The workspace is the boundary, so a share
        // can never hand a guest anything the agent's own workspace did not already hold.
        let root = scratch("share-workspace");
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("project-x")).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let mut settings = QemuSettings::new(root.join("db"));
        settings.path_lookup = false;
        let manager = QemuManager::with_settings(settings);

        // A folder inside the workspace: with or without `./`, normalized, and not necessarily there.
        assert_eq!(manager.resolve_share(&workspace, "project-x").unwrap(), "project-x");
        assert_eq!(manager.resolve_share(&workspace, "./project-x").unwrap(), "project-x");
        assert_eq!(manager.resolve_share(&workspace, "shared/data").unwrap(), "shared/data");
        assert_eq!(manager.resolve_share(&workspace, " not-yet ").unwrap(), "not-yet");
        assert!(!workspace.join("not-yet").exists(), "defining a share creates nothing yet");

        // Absolute paths are refused by name — nothing outside the workspace can be shared…
        let refused = manager.resolve_share(&workspace, "/srv/shares").unwrap_err();
        assert!(refused.contains("inside the machine's workspace"), "{refused}");
        // …and neither can a path that climbs out or leads out through a link inside the workspace.
        assert!(manager.resolve_share(&workspace, "../outside").unwrap_err().contains("climbs out"));
        assert!(manager.resolve_share(&workspace, "project-x/../../outside").unwrap_err().contains("climbs out"));
        let escape = workspace.join("escape");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        assert!(
            manager.resolve_share(&workspace, "escape").unwrap_err().contains("outside the workspace"),
            "a symlink out of the workspace is not a folder inside it"
        );

        // An empty string is not a share, and not an error either.
        let empty = QemuManager::with_settings(QemuSettings::new(root.join("db")));
        assert!(empty.resolve_share(&workspace, "   ").is_err(), "a share needs a name");
    }

    /// The same manager, over the grandchild stub.
    fn manager_with_a_grandchild(root: &Path, arch: &str) -> QemuManager {
        let bin = stub_qemu_with_a_grandchild(root, arch);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.disk_tool = stub_disk_tool(root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        QemuManager::with_settings(settings)
    }

    /// A stub QEMU that also answers `-netdev help` with `backends` (and records its argv, so the
    /// command line the manager built can be read back).
    fn stub_qemu_listing(root: &Path, arch: &str, backends: &[&str]) -> PathBuf {
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let name = platform::platform_for(arch).unwrap().binary;
        let path = dir.join(name);
        let listing = if backends.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = backends.iter().map(|backend| format!("'{backend}'")).collect();
            format!(
                "  if [ \"$1\" = -netdev ] && [ \"$2\" = help ]; then printf '%s\\n' 'Available netdev backend types:' {}; exit 0; fi\n",
                names.join(" ")
            )
        };
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{argv}\"\n{listing}echo \"stub qemu $*\"\nwhile :; do sleep 1; done\n",
                argv = root.join("bin/qemu.argv").display(),
            ),).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        dir
    }

    /// Add one small base image to the manager's library (the bytes are a fixture: the stub tool is
    /// what creates a disk, so nothing here needs a real qcow2).
    /// A library installation image, for the machines that fall back on one (`§1.4`).
    fn add_installer(manager: &QemuManager, root: &Path) {
        let source = root.join("netinst.iso");
        std::fs::write(&source, b"fixture netinst").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-netinst".to_string(),
                    name: "Fixture netinst".to_string(),
                    kind: MediaKind::Installer,
                    arch: Some("x86_64".to_string()),
                    machine: Some("q35".to_string()),
                    format: Some("iso".to_string()),
                    file: None,
                    virtual_size: None,
                    boot: Some("cdrom".to_string()),
                    firmware: None,
                    defaults: None,
                    sha256: None,
                    sha256_vars: None,
                    notes: None,
                },
                &[MediaFile { role: "file", path: &source }],
            )
            .expect("the installer is added");
    }

    /// The four bytes every qcow2 file starts with: the library reads a file's format from its own
    /// magic now, so a fixture that is not a qcow2 would be recorded (correctly) as `raw`.
    fn qcow2_bytes() -> Vec<u8> {
        let mut bytes = b"QFI\xfb".to_vec();
        bytes.extend_from_slice(&[0u8; 100]);
        bytes
    }

    fn add_base_image(manager: &QemuManager, root: &Path) {
        let source = root.join("base.qcow2");
        std::fs::write(&source, qcow2_bytes()).unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-base".to_string(),
                    name: "Fixture base".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: Some("q35".to_string()),
                    format: Some("qcow2".to_string()),
                    file: None,
                    virtual_size: Some("8G".to_string()),
                    boot: None,
                    firmware: None,
                    defaults: Some(crate::images::MediaDefaults {
                        memory_mb: Some(2048),
                        cpus: Some(2),
                        disk_gb: Some(20),
                    }),
                    sha256: None,
                    sha256_vars: None,
                    notes: None,
                },
                &[MediaFile { role: "file", path: &source }],
            )
            .expect("the fixture base is added");
    }

    /// A stub `swtpm` (`§3.7`): it records its argv, creates the control socket the manager waits for,
    /// and stays alive like the emulator does — writing its own pid so a test can see it die.
    fn stub_swtpm(root: &Path) -> PathBuf {
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("swtpm");
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{argv}\"\necho $$ > \"{pid}\"\nsocket=; state=\nfor a in \"$@\"; do\n  case \"$a\" in *path=*) socket=\"${{a##*path=}}\" ;; esac\n  case \"$a\" in dir=*) state=\"${{a#dir=}}\" ;; esac\ndone\n[ -n \"$socket\" ] && : > \"$socket\"\n[ -n \"$state\" ] && : > \"$state/tpm2-00.permall\"\nwhile :; do sleep 1; done\n",
                argv = root.join("bin/swtpm.argv").display(),
                pid = root.join("bin/swtpm.pid").display(),
            ),).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        dir
    }

    /// A manager with both host programs stubbed, so a TPM machine starts with no QEMU and no `swtpm`.
    fn manager_with_tpm(root: &Path, arch: &str) -> QemuManager {
        stub_swtpm(root);
        let bin = stub_qemu_listing(root, arch, &["dgram"]);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.disk_tool = stub_disk_tool(root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        QemuManager::with_settings(settings)
    }

    /// A manager that looks **only** in its own directory: `PATH` is off, so "this host has no swtpm"
    /// is a fact of the test rather than of the machine the tests happen to run on.
    fn manager_without_an_emulator(root: &Path) -> QemuManager {
        let bin = stub_qemu_listing(root, "x86_64", &["dgram"]);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.path_lookup = false;
        settings.disk_tool = stub_disk_tool(root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        QemuManager::with_settings(settings)
    }

    fn manager(root: &Path, arch: &str) -> QemuManager {
        // Every machine's network is the harness's conduit, so a stub QEMU that does not list the
        // backend cannot start anything: the helper's stub lists `dgram`.
        let bin = stub_qemu_listing(root, arch, &["dgram"]);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.disk_tool = stub_disk_tool(root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        QemuManager::with_settings(settings)
    }

    #[test]
    fn a_machine_is_created_from_a_base_image_with_an_overlay_disk() {
        let root = scratch("create");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("debian".to_string()),
                    image_id: Some("fixture-base".to_string()),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(status.state, "stopped");
        assert_eq!(status.memory_mb, 2048, "the image's defaults are used");
        assert_eq!(status.cpus, 2);
        assert_eq!(status.disk_gb, 20);

        // The disk is an overlay of the library file, inside the workspace, and the library file is
        // untouched (the stub records the command line).
        let recorded = std::fs::read_to_string(root.join("qemu-img.argv")).unwrap();
        assert!(recorded.contains("-F qcow2 -b"), "{recorded}");
        assert!(recorded.contains("fixture-base"), "the backing file is the library item: {recorded}");
        assert!(workspace.join(".harness/vms").join(&status.id).join("disk.qcow2").is_file());
        assert!(
            manager.library().root().join("fixture-base/image.yml").is_file(),
            "and the library item is still there, beside the workspace",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_base_image_that_is_raw_gets_an_overlay_of_a_raw_backing() {
        // The operator's report: *"I was testing temp/os-images/…-raspios-trixie-arm64.img"* and QEMU
        // answered `Could not open backing file: Image is not in qcow2 format`. A raw `.img` had been
        // recorded as `qcow2` (the form's default) and copied as it was, so the overlay was created with
        // `-F qcow2` and could never be opened. The format now comes from the **file**, so a raw image
        // is overlaid as raw — and an item that was already imported wrong works too, which is the
        // half that a fix to the import alone would have missed.
        let root = scratch("rawbase");
        let manager = manager(&root, "x86_64");
        let source = root.join("raspios.img");
        std::fs::write(&source, vec![0u8; 4096]).unwrap(); // a raw image has no magic at all
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "raspios".to_string(),
                    name: "Raspberry Pi OS".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("aarch64".to_string()),
                    machine: Some("raspi4b".to_string()),
                    // The declaration the form sends, which the file contradicts.
                    format: Some("qcow2".to_string()),
                    file: None,
                    virtual_size: None,
                    boot: None,
                    firmware: None,
                    defaults: None,
                    sha256: None,
                    sha256_vars: None,
                    notes: None,
                },
                &[MediaFile { role: "file", path: &source }],
            )
            .expect("the raw image is added");
        // What the library recorded is the file's own answer, not the declaration's.
        assert_eq!(manager.library().get("raspios").unwrap().spec.format.as_deref(), Some("raw"));

        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("pi".to_string()), image_id: Some("raspios".to_string()), ..Default::default() },
            )
            .expect("the machine is created");
        let recorded = std::fs::read_to_string(root.join("qemu-img.argv")).unwrap();
        assert!(recorded.contains("-F raw -b"), "a raw backing is overlaid as raw: {recorded}");
        assert!(!recorded.contains("-F qcow2"), "{recorded}");

        // …and an item the library already mis-recorded — imported before the format was detected —
        // is *still* overlaid from what the file is, because the manager asks the file. This one is
        // written by hand, exactly as the old import left it: a raw file, a `qcow2` field, and the
        // hash that matches the bytes (so the check that refuses a *changed* file is satisfied).
        let old_dir = manager.library().root().join("oldpi");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("oldpi.img"), vec![0u8; 4096]).unwrap();
        let hash = crate::images::sha256_file(&old_dir.join("oldpi.img")).unwrap();
        std::fs::write(
            old_dir.join("image.yml"),
            format!("id: oldpi\nname: Old Pi\nkind: base\narch: aarch64\nmachine: raspi4b\nformat: qcow2\nfile: oldpi.img\nsha256: {hash}\n"),
        )
        .unwrap();
        let workspace2 = root.join("ws2");
        std::fs::create_dir_all(&workspace2).unwrap();
        manager
            .create(
                "ws-2",
                &workspace2,
                CreateRequest { name: Some("pi2".to_string()), image_id: Some("oldpi".to_string()), ..Default::default() },
            )
            .expect("the machine is created");
        let recorded = std::fs::read_to_string(root.join("qemu-img.argv")).unwrap();
        assert!(recorded.contains("-F raw -b"), "the file decides, not the recorded field: {recorded}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installation_image_gets_an_empty_target_and_keeps_its_medium() {
        // §1.4's flow, from the definition's side: the target disk is empty, the installer is named,
        // the phase is pending, and the boot order boots the CD-ROM once.
        let root = scratch("install");
        let manager = manager(&root, "x86_64");
        let iso = root.join("netinst.iso");
        std::fs::write(&iso, b"fixture iso").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-netinst".to_string(),
                    name: "Fixture netinst".to_string(),
                    kind: MediaKind::Installer,
                    arch: Some("x86_64".to_string()),
                    machine: Some("q35".to_string()),
                    format: Some("iso".to_string()),
                    file: None,
                    virtual_size: None,
                    boot: Some("cdrom".to_string()),
                    firmware: None,
                    defaults: None,
                    sha256: None,
                    sha256_vars: None,
                    notes: None,
                },
                &[MediaFile { role: "file", path: &iso }],
            )
            .expect("the installer is added");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("netinst".to_string()),
                    installer_id: Some("fixture-netinst".to_string()),
                    disk_gb: Some(12),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(status.installer.as_deref(), Some("fixture-netinst"));
        let definition = manager.store("ws-1").get(&status.id).unwrap();
        assert!(definition.attaches_installer(), "the installation medium stays attached (§1.4)");
        assert_eq!(status.image, None, "there is no base image: the installer fills a blank disk");
        assert_eq!(status.disk_gb, 12);

        // The disk command has no backing file (an empty disk).
        let recorded = std::fs::read_to_string(root.join("qemu-img.argv")).unwrap();
        assert!(recorded.contains("create -f qcow2"), "{recorded}");
        assert!(!recorded.contains("-b "), "an install target is a blank disk: {recorded}");

        // There is no phase to move, and nothing to mark installed: what the machine boots is the disk
        // first and this medium as the fallback, every start, for as long as it lives.
        let written = std::fs::read_to_string(root.join("db/workspace_ws-1/vms.yml")).unwrap_or_default();
        assert!(!written.contains("install:"), "a new definition carries no phase: {written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_installs_from_a_medium_in_its_own_workspace() {
        // §1.4, and the operator's ask: a recipe names the medium, and the machine may name a file in
        // its **own workspace** instead — the autoinstall ISO an agent generated, or a medium it
        // downloaded from a source no recipe knows. The workspace file wins over the library item the
        // recipe names, and clearing it falls back on that item, so the override is never a one-way
        // door; the file must be there when the machine **starts**, not when it is defined.
        let root = scratch("iso");
        let manager = manager(&root, "x86_64");
        add_installer(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("isos")).unwrap();

        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("custom".to_string()),
                    installer_id: Some("fixture-netinst".to_string()),
                    installer_path: Some("isos/autoinstall.iso".to_string()),
                    disk_gb: Some(4),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(status.installer.as_deref(), Some("fixture-netinst"), "the recipe's medium is recorded");
        assert_eq!(status.installer_path.as_deref(), Some("isos/autoinstall.iso"), "and so is the override");

        // **Defined before the image exists is fine; started is not.** The sentence names the path and
        // what to do about it.
        let reason = manager.start("ws-1", &workspace, &status.id, Some(200)).expect_err("no image, no start");
        assert!(reason.contains("isos/autoinstall.iso"), "{reason}");
        assert!(reason.contains("workspace"), "{reason}");

        // With the file there it is attached as read-only optical media, in place of the library item,
        // and the boot order falls back to it exactly as it does for one.
        let iso = workspace.join("isos/autoinstall.iso");
        std::fs::write(&iso, b"fixture autoinstall iso").unwrap();
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        let argv = std::fs::read_to_string(root.join("bin/qemu.argv")).unwrap_or_default();
        assert!(
            argv.contains(&format!("file={},media=cdrom,readonly=on,format=raw", iso.display())),
            "the workspace file is the medium: {argv}"
        );
        assert!(!argv.contains("netinst.iso"), "and the library item is not attached as well: {argv}");
        assert!(argv.contains("-boot order=cd"), "the disk first, this medium as the fallback: {argv}");
        manager.stop("ws-1", &status.id, Some(500)).expect("it stops");

        // Clearing it falls back on the medium the recipe named — the reason both are recorded.
        manager.set_installer_path("ws-1", &workspace, &status.id, None).expect("the path is cleared");
        assert_eq!(manager.store("ws-1").get(&status.id).unwrap().installer_path, None);
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("it starts again");
        let argv = std::fs::read_to_string(root.join("bin/qemu.argv")).unwrap_or_default();
        assert!(argv.contains("netinst.iso"), "the library item is attached again: {argv}");
        manager.stop("ws-1", &status.id, Some(500)).expect("it stops");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_workspace_installation_image_cannot_leave_the_workspace() {
        // The boundary is the shared folder's, in its own words: relative, inside the workspace, no
        // `..`, no symlink out — and, unlike a folder, the name has to say what QEMU is being handed.
        let root = scratch("isorules");
        let manager = manager(&root, "x86_64");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("elsewhere.iso"), b"not yours").unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("link")).unwrap();

        for (path, fragment) in [
            ("/etc/passwd.iso", "absolute path"),
            ("../outside/elsewhere.iso", "climbs out"),
            ("link/elsewhere.iso", "leads outside"),
            ("isos/notes.txt", "not installation media"),
            ("isos/medium", "not installation media"),
        ] {
            let reason = manager.resolve_installer_path(&workspace, path).expect_err(path);
            assert!(reason.contains(fragment), "{path}: {reason}");
        }
        // A name inside the workspace is kept as written, normalized, and needs no file yet.
        assert_eq!(manager.resolve_installer_path(&workspace, "isos/./my.iso").unwrap(), "isos/my.iso");
        assert_eq!(manager.resolve_installer_path(&workspace, "deep/dir/auto.qcow2").unwrap(), "deep/dir/auto.qcow2");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reset_power_cycles_the_machine_and_keeps_its_disk() {
        // Reset is one of the three state operations (start, stop, reset), so it must not touch what the
        // machine *is*: an earlier version deleted the target disk and re-provisioned it, which quietly
        // threw an installation away (`§1.2`).
        let root = scratch("reset");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("debian".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        let disk = status.id.clone();
        manager.start("ws-1", &workspace, &disk, Some(500)).expect("the machine starts");
        let disk_path = workspace.join(".harness").join("vms").join(&disk).join("disk.qcow2");
        let before = std::fs::read(&disk_path).expect("the target disk exists");
        let tpm_state = workspace.join(".harness").join("vms").join(&disk).join("tpm");
        std::fs::create_dir_all(&tpm_state).unwrap();
        std::fs::write(tpm_state.join("state"), b"sealed").unwrap();

        let reset = manager.reset("ws-1", &workspace, &disk).expect("the machine resets");
        assert_eq!(reset.state, "running", "a reset leaves the machine running again");
        assert_eq!(std::fs::read(&disk_path).expect("the disk is still there"), before, "byte for byte");
        assert!(
            tpm_state.join("state").exists(),
            "the TPM the guest sealed to survives a reboot — that is what a TPM is for"
        );

        // A stopped machine resets the same way: the stop has nothing to do, and it starts.
        manager.stop("ws-1", &disk, Some(500)).expect("the machine stops");
        let reset = manager.reset("ws-1", &workspace, &disk).expect("a stopped machine resets too");
        assert_eq!(reset.state, "running");
        assert!(std::fs::read(&disk_path).is_ok(), "and its disk is untouched as well");
        let _ = manager.stop("ws-1", &disk, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_starts_stops_and_is_observed_rather_than_assumed() {
        // With a stub QEMU (this host has none), the lifecycle is the real one: a process, a status
        // that reads it, a stop that takes it away, and a console that has nothing to say.
        let root = scratch("lifecycle");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("debian".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();

        let started = match manager.start("ws-1", &workspace, &status.id, Some(500)) {
            Ok(started) => started,
            // A machine of the host's own architecture is **not** silently emulated (`§0.2`): on a host
            // without a usable KVM the start refuses with the sentence naming the flag that asks for
            // emulation. This host has KVM, so the branch is what a KVM-less host (CI) exercises.
            Err(reason) if !kvm_available() => {
                assert!(reason.contains("--vm-accel tcg"), "{reason}");
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
            Err(reason) => panic!("the machine did not start: {reason}"),
        };
        assert_eq!(started.state, "running", "{started:?}");
        assert_eq!(started.accel.as_deref(), Some("kvm"), "a native machine is accelerated, always");
        assert_eq!(started.network.as_deref(), Some("socket"), "the harness's conduit, always");
        assert!(started.ip.as_deref().unwrap_or_default().starts_with("10.177."), "and a leased address");

        // The console is a tty: a guest that wrote nothing gives nothing, and it is not an error.
        let slice = manager.console_read("ws-1", &status.id, "session-a", 4096).expect("a read");
        assert_eq!(slice.data, "");
        assert!(!manager.console_attached(&status.id), "the stub never created a console socket");

        // Its status is observed from the process, and the list agrees — including the network facts,
        // which come from the network engine and not from the definition (`ip6` is the machine's own
        // link-local, known as soon as it is running; the leased `ip` needs a guest to ask).
        let listed = manager.list("ws-1", &workspace).unwrap();
        let detail = manager.get("ws-1", &workspace, &status.id).unwrap();
        assert_eq!(listed[0].state, "running");
        assert_eq!(listed[0].ip6, detail.ip6, "the list knows the machine's IPv6 address too");
        assert!(listed[0].ip6.is_some(), "a running machine has its link-local: {:?}", listed[0].ip6);
        assert_eq!(
            listed[0].network_detail.is_some(),
            detail.network_detail.is_some(),
            "and the network's own counters"
        );
        assert_eq!(
            listed[0].accel.as_deref(),
            Some("kvm"),
            "the list reports the same accelerator the start did",
        );

        let stopped = manager.stop("ws-1", &status.id, Some(500)).expect("the machine stops");
        assert_eq!(stopped.state, "stopped");
        assert!(
            !runtime_dir(&root.join("db"), &status.id).exists(),
            "stopping removes the runtime directory",
        );
        assert_eq!(manager.list("ws-1", &workspace).unwrap()[0].state, "stopped");

        // Writing to a stopped machine's console is refused with a sentence.
        let refused = manager.console_write("ws-1", &status.id, "ls", Enter::Cr, &[]).unwrap_err();
        assert!(refused.contains("not running"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_serial_line_is_in_use_once_the_guest_writes_to_it() {
        // §3.6: the Console pane is offered on whether anything has arrived on `ttyS0`, exactly as the
        // Screen pane is offered on whether the guest is drawing. The check drains the console socket
        // first: nothing else reads a machine's tty until someone asks for it, so a check that did not
        // pump would answer "not in use" for the one guest that is using it.
        let root = scratch("serial");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("serial".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");

        // A guest that has written nothing: the pane would be silence, so it is not "in use".
        assert!(!manager.serial_in_use(&status.id), "nothing has arrived on ttyS0");

        // QEMU's side of the console socket, with a guest that prints a prompt. The check has to see it
        // without anyone having read the console first.
        let socket = runtime_dir(&root.join("db"), &status.id).join("tmp").join("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a console socket");
        let guest = std::thread::spawn(move || {
            let (mut guest, _) = listener.accept().expect("the harness connects");
            use std::io::Write as _;
            guest.write_all(b"login: ").expect("the guest writes");
            // Hold the connection open: a close would read as "QEMU exited" and drop the link.
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut in_use = false;
        for _ in 0..50 {
            if manager.serial_in_use(&status.id) {
                in_use = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(in_use, "the guest's own bytes make the serial line in use");
        guest.join().expect("the guest thread");

        let _ = manager.stop("ws-1", &status.id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_viewer_that_opens_again_is_shown_what_it_missed() {
        // §5: the operator's terminal positions itself instead of owning a cursor, so closing the dialog
        // and opening it again replays the retained scrollback — and, in the same breath, the sentence
        // "this guest is not writing to its serial console" stops being said about a guest that wrote
        // before the viewer's last visit.
        let root = scratch("replay");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("replay".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");

        let socket = runtime_dir(&root.join("db"), &status.id).join("tmp").join("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a console socket");
        let guest = std::thread::spawn(move || {
            let (mut guest, _) = listener.accept().expect("the harness connects");
            use std::io::Write as _;
            guest.write_all(b"debian login: ").expect("the guest writes");
            std::thread::sleep(Duration::from_millis(400));
        });

        // The viewer opens: it asks from the beginning of the stream and follows the cursor it is given.
        let opened = read_until(&manager, &status.id, "viewer:s", Some(0), "debian login: ");
        assert_eq!(opened.data, "debian login: ");
        assert_eq!(opened.cursor, 14, "the cursor is the position it reached");
        assert!(!opened.truncated(), "nothing was dropped: the whole scrollback is held");
        // Nothing new for a viewer that carries on from there.
        let next = manager.console_read_at("ws-1", &status.id, "viewer:s", Some(opened.cursor), 4096).unwrap();
        assert_eq!(next.data, "");

        // The agent reads the same tty from **its** cursor, and reading it does not move the viewer's…
        assert_eq!(manager.console_read("ws-1", &status.id, "session-a", 4096).unwrap().data, "debian login: ");
        assert_eq!(manager.console_read("ws-1", &status.id, "session-a", 4096).unwrap().data, "");
        // …and the dialog being closed and opened again asks from `0` again, which is the whole point:
        // the prompt is still there rather than an empty pane.
        let reopened = manager.console_read_at("ws-1", &status.id, "viewer:s", Some(0), 4096).unwrap();
        assert_eq!(reopened.data, "debian login: ");

        guest.join().expect("the guest thread");
        let _ = manager.stop("ws-1", &status.id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Read a viewer's console from `from` until it has seen `want`, or give up: the link connects to the
    /// socket lazily, so the first reads are what let the guest's bytes in.
    fn read_until(
        manager: &QemuManager,
        vm: &str,
        session: &str,
        from: Option<u64>,
        want: &str,
    ) -> ConsoleSlice {
        for _ in 0..100 {
            let slice = manager.console_read_at("ws-1", vm, session, from, 4096).expect("a read");
            if slice.data.contains(want) {
                return slice;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the guest's bytes never arrived");
    }

    /// A machine created from the fixture image, started, and left running: the four console tests
    /// below all begin the same way.
    fn running_machine(root: &Path, name: &str) -> (QemuManager, PathBuf, String) {
        let manager = manager(root, "x86_64");
        add_base_image(&manager, root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some(name.to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        (manager, workspace, status.id)
    }

    /// Stand in for QEMU's **events** monitor (`§5.3`): greet, take the handshake, then say `events`.
    ///
    /// The connection is held open afterwards, the way QEMU holds it, so the watcher sits on its read
    /// timeout rather than treating a close as the machine exiting.
    #[cfg(unix)]
    fn events_stub(listener: std::os::unix::net::UnixListener, events: Vec<&'static str>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            use std::io::{BufRead as _, Write as _};
            let (stream, _) = listener.accept().expect("the watcher connects");
            let mut writer = stream.try_clone().expect("a writer");
            let mut reader = std::io::BufReader::new(stream);
            writer.write_all(b"{\"QMP\": {\"version\": {}}}\n").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).expect("the handshake");
            writer.write_all(b"{\"return\": {}}\n").unwrap();
            writer.flush().unwrap();
            for event in events {
                writer.write_all(format!("{{\"event\": \"{event}\", \"data\": {{}}}}\n").as_bytes()).unwrap();
            }
            writer.flush().unwrap();
            std::thread::sleep(Duration::from_millis(600));
        })
    }

    /// A toy tty on a machine's console socket, behaving the way the live guest did (`§1.3`): a line is
    /// **run** when it is submitted with CR, and answered `ran: <line>`. A bare LF is taken as nothing —
    /// the observation is the authority here, not a theory of which termios flag does it.
    #[cfg(unix)]
    fn guest_tty(listener: std::os::unix::net::UnixListener) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().expect("the harness connects");
            stream.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
            let mut pending = String::new();
            let mut ran = Vec::new();
            let mut buffer = [0u8; 256];
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    // Silence is not the guest leaving: the harness writes between the test's steps.
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Ok(read) => {
                        for byte in &buffer[..read] {
                            match byte {
                                b'\r' => {
                                    let line = std::mem::take(&mut pending);
                                    let _ = stream
                                        .write_all(format!("\r\nran: {line}\r\n").as_bytes());
                                    ran.push(line);
                                }
                                b'\n' => {}
                                other => pending.push(*other as char),
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            ran
        })
    }

    #[test]
    fn a_start_begins_a_new_console_session() {
        // §5.1: the guarantee is on `start`, not on `stop` having run. A ring that somehow survived —
        // a machine left running by `--vm-shutdown leave`, a path that did not clear — goes at the
        // start, and the reader is told which session it is looking at.
        let root = scratch("clr");
        let (manager, workspace, id) = running_machine(&root, "clears");
        manager.console.append(&id, b"stale bytes");
        assert_eq!(manager.console.held(&id), "stale bytes".len());
        assert_eq!(manager.console.read(&id, "agent", 4096).data, "stale bytes");
        manager.stop("ws-1", &id, Some(500)).expect("the machine stops");

        // The bytes are put back **after** the stop, which is the situation the guarantee is about.
        manager.console.append(&id, b"a console from before");
        let session = manager.console.generation(&id);
        manager.start("ws-1", &workspace, &id, Some(500)).expect("the machine starts again");
        assert_eq!(manager.console.held(&id), 0, "a start begins with an empty console");
        assert_eq!(manager.console.generation(&id), session + 1);
        manager.console.append(&id, b"new boot\r\n");
        let view = manager.console.read(&id, "agent", 4096);
        assert!(view.reset, "the reader's cursor was from the previous session");
        assert_eq!(view.data, "new boot\r\n", "and it is the new session, from its beginning");
        let _ = manager.stop("ws-1", &id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A QMP monitor that greets, takes the handshake, and answers `input-send-event` with `replies`.
    ///
    /// The listener is bound by the caller, so the socket exists before the injector looks for it.
    #[cfg(unix)]
    fn qmp_monitor(listener: std::os::unix::net::UnixListener, replies: Vec<String>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            use std::io::{BufRead as _, Write as _};
            let (stream, _) = listener.accept().expect("the injector connects");
            let mut writer = stream.try_clone().expect("a writer");
            let mut reader = std::io::BufReader::new(stream);
            writer.write_all(b"{\"QMP\": {\"version\": {}}}\n").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).expect("the handshake");
            writer.write_all(b"{\"return\": {}}\n").unwrap();
            line.clear();
            reader.read_line(&mut line).expect("the command");
            for reply in replies {
                writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
            }
            writer.flush().unwrap();
            std::thread::sleep(Duration::from_millis(200));
        })
    }

    #[cfg(unix)]
    #[test]
    fn an_event_ahead_of_the_reply_does_not_hide_a_refused_keystroke() {
        // QEMU broadcasts events to **every** monitor, so one can sit between a command and its reply
        // (`RTC_CHANGE` on a real guest's clock, `RESET`, `STOP`). The injector reads one line, so an
        // event ahead of the reply used to be read *as* the reply — and a refusal behind it was taken
        // for a keystroke that landed, which is a key the operator pressed and the guest never saw.
        let root = scratch("inj");
        std::fs::create_dir_all(&root).unwrap();
        let refused_socket = root.join("refused.sock");
        let refused_listener = std::os::unix::net::UnixListener::bind(&refused_socket).expect("a control socket");
        let refused = qmp_monitor(
            refused_listener,
            vec![
                "{\"event\": \"RTC_CHANGE\", \"data\": {\"offset\": -2}}".to_string(),
                "{\"error\": {\"class\": \"GenericError\", \"desc\": \"no such key\"}}".to_string(),
            ],
        );
        let error = inject(&refused_socket, &[("a", true)]).unwrap_err();
        assert!(error.contains("no such key"), "the refusal is reported, not swallowed: {error}");
        refused.join().expect("the monitor finishes");

        // The same ordering with a real result is a success rather than a misplaced read…
        let plain_socket = root.join("plain.sock");
        let plain_listener = std::os::unix::net::UnixListener::bind(&plain_socket).expect("a control socket");
        let plain = qmp_monitor(
            plain_listener,
            vec![
                "{\"event\": \"RTC_CHANGE\", \"data\": {\"offset\": 1}}".to_string(),
                "{\"return\": {}}".to_string(),
            ],
        );
        inject(&plain_socket, &[("a", true)]).expect("the keystroke is confirmed");
        plain.join().expect("the monitor finishes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_guest_reboot_clears_the_console() {
        // The operator's requirement, and the one signal that did not exist before (§1.4, §5.3): QEMU
        // resets the guest and keeps running, so the `RESET` event on the machine's **second** QMP
        // monitor is what says the console session ended.
        let root = scratch("reb");
        let (manager, _workspace, id) = running_machine(&root, "reboot");
        let runtime = runtime_dir(&root.join("db"), &id);

        // The guest prints something, and the harness reads it: that is the session to be cleared.
        let listener = std::os::unix::net::UnixListener::bind(runtime.join("tmp").join("console.sock")).expect("a console socket");
        let guest = std::thread::spawn(move || {
            use std::io::Write as _;
            let (mut guest, _) = listener.accept().expect("the harness connects");
            guest.write_all(b"before the reboot\r\n").expect("the guest writes");
            std::thread::sleep(Duration::from_millis(700));
        });
        let session = manager.console.generation(&id);
        let first = read_until(&manager, &id, "agent", None, "before the reboot");
        assert_eq!(first.generation, session, "the session the machine started with");
        assert!(!first.reset);

        // The machine's events monitor, the one the watcher owns: a guest `reboot` is a `RESET` on it.
        let events = std::os::unix::net::UnixListener::bind(runtime.join("tmp").join("qmp-events.sock")).expect("an events socket");
        let watcher = events_stub(events, vec!["RESET"]);

        // The console is a new session, with nothing of the old one in it.
        let mut cleared = None;
        for _ in 0..100 {
            let view = manager.console_view("ws-1", &id, "agent", &ConsoleRequest::default()).expect("a read");
            if !view.reset && view.generation == session {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            cleared = Some(view);
            break;
        }
        let view = cleared.expect("the RESET event clears the console");
        assert_eq!(view.generation, session + 1, "a reboot is a new session");
        assert!(view.reset, "and the reader is told, rather than clamped into the new stream");
        assert_eq!(view.text, "", "the previous boot is gone: no byte of it is in this answer");
        assert_eq!(manager.console.held(&id), 0);

        guest.join().expect("the guest finishes");
        watcher.join().expect("the watcher finishes");
        let _ = manager.stop("ws-1", &id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_clean_poweroff_is_a_guest_that_powered_off_and_not_a_failure() {
        // §5.3: today a clean `poweroff` read as *"the machine exited with exit status: 0"* — a failure.
        // The QMP event is what makes the difference, and it is recorded before the process goes.
        let root = scratch("pwr");
        let (manager, workspace, id) = running_machine(&root, "poweroff");
        let runtime = runtime_dir(&root.join("db"), &id);
        let events = std::os::unix::net::UnixListener::bind(runtime.join("tmp").join("qmp-events.sock")).expect("an events socket");
        let watcher = events_stub(events, vec!["SHUTDOWN"]);

        let mut recorded = false;
        for _ in 0..100 {
            if manager.powered_off.lock().expect("the power events").contains_key(&id) {
                recorded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(recorded, "the guest's own shutdown is recorded when QMP says so");

        // QEMU follows a guest's shutdown by exiting, so this is the state the status is read in.
        {
            let mut running = manager.running.lock().expect("the running machines");
            if let Some(entry) = running.get_mut(&id) {
                kill_machine_tree(&mut entry.child);
            }
        }
        let status = manager.get("ws-1", &workspace, &id).expect("the status");
        assert_eq!(status.state, "stopped", "a guest that powered off is stopped, not failed: {status:?}");
        assert!(status.error.is_none(), "and there is no failure to report: {status:?}");

        watcher.join().expect("the watcher finishes");
        let _ = manager.stop("ws-1", &id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn removing_a_machine_forgets_its_console_and_keeps_the_session_it_was() {
        // §5.1: `remove` clears explicitly. §5.2: the **generation** is kept, so a machine created
        // again under the same id is a new session and a reader that watched the old one is told.
        let root = scratch("rem");
        let (manager, workspace, id) = running_machine(&root, "removed");
        manager.console.append(&id, b"the old machine");
        assert_eq!(manager.console.read(&id, "agent", 4096).data, "the old machine");

        manager.remove("ws-1", &workspace, &id, true).expect("the machine is removed");
        assert_eq!(manager.console.held(&id), 0, "its console is gone with it");
        manager.console.append(&id, b"a new machine, same id");
        let view = manager.console.read(&id, "agent", 4096);
        assert!(view.reset, "and the reader is told this is not the console it watched");
        assert_eq!(view.data, "a new machine, same id");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_send_runs_a_line_writes_it_with_cr_and_answers_in_one_call() {
        // §1.3 and §6.2: the two halves of the operator's complaint. `newline` appended **LF**, which
        // the live guest echoed and never ran; and "type a command, read its answer" took two calls and
        // a guess. Here a toy tty runs a line submitted with CR and answers it, and `console_send`
        // returns that answer.
        let root = scratch("snd");
        let (manager, _workspace, id) = running_machine(&root, "send");
        let socket = runtime_dir(&root.join("db"), &id).join("tmp").join("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a console socket");
        let guest = guest_tty(listener);
        // Let the link connect before the first write.
        std::thread::sleep(Duration::from_millis(50));

        // `enter: lf` is the old defect: the guest takes it as nothing at all.
        manager.console_write("ws-1", &id, "ip addr", Enter::Lf, &[]).expect("the write");
        std::thread::sleep(Duration::from_millis(150));
        let silent = manager.console_view("ws-1", &id, "agent", &ConsoleRequest::default()).expect("a read");
        assert_eq!(silent.text, "", "a bare LF runs nothing: {silent:?}");

        // CR runs it — and the answer comes back from the **same** call that wrote the line.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        let answer = runtime.block_on(manager.console_send(
            "ws-1",
            &id,
            "agent",
            &ConsoleRequest { mode: ReadMode::History, ..ConsoleRequest::default() },
            "ip addr",
            Enter::Cr,
            &["ctrl+e".to_string()],
            &ConsoleWait { wait: Duration::from_secs(5), until: None, settle: Duration::from_millis(200) },
        ))
        .expect("the send");
        assert!(answer.written >= 8, "the line and its ending were written: {answer:?}");
        assert!(!answer.timed_out, "the answer arrived: {answer:?}");
        assert!(answer.view.text.contains("ran: ip addr"), "{answer:?}");
        // `keys` are the bytes a terminal sends, before the text: `ctrl+e` is 0x05, which the toy tty
        // sees as an ordinary (unprintable) character before the line.
        assert!(answer.view.text.contains("ran: ip addr"), "the key did not break the line");

        // A pattern stops the wait as soon as it appears, and is reported as matched.
        let matched = runtime.block_on(manager.console_send(
            "ws-1",
            &id,
            "agent",
            &ConsoleRequest { mode: ReadMode::History, ..ConsoleRequest::default() },
            "echo DONE",
            Enter::Cr,
            &[],
            &ConsoleWait { wait: Duration::from_secs(5), until: Some("ran: echo DONE".to_string()), settle: Duration::ZERO },
        ))
        .expect("the send");
        assert!(matched.matched, "{matched:?}");
        assert!(!matched.timed_out);

        // And a wait with nothing coming times out honestly rather than hanging.
        let quiet = runtime.block_on(manager.console_send(
            "ws-1",
            &id,
            "agent",
            &ConsoleRequest { mode: ReadMode::History, ..ConsoleRequest::default() },
            "silence",
            Enter::Lf,
            &[],
            &ConsoleWait { wait: Duration::from_millis(250), until: None, settle: Duration::from_millis(100) },
        ))
        .expect("the send");
        assert!(quiet.timed_out, "nothing ran, so the wait ended with nothing: {quiet:?}");

        guest.join().expect("the guest finishes");
        let _ = manager.stop("ws-1", &id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_whose_process_dies_is_failed_with_its_own_output() {
        let root = scratch("dies");
        // A stub that exits immediately, the way a bad argv does.
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("qemu-system-x86_64");
        // It answers `-netdev help` (the machine's network is the harness's conduit), then exits
        // immediately the way a bad argv does.
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, "#!/bin/sh\nif [ \"$1\" = -netdev ] && [ \"$2\" = help ]; then printf '%s\\n' 'Available netdev backend types:' dgram; exit 0; fi\necho 'qemu: could not open disk image'\nexit 1\n",).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(dir);
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        let manager = QemuManager::with_settings(settings);
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("broken".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();

        let failed = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("start reports the failure");
        assert_eq!(failed.state, "failed");
        let error = failed.error.unwrap_or_default();
        assert!(error.contains("could not open disk image"), "the failure carries QEMU's own words: {error}");
        assert_eq!(manager.list("ws-1", &workspace).unwrap()[0].state, "failed");

        // **And it can be started again.** The operator's report: *"if I create a VM that starts with
        // error and try to start it again I get: the machine '…' already has a network"*. A machine that
        // died kept its conduit — `stop` detaches it, dying did not — so the next start was refused by
        // the network engine rather than reaching QEMU. The lease is the one thing that stays.
        let lease = manager.network.lease_table().iter().find(|lease| lease.key == status.id).map(|lease| lease.ip.clone());
        let again = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("a second start is not refused");
        assert_eq!(again.state, "failed", "the stub still dies: the failure is the machine's, not the network's");
        assert!(
            !again.error.unwrap_or_default().contains("already has a network"),
            "the network went with the machine that died"
        );
        assert_eq!(
            manager.network.lease_table().iter().find(|lease| lease.key == status.id).map(|lease| lease.ip.clone()),
            lease,
            "and the address is still its own (§4.2)"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ipv6_subnet_is_parsed_as_cidr_and_a_typo_is_a_sentence() {
        let (address, prefix) = parse_subnet6("fd10:177::/64").unwrap();
        assert_eq!(address, "fd10:177::".parse::<std::net::Ipv6Addr>().unwrap());
        assert_eq!(prefix, 64);
        assert_eq!(parse_subnet6(" fd10:177:5::9/64 ").unwrap().0, "fd10:177:5::".parse::<std::net::Ipv6Addr>().unwrap(), "the block is masked");
        assert!(parse_subnet6("fd10:177::").unwrap_err().contains("CIDR"));
        assert!(parse_subnet6("not-an-address/64").unwrap_err().contains("not an IPv6 address"));
        assert!(parse_subnet6("fd10::/129").unwrap_err().contains("0-128"));
    }

    #[test]
    fn a_subnet_is_parsed_as_cidr_and_a_typo_is_a_sentence() {
        assert_eq!(parse_subnet("10.177.0.0/16").unwrap(), (std::net::Ipv4Addr::new(10, 177, 0, 0), 16));
        assert_eq!(parse_subnet(" 10.44.5.9/24 ").unwrap(), (std::net::Ipv4Addr::new(10, 44, 5, 0), 24), "the block is masked");
        assert!(parse_subnet("10.177.0.0").unwrap_err().contains("CIDR"));
        assert!(parse_subnet("not-an-address/16").unwrap_err().contains("not an IPv4 address"));
        assert!(parse_subnet("10.0.0.0/33").unwrap_err().contains("0-32"));
    }

    #[test]
    fn a_tpm_machine_starts_its_emulator_and_qemu_connects_to_it() {
        // §3.7: the emulator is a **host process** the manager owns. It is started before QEMU (which
        // arrives as a client), its state is the machine's own beside the disk, and it goes down with
        // the machine rather than being left holding the state.
        // A short scratch name: the console socket lives under it, and `sun_path` is 107 bytes
        // (`socket_paths_fit` refuses a longer one — its own test covers that).
        let root = scratch("tpm");
        let manager = manager_with_tpm(&root, "x86_64");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("sealed".to_string()), arch: Some("x86_64".to_string()), tpm: true, ..Default::default() },
            )
            .expect("the machine is created");
        assert!(status.tpm, "the status says it has a TPM");
        let definition = definition_of(&manager, "ws-1", &status.id).expect("its definition");
        assert!(definition.tpm);
        let state = definition.tpm_state_path(&workspace);
        assert!(
            state.ends_with("tpm") && state.to_string_lossy().contains(".harness/vms"),
            "the state lives with the machine's disk: {}",
            state.display()
        );

        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        assert!(state.is_dir(), "the emulator's state directory is the machine's own");
        let state_dir = state.display().to_string();
        let emulator = std::fs::read_to_string(root.join("bin/swtpm.argv")).unwrap();
        assert!(emulator.contains("socket") && emulator.contains("--tpm2"), "{emulator}");
        assert!(emulator.contains(&format!("dir={state_dir}")), "{emulator}");
        assert!(emulator.contains("--terminate"), "the emulator follows QEMU down: {emulator}");
        let argv = std::fs::read_to_string(root.join("bin/qemu.argv")).unwrap();
        assert!(argv.contains("-chardev socket,id=chrtpm,path="), "{argv}");
        assert!(argv.contains("-tpmdev emulator,id=tpm0,chardev=chrtpm"), "{argv}");
        assert!(argv.contains("-device tpm-tis,tpmdev=tpm0"), "{argv}");

        // Stopping takes the emulator with it: nothing is left behind holding the machine's TPM.
        let emulator_pid: i32 = std::fs::read_to_string(root.join("bin/swtpm.pid")).unwrap().trim().parse().unwrap();
        manager.stop("ws-1", &status.id, Some(500)).expect("the machine stops");
        assert!(!Path::new(&format!("/proc/{emulator_pid}")).exists(), "the emulator outlived the machine");

        // And a restart finds the same state directory: the TPM a guest sealed to is the same TPM.
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("it starts again");
        let second = std::fs::read_to_string(root.join("bin/swtpm.argv")).unwrap();
        assert_eq!(second.matches(&format!("dir={state_dir}")).count(), 2, "{second}");
        let _ = manager.stop("ws-1", &status.id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tpm_is_refused_when_the_host_has_no_emulator() {
        // A machine that asks for a TPM on a host without `swtpm` is refused while the operator is
        // still looking at the form, with the sentence naming what to install — never created and then
        // started without the device it asked for.
        let root = scratch("tpm-missing");
        let manager = manager_without_an_emulator(&root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let capabilities = manager.capabilities();
        assert!(!capabilities.tpm, "this manager sees no swtpm");
        assert!(capabilities.swtpm.is_none() && capabilities.tpm_reason.contains("swtpm"), "{capabilities:?}");

        let refused = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("sealed".to_string()), arch: Some("x86_64".to_string()), tpm: true, ..Default::default() },
            )
            .unwrap_err();
        assert!(refused.contains("swtpm"), "{refused}");
        // Nothing was written down: the refusal is not a machine that fails later.
        assert!(manager.list("ws-1", &workspace).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tpm_is_refused_for_a_machine_whose_bus_cannot_carry_one() {
        // The device is the PC's `tpm-tis`: a foreign guest would be offered a machine that QEMU then
        // refuses to start (or starts with nothing attached), so the refusal is ours and it is early.
        let root = scratch("tpm-arch");
        let manager = manager_with_tpm(&root, "aarch64");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        assert!(manager.capabilities().tpm, "the emulator is there; the *guest* is the problem");
        let refused = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("sealed".to_string()), arch: Some("aarch64".to_string()), tpm: true, ..Default::default() },
            )
            .unwrap_err();
        assert!(refused.contains("x86") && refused.contains("aarch64"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pi_board_has_no_screen_and_its_status_says_serial() {
        // The board profile where the operator meets it: **every machine has a screen** is true of every
        // machine QEMU can show one for, and a Raspberry Pi is not one of them — its video is the
        // firmware's framebuffer, which QEMU's Pi machines do not model. The status is what the panel
        // reads to decide whether to offer a Screen pane, so a Pi has to say `serial`, or the pane is
        // offered and its socket was never opened.
        let root = scratch("pi-display");
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(stub_qemu_listing(&root, "aarch64", &["dgram"]));
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        let manager = QemuManager::with_settings(settings);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let pi = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("pi".to_string()),
                    arch: Some("aarch64".to_string()),
                    machine: Some("raspi3b".to_string()),
                    cpus: Some(4),
                    // A caller that asks for a screen gets none: the board has not got one, and the
                    // request is a preference, not a device.
                    display: Some("vnc".to_string()),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(pi.machine, "raspi3b");
        assert_eq!(pi.display, "serial", "a Pi board cannot present a screen");
        assert_eq!(manager.vm_display("ws-1", &pi.id).expect("its definition"), VmDisplay::Serial);

        // …and a board that *can* present one still says so, which is what keeps this from being a
        // blanket "everything is serial now".
        let desktop = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("desktop".to_string()),
                    arch: Some("aarch64".to_string()),
                    machine: Some("virt".to_string()),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(desktop.display, "vnc");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_can_ask_for_a_screen_and_a_typo_is_a_sentence() {
        let root = scratch("display");
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(stub_qemu_listing(&root, "x86_64", &["dgram"]));
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        let manager = QemuManager::with_settings(settings);
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        // A headless machine by default, a graphical one when it is asked for (§6.2).
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("screen".to_string()),
                    image_id: Some("fixture-base".to_string()),
                    display: Some("vnc".to_string()),
                    ..Default::default()
                },
            )
            .expect("the machine is created");
        assert_eq!(status.display, "vnc", "the status says how its screen is presented");
        assert_eq!(manager.vm_display("ws-1", &status.id).expect("its definition"), VmDisplay::Vnc);

        // Its VNC socket lives in the machine's own runtime directory, next to the console's.
        let socket = manager.vnc_socket(&status.id);
        assert!(socket.ends_with("tmp/vnc.sock"), "{}", socket.display());
        let runtime_root = std::fs::canonicalize(root.join("db")).expect("the database exists").join("runtime");
        assert!(socket.starts_with(&runtime_root), "{} is not under {}", socket.display(), runtime_root.display());

        // Starting it carries the screen into the argv QEMU is given.
        manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        let argv = std::fs::read_to_string(root.join("bin/qemu.argv")).unwrap_or_default();
        assert!(
            argv.contains("-device VGA,edid=on,xres=1280,yres=800"),
            "the video device reaches QEMU, advertising the preferred mode: {argv}",
        );
        assert!(argv.contains("-device virtio-tablet-pci"), "{argv}");
        assert!(argv.contains("-vnc unix:/tmp/vnc.sock,share=force-shared"), "{argv}");
        let _ = manager.stop("ws-1", &status.id, Some(500));

        // A display mode nobody knows is refused by name, and nothing is created.
        let refused = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("nope".to_string()),
                    image_id: Some("fixture-base".to_string()),
                    display: Some("spice".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(refused.contains("serial, vnc"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_relative_database_root_still_names_absolute_paths() {
        // The default `--database-dir` is the relative `temp/harness-db`, and QEMU runs sandboxed with
        // the **workspace** as its working directory: every path derived from the root has to be
        // absolute, or the machine dies on a file it cannot open. That is exactly what happened —
        // `-drive file=temp/harness-db/vm-images/ubuntu-24-04-mini/media.iso,…: Could not open '…': No
        // such file or directory` — and it was invisible until the machine's own log was read.
        let settings = QemuSettings::new("temp/some-relative-db");
        assert!(settings.db_root.is_absolute(), "{:?}", settings.db_root);
        assert!(settings.media_root.is_absolute(), "{:?}", settings.media_root);
        assert!(settings.recipes_dir.is_absolute(), "{:?}", settings.recipes_dir);
        assert!(settings.media_root.ends_with("temp/some-relative-db/vm-images"), "{:?}", settings.media_root);
        assert!(settings.recipes_dir.ends_with("temp/some-relative-db/vm-recipes"), "{:?}", settings.recipes_dir);
        // …and so is the per-machine runtime directory, whose `/tmp`, `/dev/shm`, console, QMP and VNC
        // sockets go into the wrapper's own argv.
        assert!(runtime_dir(&settings.db_root, "abc123").is_absolute());
        // An absolute root is left alone.
        let absolute = QemuSettings::new("/tmp/harness-db");
        assert_eq!(absolute.db_root, PathBuf::from("/tmp/harness-db"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stopping_a_machine_takes_its_whole_process_tree_with_it() {
        // Reported live: a `stop` answered `stopped` while QEMU kept running and holding the target
        // disk, so the next start died with `Failed to get "write" lock`. The manager's child is the
        // sandbox wrapper; the wrapper forks a namespace init; the init forks QEMU. Killing the child
        // alone left the other two alive, reparented to init. Machines now run in their **own process
        // group** and the stop kills the group.
        let root = scratch("tree");
        let manager = manager_with_a_grandchild(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("debian".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        let started = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        assert_eq!(started.state, "running", "{started:?}");

        let pid: i32 = std::fs::read_to_string(root.join("grandchild.pid"))
            .expect("the stub wrote its grandchild's pid")
            .trim()
            .parse()
            .expect("a pid");
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists(), "the grandchild is running");

        let stopped = manager.stop("ws-1", &status.id, Some(200)).expect("the stop");
        assert_eq!(stopped.state, "stopped");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(&format!("/proc/{pid}")).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the machine's grandchild (pid {pid}) outlived the stop",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_the_hosts_own_architecture_is_accelerated() {
        // KVM virtualizes the host CPU: a foreign guest is emulated whatever `/dev/kvm` says. This is
        // not theoretical — on an x86_64 host with `/dev/kvm`, an aarch64 machine was started with
        // `-accel kvm` and QEMU refused with `invalid accelerator kvm`, so the Pi/multi-arch recipes
        // could not run on any KVM host.
        assert!(kvm_can_run(&platform::normalize_arch(std::env::consts::ARCH)));
        for foreign in ["aarch64", "riscv64", "s390x", "ppc64le"] {
            if platform::normalize_arch(std::env::consts::ARCH) == platform::normalize_arch(foreign) {
                continue;
            }
            assert!(!kvm_can_run(foreign), "{foreign} must be emulated on {}", std::env::consts::ARCH);
        }
        // The aliases are what an operator writes, and 32-bit x86 is still x86.
        let host = platform::normalize_arch(std::env::consts::ARCH);
        if host == "x86_64" {
            assert!(kvm_can_run("amd64") && kvm_can_run("i386") && kvm_can_run("x86"));
            assert!(!kvm_can_run("arm64"));
        }
        if host == "aarch64" {
            assert!(kvm_can_run("arm64") && kvm_can_run("arm"));
        }
    }

    #[test]
    fn a_machine_of_the_hosts_own_architecture_is_never_silently_emulated() {
        // `§0.2`: KVM is the only accelerator for the host's own architecture, and `auto` is not
        // allowed to quietly pick the tens-of-times-slower path that also cannot nest — it refuses,
        // with the sentence naming what is missing and the flag that asks for emulation on purpose.
        let host = platform::normalize_arch(std::env::consts::ARCH);
        let root = scratch("native-accel");
        let bin = stub_qemu_listing(&root, &host, &["dgram"]);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        let manager = QemuManager::with_settings(settings);
        let mut capabilities = manager.capabilities();

        // No KVM: the machine refuses, and the sentence names the architecture, the host and the way out.
        capabilities.kvm = false;
        capabilities.kvm_reason = "/dev/kvm does not exist on this host".to_string();
        for arch in [host.as_str(), "amd64", "x86"] {
            if host == "aarch64" && arch == "x86" {
                continue;
            }
            let reason = manager.accelerator(arch, &capabilities).unwrap_err();
            assert!(reason.contains(&host) && reason.contains("--vm-accel tcg"), "{arch}: {reason}");
            assert!(reason.contains("/dev/kvm does not exist"), "{reason}");
        }

        // KVM available: accelerated, always — and that is what the argv turns into `-cpu host`.
        capabilities.kvm = true;
        capabilities.kvm_reason = String::new();
        assert_eq!(manager.accelerator(&host, &capabilities).unwrap(), "kvm");

        // The deliberate ceiling keeps working on the same host: `tcg` is not a refusal, it is an
        // answer, and `kvm` pinned is still the strict one.
        let mut tcg = QemuManager::with_settings(manager.settings.clone());
        tcg.settings.accel = AccelChoice::Tcg;
        assert_eq!(tcg.accelerator(&host, &capabilities).unwrap(), "tcg");
        let mut pinned = QemuManager::with_settings(manager.settings.clone());
        pinned.settings.accel = AccelChoice::Kvm;
        assert!(pinned.accelerator(&host, &capabilities).is_ok());
        capabilities.kvm = false;
        let refused = pinned.accelerator(&host, &capabilities).unwrap_err();
        assert!(refused.contains("requires KVM"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_virtualization_is_read_from_the_kvm_modules_own_parameter() {
        // `§0.2`: `-cpu host` puts `vmx`/`svm` in the guest's CPUID, and the hosting module decides
        // whether they mean anything. The parameter is sysfs's, so the parse is tested against a tree
        // of our own rather than this host's modules.
        let root = scratch("nested-status");
        let module = |name: &str, value: &str| {
            let dir = root.join(name).join("parameters");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("nested"), value).unwrap();
        };

        assert_eq!(nested_status_from(&root), (
            false,
            "this host has no kvm_intel or kvm_amd module loaded, so a guest cannot run machines of its own".to_string(),
        ));

        module("kvm_amd", "1\n");
        assert_eq!(nested_status_from(&root).0, true, "AMD writes 1");
        module("kvm_amd", "0\n");
        let (on, reason) = nested_status_from(&root);
        assert!(!on);
        assert!(reason.contains("nested virtualization off") && reason.contains("kvm_amd"), "{reason}");

        std::fs::remove_dir_all(root.join("kvm_amd")).unwrap();
        module("kvm_intel", "Y\n");
        assert_eq!(nested_status_from(&root).0, true, "Intel writes Y");
        module("kvm_intel", "N\n");
        assert_eq!(nested_status_from(&root).0, false, "and N is off");
        // Only one of the two modules is ever loaded, so a foreign module on the tree does not decide.
        module("kvm_amd", "1\n");
        assert_eq!(nested_status_from(&root).0, true, "either module saying yes is yes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_foreign_machine_is_emulated_and_the_forced_kvm_refusal_says_why() {
        // The end of the same story: with the accelerator pinned to `kvm`, a foreign machine is refused
        // with a sentence that names the host and the way out, rather than QEMU's terse line.
        let host = platform::normalize_arch(std::env::consts::ARCH);
        let foreign = if host == "aarch64" { "riscv64" } else { "aarch64" };
        let root = scratch("foreign-accel");
        let bin = stub_qemu_listing(&root, foreign, &["dgram"]);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.accel = AccelChoice::Kvm;
        let mut auto_settings = settings.clone();
        let manager = QemuManager::with_settings(settings);
        let mut capabilities = manager.capabilities();
        capabilities.kvm = true;

        let refused = manager.accelerator(foreign, &capabilities).unwrap_err();
        assert!(refused.contains(foreign) && refused.contains("--vm-accel auto"), "{refused}");
        // The default (`auto`) is not a refusal: the machine is emulated, and says so.
        auto_settings.accel = AccelChoice::Auto;
        let auto = QemuManager::with_settings(auto_settings);
        assert_eq!(auto.accelerator(foreign, &capabilities).unwrap(), "tcg");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn machine_types_come_from_qemu_and_are_cached_per_architecture() {
        // The operator's *"if qemu is present we can just ask the options of machine for each
        // architecture: `qemu-system-<architecture> -machine help`, so we can keep it on cache and give
        // as options for the combo for that architecture"*. The list is the **binary's**, parsed and
        // cached, so the recipe dialog's picker cannot drift from the QEMU this host actually runs.
        let root = scratch("machine-types");
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let asked = root.join("asked.log");
        let path = dir.join("qemu-system-x86_64");
        // Written beside its final name and **renamed** into place: a fork in another test's
        // thread can inherit the open write descriptor, and Linux then refuses the exec of a file
        // that is open for writing (`Text file busy`) — a flake that surfaced in a different test
        // each run because the tests share one process.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, format!(
                "#!/bin/sh\nif [ \"$1\" = -machine ] && [ \"$2\" = help ]; then\n\
                 echo $1 $2 >> {log}\n\
                 printf '%s\\n' 'Supported machines are:' 'microvm              microvm (i386)' \
                 'pc                   Standard PC (i440FX + PIIX, 1996) (alias of pc-i440fx-6.2)' \
                 'q35                  Standard PC (Q35 + ICH9, 2009) (alias of pc-q35-6.2)'\n\
                 exit 0\nfi\nexit 1\n",
                log = asked.display()
            ),).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &path).unwrap();
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(dir);
        settings.path_lookup = false;
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        let manager = QemuManager::with_settings(settings);

        let types = manager.machine_types("amd64").expect("the alias is normalized and QEMU is asked");
        assert_eq!(types, vec!["microvm".to_string(), "pc".to_string(), "q35".to_string()], "sorted, header dropped");
        // Cached: the second question is answered without running the binary again.
        assert_eq!(manager.machine_types("x86_64").unwrap(), types);
        let asked_once = std::fs::read_to_string(&asked).unwrap_or_default();
        assert_eq!(asked_once.lines().count(), 1, "one `-machine help` for both answers: {asked_once}");

        // An architecture this host has no binary for is a sentence, not an empty picker.
        let refused = manager.machine_types("aarch64").unwrap_err();
        assert!(refused.contains("aarch64"), "the refusal names the architecture: {refused}");
        // …and an architecture we do not know at all is refused before any binary is looked for.
        let unknown = manager.machine_types("vax").unwrap_err();
        assert!(unknown.contains("vax") && unknown.contains("not an architecture"), "{unknown}");

        // A QEMU that refuses the question is a sentence too, not a panic or an empty list.
        let broken = scratch("machine-types-broken");
        let bad = broken.join("qemu-system-x86_64");
        std::fs::create_dir_all(&broken).unwrap();
        // Written beside its final name and renamed, like every other stub here: a fork in another
        // test's thread inherits the open write descriptor, and Linux then refuses to exec a file that
        // is open for writing (`Text file busy`). This one fixture was left writing in place, which
        // made the suite flaky under load — the failure was `cannot ask '…' for its machine types:
        // Text file busy`, in a test that passes on its own.
        let temporary = bad.with_extension("writing");
        std::fs::write(&temporary, "#!/bin/sh\necho 'qemu: unrecognized option' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&temporary, &bad).unwrap();
        // Another test's `fork` can inherit the descriptor this stub was written through — a `fork` in
        // *another* thread duplicates every open descriptor, and Linux refuses to exec a file that is
        // open for writing (`Text file busy`) until that child closes it. The rename above keeps this
        // write out of the window; the retry covers the other test's child, which is not ours to close.
        let mut failed = String::new();
        for _ in 0..100 {
            match platform::machine_types(&bad) {
                Ok(types) => panic!("the broken stub answered {types:?}"),
                Err(err) => failed = err,
            }
            if !failed.contains("Text file busy") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(failed.contains("unrecognized option"), "{failed}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&broken);
    }

    #[test]
    fn the_disk_tool_is_looked_for_where_the_qemu_binaries_are() {
        let root = scratch("disk-tool-beside-qemu");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A `qemu-img` **in the QEMU directory**, named exactly as a bundle has it (`<root>/bin`).
        let bundled = bin.join("qemu-img");
        std::fs::write(&bundled, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        // `disk_tool` is left at its default — a bare **name** — and `path_lookup` is off, so the only
        // place this answer can have come from is the QEMU directory.
        settings.path_lookup = false;
        assert_eq!(settings.disk_tool, PathBuf::from("qemu-img"), "the default is a name, not a path");
        let manager = QemuManager::with_settings(settings);
        assert_eq!(manager.disks.binary(), bundled, "the bundle's own qemu-img is the one that runs");
        assert!(manager.capabilities().disk_tool, "and it counts as present");
    }

    #[test]
    fn a_path_the_caller_named_is_left_alone_for_the_disk_tool() {
        let root = scratch("disk-tool-explicit");
        // An operator's own tool — or a test's stub — is an **answer**, not a name to look up, even
        // when a QEMU directory with a `qemu-img` of its own is configured.
        let mine = stub_disk_tool(&root);
        let mut settings = QemuSettings::new(root.join("db"));
        settings.disk_tool = mine.clone();
        settings.qemu_dir = Some(root.join("bin"));
        settings.path_lookup = false;
        let manager = QemuManager::with_settings(settings);
        assert_eq!(manager.disks.binary(), mine);
    }

    #[test]
    fn keymaps_are_read_from_the_bundle_data_directory() {
        let root = scratch("keymaps-bundle");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A bundle's layout: `<root>/bin` beside `<root>/share/qemu/keymaps` — which is where QEMU
        // itself resolves its data directory from (relative to its own executable, measured).
        let data = root.join("share/qemu/keymaps");
        std::fs::create_dir_all(&data).unwrap();
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin.clone());
        settings.path_lookup = false;
        let manager = QemuManager::with_settings(settings);
        assert_eq!(manager.keymap_dir(), data, "the bundle's keymaps, not the system's");

        // A directory that keeps them right beside the binaries still wins: that is what `--qemu-dir`
        // alone has always meant.
        let beside = bin.join("keymaps");
        std::fs::create_dir_all(&beside).unwrap();
        assert_eq!(manager.keymap_dir(), beside);
    }

    #[test]
    fn a_host_without_qemu_says_so_and_buys_nothing() {
        let root = scratch("no-qemu");
        let mut settings = QemuSettings::new(root.join("db"));
        // A directory with no QEMU in it, and no PATH lookup: the answer is the same on a host that
        // happens to have its own QEMU installed.
        settings.qemu_dir = Some(root.join("empty-bin"));
        settings.path_lookup = false;
        std::fs::create_dir_all(root.join("empty-bin")).unwrap();
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        let manager = QemuManager::with_settings(settings);
        let capabilities = manager.capabilities();
        assert!(!capabilities.any_qemu());
        let reason = manager.availability().unwrap_err();
        assert!(reason.contains("no QEMU") && reason.contains("--qemu-dir"), "{reason}");
        // A machine cannot be created either: the architecture has no binary.
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let refused = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("nope".to_string()), arch: Some("x86_64".to_string()), ..Default::default() },
            )
            .unwrap_err();
        assert!(refused.contains("no QEMU") || refused.contains("no qemu-system"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_socket_conduit_is_refused_when_this_qemu_has_no_backend() {
        // There is no fallback network: a QEMU whose `-netdev help` lists neither backend must refuse
        // to start a machine, with the sentence naming what is missing.
        let root = scratch("no-netdev");
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(stub_qemu(&root, "x86_64"));
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        let manager = QemuManager::with_settings(settings);
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("conduit".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        let refused = manager.start("ws-1", &workspace, &status.id, Some(200)).unwrap_err();
        assert!(refused.contains("no dgram, stream or socket netdev backend"), "{refused}");
        assert!(refused.contains("-netdev help"), "the sentence says how to check: {refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_legacy_socket_backend_carries_the_conduit_on_an_old_qemu() {
        // The distribution case (Ubuntu 22.04's QEMU 6.2): `-netdev help` lists `socket`, `tap` and
        // `user` but neither `dgram` nor `stream`. The conduit is then a **stream** socketpair, and
        // QEMU is told the legacy `-netdev socket,id=net0,fd=<n>` — the same wire, spelled the way a
        // pre-7.2 QEMU understands (`§4.5`).
        let root = scratch("legacy");
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(stub_qemu_listing(&root, "x86_64", &["socket", "tap", "user"]));
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        let manager = QemuManager::with_settings(settings);
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("legacy".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        let started = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        assert_eq!(started.state, "running", "{started:?}");
        assert_eq!(started.network.as_deref(), Some("socket"));
        let engine = manager.network().engine(&status.id).expect("the machine's network");
        assert_eq!(engine.conduit_framing(), Framing::Stream, "the legacy backend is the stream wire");
        let argv = std::fs::read_to_string(root.join("bin/qemu.argv")).unwrap_or_default();
        assert!(argv.contains("-netdev socket,id=net0,fd="), "the legacy spelling is what QEMU is given: {argv}");
        let _ = manager.stop("ws-1", &status.id, Some(500));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_socket_conduit_is_chosen_and_carried_by_an_inherited_descriptor() {
        // A stub QEMU that lists `dgram`: the machine's network is our conduit, QEMU is told the fd,
        // and the harness keeps the lease, the address and the machine's engine.
        let root = scratch("conduit");
        let mut settings = QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(stub_qemu_listing(&root, "x86_64", &["dgram", "user"]));
        settings.disk_tool = stub_disk_tool(&root);
        settings.launch = LaunchMode::Direct;
        settings.start_timeout = Duration::from_millis(300);
        settings.stop_timeout = Duration::from_millis(500);
        let manager = QemuManager::with_settings(settings);
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest {
                    name: Some("conduit".to_string()),
                    image_id: Some("fixture-base".to_string()),
                    ports: vec![],
                    ..Default::default()
                },
            )
            .unwrap();
        let started = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine starts");
        assert_eq!(started.state, "running", "{started:?}");
        assert_eq!(started.network.as_deref(), Some("socket"), "our conduit, not slirp");
        let ip = started.ip.as_deref().expect("the machine was leased an address");
        assert!(ip.starts_with("10.177."), "{ip}");
        // The engine is attached, and the address it reports is the lease the status carries.
        let engine = manager.network().engine(&status.id).expect("the machine's network");
        assert_eq!(engine.guest().ip.to_string(), ip);
        // The descriptor QEMU was told about is in the argv the stub recorded.
        let argv = std::fs::read_to_string(manager.settings().db_root.join("..").join("bin").join("qemu.argv")).unwrap_or_default();
        assert!(argv.contains("-netdev dgram,id=net0,local.type=fd,local.str="), "{argv}");
        // Stopping detaches the network but keeps the lease (a restart is the same address).
        manager.stop("ws-1", &status.id, Some(500)).expect("the machine stops");
        assert!(manager.network().engine(&status.id).is_none(), "the engine is gone");
        assert!(
            manager.network().lease_table().iter().any(|lease| lease.key == status.id && lease.ip.to_string() == ip),
            "the lease stays in the table",
        );
        let restarted = manager.start("ws-1", &workspace, &status.id, Some(500)).expect("the machine restarts");
        assert_eq!(restarted.ip.as_deref(), Some(ip), "and the restart is the same address");
        manager.stop("ws-1", &status.id, Some(500)).expect("the machine stops again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recipe_creates_the_machine_and_its_disk_in_one_call() {
        let root = scratch("recipe");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        // Write a recipe that names the fixture base image.
        std::fs::create_dir_all(manager.recipes().dir()).unwrap();
        std::fs::write(
            manager.recipes().dir().join("fixture.yml"),
            "id: fixture\nname: Fixture machine\narch: x86_64\nmachine: q35\nmedia:\n  base: fixture-base\nmemory_mb: 512\ncpus: 1\ndisk_gb: 4\n",
        )
        .unwrap();

        let status = manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { recipe: Some("fixture".to_string()), name: None, ..Default::default() },
            )
            .expect("the recipe makes a machine");
        assert_eq!(status.name, "Fixture machine");
        assert_eq!(status.memory_mb, 512);
        assert_eq!(status.disk_gb, 4);
        assert_eq!(status.image.as_deref(), Some("fixture-base"));
        assert!(workspace.join(".harness/vms").join(&status.id).join("disk.qcow2").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_media_library_knows_which_machines_use_an_item() {
        let root = scratch("in-use");
        let manager = manager(&root, "x86_64");
        add_base_image(&manager, &root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        manager
            .create(
                "ws-1",
                &workspace,
                CreateRequest { name: Some("debian".to_string()), image_id: Some("fixture-base".to_string()), ..Default::default() },
            )
            .unwrap();
        let users = manager.in_use_by("fixture-base");
        assert_eq!(users.len(), 1);
        assert!(users[0].starts_with("debian"), "{users:?}");
        assert!(manager.in_use_by("nothing").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_deployment_flags_parse_and_refuse_a_typo() {
        assert_eq!(AccelChoice::parse("TCG").unwrap(), AccelChoice::Tcg);
        assert!(AccelChoice::parse("kvm2").unwrap_err().contains("auto, kvm, tcg"));
        assert_eq!(ShutdownChoice::parse("leave").unwrap(), ShutdownChoice::Leave);
        assert!(ShutdownChoice::parse("now").is_err());
    }
}
