//! The session hub: the live sessions, the workspaces and their persistence, and the turn queues an orchestrator drains.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// The name of the **reserved admin workspace**: the one the admin surface uses when a `docker` client
/// names none (`specs/feature-sandboxed-containers.md` §6.1).
///
/// A fixed name, not an id: the whole point is that an operator's `docker` needs nothing but the
/// context line, and a name is what a person can recognize in the workspace list. A deployment that
/// already has a workspace under this name uses it — the switches are turned on for it, and nothing
/// else about it is touched.
pub const ADMIN_WORKSPACE_NAME: &str = "harness-admin";

/// What woke a session's drive task.
///
/// The queue carries more than user messages: an autonomous goal that becomes
/// drivable (created or resumed) while the session is idle must drive too, with no
/// human turn at all. That is what makes a goal "injected whenever the conversation
/// is idle".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnRequest {
    /// The session's durable inbox has work (a queued prompt, a steering message, or both). The
    /// message itself lives in the inbox, so the wake carries no payload: the drive task claims it
    /// at the boundary it belongs to.
    Inbox,
    /// No human message: drive whatever autonomous goal is currently drivable. The
    /// orchestrator injects the goal's continuation as an attributed turn.
    Goals,
    /// No human message: a background job settled and queued a completion notice. The
    /// orchestrator delivers the pending notices (bounded by the wake budget), which is
    /// what lets an **idle** agent learn about the job without polling (spec §4.5).
    Notice,
    /// No human message: the operator asked for one **manual compaction pass** on an idle session.
    /// The orchestrator summarizes and commits the checkpoint, then stops — the request asked for a
    /// compaction, not for work, so no turn is driven. The automatic pass, which fires on context
    /// pressure inside a turn, is untouched.
    Compact,
}

/// The turn queue handed to the orchestrator for one session: its id plus the
/// receiver the drive task reads its work items from.
#[derive(Debug)]
pub struct SessionTurns {
    /// The session this turn queue belongs to.
    pub id: String,
    /// Receives the work items to drive for this session.
    pub rx: mpsc::UnboundedReceiver<TurnRequest>,
}

pub(crate) struct HubSession {
    bridge: SessionBridge,
    turns_tx: mpsc::UnboundedSender<TurnRequest>,
    /// The workspace root the session's engine was booted with, when the workspace has one.
    ///
    /// The engine owns its copy (the context engine reads instruction files through it); this is
    /// the same path kept beside the session so an HTTP request can resolve a workspace file —
    /// the image a `read_image` card shows — without going back to the database.
    workspace_root: Option<String>,
}

/// The registry of live sessions plus the persistence for their metadata.
///
/// It is cheap to clone (everything is behind `Arc`), so the orchestrator keeps
/// one handle and passes a clone to the http router. Workspace and session
/// metadata is persisted through an owned [`Database`]; each live session is a
/// [`SessionBridge`] behind an `Arc<Mutex<…>>`.
///
/// When a session is brought up live (at startup or via the API) the hub pushes
/// its turn queue onto a channel the orchestrator reads (`take_notifications`).
/// The orchestrator spawns one drive task per notification; a session is driven
/// until its turn channel closes (when the hub [`SessionHub::remove`]s it).
#[derive(Clone)]
pub struct SessionHub {
    sessions: Arc<Mutex<HashMap<String, HubSession>>>,
    started: mpsc::UnboundedSender<SessionTurns>,
    started_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<SessionTurns>>>>,
    db: Database,
    /// The injected factory that boots a session's [`SessionEngine`] (see
    /// [`EngineFactory`]). The app owns the concrete summarizer + config; the hub
    /// only calls it.
    engine_factory: EngineFactory,
    /// Every declared provider: its client and its model registry (see [`ProviderPool`]).
    ///
    /// A session's turn resolves *its* provider's client here, which is what lets sessions on
    /// different providers run in parallel: one pool, many transports, one shared tool registry.
    pool: Arc<ProviderPool>,
    /// The operator's `--force-ctx-size`, when set: it wins over every other source.
    forced_context_window: Option<u64>,
    /// The operator's **live** path policy: the agent's bash subprocesses and its
    /// filesystem tools are confined by it. Shared with the tool runtimes, so saving new
    /// restrictions takes effect on the next tool call.
    path_policy: harness_sandbox::SharedPathPolicy,
    /// The skill library (`skills/` + `pending-skills/` + `skills-settings.yml` in the
    /// database directory). It is **global** — one enablement serves every session — so the
    /// hub owns the single store the Skills tab governs and the model's tools read.
    skills: harness_skills::SkillStore,
    /// The MCP bridge: the declarations in `mcp-servers.yml` and the servers they name. It is
    /// **global** too (a bridged tool belongs to the deployment, not to a session), and it is
    /// the hub that owns it so the MCP tab can read statuses and edit declarations while the
    /// bridge runs. `harness-core` attaches the tool registry the bridged tools register into.
    mcp: Arc<harness_mcp::McpRuntime>,
    /// The system prompt every request currently carries. The deployment's configured
    /// prompt (CLI/env/config file, else the built-in default) is the baseline; a custom
    /// prompt saved from the settings modal overrides it. Read per turn, so a change lands
    /// on the next request without a restart.
    system_prompt: Arc<std::sync::RwLock<String>>,
    /// What *Reset to default* falls back to: this deployment's configured prompt, which is
    /// the built-in one unless the operator overrode it at boot.
    default_system_prompt: String,
    /// The screens: one per session, alive exactly while its screen is.
    displays: Arc<HarnessDisplays>,
    /// The deployment's GPU ceiling (`--gpu-classes`): the classes a workspace's switch may reach.
    /// Empty means the feature is off deployment-wide. Set once, at creation.
    gpu_classes: Vec<harness_sandbox::gpu::GpuClass>,
    /// The machines: the media library, the definitions, the processes and the consoles
    /// (`specs/qemu-vms-specs.md`). One manager for the deployment; a workspace's `vm` switch decides
    /// who may reach it.
    qemu: Arc<harness_qemu::QemuManager>,
    /// The container **image catalogue** (`<db>/container-images`): the store the container feature
    /// pulls into, and the list the workspace dialog's image table reads. It is held here because the
    /// operator's front end must see what the store holds, and reading it needs no manager, no runtime
    /// and no privilege — a directory of documents and content-addressed blobs.
    container_images: harness_docker_images::ImageStore,
    /// The container **manager** (`specs/feature-sandboxed-containers.md`): the lifecycle, the runtime
    /// and the network for one deployment, as `qemu` is for the machines. `None` until the deployment
    /// builds one (`with_containers`), which is what a build without the feature sees.
    containers: Option<Arc<harness_docker_containers::ContainerManager>>,
    /// Per-workspace rootless BuildKit processes. They are started only by the explicit BuildKit
    /// endpoint action and stopped when a workspace loses image-admin permission or is deleted.
    buildkit: Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor>,
    /// Whether a build may pull a base image the **store does not hold** (`specs/buildkit-support.md`
    /// §5.5). Either way the store is the daemon's registry mirror and therefore the first source.
    buildkit_pull_through: bool,
    /// Whether the deployment serves the BuildKit endpoint at all (`specs/buildkit-support.md` §7).
    /// **On by default** — BuildKit is the deployment's default build path — and `--no-buildkit`
    /// turns it off, in which case the endpoint refuses with a sentence and the legacy engine remains.
    buildkit_enabled: bool,
    /// The workspaces whose container socket is already being served, so a switch that is turned on
    /// twice does not bind twice.
    container_sockets: Arc<Mutex<std::collections::HashSet<String>>>,
    /// The deployment's **admin port** (`specs/feature-sandboxed-containers.md` §6.1), when it serves
    /// one. `None` is the default: the front end then says the admin surface is off rather than
    /// printing a `docker context` line that would not connect.
    container_admin: Option<harness_docker_admin::api::AdminEndpoint>,
}

/// Convert the persisted `path-restrictions.yml` document into the sandbox policy.
///
/// The document carries what an operator configured; the policy's **built-ins** come with the type.
/// `private_homes` is one of them and is not in the document on purpose: leaving every user's home
/// readable is not a setting anybody should be able to flip by editing a list of blocks, and a
/// deployment that needs a home for its own tooling sets the field (see its own documentation).
pub(crate) fn path_policy_from_restrictions(restrictions: &harness_database::PathRestrictions) -> harness_sandbox::PathPolicy {
    harness_sandbox::PathPolicy {
        blocked: restrictions.blocked.iter().map(std::path::PathBuf::from).collect(),
        allow_read: restrictions.allow_read.iter().map(std::path::PathBuf::from).collect(),
        allow_list_only: restrictions.allow_list_only,
        private_homes: true,
    }
}

/// Convert the sandbox policy back into the persisted document shape.
pub(crate) fn restrictions_from_policy(policy: &harness_sandbox::PathPolicy) -> harness_database::PathRestrictions {
    harness_database::PathRestrictions {
        blocked: policy.blocked.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        allow_read: policy.allow_read.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        allow_list_only: policy.allow_list_only,
    }
}

/// The stored word a `PATCH` body asked for, from either shape the API accepts
/// (`specs/full-access-specs.md` §1.1): the word itself, or a boolean for symmetry with the other
/// switches.
///
/// Anything else is refused **by name**, never guessed at: a value that silently disabled the sandbox
/// is the one failure this feature cannot have. The sentence for a workspace that already has full
/// access is [`harness_database::full_access_refusal`].
pub fn parse_full_access_request(value: &serde_json::Value) -> Result<String, String> {
    match value {
        serde_json::Value::String(word) => harness_database::parse_full_access(word),
        serde_json::Value::Bool(true) => Ok(harness_database::FULL_ACCESS_ENABLED.to_string()),
        serde_json::Value::Bool(false) => Ok(harness_database::FULL_ACCESS_DISABLED.to_string()),
        other => Err(format!("'{other}' is not a full-access value: use 'enabled' or 'disabled'")),
    }
}

/// One workspace write: every field the settings dialog can change, in one value
/// (`specs/full-access-specs.md` §4).
///
/// It replaced ten positional arguments, so a call site reads
/// `WorkspaceSettings { vm: Some(true), ..Default::default() }` instead of counting `None`s — which is
/// what makes the eleventh switch safe to add. A field left `None` is left as it is.
#[derive(Debug, Default, Clone)]
pub struct WorkspaceSettings {
    pub name: Option<String>,
    pub desktop: Option<bool>,
    pub geometry: Option<String>,
    pub gpu: Option<bool>,
    pub vm: Option<bool>,
    pub containers: Option<bool>,
    pub allowed_images: Option<Vec<harness_database::AllowedImage>>,
    pub image_admin: Option<bool>,
    pub env: Option<Vec<harness_database::EnvVar>>,
    /// `"enabled"`/`"disabled"`, or a JSON boolean; see [`parse_full_access_request`].
    pub full_access: Option<serde_json::Value>,
}

/// A refused workspace write (`specs/full-access-specs.md` §1.3, §1.4).
///
/// The sentence is the same whichever surface reads it; `conflict` is the HTTP half — a write that
/// contradicts another setting is a **409**, because the request was understood and cannot be honoured,
/// rather than a missing credential or a malformed body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceWriteError {
    pub conflict: bool,
    pub message: String,
}

impl WorkspaceWriteError {
    /// A request that contradicts another setting (`409`).
    pub fn conflict(message: impl Into<String>) -> Self {
        Self { conflict: true, message: message.into() }
    }

    /// A request that cannot be honoured at all: an unknown value, an unreadable resolution.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self { conflict: false, message: message.into() }
    }
}

impl std::fmt::Display for WorkspaceWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkspaceWriteError {}

impl SessionHub {
    /// An empty hub rooted at `db`, booting each session with `engine_factory`.
    /// Creates the notification channel the orchestrator drains via
    /// [`SessionHub::take_notifications`].
    pub fn new(db: Database, engine_factory: EngineFactory) -> Self {
        // Nothing in this process owns a screen yet, so anything under the runtime root is left over
        // from a previous run: a dead socket, a stale private `/tmp`, and one directory per session
        // that ever opened a screen. Clear them once, here, before the first screen can start.
        display_backend::sweep_runtime_dirs(&db.runtime_root());
        let (started_tx, started_rx) = mpsc::unbounded_channel();
        // Load the operator's path restrictions (best-effort: a read failure falls back to
        // the default policy — read outside, write only the workspace — and is logged).
        let restrictions = match db.load_path_restrictions() {
            Ok(restrictions) => restrictions,
            Err(err) => {
                harness_log::warn("harness-httpd", format!("could not load path-restrictions.yml: {err}; using the default policy"));
                harness_database::PathRestrictions::default()
            }
        };
        let policy = path_policy_from_restrictions(&restrictions);
        // The system prompt: a custom one saved from the settings modal wins; otherwise the
        // deployment's configured prompt (the hub starts from the built-in default and the
        // app replaces it with its resolved config).
        let default_system_prompt = harness_config::default_system_prompt().to_string();
        let system_prompt = match db.load_system_prompt() {
            Ok(Some(custom)) => custom,
            Ok(None) => default_system_prompt.clone(),
            Err(err) => {
                harness_log::warn("harness-httpd", format!("could not load system-prompt.yml: {err}; using the default prompt"));
                default_system_prompt.clone()
            }
        };
        let skills = harness_skills::SkillStore::new(db.clone());
        let mcp = harness_mcp::McpRuntime::new(db.clone());
        // A default pool over a fresh, empty tool registry. `harness-core` replaces it with the
        // pool built over the registry the harness's tools are registered into
        // (`with_provider_pool`); a hub built without one (a unit test, the standalone server)
        // simply has no providers and refuses turns, rather than guessing a transport.
        let pool = Arc::new(ProviderPool::new(
            db.clone(),
            Arc::new(Mutex::new(harness_client::tools::ToolRegistry::new())),
        ));
        // The screens' runtime resolver borrows the database; the hub itself owns it. The machine
        // manager is rooted the same way (its media, recipes, definitions and runtime state all live
        // under the database).
        let runtime_db = db.clone();
        let db_root = db.root().to_path_buf();
        SessionHub {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            started: started_tx,
            started_rx: Arc::new(Mutex::new(Some(started_rx))),
            db,
            engine_factory,
            pool,
            forced_context_window: None,
            path_policy: harness_sandbox::shared_policy(policy),
            skills,
            mcp,
            system_prompt: Arc::new(std::sync::RwLock::new(system_prompt)),
            default_system_prompt,
            displays: HarnessDisplays::new(Arc::new(move |session: &str| {
                runtime_db.session_runtime_dir(session)
            })),
            // Until an embedder says otherwise, no workspace switch can reach a GPU. The app sets
            // this from `--gpu-classes` at creation, so "no GPU" is what a forgotten wiring gives —
            // the safe direction.
            gpu_classes: Vec::new(),
            // The machine manager with the deployment's defaults (QEMU from `PATH`, `auto`
            // acceleration, the fallback network, `qemu-img` from `PATH`). The app replaces it with
            // one built from the operator's flags.
            container_images: harness_docker_images::ImageStore::new(db_root.join("container-images")),
            containers: None,
            buildkit: Arc::new(harness_docker_build::buildkit::RootlessBuildKitSupervisor::new(db_root.join("buildkit"))),
            buildkit_enabled: true,
            buildkit_pull_through: true,
            container_sockets: Arc::new(Mutex::new(std::collections::HashSet::new())),
            container_admin: None,
            qemu: Arc::new(harness_qemu::QemuManager::new(db_root)),
        }
    }

    /// Replace the machine manager (the app builds it from the operator's flags).
    pub fn with_qemu(mut self, manager: Arc<harness_qemu::QemuManager>) -> Self {
        self.qemu = manager;
        self
    }

    /// The machine manager.
    /// Give the deployment its container manager (`specs/feature-sandboxed-containers.md` §9): the
    /// lifecycle, the runtime and the workspace sockets all go through this one, as the machines do.
    pub fn with_containers(mut self, manager: Arc<harness_docker_containers::ContainerManager>) -> Self {
        self.containers = Some(manager);
        self
    }

    /// The container manager, when this deployment has one.
    pub fn container_manager(&self) -> Option<&Arc<harness_docker_containers::ContainerManager>> {
        self.containers.as_ref()
    }

    /// Replace the default per-workspace BuildKit supervisor (used by tests and embedders).
    pub fn with_buildkit(mut self, supervisor: Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor>) -> Self {
        self.buildkit = supervisor;
        self
    }

    /// The per-workspace rootless BuildKit supervisor.
    pub fn buildkit_supervisor(&self) -> &dyn harness_docker_build::buildkit::BuildKitSupervisor {
        self.buildkit.as_ref()
    }

    /// The same supervisor as an `Arc`, for the container surfaces (`/grpc`, `/session`) that hold one
    /// for the life of the server rather than borrowing the hub.
    pub fn buildkit_supervisor_arc(&self) -> Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor> {
        Arc::clone(&self.buildkit)
    }

    /// Say whether a build may pull a base image the store does not hold (`specs/buildkit-support.md`
    /// §5.5): the store is the daemon's registry mirror either way, so it is the first source, and this
    /// decides what a miss does.
    pub fn with_buildkit_pull_through(mut self, pull_through: bool) -> Self {
        self.buildkit_pull_through = pull_through;
        self
    }

    /// Whether a build may pull a base image the store does not hold.
    pub fn buildkit_pull_through(&self) -> bool {
        self.buildkit_pull_through
    }

    /// Say whether the deployment serves the BuildKit endpoint (the `--buildkit`/`--no-buildkit`
    /// switch). On unless the operator turned it off.
    pub fn with_buildkit_enabled(mut self, enabled: bool) -> Self {
        self.buildkit_enabled = enabled;
        self
    }

    /// Whether the BuildKit endpoint is served.
    pub fn buildkit_enabled(&self) -> bool {
        self.buildkit_enabled
    }

    /// Say that the deployment serves its container **admin port**, and on what port with which
    /// certificate (`specs/feature-sandboxed-containers.md` §6.1). The app calls this once, before the
    /// server starts, so `/api/container-admin` can hand the operator the real line.
    pub fn with_container_admin(mut self, endpoint: harness_docker_admin::api::AdminEndpoint) -> Self {
        self.container_admin = Some(endpoint);
        self
    }

    /// The deployment's container admin endpoint, when it serves one.
    pub fn container_admin(&self) -> Option<&harness_docker_admin::api::AdminEndpoint> {
        self.container_admin.as_ref()
    }

    /// The container image catalogue: what the store holds, for the front end's image table.
    pub fn container_images(&self) -> &harness_docker_images::ImageStore {
        &self.container_images
    }

    pub fn qemu(&self) -> &harness_qemu::QemuManager {
        &self.qemu
    }

    /// The machine manager, as the agent's tools hold it (they outlive any one call).
    pub fn qemu_manager(&self) -> Arc<harness_qemu::QemuManager> {
        Arc::clone(&self.qemu)
    }

    /// Set the deployment's GPU ceiling (the classes a workspace's switch may reach).
    pub fn with_gpu_classes(mut self, classes: Vec<harness_sandbox::gpu::GpuClass>) -> Self {
        self.gpu_classes = classes;
        self
    }

    /// The deployment's GPU ceiling.
    pub fn gpu_classes(&self) -> &[harness_sandbox::gpu::GpuClass] {
        &self.gpu_classes
    }

    /// The session screens.
    pub fn displays(&self) -> Arc<HarnessDisplays> {
        Arc::clone(&self.displays)
    }

    /// Whether this session's workspace allows a desktop at all.
    ///
    /// A workspace with the desktop disabled is an ordinary workspace — commands, files, jobs and the
    /// network are exactly the same — but no session of it starts a screen, and the screen tools are
    /// not offered to its models. The reason is the one the status and the refusal carry, so the
    /// operator reads the same sentence wherever they meet it.
    pub fn desktop_allowed(&self, session_id: &str) -> Result<(), String> {
        let session = match self.db.load_session(session_id) {
            Ok(Some(session)) => session,
            Ok(None) => return Err("this session does not exist".to_string()),
            Err(err) => return Err(err.to_string()),
        };
        let workspace = self.db.get_workspace(&session.workspace).map_err(|err| err.to_string())?;
        if workspace.desktop_enabled() {
            Ok(())
        } else if workspace.full_access_enabled() {
            // A full-access workspace has no session screen because it is *on* the operator's — the
            // refusal names that rather than telling them to switch a screen on (`§1.3`, `§2.4`).
            Err(harness_database::full_access_refusal(&workspace.name))
        } else {
            Err(format!(
                "the desktop is disabled for workspace '{}'; enable it in the workspace's settings",
                workspace.name
            ))
        }
    }

    /// Whether this session's workspace allows a desktop (the switch, without the refusal sentence).
    ///
    /// `true` when the session or its workspace cannot be read: a caller that cannot tell should keep
    /// the deployment's previous behaviour rather than silently withdrawing tools.
    pub fn workspace_allows_desktop(&self, session_id: &str) -> bool {
        self.db
            .load_session(session_id)
            .ok()
            .flatten()
            .and_then(|session| self.db.get_workspace(&session.workspace).ok())
            .map(|workspace| workspace.desktop_enabled())
            .unwrap_or(true)
    }

    /// Whether this session's workspace runs as the operator (`specs/full-access-specs.md`).
    ///
    /// `false` when the session or its workspace cannot be read: a caller that cannot tell keeps the
    /// sandbox, which is the safe direction for every layer this switch removes.
    pub fn workspace_full_access(&self, session_id: &str) -> bool {
        self.session_workspace(session_id)
            .map(|workspace| workspace.full_access_enabled())
            .unwrap_or(false)
    }

    /// The status of one session's screen, whichever backend produces it.
    pub fn desktop_status(&self, session_id: &str) -> DesktopStatus {
        let mut status = self.backend_desktop_status(session_id);
        if let Err(reason) = self.desktop_allowed(session_id) {
            // Not an error to report *instead* of the backend's status: the screen may even be
            // running (the operator disabled the desktop while it was up, and that stops it). The
            // status simply is not available, and this is why.
            status.available = false;
            status.reason = Some(reason);
        }
        status
    }

    /// What one session's screen is, before the workspace's switch is applied.
    fn backend_desktop_status(&self, session_id: &str) -> DesktopStatus {
        DesktopStatus {
            available: true,
            running: self.displays.running(session_id),
            display: display_backend::DISPLAY.to_string(),
            // Our own X socket, where the sandbox's commands find it (its `/tmp` is the session's
            // runtime directory). The RFB half has no socket of its own: it is served on this
            // process's WebSocket.
            socket: self.displays.x_socket_path(session_id).to_string_lossy().into_owned(),
            geometry: {
                // What is up, when something is: the operator asked for a size and should see the one
                // that was actually created, not the one a setting would pick now. With no screen up
                // it is the size a start *would* use — the workspace's resolution.
                let (width, height) = self
                    .displays
                    .size(session_id)
                    .unwrap_or_else(|| self.screen_size(session_id));
                format!("{width}x{height}")
            },
            reason: None,
            isolated: true,
            runtime_dir: self.db.session_runtime_dir(session_id).to_string_lossy().into_owned(),
            xauthority: display_backend::XAUTHORITY_IN_SANDBOX.to_string(),
        }
    }

    /// The size a screen for this session starts at: its workspace's resolution when it names one,
    /// else the deployment's default (`HARNESS_DESKTOP_GEOMETRY`, `1280x800` out of the box).
    ///
    /// A stored value that cannot be read (a hand-edited file) falls back to the default rather than
    /// making the screen unstartable — the same posture the deployment's own knob takes.
    pub fn screen_size(&self, session_id: &str) -> (u16, u16) {
        match self.workspace_geometry(session_id) {
            Some(geometry) => display_backend::size_of(&geometry),
            None => display_backend::screen_size(),
        }
    }

    /// Whether this session's workspace may use the GPU (the switch, resolved from the session).
    ///
    /// `false` when the session or its workspace cannot be read: a caller that cannot tell grants
    /// nothing, which is the safe direction for a device.
    pub fn workspace_gpu(&self, session_id: &str) -> bool {
        self.session_workspace(session_id).map(|workspace| workspace.gpu_enabled()).unwrap_or(false)
    }

    /// Whether this session's workspace may run virtual machines (the switch, resolved from the
    /// session).
    ///
    /// `false` when the session or its workspace cannot be read: a caller that cannot tell starts no
    /// machine, which is the safe direction for a process that outlives the request.
    pub fn workspace_vm(&self, session_id: &str) -> bool {
        self.session_workspace(session_id).map(|workspace| workspace.vm_enabled()).unwrap_or(false)
    }

    /// Whether this session's workspace may use containers (the switch, resolved from the session).
    ///
    /// `false` when the session or its workspace cannot be read: a caller that cannot tell starts no
    /// container and offers no Docker surface, which is the safe direction for a workload that would
    /// otherwise escape the workspace's allow list.
    pub fn workspace_containers(&self, session_id: &str) -> bool {
        self.session_workspace(session_id).map(|workspace| workspace.containers_enabled()).unwrap_or(false)
    }

    /// Whether this session's workspace may manage the deployment's image store (the switch, resolved
    /// from the session).
    ///
    /// Kept apart from [`Self::workspace_containers`]: running containers and managing the store the
    /// containers come from are two different grants, and a workspace may hold either without the
    /// other (§7.4). `false` when the session or its workspace cannot be read.
    pub fn workspace_image_admin(&self, session_id: &str) -> bool {
        self.session_workspace(session_id)
            .map(|workspace| workspace.image_admin_enabled())
            .unwrap_or(false)
    }

    /// The workspace a session belongs to: what every VM route is scoped to (the id its machine
    /// definitions are keyed by, and the path its target disks live under).
    pub fn workspace_for_session(&self, session_id: &str) -> Option<harness_database::Workspace> {
        self.session_workspace(session_id)
    }

    /// The resolution this session's workspace asks for, when it names one.
    pub fn workspace_geometry(&self, session_id: &str) -> Option<String> {
        self.session_workspace(session_id)
            .and_then(|workspace| workspace.desktop_geometry)
    }

    /// The workspace this session belongs to, when both records can be read.
    fn session_workspace(&self, session_id: &str) -> Option<harness_database::Workspace> {
        let session = self.db.load_session(session_id).ok().flatten()?;
        self.db.get_workspace(&session.workspace).ok()
    }

    /// Start one session's screen, at the size its workspace asks for.
    pub fn start_desktop(&self, session_id: &str) -> Result<(), String> {
        // The workspace's switch comes first: a workspace with no desktop starts no screen, and the
        // caller gets the operator's sentence rather than a size or a backend error.
        self.desktop_allowed(session_id)?;
        self.displays.start(session_id, self.screen_size(session_id))?;
        Ok(())
    }

    /// Stop one session's screen, taking its private `/tmp` and `/dev/shm`, its framebuffer and its
    /// thread with it.
    pub fn stop_desktop(&self, session_id: &str) {
        self.displays.stop(session_id);
    }

    /// Stop every session's screen: server shutdown.
    pub fn stop_all_displays(&self) {
        self.displays.stop_all();
    }

    /// Stop **every** workspace's BuildKit daemon, answering how many were running.
    ///
    /// The harness calls this on the way out, for the same reason the containers get a sweep: a
    /// `buildkitd` that outlives the harness is a RootlessKit process that still holds its workspace's
    /// state lock, and the **next** start then fails with *"failed to lock …/lock, another RootlessKit is
    /// running with the same state directory?"*. That failure is invisible where it matters — `/_ping`
    /// still says `Builder-Version: 2`, `/grpc` answers `501`, and buildx falls back to its
    /// `docker-container` driver, so the client sees a sentence about *booting a builder container* and
    /// nothing about the cause (measured).
    ///
    /// Every configured workspace is asked, not only the daemons this process started: a leftover socket
    /// and RootlessKit state directory from an earlier run are cleared by the same call, which is what
    /// makes the next start clean.
    pub fn stop_all_buildkit(&self) -> usize {
        let mut stopped = 0;
        for workspace in self.db.list_workspaces_with_archived().unwrap_or_default() {
            match self.buildkit.stop_workspace(std::path::Path::new(&workspace.path)) {
                Ok(true) => stopped += 1,
                Ok(false) => {}
                Err(err) => harness_log::warn(
                    "harness-httpd",
                    format!("BuildKit for '{}' could not be stopped at shutdown: {err}", workspace.id),
                ),
            }
        }
        if stopped > 0 {
            harness_log::info("harness-httpd", format!("stopped {stopped} BuildKit daemon(s) with the harness"));
        }
        stopped
    }

    /// The shared, live path policy handle (clone it into every tool runtime).
    pub fn path_policy(&self) -> harness_sandbox::SharedPathPolicy {
        self.path_policy.clone()
    }

    /// The policy currently in force, as the persisted document shape.
    pub fn path_restrictions(&self) -> harness_database::PathRestrictions {
        restrictions_from_policy(&harness_sandbox::policy_snapshot(&self.path_policy))
    }

    /// Replace the global path restrictions: validate them, persist
    /// `path-restrictions.yml`, and publish the new policy to every live tool runtime.
    ///
    /// A policy Landlock cannot enforce (a blocked path nested inside an allowed one) is
    /// rejected with the reason, and nothing is written.
    pub fn set_path_restrictions(&self, restrictions: harness_database::PathRestrictions) -> Result<harness_database::PathRestrictions, String> {
        let policy = path_policy_from_restrictions(&restrictions);
        policy.validate().map_err(|err| err.to_string())?;
        self.db.save_path_restrictions(&restrictions).map_err(|err| format!("could not save path-restrictions.yml: {err}"))?;
        *self.path_policy.write().expect("path policy lock poisoned") = policy;
        Ok(restrictions)
    }

    /// The global skill library.
    pub fn skills(&self) -> harness_skills::SkillStore {
        self.skills.clone()
    }

    /// The MCP bridge (declarations plus the servers they name).
    pub fn mcp(&self) -> Arc<harness_mcp::McpRuntime> {
        Arc::clone(&self.mcp)
    }

    /// The skill catalog every session shares.
    ///
    /// Skills are **global** — one library, one enablement, and enabling a skill makes it
    /// available to every session whatever workspace it works in — so there is nothing to
    /// resolve from a session id. The tools and the prompt composer both read this.
    pub fn skill_catalog(&self) -> Arc<harness_skills::SkillCatalog> {
        Arc::new(harness_skills::SkillCatalog::new(self.skills.clone()))
    }

    /// The system prompt the next request will carry.
    pub fn system_prompt(&self) -> String {
        self.system_prompt.read().expect("system prompt lock poisoned").clone()
    }

    /// What *Reset to default* restores: the prompt this deployment was configured with,
    /// which is the built-in one unless the operator overrode it at boot.
    pub fn default_system_prompt(&self) -> String {
        self.default_system_prompt.clone()
    }

    /// Replace the system prompt the agent runs with, persisting `system-prompt.yml`.
    ///
    /// `None` (or a blank prompt) clears the operator's custom prompt, so the configured
    /// default applies again. The prompt is read per turn by the drive loop, so the change
    /// lands on the next request without a restart.
    pub fn set_system_prompt(&self, prompt: Option<String>) -> Result<String, String> {
        let effective = match prompt.map(|prompt| prompt.trim().to_string()).filter(|prompt| !prompt.is_empty()) {
            Some(prompt) => {
                self.db.save_system_prompt(Some(&prompt)).map_err(|err| format!("could not save system-prompt.yml: {err}"))?;
                prompt
            }
            None => {
                self.db.save_system_prompt(None).map_err(|err| format!("could not clear system-prompt.yml: {err}"))?;
                self.default_system_prompt.clone()
            }
        };
        *self.system_prompt.write().expect("system prompt lock poisoned") = effective.clone();
        Ok(effective)
    }

    /// Wire the system prompt this deployment was configured with (the app's resolved
    /// config: `--system-prompt`, the env var, the config file, else the built-in default).
    ///
    /// A custom prompt loaded from `system-prompt.yml` still wins; this is the fallback a
    /// reset restores.
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return self;
        }
        self.default_system_prompt = prompt.to_string();
        let mut current = self.system_prompt.write().expect("system prompt lock poisoned");
        // Only replace what is in force when it is still the built-in default: a custom
        // prompt (or an earlier wiring) must not be overwritten by the fallback.
        if *current == harness_config::default_system_prompt() {
            *current = prompt.to_string();
        }
        drop(current);
        self
    }

    /// Wire the operator's **provider pool**: every declared provider's client and model registry.
    ///
    /// `harness-core` builds it over the shared tool registry and hands it here, so the hub
    /// resolves a session's transport per turn from the same pool the settings API governs.
    pub fn with_provider_pool(mut self, pool: Arc<ProviderPool>) -> Self {
        self.pool = pool;
        self
    }

    /// The provider pool (a cheap, clonable handle).
    pub fn provider_pool(&self) -> Arc<ProviderPool> {
        Arc::clone(&self.pool)
    }

    /// Wire the operator's `--force-ctx-size`, which wins over every other source.
    pub fn with_forced_context_window(mut self, forced: Option<u64>) -> Self {
        self.forced_context_window = forced;
        self
    }

    /// The context window a session's (`provider`, `model`) is measured against.
    ///
    /// Resolution order: the operator's `--force-ctx-size`, then the saved `models-settings.yml`
    /// entry for that exact (`provider`, `model`), then the window the provider advertises for it,
    /// then the built-in default.
    ///
    /// There is deliberately **no fallback model**: a session without a route is not measured
    /// against some other model's window — it has none, and cannot run (see
    /// [`SessionHub::client_for`]).
    pub fn resolved_context_window(&self, provider: Option<&str>, model: Option<&str>) -> u64 {
        if let Some(forced) = self.forced_context_window {
            return forced;
        }
        let provider = provider.map(str::trim).filter(|provider| !provider.is_empty());
        let model = model.map(str::trim).filter(|model| !model.is_empty());
        let (Some(provider), Some(model)) = (provider, model) else {
            return DEFAULT_CONTEXT_WINDOW;
        };
        self.model_context_length(provider, model)
            .or_else(|| self.pool.cached_window(provider, model))
            .unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }

    /// The client a session's provider sends through, or `None` when it is undeclared.
    ///
    /// `None` is the "no route" answer a turn refuses on: the harness keeps no default model, so
    /// there is nothing sensible to fall back to.
    pub fn client_for(&self, provider: Option<&str>) -> Option<Arc<harness_client::OpenAiClient>> {
        let provider = provider.map(str::trim).filter(|provider| !provider.is_empty())?;
        self.pool.client_for(provider)
    }

    /// Re-resolve every live session's context window and broadcast it.
    ///
    /// Called when the operator changes a model setting, drops one, or edits a provider: the status
    /// bar's denominator is read from the session, so without this it would keep the old window
    /// until that session's next turn.
    pub fn reapply_context_windows(&self) {
        let guard = self.sessions.lock().expect("sessions mutex poisoned");
        for entry in guard.values() {
            let model = entry.bridge.model();
            let provider = entry.bridge.provider();
            entry.bridge.set_context_window(self.resolved_context_window(provider.as_deref(), model.as_deref()));
        }
    }

    /// One provider's model registry, served from its TTL cache when it is still fresh.
    pub async fn provider_models(&self, provider: &str, refresh: bool) -> Vec<ProviderModel> {
        self.pool.models(provider, refresh).await
    }

    /// Collect every declared provider's registry now, ignoring cached copies (startup warm-up).
    pub async fn warm_provider_models(&self) {
        self.pool.warm().await;
        // A provider that advertises context windows changes the resolution for its models, so
        // live sessions re-resolve now instead of keeping the default.
        self.reapply_context_windows();
    }

    /// An empty hub rooted at `db`, booting each session with the stub summarizer.
    /// Used by the standalone server (tests that only check the offline bundle).
    pub fn throwaway(db: Database) -> Self {
        Self::new(db, SessionEngine::default_factory())
    }

    /// The persistence handle (clonable and cheap).
    pub fn database(&self) -> Database {
        self.db.clone()
    }

    // --- Per-model settings (`models-settings.yml`) -------------------------

    /// The saved per-model settings (empty when the file does not exist).
    pub fn load_model_settings(&self) -> harness_database::ModelSettings {
        self.db.load_model_settings().unwrap_or_default()
    }

    /// Insert or replace one model's settings, returning the resulting document.
    pub fn upsert_model_setting(&self, setting: harness_database::ModelSetting) -> Result<harness_database::ModelSettings, String> {
        let saved = self.db.upsert_model_setting(setting).map_err(|e| e.to_string())?;
        // The saved window/gate applies from now on, so live sessions on that route re-resolve.
        self.reapply_context_windows();
        Ok(saved)
    }

    /// Remove one model's settings, returning the resulting document.
    pub fn remove_model_setting(&self, provider: &str, id: &str) -> Result<harness_database::ModelSettings, String> {
        let saved = self.db.remove_model_setting(provider, id).map_err(|e| e.to_string())?;
        self.reapply_context_windows();
        Ok(saved)
    }

    /// Insert or replace one provider, returning the resulting document.
    pub fn upsert_provider(&self, provider: harness_database::Provider) -> Result<harness_database::ModelSettings, String> {
        let id = provider.id.clone();
        let saved = self.db.upsert_provider(provider).map_err(|e| e.to_string())?;
        // The URL or key may have changed: drop the cached client and registry so the next turn
        // rebuilds from the new declaration.
        self.pool.invalidate(&id);
        self.reapply_context_windows();
        Ok(saved)
    }

    /// Remove one provider (and its models), returning the resulting document.
    pub fn remove_provider(&self, id: &str) -> Result<harness_database::ModelSettings, String> {
        let saved = self.db.remove_provider(id).map_err(|e| e.to_string())?;
        self.pool.invalidate(id);
        self.reapply_context_windows();
        Ok(saved)
    }

    /// The saved context window for (`provider`, `model`), if the operator configured one.
    pub fn model_context_length(&self, provider: &str, model: &str) -> Option<u64> {
        self.db.model_context_length(provider, model)
    }

    /// The saved vision capability for (`provider`, `model`), if the operator configured one.
    pub fn model_vision(&self, provider: &str, model: &str) -> Option<bool> {
        self.db.model_vision(provider, model)
    }


    /// Store one uploaded image attachment for a session (content-addressed, per session).
    pub fn store_attachment(&self, session: &str, bytes: &[u8], extension: &str) -> Result<std::path::PathBuf, String> {
        self.db
            .write_attachment(session, bytes, extension)
            .map_err(|err| err.to_string())
    }

    /// The path of one stored attachment, for the route that serves it to the browser.
    /// Refuses anything that is not a plain file name (see `Database::attachment_path`).
    pub fn attachment_path(&self, session: &str, name: &str) -> Option<std::path::PathBuf> {
        self.db.attachment_path(session, name)
    }

    /// Take the orchestrator's notification receiver (once). Drives the spawn
    /// loop: each notification starts a new session's drive task.
    pub fn take_notifications(&self) -> mpsc::UnboundedReceiver<SessionTurns> {
        self.started_rx.lock().expect("started rx poisoned").take().expect("notifications receiver already taken")
    }

    /// Bring a session up live: boot its [`SessionEngine`] from the persisted event
    /// log (replaying it), build its bridge, register it and return its id. Its turn
    /// queue is pushed onto the orchestrator's channel (see
    /// [`SessionHub::take_notifications`]) so a running spawn loop picks it up —
    /// both at startup and for a session created via the API afterwards.
    pub fn register_live(&self, db_session: harness_database::Session) -> String {
        let id = db_session.id.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        // Resolve the workspace root so the context engine can load instruction files.
        let workspace_root = self
            .db
            .list_workspaces()
            .unwrap_or_default()
            .into_iter()
            .find(|w| w.id == db_session.workspace)
            .map(|w| w.path);
        let seed = EngineSeed {
            id: db_session.id.clone(),
            workspace: db_session.workspace.clone(),
            name: db_session.name.clone(),
            model: db_session.model.clone(),
            provider: db_session.provider.clone(),
            created: db_session.created.clone(),
            workspace_root: workspace_root.clone(),
        };
        let sender = broadcast::channel(4096).0;
        // Boot an empty engine, then replay the persisted event log into it.
        let mut engine = (self.engine_factory)(seed, sender);
        engine.restore(&db_session.events);
        // Pin the window this session is measured against *now*, so a session that
        // has not run a turn since the operator changed a setting still reports (and
        // measures against) the resolved size instead of the built-in default.
        let window = self.resolved_context_window(db_session.provider.as_deref(), db_session.model.as_deref());
        engine.set_context_window(window);
        // Say what was resolved and from which route: a window that looks wrong is then
        // diagnosable straight from the log (`--force-ctx-size`? the saved setting? the provider's
        // advertised window?).
        harness_log::info(
            "harness-httpd",
            format!(
                "session {id} context window: {window} tokens (provider {:?}, model {:?})",
                db_session.provider, db_session.model,
            ),
        );
        let bridge = SessionBridge::new(engine);
        // A settled background job wakes this queue, so the drive task learns about it
        // while it is idle instead of waiting for the next user message.
        bridge.attach_turns(tx.clone());
        self.sessions
            .lock()
            .expect("sessions mutex poisoned")
            .insert(id.clone(), HubSession { bridge: bridge.clone(), turns_tx: tx, workspace_root });
        // Buffered on an unbounded channel, so registering before the spawn loop
        // starts (at startup) is not a loss — the loop drains everything.
        let _ = self.started.send(SessionTurns { id: id.clone(), rx });
        id
    }

    /// Enqueue a user message on a session, recording the route it runs on.
    ///
    /// A blank value means *no* change: forwarding `""` as the model is a 400 on strict providers,
    /// and an empty provider is not a provider.
    pub fn enqueue_turn(
        &self,
        id: &str,
        text: String,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<(), String> {
        self.enqueue_turn_with_images(id, text, provider, model, Vec::new())
    }

    /// [`SessionHub::enqueue_turn`] with images attached to the message.
    pub fn enqueue_turn_with_images(
        &self,
        id: &str,
        text: String,
        provider: Option<String>,
        model: Option<String>,
        images: Vec<ImageAttachment>,
    ) -> Result<(), String> {
        self.enqueue_message(id, text, images, harness_surface::InboxTarget::NextTurn, provider, model).map(|_| ())
    }

    /// The route a session is currently set to run on: (`provider`, `model`), either half possibly
    /// still unset. `None` when there is no such session.
    pub fn session_route(&self, id: &str) -> Option<(Option<String>, Option<String>)> {
        let guard = self.sessions.lock().expect("sessions mutex poisoned");
        let entry = guard.get(id)?;
        Some((entry.bridge.provider(), entry.bridge.model()))
    }

    /// Adopt the (`provider`, `model`) a request carries as the session's route.
    ///
    /// **The route belongs to the session, and it travels with the request that is about to use
    /// it.** A message the operator sends has always carried one; an autonomous goal needs the same
    /// thing, because a session that has never been sent a message has no route on the server at all
    /// — the composer's pick is in the browser until something hands it over. Without this, resuming
    /// a goal on a fresh session activated a goal that had no model to run on and simply sat there.
    ///
    /// Half a route is not a route, but a blank half is also not a *clearing*: a caller that names
    /// only one half leaves the other as it was, exactly like a send does. `Ok(())` when there is
    /// nothing to adopt.
    pub fn adopt_route(&self, id: &str, provider: Option<&str>, model: Option<&str>) -> Result<(), String> {
        let provider = provider.map(str::trim).filter(|p| !p.is_empty());
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        if provider.is_none() && model.is_none() {
            return Ok(());
        }
        let guard = self.sessions.lock().expect("sessions mutex poisoned");
        let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
        if let Some(p) = provider {
            entry.bridge.set_provider(Some(p.to_string()));
        }
        if let Some(m) = model {
            entry.bridge.set_model(Some(m.to_string()));
        }
        Ok(())
    }

    /// Add one message to the session's durable inbox and wake its drive task, returning the
    /// pending item's id.
    ///
    /// `target` **is** the scheduling decision, and it is the whole difference between the
    /// composer's two actions: [`harness_surface::InboxTarget::NextStep`] joins the running turn at
    /// its next step boundary (the agent picks it up without the in-flight request being
    /// interrupted), while [`harness_surface::InboxTarget::NextTurn`] waits for its own turn. The
    /// message is parked in the inbox — durable, editable, removable — and only becomes a transcript
    /// node when the drive loop claims it.
    pub fn enqueue_message(
        &self,
        id: &str,
        text: String,
        images: Vec<ImageAttachment>,
        target: harness_surface::InboxTarget,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<String, String> {
        // **The message's route is the session's route from here on** (see `adopt_route`): the
        // composer's pick travels with the send that uses it, so a session that is handed a message
        // is handed the model to run it on in the same request.
        self.adopt_route(id, provider.as_deref(), model.as_deref())?;
        // The lock is released before the session is written (see `persist_pending`), so the
        // mutation and the wake happen in a scope of their own.
        let item_id = {
            let guard = self.sessions.lock().expect("sessions mutex poisoned");
            let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
            // A new instruction **is** the operator asking for work: it releases a stop's hold, and
            // the message it was holding goes first because it was written first.
            entry.bridge.release_inbox();
            let item_id = format!("msg-{}", harness_surface::SurfaceUuid::new_v4());
            entry.bridge.inbox_append(
                target,
                harness_surface::PendingMessage {
                    id: item_id.clone(),
                    text,
                    images,
                    source: harness_surface::PendingSource::User,
                },
            );
            entry
                .turns_tx
                .send(TurnRequest::Inbox)
                .map_err(|e| format!("failed to enqueue work on '{id}': {e}"))?;
            item_id
        };
        self.persist_pending(id, "took a message the operator handed over");
        Ok(item_id)
    }

    /// Write the session to disk after an **inbox** mutation, warning (never failing) when it cannot.
    ///
    /// A pending message, an edit of one, a removal, a steer: each is the operator's own input, and
    /// the session file is what a restart reads. The log append alone leaves it in memory until the
    /// drive task happens to persist — and the drive task is *busy* during the very window this
    /// matters in, because a tool round can run for minutes: a restart in that window lost the
    /// message silently, with the operator's row still on screen before it.
    fn persist_pending(&self, id: &str, what: &str) {
        if let Err(err) = self.persist(id) {
            harness_log::warn(
                "harness-httpd",
                format!("{what} on {id}, but the session file could not be written: {err}"),
            );
        }
    }

    /// Move one queued prompt onto the running turn's steering list, waking the session when it is
    /// idle (a steer with no running turn simply opens one).
    ///
    /// Like a new instruction, this is the operator asking for work, so it releases a stop's hold —
    /// otherwise steering a message a stop was holding would be a click that did nothing.
    pub fn steer_message(&self, id: &str, item_id: &str) -> Result<(), String> {
        {
            let guard = self.sessions.lock().expect("sessions mutex poisoned");
            let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
            if !entry.bridge.inbox_steer(item_id) {
                return Err("the message is no longer queued".to_string());
            }
            entry.bridge.release_inbox();
            let _ = entry.turns_tx.send(TurnRequest::Inbox);
        }
        self.persist_pending(id, "steered a waiting message into the running turn");
        Ok(())
    }

    /// Edit one pending message's text in place, keeping its identity and images.
    ///
    /// Text only, like the reference implementation's queue edits: an attachment change re-uploads
    /// bytes, and a pending item's identity must survive the edit so a later claim still addresses
    /// the same message.
    pub fn edit_message(&self, id: &str, item_id: &str, text: String) -> Result<(), String> {
        {
            let guard = self.sessions.lock().expect("sessions mutex poisoned");
            let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
            let inbox = entry.bridge.inbox();
            let Some(existing) = inbox
                .next_turn
                .iter()
                .chain(inbox.next_step.iter())
                .find(|message| message.id == item_id)
                .cloned()
            else {
                return Err("the message is no longer pending".to_string());
            };
            let message = harness_surface::PendingMessage { text, ..existing };
            if !entry.bridge.inbox_replace(item_id, message) {
                return Err("the message is no longer pending".to_string());
            }
        }
        self.persist_pending(id, "edited a waiting message");
        Ok(())
    }

    /// Remove one pending message. Returns an error when it is no longer pending.
    pub fn remove_message(&self, id: &str, item_id: &str) -> Result<(), String> {
        {
            let guard = self.sessions.lock().expect("sessions mutex poisoned");
            let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
            if !entry.bridge.inbox_remove(item_id) {
                return Err("the message is no longer pending".to_string());
            }
        }
        self.persist_pending(id, "dropped a waiting message");
        Ok(())
    }

    /// Wake a session's drive task for work its **durable inbox already holds**, with no new
    /// message.
    ///
    /// This is start-up's: a session the operator left messages in is brought back live by
    /// `load_existing`, and its drive task would otherwise park on an empty turn queue with the
    /// operator's words sitting on screen, unread, until they typed something else. A session the
    /// API creates or forks does not need it — the hand-over that filled its queue sent its own
    /// wake.
    ///
    /// A **held** inbox is left alone by the caller: a stop keeps the queue, and resuming it on the
    /// next boot is exactly what the operator asked not to happen. (`inbox_claim` refuses a held
    /// inbox anyway, so a stray wake is harmless rather than wrong.)
    pub fn wake_inbox(&self, id: &str) -> Result<(), String> {
        let guard = self.sessions.lock().expect("sessions mutex poisoned");
        let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
        entry
            .turns_tx
            .send(TurnRequest::Inbox)
            .map_err(|e| format!("failed to wake '{id}' for its pending messages: {e}"))
    }

    /// Ask a session to run **one manual compaction pass**, now.
    ///
    /// The operator presses *Compress context* in the sidebar; the pass itself runs in the session's
    /// drive task (the same place the automatic one runs), so the engine lock is not held across the
    /// summarizer's model call and the live compaction view reaches the browser as usual.
    ///
    /// It is refused, with a sentence the operator can act on, when the session **is working** (a
    /// pass would race the turn that is writing the context) or when it has **no conversation yet**
    /// (there is nothing to summarize). Both are checked here, not only in the UI: the API is a door
    /// like any other, and the drive task must never be woken for a pass that cannot mean anything.
    pub fn compact_session(&self, id: &str) -> Result<(), String> {
        // The bridge is cloned out of the registry before it is asked anything, so the sessions lock
        // is never held while the session's own engine lock is taken.
        let bridge = self.get_bridge(id).ok_or_else(|| format!("unknown session '{id}'"))?;
        if bridge.sending() {
            return Err("this session is working: stop it or wait for the turn to finish, then compress the context".to_string());
        }
        if bridge.messages().is_empty() {
            return Err("this session has no conversation yet: there is no context to compress".to_string());
        }
        let guard = self.sessions.lock().expect("sessions mutex poisoned");
        let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
        entry
            .turns_tx
            .send(TurnRequest::Compact)
            .map_err(|e| format!("failed to ask '{id}' to compress its context: {e}"))
    }

    /// Wake a session's drive task to work on its autonomous goals, with no human
    /// turn.
    ///
    /// The goal REST surface calls this whenever a goal becomes drivable — created,
    /// or resumed — so an idle session starts (or resumes) the agent's autonomous
    /// work immediately instead of waiting for the user to type something. The
    /// drive task injects the goal as an attributed continuation turn; if nothing
    /// is drivable it simply returns.
    pub fn enqueue_goal_drive(&self, id: &str) -> Result<(), String> {
        {
            let guard = self.sessions.lock().expect("sessions mutex poisoned");
            let entry = guard.get(id).ok_or_else(|| format!("unknown session '{id}'"))?;
            // Resuming or creating a drivable goal **is** the operator asking for work, exactly like
            // a new instruction: it releases a stop's hold. Without this, activating a goal on a
            // stopped session left the queue held, and the messages the operator could see waiting
            // never ran.
            entry.bridge.release_inbox();
            entry
                .turns_tx
                .send(TurnRequest::Goals)
                .map_err(|e| format!("failed to enqueue a goal drive on '{id}': {e}"))?;
        }
        // The release is the operator's own queue state, so it is written like every other inbox
        // mutation: a session that comes back from a restart must not still be holding a queue the
        // operator had already let go of.
        self.persist_pending(id, "released a stopped queue for a goal drive");
        Ok(())
    }

    /// Ask a session's in-flight turn to stop.
    pub fn stop(&self, id: &str) {
        let Some(bridge) = self.get_bridge(id) else {
            return;
        };
        bridge.request_stop();
        // **The screen goes with the stop.** A screen is part of what the session was doing: it
        // holds an X server, a framebuffer and the session's private `/tmp`, and it is painted only
        // while the session works. Left to the session's own lifetime instead, it outlived the work
        // — found live by asking a session for `gnome-calculator`, stopping it, and watching
        // `GET /api/desktop` still report `running: true` (with the app still on the screen) long
        // after the session went idle. Stopping a session whose screen is not up is a no-op, so the
        // Stop button can be pressed again without consequence, and a *deleted* session already
        // takes its screen with it (`remove`).
        self.stop_desktop(id);
        // **Stop means stopped.** The user asked this session to stop working, so any
        // autonomous goal it was driving is paused with it: leaving the goal Active (even
        // disarmed) would let the next user turn pick the work back up, which is exactly what
        // the user did not ask for. The paused state is persisted here, because a goal
        // transition is a log event and the session file is only written when someone asks.
        let paused = bridge.pause_active_goals("the user stopped this session");
        // …and the same goes for input the harness is already holding. Every handed-over message
        // has a wake behind it in the drive task's queue, so without this the stopped turn would
        // unwind straight into the next pending message. The hold is durable: it survives the
        // restart a stop often precedes, and only the operator's next instruction (or an explicit
        // steer) releases it. The hold reaches **job notices** too (the bridge's sink and
        // `deliver_job_notices` both check it): stopping the screen kills the applications on it, so
        // their settles arrive right after the stop, and waking on one would start the very turn the
        // operator stopped — and bring the desktop back up.
        //
        // Steering that never reached a step boundary goes back on the queue first: the turn it was
        // steering into is over, so it is an ordinary pending prompt — the row stops claiming a
        // running turn, and it is claimed in its own turn, in order, ahead of anything queued later
        // and ahead of any goal round.
        bridge.demote_steering();
        bridge.hold_inbox();
        match self.persist(id) {
            Ok(()) => harness_log::info(
                "harness-httpd",
                format!("stop requested for {id}: paused {paused} active goal(s); inbox held"),
            ),
            Err(err) => harness_log::warn(
                "harness-httpd",
                format!("stop requested for {id}: paused {paused} goal(s) and held the inbox, but could not persist: {err}"),
            ),
        }
    }

    /// One older page of a session's conversation: the rows just before `before_seq`, with the
    /// transcript slice that goes with them. `None` for an unknown session or nothing older.
    pub fn page_before(&self, id: &str, before_seq: SeqNo, max_rows: usize) -> Option<Page> {
        self.get_bridge(id).and_then(|bridge| bridge.page_before(before_seq, max_rows))
    }

    /// The current snapshot of a session, if it is live.
    pub fn snapshot(&self, id: &str) -> Option<Session> {
        self.sessions.lock().expect("sessions mutex poisoned").get(id).map(|e| e.bridge.snapshot())
    }

    /// The live bridge of a session, if any.
    pub fn get_bridge(&self, id: &str) -> Option<SessionBridge> {
        self.sessions.lock().expect("sessions mutex poisoned").get(id).map(|e| e.bridge.clone())
    }

    /// The workspace root a live session was booted with (`None` for an unknown session, or one
    /// whose workspace has no directory on disk).
    pub fn workspace_root(&self, id: &str) -> Option<String> {
        self.sessions.lock().expect("sessions mutex poisoned").get(id).and_then(|entry| entry.workspace_root.clone())
    }

    /// Persist any goal-state change of a session **and save it**, so a goal created or
    /// transitioned through the REST surface survives a restart.
    ///
    /// `GoalChange` is a log event like any other: appending it leaves it in memory until the
    /// session is written. A goal the operator (or the agent) made and a restart lost is worse than
    /// one that never appeared — the browser showed it from the registry, and it was simply gone
    /// afterwards.
    pub fn persist_goals(&self, id: &str) -> Result<(), String> {
        match self.get_bridge(id) {
            Some(bridge) => {
                bridge.persist_goals();
                self.persist(id)
            }
            None => Err(format!("unknown session '{id}'")),
        }
    }

    /// Persist a live session to the database, using its current in-memory
    /// conversation (the event log). The orchestrator calls this after each
    /// completed message (never mid-stream) so a restart can replay the log.
    pub fn persist(&self, id: &str) -> Result<(), String> {
        match self.get_bridge(id) {
            Some(bridge) => self.db.save_session(&bridge.persist()).map_err(|e| e.to_string()),
            None => Err(format!("unknown session '{id}'")),
        }
    }

    /// Remove a live session: dropping its turn channel lets its drive task exit
    /// cleanly (its `rx.recv()` then returns `None`). No notification is needed
    /// — the task self-terminates. Any background job the session started is torn
    /// down with it, so its process tree never outlives the session.
    pub fn remove(&self, id: &str) {
        if let Some(entry) = self.sessions.lock().expect("sessions mutex poisoned").remove(id) {
            entry.bridge.shutdown_jobs();
        }
        // The screen dies with the session. Without this a deleted session kept its screen (and
        // with it a `/tmp`, a `/dev/shm` and a framebuffer on the host) alive and serving nobody —
        // and the spec's lifetime rule is the opposite: the directories exist only while the screen
        // does (`specs/new-feature-fs-redirection.md` §6). Found by the real-model run:
        // `DELETE /api/sessions/{id}` removed the row and killed the jobs, and the screen and its
        // runtime directory stayed.
        self.stop_desktop(id);
    }

    /// Stop every background job of every live session (server shutdown).
    pub fn shutdown_jobs(&self) {
        let bridges: Vec<SessionBridge> = self
            .sessions
            .lock()
            .expect("sessions mutex poisoned")
            .values()
            .map(|entry| entry.bridge.clone())
            .collect();
        for bridge in bridges {
            bridge.shutdown_jobs();
        }
    }

    /// The ids of all currently live sessions.
    pub fn live_ids(&self) -> Vec<String> {
        self.sessions.lock().expect("sessions mutex poisoned").keys().cloned().collect()
    }

    // --- Workspace + session metadata (persisted through `db`) --------------

    /// All workspaces, newest first.
    pub fn list_workspaces(&self) -> Vec<harness_database::Workspace> {
        self.db.list_workspaces().unwrap_or_default()
    }

    /// The root `path` of `workspace_id`, if it exists. The session's tools resolve
    /// their working directory from this (the workspace is created through the API).
    pub fn workspace_path(&self, workspace_id: &str) -> Option<String> {
        self.list_workspaces().into_iter().find(|w| w.id == workspace_id).map(|w| w.path)
    }

    /// Create a workspace and persist it.
    pub fn create_workspace(&self, name: &str, path: &str) -> Result<harness_database::Workspace, String> {
        self.create_workspace_with_root(name, path, false)
    }

    /// [`SessionHub::create_workspace`] with the operator's answer to "create this directory?": when
    /// `create_root` is set, a root that is not there is created (with its parents) first.
    pub fn create_workspace_with_root(
        &self,
        name: &str,
        path: &str,
        create_root: bool,
    ) -> Result<harness_database::Workspace, String> {
        self.db
            .create_workspace_with_root(name, path, create_root)
            .map_err(|e| e.to_string())
    }

    /// Rename a workspace.
    pub fn rename_workspace(&self, id: &str, name: &str) -> Result<(), String> {
        self.db.rename_workspace(id, name).map_err(|e| e.to_string())
    }

    /// Configure a workspace: rename it, switch any of its features, or both.
    pub fn configure_workspace(
        &self,
        id: &str,
        settings: WorkspaceSettings,
    ) -> Result<harness_database::Workspace, WorkspaceWriteError> {
        // The resolution is validated here — the database stores what it is given, and a value that
        // cannot be a screen must be refused with a sentence rather than written down.
        let geometry = match settings.geometry.as_deref() {
            Some(raw) => Some(display_backend::normalize_geometry(raw).map_err(WorkspaceWriteError::invalid)?),
            None => None,
        };
        let before = self.db.get_workspace(id).ok();
        // Full access is resolved **before** anything is written, because it decides what the other
        // switches mean (`specs/full-access-specs.md` §1.3): with it on, a request that turns one of
        // them on is refused rather than stored, so the operator's configuration survives the round
        // trip through full access.
        let requested = match settings.full_access.as_ref() {
            Some(value) => Some(parse_full_access_request(value).map_err(WorkspaceWriteError::invalid)?),
            None => None,
        };
        let full_access_on = match requested.as_deref() {
            Some(word) => word == harness_database::FULL_ACCESS_ENABLED,
            None => before.as_ref().map(|ws| ws.full_access_enabled()).unwrap_or(false),
        };
        let name = settings.name.as_deref().or_else(|| before.as_ref().map(|ws| ws.name.as_str()));
        if full_access_on {
            if requested.as_deref() == Some(harness_database::FULL_ACCESS_ENABLED)
                && name == Some(ADMIN_WORKSPACE_NAME)
            {
                // The reserved admin workspace is the operator's own `docker` door: its containers must
                // keep working exactly as they do now (`§1.4`).
                return Err(WorkspaceWriteError::conflict(format!(
                    "the reserved '{ADMIN_WORKSPACE_NAME}' workspace cannot have full access: it is the \
                     operator's own docker door, and its containers must keep working"
                )));
            }
            if settings.desktop == Some(true)
                || settings.gpu == Some(true)
                || settings.vm == Some(true)
                || settings.containers == Some(true)
                || settings.image_admin == Some(true)
            {
                return Err(WorkspaceWriteError::conflict(harness_database::full_access_refusal(name.unwrap_or(id))));
            }
        }
        let workspace = self
            .db
            .configure_workspace(
                id,
                settings.name.as_deref(),
                settings.desktop,
                geometry.as_deref(),
                settings.gpu,
                settings.vm,
                settings.containers,
                settings.allowed_images,
                settings.image_admin,
                settings.env,
                requested.as_deref(),
            )
            .map_err(|err| WorkspaceWriteError::invalid(err.to_string()))?;
        // Switching full access **on** is the one write that takes things away: the sandbox's own
        // surfaces cannot be *in* this workspace (`§1.3`), and leaving a screen, a machine, a container
        // or a build daemon running behind a switch nobody can see is a leak — the confirmation says it
        // happens (`§5.4`).
        let full_access_turned_on = full_access_on
            && !before.as_ref().map(|ws| ws.full_access_enabled()).unwrap_or(false);
        let resolution_changed =
            before.as_ref().and_then(|ws| ws.desktop_geometry.as_deref()) != workspace.desktop_geometry.as_deref();
        // The switches are read through the **effective** accessors, because full access supersedes
        // them: a workspace that just gained it has no containers whatever the stored value says.
        if !workspace.containers_enabled() || !workspace.image_admin_enabled() {
            if let Err(err) = self
                .buildkit
                .stop_workspace(std::path::Path::new(&workspace.path))
            {
                harness_log::warn("harness-httpd", format!("BuildKit for '{}' could not be stopped after a policy change: {err}", workspace.id));
            }
        }
        // A **BuildKit** daemon's store bridge is a snapshot of the allow list (`specs/buildkit-support.md`
        // §5.5): its registry answers what the workspace was allowed when it started. So an edit to the
        // list stops the daemon, and the next build starts one that answers the new list — the same rule
        // the switches already follow, and the reason a revoked image cannot be pulled from a daemon
        // that was started before the revocation.
        if before.as_ref().map(|ws| &ws.allowed_images) != Some(&workspace.allowed_images) {
            if let Err(err) = self.buildkit.stop_workspace(std::path::Path::new(&workspace.path)) {
                harness_log::warn("harness-httpd", format!("BuildKit for '{}' could not be stopped after an allow-list change: {err}", workspace.id));
            }
        }
        // The GPU switch needs no teardown: a device node is a bind in the command's own namespace,
        // so a command that was started while the switch was on keeps what it was born with (as a
        // background job should), and the next one is born without it. Nothing outlives a command
        // here, unlike a screen.
        // The container switch is the workspace's **door**: turning it on binds the socket its commands
        // and its agent talk to, and turning it off takes the socket away (`§6.1`). Done here, on the
        // same write as every other attribute, so the file and the door never disagree.
        if let Some(containers) = settings.containers {
            if containers {
                if let Err(err) = self.start_container_socket(&workspace.id) {
                    harness_log::warn(
                        "harness-httpd",
                        format!("the container socket for '{}' could not be served: {err}", workspace.id),
                    );
                }
            } else {
                self.stop_container_socket(&workspace.id);
            }
        }
        if full_access_turned_on {
            // Full access is the **absence** of all of this: take the door away, stop the containers
            // behind it, stop the machines whose manager this workspace can no longer reach, and stop
            // the screens its sessions will never be offered again (`§2.4`, `§2.6`, `§2.7`).
            self.stop_container_socket(&workspace.id);
            self.stop_workspace_containers(&workspace.id);
            self.qemu().stop_workspace(&workspace.id);
        }
        if settings.desktop == Some(false) || resolution_changed || full_access_turned_on {
            // "No session of this workspace has a desktop" has to be true of the sessions that have
            // one right now, not only of the next ones: disabling it stops what is up, exactly as the
            // Desktop tab's own Stop does. A resolution change stops them for a related reason — a
            // screen's size is fixed when it is created (the framebuffer is allocated then), so the
            // new size applies to the next screen rather than pretending to resize a running one.
            for session in self.db.list_sessions(id).unwrap_or_default() {
                self.stop_desktop(&session.id);
            }
        }
        Ok(workspace)
    }

    /// Stop every container a workspace has running (`specs/full-access-specs.md` §2.7).
    ///
    /// Called when full access is switched on: the containers tab and the container tools are gone, so
    /// a container still running would be a workload nobody can see. They are **stopped**, not removed:
    /// the records and the volumes are still there if the operator turns full access back off.
    fn stop_workspace_containers(&self, workspace_id: &str) {
        let Some(manager) = self.container_manager() else {
            return;
        };
        let Ok(workspace) = self.db.get_workspace(workspace_id) else {
            return;
        };
        let reference = harness_docker_containers::WorkspaceRef {
            id: workspace.id.clone(),
            root: std::path::PathBuf::from(&workspace.path),
        };
        let records = match manager.list(&reference) {
            Ok(records) => records,
            Err(err) => {
                harness_log::warn(
                    "harness-httpd",
                    format!("cannot list the containers of '{}': {err}", workspace.id),
                );
                return;
            }
        };
        for record in records.iter().filter(|record| record.status.is_running()) {
            if let Err(err) = manager.stop(&reference, &record.id, harness_docker_containers::DEFAULT_GRACE) {
                harness_log::warn(
                    "harness-httpd",
                    format!(
                        "container '{}' of workspace '{}' could not be stopped: {err}",
                        record.id, workspace.id
                    ),
                );
            }
        }
    }

    /// Change a workspace's visibility (`listing` / `archived`).
    pub fn set_workspace_visibility(&self, id: &str, visibility: &str) -> Result<(), String> {
        self.db.set_workspace_visibility(id, visibility).map_err(|e| e.to_string())
    }

    /// Delete a workspace and all of its sessions, and drop any live sessions.
    ///
    /// **The machines go too.** Their definitions live in `<db>/workspace_<id>/vms.yml` — a directory
    /// beside the sessions, owned by the machine manager rather than by `harness-database` — so the
    /// database's own delete (the record, and `<db>/<id>`) never touched it: every workspace deleted
    /// from the UI left a store behind for good, and the machine store's own scan of `workspace_*`
    /// directories kept finding them. A machine still running is stopped first, because its disk may
    /// live in the workspace that is going away.
    pub fn delete_workspace(&self, id: &str) -> Result<(), String> {
        if let Ok(workspace) = self.db.get_workspace(id) {
            if let Err(err) = self
                .buildkit
                .remove_workspace(std::path::Path::new(&workspace.path))
            {
                harness_log::warn("harness-httpd", format!("BuildKit state for workspace '{}' could not be removed: {err}", workspace.id));
            }
        }
        let live: Vec<String> = self
            .sessions
            .lock()
            .expect("sessions mutex poisoned")
            .iter()
            .filter(|(_, e)| e.bridge.snapshot().workspace == id)
            .map(|(id, _)| id.clone())
            .collect();
        for sid in live {
            self.remove(&sid);
        }
        self.qemu().stop_workspace(id);
        let store = self.qemu().store(id);
        if let Some(dir) = store.file().parent() {
            if dir.exists() {
                if let Err(err) = std::fs::remove_dir_all(dir) {
                    harness_log::warn(
                        "harness-httpd",
                        format!("workspace {id}'s machines could not be removed: {err}"),
                    );
                }
            }
        }
        self.db.delete_workspace(id).map_err(|e| e.to_string())
    }

    /// One workspace, by id.
    pub fn get_workspace(&self, id: &str) -> Result<harness_database::Workspace, String> {
        self.db.get_workspace(id).map_err(|e| e.to_string())
    }

    /// The **reserved admin workspace**: the one the admin surface uses when a `docker` client names
    /// none (`specs/feature-sandboxed-containers.md` §6.1).
    ///
    /// Its containers are ordinary containers — the start-up sweep clears them with everything else a
    /// previous run left — but it belongs to the **deployment**, not to a session: an operator's
    /// `docker` on the admin port has no session to scope a container to, and every container belongs
    /// to a workspace (requirement 11). Keeping one for that purpose is what lets the port work with
    /// nothing to configure: no header, no workspace name.
    pub fn admin_workspace(&self) -> Option<harness_database::Workspace> {
        // **Archived workspaces included**: the reserved one is archived so the panel does not list it,
        // and the lookup that exists to find it must not use the panel's list.
        self.db
            .list_workspaces_with_archived()
            .unwrap_or_default()
            .into_iter()
            .find(|workspace| workspace.name == ADMIN_WORKSPACE_NAME)
    }

    /// Make sure the reserved admin workspace exists, with the container and image-administrator
    /// switches **on**.
    ///
    /// Called once at start-up, before the container sweep's own socket loop, so the workspace is there
    /// for the admin port and its socket is served like any other. A workspace that already exists is
    /// left as it is apart from the two switches: it is the admin surface's, and one whose whole
    /// purpose is denied would be a trap the operator has to debug.
    pub fn ensure_admin_workspace(&self) -> Result<harness_database::Workspace, String> {
        let existing = self.admin_workspace();
        let workspace = match existing {
            Some(workspace) => workspace,
            None => {
                // Under the database: this workspace is the harness's own, and its root is not a
                // project directory the operator picked.
                let root = self.db.root().join("admin-workspace");
                let workspace = self.create_workspace_with_root(
                    ADMIN_WORKSPACE_NAME,
                    &root.to_string_lossy(),
                    true,
                )?;
                harness_log::info(
                    "harness-httpd",
                    format!("created the reserved admin workspace '{}'", workspace.id),
                );
                workspace
            }
        };
        // **Archived**: it belongs to the admin surface, not to the operator's workspace list, and
        // `visibility: archived` is the existing switch for exactly that — the workspace stays on disk
        // and stays findable by name, and the panel does not show it.
        if workspace.visibility != harness_database::VISIBILITY_ARCHIVED {
            self.db
                .set_workspace_visibility(&workspace.id, harness_database::VISIBILITY_ARCHIVED)
                .map_err(|err| err.to_string())?;
        }
        // **The wildcard rule**: the reserved workspace may build from anything the store holds, so the
        // operator's own port is where `docker pull X` followed by `docker build` is the whole workflow,
        // with no second step to grant the image. `*` is resolved against the catalogue on every request
        // (`AllowedImage::digest` is `None` for it), so an image pulled a moment ago is already allowed —
        // which is why the daemon does not have to be restarted for a fresh pull either. A workspace
        // socket keeps its explicit per-image grants: this is the *reserved* workspace's rule, not the
        // port's and not the surface's.
        let unrestricted = workspace.allowed_images.len() == 1
            && workspace.allowed_images[0].rule == "*"
            && workspace.allowed_images[0].digest.is_none();
        if workspace.containers && workspace.image_admin && unrestricted {
            return Ok(workspace);
        }
        self.configure_workspace(
            &workspace.id,
            WorkspaceSettings {
                containers: Some(true),
                allowed_images: Some(vec![harness_database::AllowedImage { rule: "*".to_string(), digest: None }]),
                image_admin: Some(true),
                ..WorkspaceSettings::default()
            },
        )
        .map_err(|err| err.message)
    }

    /// All sessions of a workspace, newest first.
    pub fn list_sessions(&self, workspace_id: &str) -> Vec<harness_database::Session> {
        self.db.list_sessions(workspace_id).unwrap_or_default()
    }

    /// The ids of the sessions that are **working** right now: a turn is open in them.
    ///
    /// The sidebar shows every session of every workspace, but it holds a websocket for the selected
    /// one alone — and a session is driven by the harness, so a goal can be running in a session no
    /// browser has open. This is therefore the only thing that can tell the list what is running, and
    /// it is deliberately a list of ids: the marks are one bit per session, not a snapshot of each.
    ///
    /// The bridge is cloned out of the registry before its engine is asked, so the registry lock is
    /// never held while a session's own lock is taken (see `SessionBridge`'s field notes).
    pub fn working_sessions(&self) -> Vec<String> {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .expect("sessions mutex poisoned")
            .keys()
            .cloned()
            .collect();
        ids.into_iter()
            .filter(|id| self.get_bridge(id).map(|bridge| bridge.sending()).unwrap_or(false))
            .collect()
    }

    /// Create a session for a workspace, persist it and bring it up live so the
    /// front end can start chatting immediately (the orchestrator spawns its
    /// drive task from the broadcast).
    pub fn create_session(&self, workspace_id: &str, name: &str) -> Result<harness_database::Session, String> {
        let s = self.db.create_session(workspace_id, name).map_err(|e| e.to_string())?;
        // Bring the freshly-created session up live with an empty (replayable) log.
        self.register_live(s.clone());
        Ok(s)
    }

    /// Rename an archived-able session.
    /// Rename a session: its file **and** its live runtime.
    ///
    /// The live half is not optional. A running session's name lives in its engine, which is what a
    /// snapshot reports and what every later save writes back into the file — so a rename that only
    /// touched the file looked right until the session ran another turn, which silently restored the
    /// old name (measured in a real browser: rename, reload, then one turn → the old name was back).
    pub fn rename_session(&self, id: &str, name: &str) -> Result<(), String> {
        self.db.rename_session(id, name).map_err(|e| e.to_string())?;
        if let Some(bridge) = self.get_bridge(id) {
            bridge.rename(name);
        }
        Ok(())
    }

    /// Archive (hide) or un-archive a session — its file and its live runtime, for the same reason
    /// [`SessionHub::rename_session`] updates both: a live save writes the record's fields itself.
    pub fn set_session_visibility(&self, id: &str, visibility: &str) -> Result<(), String> {
        if visibility == harness_database::VISIBILITY_ARCHIVED {
            self.db.archive_session(id).map_err(|e| e.to_string())?;
        } else {
            self.db.unarchive_session(id).map_err(|e| e.to_string())?;
        }
        if let Some(bridge) = self.get_bridge(id) {
            bridge.set_visibility(visibility);
        }
        Ok(())
    }

    /// Delete a session: stop its live runtime and remove its file and attachments.
    ///
    /// An unknown id is an error (the caller asked to delete something that is not there). The
    /// live half is [`SessionHub::remove`], which is also what a workspace delete does per session:
    /// it drops the bridge (the drive task's queue closes) and stops the session's background jobs.
    pub fn delete_session(&self, id: &str) -> Result<(), String> {
        if self.db.load_session(id).map_err(|e| e.to_string())?.is_none() {
            return Err(format!("unknown session '{id}'"));
        }
        self.remove(id);
        self.db.delete_session(id).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Fork a session (copy its messages into a new session) and bring the fork
    /// up live.
    pub fn fork_session(&self, id: &str, new_name: &str) -> Result<harness_database::Session, String> {
        // `fork_session` re-sequences the copied log so the fork's event seqs are
        // independent of the original; `register_live` replays them into the engine.
        let f = self.db.fork_session(id, new_name).map_err(|e| e.to_string())?;
        self.register_live(f.clone());
        Ok(f)
    }

    /// List the immediate children of a directory, for the workspace-root picker.
    pub fn list_directory(&self, path: &str) -> Result<Vec<harness_database::DirEntry>, String> {
        harness_database::Database::list_directory(path).map_err(|e| e.to_string())
    }

    /// Browse a path for the workspace picker: the directory's contents, or the siblings whose
    /// names complete an incomplete last component (see `Database::browse_directory`).
    pub fn browse_directory(&self, path: &str) -> Result<harness_database::DirBrowse, String> {
        harness_database::Database::browse_directory(path).map_err(|e| e.to_string())
    }
}

impl SessionHub {
    /// Whether a workspace's container socket is being served right now.
    ///
    /// The socket is started for a container-enabled workspace and again when the switch is turned
    /// on, and it is dropped when the task ends; the operator's answer for the workspace dialog is
    /// this flag beside the path from [`container_socket_paths`].
    pub fn container_socket_served(&self, workspace: &str) -> bool {
        self.container_sockets.lock().expect("the container sockets").contains(workspace)
    }

    /// Serve a workspace's container socket, unless it is already being served.
    ///
    /// Called for every container-enabled workspace at start-up and again when an operator turns the
    /// switch on, so a workspace that was enabled a moment ago is reachable without a restart. A
    /// workspace whose switch is off has **no socket** — that is what `DOCKER_HOST` pointing at
    /// nothing means, and it is why the door needs no separate policy.
    pub fn start_container_socket(&self, workspace: &str) -> Result<(), String> {
        let Some(manager) = self.container_manager() else {
            return Err("this deployment was built without the container manager".to_string());
        };
        {
            let mut served = self.container_sockets.lock().expect("the container sockets");
            if !served.insert(workspace.to_string()) {
                return Ok(());
            }
        }
        let (path, _inside) = container_socket_paths(self.db.root(), workspace);
        let admin = Arc::new(harness_docker_admin::Admin::new(
            Arc::clone(manager),
            Arc::new(self.clone()),
            harness_docker_admin::Surface::Workspace,
            Some(workspace.to_string()),
        )
        // The workspace socket answers the same BuildKit path the admin port does: a `docker build`
        // inside the sandbox reads `Builder-Version: 2` from its own `_ping` and exits through `/grpc`
        // and `/session`, proxied to **this** workspace's daemon.
        .with_buildkit(self.buildkit_supervisor_arc(), self.buildkit_enabled()));
        let app = harness_docker_admin::router(admin);
        let served = Arc::clone(&self.container_sockets);
        let workspace = workspace.to_string();
        tokio::spawn(async move {
            harness_log::info("harness-httpd", format!("container socket for workspace {workspace} at {}", path.display()));
            if let Err(err) = harness_docker_admin::serve_workspace_socket(&path, app).await {
                harness_log::warn("harness-httpd", format!("the container socket for {workspace} ended: {err}"));
                served.lock().expect("the container sockets").remove(&workspace);
            }
        });
        Ok(())
    }

    /// Stop serving a workspace's container socket (its switch was turned off).
    ///
    /// The listener cannot be cancelled from here — it is a task — so the socket file is removed, which
    /// is what a client sees: `connect` fails, exactly as it does for a workspace that never had one,
    /// and the next start-up sweep clears the directory anyway.
    pub fn stop_container_socket(&self, workspace: &str) {
        self.container_sockets.lock().expect("the container sockets").remove(workspace);
        let (path, _) = container_socket_paths(self.db.root(), workspace);
        let _ = std::fs::remove_file(&path);
    }
}
