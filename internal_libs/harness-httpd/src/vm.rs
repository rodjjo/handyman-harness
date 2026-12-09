//! The **VM API**: the Tool box's machines and the media library behind them.
//!
//! Everything here is scoped to a workspace through its session (`?session_id=…`, or `?workspace=…`
//! for a caller that has an id and no session), and **every route refuses when the workspace's `vm`
//! switch is off** — with one sentence, so the UI shows one wording everywhere
//! (`specs/qemu-vms-specs.md` §2.2).
//!
//! The shapes are deliberately flat and always the same: a status body carries the workspace's switch,
//! whether the host can run anything, and why not (`available`, `reason`), so a button can be disabled
//! with the backend's own sentence instead of a guess.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::Json;
use serde::Deserialize;

use harness_qemu::definition::PortMapping;
use harness_qemu::images::{MediaChanges, MediaFile, MediaItem, MediaKind, MediaSpec};
use harness_qemu::{CreateRequest, QemuManager};

use crate::SessionHub;

/// An API error: the repo's `{status, error}` shape, with the sentence the UI shows.
type ApiError = (StatusCode, Json<serde_json::Value>);

/// A `400` with a sentence.
fn bad(message: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": message.into() })))
}

/// A `404` with a sentence.
fn missing(message: impl Into<String>) -> ApiError {
    (StatusCode::NOT_FOUND, Json(serde_json::json!({ "status": "error", "error": message.into() })))
}

/// A `409` with a sentence (the switch is off, or something is in the way).
fn conflict(message: impl Into<String>) -> ApiError {
    (StatusCode::CONFLICT, Json(serde_json::json!({ "status": "error", "error": message.into() })))
}

/// Run one of the manager's **blocking** operations off the async runtime.
///
/// The manager is `std::process`, `std::fs` and hashing: creating a machine (which reads a base image),
/// copying or importing a medium, replacing a disk, starting a QEMU and waiting for it. Run inline,
/// that work owns a runtime worker until it finishes — and a three-gigabyte image is a minute of
/// reading, which is a minute in which the front end is served badly or not at all. That is the
/// operator's *"the interface freezes and the connection is lost"*: the blocking pool is where this
/// belongs, so the runtime keeps answering while a request waits for its own answer (`§1.2`, `§1.5`).
async fn offloaded<T, F>(what: &str, work: F) -> Result<T, ApiError>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(bad),
        Err(err) => Err(bad(format!("{what} did not finish: {err}"))),
    }
}

/// The workspace one request is about: where its machines live, and the id their definitions are
/// keyed by.
struct Scope {
    workspace_id: String,
    workspace_path: std::path::PathBuf,
    session_id: String,
}

/// Resolve and gate the request's workspace.
///
/// The gate is the switch: `vm: false` (or absent) means every route here answers `409` with the
/// sentence that says where to turn it on — the same posture the desktop takes for a workspace with
/// no screen.
fn scope(hub: &SessionHub, session_id: Option<&str>, workspace: Option<&str>) -> Result<Scope, ApiError> {
    let session_id = session_id.map(str::trim).filter(|id| !id.is_empty());
    let workspace_id = workspace.map(str::trim).filter(|id| !id.is_empty());
    let (workspace_id, session_id) = match (session_id, workspace_id) {
        (Some(session), _) => {
            let workspace = hub
                .workspace_for_session(session)
                .ok_or_else(|| missing(format!("no session '{session}'")))?;
            (workspace.id, session.to_string())
        }
        (None, Some(id)) => {
            let workspace = hub
                .database()
                .get_workspace(id)
                .map_err(|_| missing(format!("no workspace '{id}'")))?;
            (workspace.id, String::new())
        }
        (None, None) => {
            return Err(bad("session_id (or workspace) is required: machines belong to a workspace"))
        }
    };
    let workspace = hub
        .database()
        .get_workspace(&workspace_id)
        .map_err(|_| missing(format!("no workspace '{workspace_id}'")))?;
    if workspace.full_access_enabled() {
        // A machine is a sandboxed process on the workspace network: a workspace that runs as the
        // operator cannot have one, and the refusal says so rather than pointing at a switch full access
        // supersedes (`specs/full-access-specs.md` §1.3, §2.6).
        return Err(conflict(harness_database::full_access_refusal(&workspace.name)));
    }
    if !workspace.vm_enabled() {
        return Err(conflict(
            "virtual machines are switched off for this workspace: turn the VMs switch on in its settings",
        ));
    }
    Ok(Scope {
        workspace_id,
        workspace_path: std::path::PathBuf::from(workspace.path),
        session_id,
    })
}

/// The status body's shared head: the switch (true by definition here), whether the host can run a
/// machine at all, and the reason when it cannot.
fn vm_head(hub: &SessionHub, scope: &Scope) -> serde_json::Map<String, serde_json::Value> {
    let mut head = serde_json::Map::new();
    head.insert("status".to_string(), serde_json::json!("ok"));
    head.insert("workspace".to_string(), serde_json::json!(true));
    let qemu = hub.qemu();
    let capabilities = qemu.capabilities();
    let available = qemu.availability();
    head.insert("available".to_string(), serde_json::json!(available.is_ok()));
    head.insert(
        "reason".to_string(),
        match &available {
            Ok(()) => serde_json::Value::Null,
            Err(reason) => serde_json::json!(reason),
        },
    );
    head.insert(
        "accel".to_string(),
        serde_json::json!(if capabilities.kvm { "kvm" } else { "tcg" }),
    );
    head.insert("kvm".to_string(), serde_json::json!(capabilities.kvm));
    head.insert("kvm_reason".to_string(), serde_json::json!(capabilities.kvm_reason));
    // **Nested virtualization** (`specs/qemu-vms-specs.md` §0.2): a KVM guest is given the host's own
    // CPU (`-cpu host`), so it sees `vmx`/`svm` — but whether it can *use* them is the hosting module's
    // `nested` parameter. Reported here so the operator learns it before a guest does not boot.
    head.insert("nested".to_string(), serde_json::json!(capabilities.nested));
    head.insert("nested_reason".to_string(), serde_json::json!(capabilities.nested_reason));
    // The rule the start applies, in the head as well — but only where it applies: a host whose KVM is
    // usable has nothing to refuse, and a sentence about a refusal nobody will get is noise in the
    // panel (`std::env::consts::ARCH` is what this binary was built for, i.e. the host's own
    // architecture; `native_needs_kvm` normalizes the spelling).
    if !capabilities.kvm {
        head.insert(
            "native_needs_kvm".to_string(),
            serde_json::json!(harness_qemu::native_needs_kvm(std::env::consts::ARCH, &capabilities.kvm_reason)),
        );
    }
    head.insert("qemu".to_string(), serde_json::json!(capabilities.qemu));
    head.insert("disk_tool".to_string(), serde_json::json!(capabilities.disk_tool));
    // The TPM emulator this host has, and the sentence refusing one when it has none (`§3.7`): the
    // dialog offers the field only where it would work, and says why where it would not.
    head.insert("tpm".to_string(), serde_json::json!(capabilities.tpm));
    head.insert("tpm_reason".to_string(), serde_json::json!(capabilities.tpm_reason));
    head.insert("swtpm".to_string(), serde_json::json!(capabilities.swtpm));
    head.insert("session_id".to_string(), serde_json::json!(scope.session_id));
    head.insert("workspace_id".to_string(), serde_json::json!(scope.workspace_id));
    head
}

/// A machine's status, as JSON.
fn vm_json(status: &harness_qemu::VmStatus) -> serde_json::Value {
    serde_json::to_value(status).unwrap_or(serde_json::Value::Null)
}

/// One library item, with the machines that use it.
fn image_json(manager: &QemuManager, item: &MediaItem) -> serde_json::Value {
    serde_json::json!({
        "id": item.spec.id,
        "name": item.spec.name,
        "kind": item.spec.kind.as_str(),
        "arch": item.spec.arch,
        "machine": item.spec.machine,
        "format": item.spec.format,
        "size": item.size,
        "virtual_size": item.spec.virtual_size,
        "sha256": item.spec.sha256,
        "firmware": item.spec.firmware,
        "boot": item.spec.boot,
        "notes": item.spec.notes,
        "in_use_by": manager.in_use_by(&item.spec.id),
    })
}

/// The media library's body.
fn images_body(hub: &SessionHub) -> Result<serde_json::Value, ApiError> {
    let items = hub.qemu().library().list().map_err(bad)?;
    let images: Vec<serde_json::Value> = items.iter().map(|item| image_json(hub.qemu(), item)).collect();
    Ok(serde_json::json!({ "status": "ok", "images": images }))
}

// --- the machines -----------------------------------------------------------

/// `GET /api/vms?session_id=…` — the workspace's machines, and whether they can run here.
pub(crate) async fn api_vms(State(hub): State<SessionHub>, uri: Uri) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let vms = hub.qemu().list(&scope.workspace_id, &scope.workspace_path).map_err(bad)?;
    let mut body = vm_head(&hub, &scope);
    body.insert(
        "vms".to_string(),
        serde_json::json!(vms.iter().map(vm_json).collect::<Vec<_>>()),
    );
    Ok(Json(serde_json::Value::Object(body)))
}

/// The body of `POST /api/vms` and `PATCH /api/vms/{id}`.
#[derive(Debug, Deserialize)]
pub(crate) struct VmRequest {
    /// The session whose workspace the machine belongs to.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The workspace id, for a caller without a session.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The display name.
    #[serde(default)]
    pub name: Option<String>,
    /// A ready base image to overlay the disk from.
    #[serde(default)]
    pub image_id: Option<String>,
    /// An installation image the first boot runs.
    #[serde(default)]
    pub installer_id: Option<String>,
    /// An **installation image inside the machine's workspace** (`§1.4`), relative to it
    /// (`isos/autoinstall.iso`), which wins over the recipe's medium when it is set. Empty clears it,
    /// falling back on the recipe — the door an agent uses to install from a medium it downloaded or
    /// generated itself, which no recipe names.
    #[serde(default)]
    pub installer_path: Option<String>,
    /// A recipe whose defaults fill in what the caller left open.
    #[serde(default)]
    pub recipe: Option<String>,
    /// Memory in MiB.
    #[serde(default)]
    pub memory_mb: Option<u32>,
    /// Virtual CPUs.
    #[serde(default)]
    pub cpus: Option<u16>,
    /// Target disk size in GiB.
    #[serde(default)]
    pub disk_gb: Option<u32>,
    /// Host-to-guest port mappings, in either spelling: the shorthand an operator writes
    /// (`["2222:22", "0.0.0.0:8080:80", "5353:53/udp"]` — the last colon is the *guest's* port, and a
    /// bare port means loopback) or the object form (`[{host, to, proto}]`) the status comes back in.
    #[serde(default)]
    pub ports: Option<serde_json::Value>,
    /// The firmware to boot.
    #[serde(default)]
    pub firmware: Option<harness_qemu::definition::FirmwareRef>,
    /// The architecture, when no media names one.
    #[serde(default)]
    pub arch: Option<String>,
    /// The machine type.
    #[serde(default)]
    pub machine: Option<String>,
    /// A note for the operator.
    #[serde(default)]
    pub notes: Option<String>,
    /// How the machine's screen is presented (`serial`, the default, or `vnc`; §6.2).
    #[serde(default)]
    pub display: Option<String>,
    /// Whether the machine has a TPM 2.0 emulator (`§3.7`).
    #[serde(default)]
    pub tpm: Option<bool>,
    /// The folder to share with the guest (`§3.8`): **inside the machine's workspace**, relative to it
    /// (`share`, `shared/data`). Empty means no share; a machine that is running cannot be changed.
    pub share: Option<String>,
    /// The keyboard layout the **guest** runs (`§3.6.1`): a QEMU keymap name (`en-us`, `pt-br`). It is
    /// the guest's, not the operator's — the operator may switch their own keyboard at will.
    pub keyboard: Option<String>,
    /// Whether the machine starts with the harness.
    #[serde(default)]
    pub autostart: Option<bool>,
    /// Milliseconds to wait for liveness on start.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Milliseconds to wait for a graceful stop.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    // A `confirm` field is accepted and ignored: a reset is a power cycle now, and the UI still sends
    // the confirmation it always did (`§1.2`). Unknown fields are not denied, so it costs nothing here.
    /// A target disk's size in GiB (`POST /api/vms/{id}/disks`).
    #[serde(default)]
    pub size_gb: Option<u32>,
    /// The base image a new target disk is overlaid from.
    #[serde(default)]
    pub base_image_id: Option<String>,
    /// Replace a disk that is in use.
    #[serde(default)]
    pub force: Option<bool>,
    /// What a console write sends.
    #[serde(default)]
    pub text: Option<String>,
    /// Whether a console write ends with a newline. Kept for compatibility, and it means **CR** now
    /// (`§6.3`): the old LF never submitted a shell line (`§1.3`).
    #[serde(default)]
    pub newline: Option<bool>,
    /// How a console write ends its line: `cr` (default), `lf` or `none` (`§6.3`).
    #[serde(default)]
    pub enter: Option<String>,
    /// Named keys to send before the text (`ctrl+c`, `up`, `f1`): the display tools' vocabulary, as the
    /// bytes a terminal sends (`§7.2`).
    #[serde(default)]
    pub keys: Option<Vec<String>>,
}

/// Parse the port mappings a request carries, in either the shorthand or the full shape.
fn parse_ports(value: Option<&serde_json::Value>) -> Result<Vec<PortMapping>, String> {
    let Some(value) = value else { return Ok(Vec::new()) };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let ports: Vec<PortMapping> = serde_json::from_value(value.clone()).map_err(|err| {
        format!("ports must be [\"2222:22\", \"0.0.0.0:8080:80\", \"5353:53/udp\"] or [{{host, to, proto}}]: {err}")
    })?;
    for port in &ports {
        port.host_port()?;
        if !matches!(port.proto.as_str(), "tcp" | "udp") {
            return Err(format!("'{}' is not a protocol (tcp, udp)", port.proto));
        }
    }
    Ok(ports)
}

/// `POST /api/vms` — create a machine (`§3.3`).
pub(crate) async fn api_create_vm(
    State(hub): State<SessionHub>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let ports = parse_ports(req.ports.as_ref()).map_err(bad)?;
    let request = CreateRequest {
        name: req.name.clone(),
        image_id: req.image_id.clone(),
        installer_id: req.installer_id.clone(),
        installer_path: req.installer_path.clone(),
        recipe: req.recipe.clone(),
        memory_mb: req.memory_mb,
        cpus: req.cpus,
        disk_gb: req.disk_gb,
        ports,
        firmware: req.firmware.clone(),
        arch: req.arch.clone(),
        machine: req.machine.clone(),
        notes: req.notes.clone(),
        autostart: req.autostart.unwrap_or(false),
        display: req.display.clone(),
        tpm: req.tpm.unwrap_or(false),
        share: req.share.clone(),
        keyboard: req.keyboard.clone(),
    };
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let workspace_path = scope.workspace_path.clone();
    let status = offloaded("the machine's creation", move || {
        manager.create(&workspace_id, &workspace_path, request)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `GET /api/vms/{id}` — one machine.
pub(crate) async fn api_get_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let status = hub
        .qemu()
        .get(&scope.workspace_id, &scope.workspace_path, &id)
        .map_err(|err| missing(err))?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `PATCH /api/vms/{id}` — the fields an operator may change (a stopped machine only).
pub(crate) async fn api_update_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let store = hub.qemu().store(&scope.workspace_id);
    let mut definition = store.get(&id).map_err(missing)?;
    let running = hub
        .qemu()
        .list(&scope.workspace_id, &scope.workspace_path)
        .map_err(bad)?
        .iter()
        .find(|vm| vm.id == id)
        .map(|vm| vm.state == "running")
        .unwrap_or(false);
    // The resources of a running machine are its own until it stops: changing them under a running
    // QEMU would describe a machine nobody is running.
    // The screen is an argv fact (`-device VGA -vnc …`), so it can no more change under a running
    // QEMU than its memory can (§6.2) — and so is a TPM, which is a device on the machine's bus (§3.7).
    // A port mapping is the same kind of fact: its listener is bound at start and there is no path that
    // rebinds one, so a mapping changed on a running machine would be stored, never served, and the
    // status would still show the old listener's row (§4.3). The installation medium (`§1.4`) is the
    // same again: it is attached when QEMU is launched.
    // A **rename** is refused while the machine runs, for a reason of its own: the name is what the
    // workspace's network publishes for it (`vm-<name>`, §4.4), so a machine renamed under a running
    // QEMU would be known by its old name to every peer that resolved it until the next start. The
    // honest move is to stop it first — and the dialog says the same sentence (`§3.3`).
    if running
        && (req.name.is_some()
            || req.memory_mb.is_some()
            || req.cpus.is_some()
            || req.display.is_some()
            || req.tpm.is_some()
            || req.share.is_some()
            || req.keyboard.is_some()
            || req.ports.is_some()
            || req.installer_path.is_some())
    {
        return Err(conflict(format!(
            "'{}' is running: stop it before changing its name, memory, CPUs, screen, TPM, keyboard, shared folder, port mappings or installation image",
            definition.name
        )));
    }
    if let Some(name) = req.name.clone() {
        // The name is the operator's label and the machine's network name: trimmed, and never blank.
        // Two machines may share one (the create form defaults to `machine`), which is why the id —
        // not the name — is what every path, lease and socket is keyed by.
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(bad("a machine needs a name: it is what the operator sees, and the name it answers to on the workspace's network".to_string()));
        }
        definition.name = name;
    }
    if let Some(memory_mb) = req.memory_mb {
        definition.memory_mb = memory_mb;
    }
    if let Some(cpus) = req.cpus {
        definition.cpus = cpus;
    }
    if let Some(display) = req.display.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        // `serial`/`vnc` both mean the screen every machine has now (§6.2), and a value that is not a
        // display mode is still refused by name: what is *stored* is always the screen.
        harness_qemu::definition::VmDisplay::parse(display).map_err(bad)?;
        definition.display = harness_qemu::definition::VmDisplay::Vnc;
    }
    if req.ports.is_some() {
        definition.ports = parse_ports(req.ports.as_ref()).map_err(bad)?;
    }
    if let Some(path) = req.installer_path.clone() {
        // The workspace installation image (`§1.4`): an empty value clears it, which is how a machine
        // falls back on the medium its recipe names — the rule the shared folder follows (`§3.8`).
        definition.installer_path = match path.trim().is_empty() {
            true => None,
            false => Some(hub.qemu().resolve_installer_path(&scope.workspace_path, &path).map_err(bad)?),
        };
    }
    if let Some(autostart) = req.autostart {
        definition.autostart = autostart;
    }
    // A TPM can only be given to a machine that could carry one here: the architecture's bus has to
    // have the device and the host has to have `swtpm` (§3.7). Asked through the manager, so the rule
    // is the same one creation applies.
    if let Some(tpm) = req.tpm {
        if tpm {
            hub.qemu().tpm_can_attach(&definition.machine, &definition.arch).map_err(bad)?;
        }
        definition.tpm = tpm;
    }
    if let Some(keyboard) = req.keyboard.clone().filter(|value| !value.trim().is_empty()) {
        // The guest's layout, validated against the keymaps this host has: a typo is refused by name
        // rather than quietly leaving the machine on the default (`§3.6.1`).
        hub.qemu().keyboard_can_attach(&keyboard).map_err(bad)?;
        definition.keyboard = Some(keyboard);
    }
    if let Some(share) = req.share.clone() {
        // The same rule creation and the agent's tool call use (`§3.8`): inside the deployment's share
        // root, an existing directory, and refused by name on a machine with no PCI bus for 9p.
        harness_qemu::platform::share_support(&definition.arch).map_err(bad)?;
        definition.share = match share.trim() {
            "" => None,
            path => Some(hub.qemu().resolve_share(&scope.workspace_path, path).map_err(bad)?),
        };
    }
    if let Some(notes) = req.notes.clone() {
        definition.notes = Some(notes);
    }
    store.put(&definition).map_err(bad)?;
    let status = hub
        .qemu()
        .get(&scope.workspace_id, &scope.workspace_path, &id)
        .map_err(bad)?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `DELETE /api/vms/{id}?delete_disk=true` — forget a machine, optionally with its disk.
pub(crate) async fn api_delete_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let delete_disk = crate::query_param(&uri, "delete_disk")
        .map(|value| value != "false" && value != "0")
        .unwrap_or(false);
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let workspace_path = scope.workspace_path.clone();
    let machine = id.clone();
    offloaded("the machine's removal", move || {
        manager.remove(&workspace_id, &workspace_path, &machine, delete_disk)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), serde_json::json!(id));
    body.insert("deleted_disk".to_string(), serde_json::json!(delete_disk));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vms/{id}/start` — start a machine (`§3.4`).
pub(crate) async fn api_start_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    // A shared folder named **at start** (`§3.8`): part of how QEMU is launched, so it is written to the
    // stopped definition first and the machine starts with it — the same rule the agent's `vm_start`
    // applies, so the API and the tool cannot disagree.
    let share = req.share.clone();
    let installer_path = req.installer_path.clone();
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let workspace_path = scope.workspace_path.clone();
    let machine = id.clone();
    let wait_ms = req.wait_ms;
    // Starting runs QEMU and waits for it to prove it is alive, so the whole step is off the runtime.
    let status = offloaded("the machine's start", move || {
        if let Some(share) = share {
            manager.set_share(&workspace_id, &workspace_path, &machine, Some(&share))?;
        }
        // An installation image named **at start** (`§1.4`): the same rule as the shared folder, and
        // the same meaning for an empty value — it clears, so the recipe's medium is used again.
        if let Some(path) = installer_path {
            manager.set_installer_path(&workspace_id, &workspace_path, &machine, Some(&path))?;
        }
        manager.start(&workspace_id, &workspace_path, &machine, wait_ms)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vms/{id}/stop` — stop a machine (`§3.5`).
pub(crate) async fn api_stop_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let machine = id.clone();
    let timeout = req.timeout_ms;
    let status = offloaded("the machine's stop", move || manager.stop(&workspace_id, &machine, timeout)).await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vms/{id}/reset` — a fresh target disk (`§1.2`).
pub(crate) async fn api_reset_vm(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let workspace_path = scope.workspace_path.clone();
    let machine = id.clone();
    let status = offloaded("the machine's reset", move || {
        manager.reset(&workspace_id, &workspace_path, &machine)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vms/{id}/disks` — create or replace the target disk (`§1.3`).
pub(crate) async fn api_vm_disk(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let size_gb = req.size_gb.ok_or_else(|| bad("size_gb is required: a disk needs a size"))?;
    let manager = hub.qemu_manager();
    let workspace_id = scope.workspace_id.clone();
    let workspace_path = scope.workspace_path.clone();
    let machine = id.clone();
    let base = req.base_image_id.clone();
    let force = req.force.unwrap_or(false);
    let status = offloaded("the disk's creation", move || {
        manager.disk_create(&workspace_id, &workspace_path, &machine, size_gb, base.as_deref(), force)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("vm".to_string(), vm_json(&status));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `GET /api/vms/{id}/screen` — whether the **guest is using** its screen (`§6.2`).
///
/// Every machine has one, so the question the dialog and the agent both need answered is whether
/// anything is drawn on it: `available: false` with a reason means "look at the console instead", and
/// it is what the Screen tab and the four display tools are gated on — never a black rectangle.
pub(crate) async fn api_vm_screen(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let state = hub.qemu().screen_in_use(&scope.workspace_id, &id).await;
    let (available, reason) = match state {
        Ok(true) => (true, None),
        Ok(false) => (
            false,
            Some(
                "the guest is not drawing to its display yet: a system that boots to its serial console \
                 looks exactly like this"
                    .to_string(),
            ),
        ),
        Err(err) => (false, Some(err)),
    };
    // And the same question for the serial line: the Console pane is offered on it too (`§6.2`).
    let console_available = hub.qemu().serial_in_use(&id);
    Ok(Json(serde_json::json!({
        "status": "ok",
        "available": available,
        "reason": reason,
        "console": {
            "available": console_available,
            "reason": if console_available {
                serde_json::Value::Null
            } else {
                serde_json::json!(
                    "the guest is not writing to its serial line: a system that boots to its screen, or \
                     one that never sets `console=ttyS0`, looks exactly like this"
                )
            },
        },
    })))
}

/// `GET /api/vms/{id}/screenshot` — one picture of a graphical machine's screen (`§6.2`).
///
/// `region=x,y,width,height` clips it and `scale=0.5` shrinks it; both are optional, and both are
/// validated by name rather than silently ignored. The body is a PNG with no wrapper, so the operator's
/// browser can `src` it directly and the agent's `vm_screenshot` can write it to a file.
pub(crate) async fn api_vm_screenshot(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    // Every machine has a screen (`§3.6`), so this only answers "does this machine exist" — whether
    // anything is *drawn* on it is the guest's answer, and a capture of a display nothing has painted is
    // a uniform frame rather than a refusal.
    hub.qemu().vm_display(&scope.workspace_id, &id).map_err(missing)?;
    let socket = hub.qemu().vnc_socket(&id);
    let frame = hub.qemu().screen().capture(&id, &socket).await.map_err(bad)?;
    let frame = match crate::query_param(&uri, "region").as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        Some(region) => {
            let numbers: Vec<u16> = region
                .split(',')
                .map(|part| part.trim().parse::<u16>().map_err(|_| bad(format!("region '{region}' is not x,y,width,height"))))
                .collect::<Result<_, _>>()?;
            if numbers.len() != 4 {
                return Err(bad(format!("region '{region}' is not x,y,width,height")));
            }
            frame.clip(harness_vm_display::frame::Region {
                x: numbers[0],
                y: numbers[1],
                width: numbers[2],
                height: numbers[3],
            })
        }
        None => frame,
    };
    let frame = match crate::query_param(&uri, "scale").as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        Some(scale) => {
            let scale: f64 = scale.parse().map_err(|_| bad(format!("scale '{scale}' is not a number")))?;
            if !(scale > 0.0 && scale <= 1.0) {
                return Err(bad("scale must be greater than 0 and at most 1"));
            }
            frame.resample(scale)
        }
        None => frame,
    };
    let png = frame.to_png().map_err(|err| bad(format!("cannot encode the screenshot: {err}")))?;
    Response::builder()
        .header(axum::http::header::CONTENT_TYPE, "image/png")
        .header(axum::http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(png))
        .map_err(|err| bad(format!("cannot answer with the screenshot: {err}")))
}

/// `GET /api/vms/{id}/console` — what the guest wrote since this reader's last read (`§5`).
///
/// A caller may instead name the position it wants with `cursor=`: the operator's terminal asks from
/// `0` when it opens (the whole retained scrollback, which is how a closed viewer comes back to what it
/// missed) and then from the cursor this answered with. Without one, the session's own cursor is used,
/// which is what the agent's `vm_console_read` relies on.
pub(crate) async fn api_vm_console_get(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    // The API's default stays **raw**, which is what the operator's pane polls with when the websocket
    // drops: its bytes are the guest's own (xterm.js parses them) and its cursor is the stream's. The
    // rendered modes are opt-in here and the default of the *tool* (`specs/vm-console-specs.md` §6.1).
    let mode = match crate::query_param(&uri, "mode") {
        Some(mode) => harness_qemu::ReadMode::parse(&mode).map_err(bad)?,
        None => harness_qemu::ReadMode::Raw,
    };
    let lines = crate::query_param(&uri, "lines")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(harness_qemu::DEFAULT_LINES);
    let max_bytes = crate::query_param(&uri, "max_bytes")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(64 * 1024);
    let cursor = crate::query_param(&uri, "cursor").and_then(|value| value.parse::<u64>().ok());
    let until = crate::query_param(&uri, "until");
    let wait_ms = crate::query_param(&uri, "wait_ms")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        .min(60_000);
    let request = harness_qemu::ConsoleRequest {
        mode,
        lines,
        max_bytes,
        // A viewer that names its own position parses the bytes itself (xterm.js): `ansi: keep` is
        // what makes the pane's stream the guest's own. `ansi=strip` asks for the text.
        from: cursor,
        keep_ansi: crate::query_param(&uri, "ansi").as_deref() != Some("strip"),
        collapse: crate::query_param(&uri, "collapse").as_deref() != Some("false"),
        notes: false,
    };
    let reader = if scope.session_id.is_empty() { "api" } else { scope.session_id.as_str() };
    let answer = if wait_ms > 0 {
        let policy = harness_qemu::console::ConsoleWait {
            wait: std::time::Duration::from_millis(wait_ms),
            until,
            // The API's wait is "the output arrived", not "it settled": a caller that wants the whole
            // answer names `until` (`specs/vm-console-specs.md` §6.1).
            settle: std::time::Duration::ZERO,
        };
        hub.qemu()
            .console_wait(&scope.workspace_id, &id, reader, &request, &policy)
            .await
            .map_err(bad)?
    } else {
        let view = hub
            .qemu()
            .console_view(&scope.workspace_id, &id, reader, &request)
            .map_err(bad)?;
        harness_qemu::ConsoleAnswer { view, matched: false, timed_out: false, written: 0 }
    };
    let view = answer.view;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "mode": view.mode,
        // `data` is the name every caller already reads, whatever the mode: the window, the tail, or
        // the stream.
        "data": view.text,
        "cursor": view.cursor,
        // The session this console belongs to, and whether this reader's position was from an older
        // one (`specs/vm-console-specs.md` §5.2).
        "generation": view.generation,
        "reset": view.reset,
        "dropped": view.dropped,
        "more": view.more,
        "truncated": view.dropped || view.more,
        "alternate": view.alternate,
        "title": view.title,
        "rows": view.rows,
        "cols": view.cols,
        "lines": view.shown_lines,
        "total_lines": view.total_lines,
        "matched": answer.matched,
        "timed_out": answer.timed_out,
        "attached": hub.qemu().console_attached(&id),
    })))
}

/// `POST /api/vms/{id}/console` — write to the guest's serial line (`§5`).
pub(crate) async fn api_vm_console_post(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<VmRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let text = req.text.clone().unwrap_or_default();
    // `enter` is how the line ends (`§6.3`); `newline: true` is the old spelling of `cr`, kept for the
    // callers that still send it — and **it means CR now**, which is what makes a typed command run.
    let enter = match (&req.enter, req.newline) {
        (Some(enter), _) => harness_qemu::Enter::parse(enter).map_err(bad)?,
        (None, Some(true)) => harness_qemu::Enter::Cr,
        (None, _) => harness_qemu::Enter::None,
    };
    let keys = req.keys.clone().unwrap_or_default();
    let written = hub
        .qemu()
        .console_write(&scope.workspace_id, &id, &text, enter, &keys)
        .map_err(bad)?;
    Ok(Json(serde_json::json!({ "status": "ok", "written": written, "enter": enter.as_str() })))
}

/// `GET /ws/vm?session_id=…&vm=…` — the machine's console, live (`§5`).
pub(crate) async fn ws_vm(
    ws: axum::extract::WebSocketUpgrade,
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Response<Body> {
    let session_id = crate::query_param(&uri, "session_id").unwrap_or_default();
    let vm = crate::query_param(&uri, "vm").unwrap_or_default();
    let scope = match scope(&hub, Some(&session_id), None) {
        Ok(scope) => scope,
        Err((status, Json(body))) => return (status, Json(body)).into_response(),
    };
    if vm.trim().is_empty() {
        return bad("vm is required: a console belongs to one machine").into_response();
    }
    if let Err(err) = hub.qemu().get(&scope.workspace_id, &scope.workspace_path, &vm) {
        return missing(err).into_response();
    }
    ws.on_upgrade(move |client| serve_console(hub, scope, vm, client))
}

/// `GET /ws/vm-vnc?session_id=…&vm=…` — a graphical machine's screen, live (`§6.2`).
///
/// The viewer is noVNC, and the bytes are QEMU's own RFB: the relay in `harness-vm-display` pumps them
/// and **enforces the view-only gate** (`§6.2`), so a viewer starts unable to type and asks for control
/// with a text frame (`{"control":true}`) — the operator's *Controls on* toggle. A machine with no
/// screen is refused by name rather than served an empty one.
pub(crate) async fn ws_vm_vnc(ws: axum::extract::WebSocketUpgrade, State(hub): State<SessionHub>, uri: Uri) -> Response {
    let session_id = crate::query_param(&uri, "session_id").unwrap_or_default();
    let vm = crate::query_param(&uri, "vm").unwrap_or_default();
    let scope = match scope(&hub, Some(&session_id), None) {
        Ok(scope) => scope,
        Err((status, Json(body))) => return (status, Json(body)).into_response(),
    };
    if vm.trim().is_empty() {
        return bad("vm is required: a screen belongs to one machine").into_response();
    }
    // A machine always has a screen (§3.6); this is the existence check, and a machine that is not
    // running is answered below with the sentence that says so.
    if let Err(err) = hub.qemu().vm_display(&scope.workspace_id, &vm) {
        return missing(err).into_response();
    }
    if let Err(err) = hub.qemu().get(&scope.workspace_id, &scope.workspace_path, &vm) {
        return missing(err).into_response();
    }
    ws.on_upgrade(move |client| serve_vm_screen(hub, scope, vm, client))
}

/// Relay one machine's VNC socket onto a browser WebSocket.
///
/// Binary frames are RFB in both directions; a **text** frame is the viewer's control request, which is
/// what makes "view only until the operator says otherwise" a server-side fact rather than a client
/// promise. Control frames are `{"control":true}` and `{"control":false}`.
/// How many keystrokes one QMP connection carries: a burst's worth. Large enough that a fast typist's
/// backlog becomes one command, small enough that a stuck key does not sit behind a huge array.
const INJECT_BATCH: usize = 64;

async fn serve_vm_screen(hub: SessionHub, scope: Scope, vm: String, client: axum::extract::ws::WebSocket) {
    use axum::extract::ws::Message as WsMessage;
    use futures::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let socket = hub.qemu().vnc_socket(&vm);
    let qemu = match harness_vm_display::relay::connect(&socket).await {
        Ok(stream) => stream,
        Err(err) => {
            // QEMU is not listening: the machine is not running, or it was started headless.
            harness_log::warn(
                "harness-httpd",
                format!("cannot open {vm}'s screen at {}: {err}", socket.display()),
            );
            let (mut sink, _stream) = client.split();
            let _ = sink
                .send(WsMessage::Text(
                    format!("[the machine's screen is not running]\r\n").into(),
                ))
                .await;
            let _ = sink.close().await;
            return;
        }
    };

    let (mut sink, mut stream) = client.split();
    let (relay_side, ws_side) = tokio::io::duplex(4 * 1024 * 1024);
    let (mut from_relay, mut to_relay) = tokio::io::split(ws_side);
    let (control_tx, control_rx) = tokio::sync::watch::channel(false);

    // **The keys are taken off the RFB stream.** A viewer with control does not type *into* QEMU's VNC
    // server: the relay hands each keystroke here, and it is injected through QMP — QEMU's own input API,
    // on the machine's control socket, landing on the emulated keyboard a bootloader reads (`§3.8`). The
    // picture keeps flowing over RFB; only the keys take the channel that cannot lose them.
    let (keys_tx, mut keys_rx) =
        tokio::sync::mpsc::unbounded_channel::<harness_vm_display::keys::KeyStroke>();
    let _injector = {
        // The manager is an `Arc` and outlives the session; the hub is not, so only this is moved in.
        let manager = hub.qemu_manager();
        let machine = vm.clone();
        let workspace = scope.workspace_id.clone();
        // Whether this machine declares a layout of its own (`§3.6.1`): only a machine on the default
        // needs the hint below, and a plain bool is enough — it is read, not changed.
        let keyboard_declared = hub
            .qemu()
            .store(&scope.workspace_id)
            .get(&vm)
            .map(|definition| definition.keyboard.is_some())
            .unwrap_or(false);
        tokio::spawn(async move {
            // One line per session, not one per keystroke: a viewer that cannot type should say so once.
            let mut complained = false;
            let mut hinted = false;
            while let Some(stroke) = keys_rx.recv().await {
                // **One QMP connection per burst, not per keystroke.** A fast typist produces a stream of
                // strokes; each one used to be its own connect + capabilities + command + close (and a
                // `spawn_blocking` of its own), which is a keyboard that falls behind and then catches up
                // — the reported "stuck for a long time". Draining what has already arrived and sending
                // it as **one** `input-send-event` keeps the order (a down and its up stay adjacent) and
                // makes the cost per burst rather than per key.
                let mut batch = vec![stroke];
                while batch.len() < INJECT_BATCH {
                    match keys_rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                // Once per session: a viewer whose keyboard is not US, on a machine that declares the
                // default `en-us`, is typing through the wrong layout — the operator's `;`→`ç` report,
                // said out loud instead of waiting for them to describe it (`§3.6.1`).
                if !hinted
                    && harness_vm_display::keys::viewer_is_not_us(stroke.keysym, stroke.scancode)
                    && !keyboard_declared
                {
                    hinted = true;
                    harness_log::warn(
                        "harness-httpd",
                        format!(
                            "{machine}: the viewer's keyboard layout is not US, and this machine declares none \
                             (so `en-us` is used): set its `keyboard` layout to the one its **guest** runs \
                             (`pt-br` for ABNT2) or keys will be placed by the wrong layout"
                        ),
                    );
                }
                let manager = manager.clone();
                let machine = machine.clone();
                let named = machine.clone();
                let workspace = workspace.clone();
                match tokio::task::spawn_blocking(move || manager.inject_input(&workspace, &machine, &batch)).await {
                    Ok(Ok(unknown)) => {
                        harness_log::debug(
                            "harness-httpd",
                            format!(
                                "machine {named}: injected a keystroke ({} had no qcode)",
                                unknown.len()
                            ),
                        );
                    }
                    Ok(Err(err)) if !complained => {
                        complained = true;
                        harness_log::warn("harness-httpd", format!("cannot inject a keystroke: {err}"));
                    }
                    _ => {}
                }
            }
        })
    };

    // The relay itself: QEMU's bytes out, the viewer's bytes in through the view-only gate.
    let options = harness_vm_display::relay::RelayOptions { name: vm.clone(), keys: Some(keys_tx) };
    let relay = tokio::spawn(async move {
        if let Err(err) = harness_vm_display::relay::serve(relay_side, qemu, options, control_rx).await {
            harness_log::debug("harness-httpd", format!("the screen relay ended: {err}"));
        }
    });

    // The viewer → the relay: RFB as binary, the control request as text.
    let inbound = tokio::spawn(async move {
        while let Some(message) = stream.next().await {
            match message {
                Ok(WsMessage::Binary(bytes)) => {
                    if to_relay.write_all(&bytes).await.is_err() {
                        harness_log::warn(
                            "harness-httpd",
                            format!("machine {vm}: the screen relay is gone; the viewer's input stops here"),
                        );
                        break;
                    }
                }
                Ok(WsMessage::Text(text)) => match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(value) => {
                        if let Some(control) = value.get("control").and_then(serde_json::Value::as_bool) {
                            // One line per toggle: "I enabled the controls" is an operator action, and
                            // whether the relay ever heard it is the first question when typing does
                            // nothing (`§6.2`).
                            harness_log::info(
                                "harness-httpd",
                                format!("machine {vm}: the viewer {} control of the screen", if control { "took" } else { "gave back" }),
                            );
                            let _ = control_tx.send(control);
                        }
                    }
                    Err(_) => {
                        // Not a control frame and not RFB: ignore it rather than closing a viewer that
                        // sent something we do not understand.
                    }
                },
                Ok(WsMessage::Close(_)) => {
                    harness_log::debug("harness-httpd", format!("machine {vm}: the viewer closed the screen"));
                    break;
                }
                Err(err) => {
                    harness_log::warn(
                        "harness-httpd",
                        format!("machine {vm}: the viewer's screen connection failed: {err}"),
                    );
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    // The relay → the viewer.
    let outbound = tokio::spawn(async move {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match from_relay.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if sink.send(WsMessage::Binary(buffer[..read].to_vec().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let _ = tokio::join!(inbound, outbound);
    relay.abort();
    let _ = scope;
}

/// Pump one machine's console onto a browser WebSocket.
///
/// The console is a socket and a scrollback, not a stream we can subscribe to, so the relay polls:
/// every 200 ms it hands the reader whatever the guest wrote, and every frame the browser sends goes
/// straight to the guest. A machine that stops closes the viewer with a line that says so.
///
/// A **new** viewer starts at the beginning of the retained scrollback (§5): a terminal that opens late
/// — or opens again after the dialog was closed — is shown what the guest printed in the meantime.
/// Where the relay has got to rides back on a **binary** frame (the cursor, eight bytes little-endian),
/// which the terminal keeps so that it can carry on exactly there if it has to fall back to polling;
/// text frames are the guest's own bytes, in both directions, and nothing else.
async fn serve_console(hub: SessionHub, scope: Scope, vm: String, client: axum::extract::ws::WebSocket) {
    use axum::extract::ws::Message as WsMessage;
    use futures::{SinkExt as _, StreamExt as _};

    let reader = format!("viewer:{}", if scope.session_id.is_empty() { "api" } else { &scope.session_id });
    let (mut sink, mut stream) = client.split();
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(200));
    let mut from = Some(0u64);
    // Which console session this viewer has been shown. When it changes, the machine ended a boot and
    // started another (`specs/vm-console-specs.md` §5.4): the pane is cleared and told, rather than
    // showing the new boot under the old one's output.
    let mut generation: Option<u64> = None;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match hub.qemu().console_read_at(&scope.workspace_id, &vm, &reader, from, 64 * 1024) {
                    Ok(slice) => {
                        if generation.is_some_and(|seen| seen != slice.generation) {
                            // `ESC c` is xterm's full reset: the screen **and** the scrollback. The
                            // sentence says why. It is output, not input, so the view-only gate is
                            // untouched.
                            let notice = "\x1bc[console cleared: this machine started a new session]\r\n";
                            if sink.send(WsMessage::Text(notice.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        generation = Some(slice.generation);
                        if !slice.data.is_empty() {
                            if sink.send(WsMessage::Text(slice.data.into())).await.is_err() {
                                break;
                            }
                            // The terminal's position, so a viewer that has to fall back to the text
                            // endpoint asks for what comes next instead of the whole scrollback again.
                            if sink.send(WsMessage::Binary(slice.cursor.to_le_bytes().to_vec().into())).await.is_err() {
                                break;
                            }
                        }
                        from = Some(slice.cursor);
                    }
                    Err(_) => {
                        // The machine stopped (or went away): tell the viewer, then close.
                        let _ = sink.send(WsMessage::Text("\r\n[machine stopped]\r\n".to_string().into())).await;
                        break;
                    }
                }
            }
            message = stream.next() => match message {
                Some(Ok(WsMessage::Text(text))) => {
                    let _ = hub.qemu().console_write_bytes(&scope.workspace_id, &vm, text.as_bytes());
                }
                Some(Ok(WsMessage::Binary(bytes))) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let _ = hub.qemu().console_write_bytes(&scope.workspace_id, &vm, text.as_bytes());
                }
                Some(Ok(WsMessage::Ping(payload))) => {
                    let _ = sink.send(WsMessage::Pong(payload)).await;
                }
                Some(Ok(WsMessage::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    }
    let _ = sink.close().await;
}

// --- the media library ------------------------------------------------------

/// The body of the library's mutations.
#[derive(Debug, Deserialize)]
pub(crate) struct ImageRequest {
    /// The session whose workspace the caller is in (the switch gate).
    #[serde(default)]
    pub session_id: Option<String>,
    /// The workspace id, for a caller without a session.
    #[serde(default)]
    pub workspace: Option<String>,
    /// `base`, `installer` or `firmware`. On a create it is the kind; on an edit it is a
    /// **correction** — an upload can pick the wrong one, and the operator is who knows which it is.
    #[serde(default)]
    pub kind: Option<String>,
    /// The display name.
    #[serde(default)]
    pub name: Option<String>,
    /// A file already on the host (the *add from a path* door).
    #[serde(default)]
    pub path: Option<String>,
    /// An `http(s)` address to fetch the image from (the *download* door): the server downloads it,
    /// so an operator on a laptop does not have to fetch a multi-gigabyte image to upload it again.
    #[serde(default)]
    pub url: Option<String>,
    /// The firmware code file's path.
    #[serde(default)]
    pub code: Option<String>,
    /// The firmware variables file's path.
    #[serde(default)]
    pub vars: Option<String>,
    /// The architecture.
    #[serde(default)]
    pub arch: Option<String>,
    /// The machine type this image wants (`q35`, `virt`, `raspi3b`, …). It is the default for every
    /// machine created from the image, which is the only way a **Pi image** can say it is one
    /// (`specs/qemu-vms-specs.md` §1.1).
    #[serde(default)]
    pub machine: Option<String>,
    /// The container format.
    #[serde(default)]
    pub format: Option<String>,
    /// What the disk reports as its size.
    #[serde(default)]
    pub virtual_size: Option<String>,
    /// The boot hint an installer carries.
    #[serde(default)]
    pub boot: Option<String>,
    /// A note.
    #[serde(default)]
    pub notes: Option<String>,
    /// The library id, when a caller names one instead of deriving it.
    #[serde(default)]
    pub id: Option<String>,
    /// A **kind** correction on an item a machine already uses: `?force=true`'s body twin, the same
    /// escape hatch `DELETE` has. A correction that would break a machine is refused by naming it.
    #[serde(default)]
    pub force: Option<bool>,
}

/// The architecture an upload is assumed to be for when the caller names none: the host's own.
fn host_arch() -> String {
    let arch = harness_qemu::platform::normalize_arch(std::env::consts::ARCH);
    if harness_qemu::platform::platform_for(&arch).is_ok() {
        arch
    } else {
        "x86_64".to_string()
    }
}

/// Build a media spec from a request, filling in the fields a kind implies.
fn spec_from(req: &ImageRequest, kind: MediaKind, file_name: Option<String>) -> Result<MediaSpec, ApiError> {
    let name = req
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| bad("the media needs a name"))?;
    let id = match req.id.clone().filter(|id| !id.trim().is_empty()) {
        Some(id) => id,
        None => {
            let derived = harness_qemu::images::id_from_name(&name);
            if derived.is_empty() {
                return Err(bad(format!("'{name}' does not make a usable id: name it with letters or digits")));
            }
            derived
        }
    };
    let arch = match req.arch.clone().filter(|arch| !arch.trim().is_empty()) {
        Some(arch) => Some(arch),
        // A firmware item does not need an architecture; a disk does, and the host's own is the only
        // honest default (the UI's arch field is empty for a quick upload).
        None if kind == MediaKind::Firmware => None,
        None => Some(host_arch()),
    };
    let format = req.format.clone().filter(|format| !format.trim().is_empty()).or_else(|| {
        match kind {
            MediaKind::Base => Some("qcow2".to_string()),
            MediaKind::Installer => Some("iso".to_string()),
            MediaKind::Firmware => None,
        }
    });
    Ok(MediaSpec {
        id,
        name,
        kind,
        arch,
        machine: req.machine.clone().filter(|machine| !machine.trim().is_empty()).map(|machine| machine.trim().to_string()),
        format,
        file: file_name,
        virtual_size: req.virtual_size.clone().filter(|size| !size.trim().is_empty()),
        boot: req
            .boot
            .clone()
            .filter(|boot| !boot.trim().is_empty())
            .or_else(|| (kind == MediaKind::Installer).then(|| "cdrom".to_string())),
        firmware: None,
        defaults: None,
        sha256: None,
        sha256_vars: None,
        notes: req.notes.clone(),
    })
}

/// `GET /api/vm-images?session_id=…&kind=…` — the media library.
pub(crate) async fn api_vm_images(
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let filter = match crate::query_param(&uri, "kind").filter(|kind| !kind.trim().is_empty()) {
        Some(kind) => Some(MediaKind::parse(&kind).map_err(bad)?),
        None => None,
    };
    let mut body = vm_head(&hub, &scope);
    let library = images_body(&hub)?;
    let images = match filter {
        Some(kind) => serde_json::Value::Array(
            library["images"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|image| image["kind"] == kind.as_str())
                .collect(),
        ),
        None => library["images"].clone(),
    };
    body.insert("images".to_string(), images);
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vm-images` — adopt a file (or a firmware pair) already on the host.
pub(crate) async fn api_add_vm_image(
    State(hub): State<SessionHub>,
    Json(req): Json<ImageRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let kind = MediaKind::parse(req.kind.as_deref().unwrap_or_default()).map_err(bad)?;
    let path = req
        .path
        .clone()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| bad("path is required: name the file on the host to adopt"))?;
    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    match kind {
        MediaKind::Firmware => {
            // `path` (or `code`) is the code file; `vars` is the variable store.
            let code = req
                .code
                .clone()
                .filter(|code| !code.trim().is_empty())
                .unwrap_or_else(|| path.clone());
            files.push(("code".to_string(), std::path::PathBuf::from(code)));
            if let Some(vars) = req.vars.clone().filter(|vars| !vars.trim().is_empty()) {
                files.push(("vars".to_string(), std::path::PathBuf::from(vars)));
            }
        }
        _ => files.push(("file".to_string(), std::path::PathBuf::from(path))),
    }
    let spec = spec_from(&req, kind, None)?;
    // Adopting copies the file into the library and hashes it, which for a cloud image is minutes.
    let owned: Vec<(String, std::path::PathBuf)> = files.clone();
    let library = hub.qemu().library().root().to_path_buf();
    let item = offloaded("the media's import", move || {
        let library = harness_qemu::images::MediaLibrary::new(library);
        let media: Vec<MediaFile<'_>> = owned
            .iter()
            .map(|(role, path)| MediaFile { role: role.as_str(), path: path.as_path() })
            .collect();
        library.add_paths(spec, &media)
    })
    .await?;
    let mut body = vm_head(&hub, &scope);
    body.insert("image".to_string(), image_json(hub.qemu(), &item));
    Ok(Json(serde_json::Value::Object(body)))
}

/// How much is fetched between two progress lines.
///
/// One line per chunk would be hundreds of thousands of tiny JSON objects for a cloud image; one line
/// per MiB is a bar that moves at any real speed and a stream that costs nothing to read.
const DOWNLOAD_PROGRESS_STEP: u64 = 1024 * 1024;

/// One NDJSON line: a JSON object and its newline. Errors never travel as a stream `Err` — the status
/// has already been sent by the time a fetch can fail — so every verdict is a line like any other.
fn download_line(value: serde_json::Value) -> Result<axum::body::Bytes, std::io::Error> {
    Ok(axum::body::Bytes::from(format!("{value}\n")))
}

/// `POST /api/vm-images/download` — fetch an image over `http(s)` into the library (`§1.5`).
///
/// The answer **is a stream of one JSON object per line** (`application/x-ndjson`), because a cloud
/// image is minutes of download and a bar that only appears when it is over is not progress:
///
/// ```text
/// {"state":"downloading","received":0,"total":2136926208}
/// {"state":"downloading","received":1048576,"total":2136926208}
/// {"state":"done","status":"ok","image":{…}}
/// ```
///
/// A refusal the caller can fix — no url, a scheme that is not `http`/`https`, a name whose id the
/// library already holds — is an ordinary `400` **before** the stream starts. A failure only the
/// network can produce (a 404, a TLS refusal, a full disk) has no status left to change once bytes are
/// on the wire, so it arrives as the last line: `{"state":"error","status":"error","error":"…"}`.
///
/// The fetch belongs to the request: a client that goes away drops the body, the worker stops at its
/// next progress line, and the partial file is removed — no orphan gigabytes, and nothing in the
/// library. A `Content-Length` the origin did not send leaves `total` null and the bar indeterminate.
///
/// **The operator's door, not the agent's**: there is no tool for this, exactly as there is none for
/// adopting a host path, because the media library and the recipe book are the operator's to fill.
/// The agent **reads** both (`vm_image_list`, `vm_recipe_list`, `vm_recipe_show`) — it has to name a
/// recipe or a medium to build a machine — but every writing door is here in the API.
pub(crate) async fn api_download_vm_image(
    State(hub): State<SessionHub>,
    Json(mut req): Json<ImageRequest>,
) -> Result<Response, ApiError> {
    let _scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let kind = MediaKind::parse(req.kind.as_deref().unwrap_or_default()).map_err(bad)?;
    let raw = req
        .url
        .clone()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| bad("url is required: name the http(s) address to download"))?;
    let url = reqwest::Url::parse(raw.trim()).map_err(|err| bad(format!("'{raw}' is not a URL: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad(format!("'{raw}' is a {} URL: an image is fetched over http or https", url.scheme())));
    }
    // The name the address itself suggests, when the caller named none: its last path segment.
    if req.name.as_deref().map(str::trim).unwrap_or("").is_empty() {
        req.name = url
            .path_segments()
            .and_then(|segments| segments.filter(|segment| !segment.is_empty()).next_back())
            .map(str::to_string);
    }
    // The file's name inside the item: the **address's own extension** when it has a sane one (a
    // `…-cloudimg-amd64.img` is stored as `media.img`, not as the kind's default `media.qcow2`), else
    // the declared format, else the kind's default. The library detects the real container from the
    // bytes either way (`MediaLibrary::add_paths`), so the name is about the operator finding the file
    // again in `<db>/vm-images/<id>/`, not about what QEMU is told.
    let declared_format = req.format.clone().filter(|format| !format.trim().is_empty());
    let extension = url
        .path_segments()
        .and_then(|segments| segments.filter(|segment| !segment.is_empty()).next_back())
        .and_then(|name| name.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()))
        .filter(|extension| (1..=8).contains(&extension.len()) && extension.chars().all(|c| c.is_ascii_alphanumeric()))
        .or(declared_format);
    let file_name = match kind {
        MediaKind::Base => format!("media.{}", extension.unwrap_or_else(|| "qcow2".to_string())),
        MediaKind::Installer => format!("media.{}", extension.unwrap_or_else(|| "iso".to_string())),
        MediaKind::Firmware => req
            .code
            .clone()
            .filter(|code| !code.trim().is_empty())
            .unwrap_or_else(|| "bios.bin".to_string()),
    };
    let spec = spec_from(&req, kind, Some(file_name.clone()))?;
    let manager = hub.qemu_manager();
    // Fail *before* a multi-gigabyte fetch when the library already holds what this would become.
    if manager.library().root().join(&spec.id).exists() {
        return Err(bad(format!("a media item '{}' is already in the library", spec.id)));
    }
    // Download into the library's own incoming directory: same filesystem, so adopting the file is a
    // rename rather than a second copy of it (`MediaLibrary::add_paths`).
    let incoming = manager.library().incoming_dir();
    tokio::fs::create_dir_all(&incoming)
        .await
        .map_err(|err| bad(format!("cannot create '{}': {err}", incoming.display())))?;
    let scratch = incoming.join(format!("{}-{}", uuid::Uuid::new_v4(), file_name));

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(8);
    tokio::spawn(fetch_into_library(manager, url, scratch, spec, tx));

    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|line| (line, rx)) });
    let mut response = Response::new(Body::from_stream(stream));
    response
        .headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/x-ndjson"));
    Ok(response)
}

/// Fetch `url` into the library, reporting progress as it goes, and adopt what arrived.
///
/// The last line it sends is always the verdict, and the scratch file exists only while the fetch
/// does: every way out of here removes it.
async fn fetch_into_library(
    manager: std::sync::Arc<QemuManager>,
    url: reqwest::Url,
    scratch: std::path::PathBuf,
    spec: MediaSpec,
    tx: tokio::sync::mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>,
) {
    use tokio::io::AsyncWriteExt as _;

    // Every failure is the same three steps — drop the partial file, say why, stop — so they are one
    // closure. A send that fails means the operator's dialog is gone: the fetch stops here.
    macro_rules! give_up {
        ($message:expr) => {{
            let _ = tokio::fs::remove_file(&scratch).await;
            let _ = tx
                .send(download_line(serde_json::json!({
                    "state": "error",
                    "status": "error",
                    "error": $message,
                })))
                .await;
            return;
        }};
    }
    macro_rules! report {
        ($value:expr) => {
            if tx.send($value).await.is_err() {
                let _ = tokio::fs::remove_file(&scratch).await;
                return;
            }
        };
    }

    let client = match reqwest::Client::builder().build() {
        Ok(client) => client,
        Err(err) => give_up!(format!("cannot prepare the download: {err}")),
    };
    let mut response = match client.get(url.clone()).send().await {
        Ok(response) => response,
        Err(err) => give_up!(format!("cannot fetch '{url}': {err}")),
    };
    if !response.status().is_success() {
        give_up!(format!("'{url}' answered HTTP {}", response.status().as_u16()));
    }
    // The origin's own length, when it sent one: the bar is determinate from the first line.
    let total = response.content_length();
    let mut file = match tokio::fs::File::create(&scratch).await {
        Ok(file) => file,
        Err(err) => give_up!(format!("cannot write '{}': {err}", scratch.display())),
    };
    let mut received: u64 = 0;
    let mut reported: u64 = 0;
    report!(download_line(serde_json::json!({ "state": "downloading", "received": received, "total": total })));
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => give_up!(format!("the download of '{url}' was interrupted after {received} bytes: {err}")),
        };
        if let Err(err) = file.write_all(&chunk).await {
            give_up!(format!("cannot write '{}': {err}", scratch.display()));
        }
        received += chunk.len() as u64;
        if received - reported >= DOWNLOAD_PROGRESS_STEP {
            reported = received;
            report!(download_line(
                serde_json::json!({ "state": "downloading", "received": received, "total": total })
            ));
        }
    }
    if let Err(err) = file.flush().await {
        give_up!(format!("cannot write '{}': {err}", scratch.display()));
    }
    drop(file);

    // The bytes are on disk; what is left is the library's own import (hash, spec, modes), which is
    // CPU and blocking I/O for a multi-gigabyte file.
    let adopt = std::sync::Arc::clone(&manager);
    let path = scratch.clone();
    let role = if spec.kind == MediaKind::Firmware { "code" } else { "file" };
    let item = tokio::task::spawn_blocking(move || {
        let media = vec![MediaFile { role, path: path.as_path() }];
        adopt.library().add_paths(spec, &media)
    })
    .await;
    match item {
        Ok(Ok(item)) => {
            let _ = tx
                .send(download_line(serde_json::json!({
                    "state": "done",
                    "status": "ok",
                    "image": image_json(&manager, &item),
                })))
                .await;
        }
        Ok(Err(err)) => {
            // `add_paths` may have renamed the file into a half-made item; the item is what it is,
            // and the library's listing ignores a directory with no `image.yml`.
            let _ = tokio::fs::remove_file(&scratch).await;
            let _ = tx.send(download_line(serde_json::json!({ "state": "error", "status": "error", "error": err }))).await;
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&scratch).await;
            let _ = tx
                .send(download_line(serde_json::json!({
                    "state": "error",
                    "status": "error",
                    "error": format!("the library's import did not finish: {err}"),
                })))
                .await;
        }
    }
}

/// `POST /api/vm-images/upload?…` — upload the bytes (`§2.4`).
///
/// The body **is** the file: no multipart, no base64, so a multi-gigabyte ISO streams to disk while
/// the browser reports progress. `role=vars` (with `id=…`) adds the UEFI variable store to a firmware
/// item that already exists (`§1.1`).
pub(crate) async fn api_upload_vm_image(
    State(hub): State<SessionHub>,
    uri: Uri,
    body: Body,
) -> Result<Json<serde_json::Value>, ApiError> {
    use tokio::io::AsyncWriteExt as _;

    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let kind = MediaKind::parse(crate::query_param(&uri, "kind").unwrap_or_default().as_str()).map_err(bad)?;
    let role = crate::query_param(&uri, "role").unwrap_or_else(|| "file".to_string());
    let id = crate::query_param(&uri, "id").unwrap_or_default();
    let request = ImageRequest {
        session_id: Some(scope.session_id.clone()),
        workspace: None,
        kind: Some(kind.as_str().to_string()),
        name: crate::query_param(&uri, "name"),
        path: None,
        url: None,
        code: crate::query_param(&uri, "code"),
        vars: crate::query_param(&uri, "vars"),
        arch: crate::query_param(&uri, "arch"),
        machine: crate::query_param(&uri, "machine"),
        format: crate::query_param(&uri, "format"),
        virtual_size: crate::query_param(&uri, "virtual_size"),
        boot: crate::query_param(&uri, "boot"),
        notes: crate::query_param(&uri, "notes"),
        id: None,
        // The *add from a path* door never corrects a kind.
        force: None,
    };

    // The names the files get inside the item, so the library's layout is the spec's (`media.<ext>`
    // for a disk or an ISO, the caller's names for a firmware pair).
    let (file_name, spec) = if role == "vars" {
        let name = request.code.clone().filter(|code| !code.trim().is_empty()).unwrap_or_else(|| "OVMF_VARS.fd".to_string());
        (name, None)
    } else {
        let name = match kind {
            MediaKind::Base => format!("media.{}", request.format.clone().unwrap_or_else(|| "qcow2".to_string())),
            MediaKind::Installer => format!("media.{}", request.format.clone().unwrap_or_else(|| "iso".to_string())),
            MediaKind::Firmware => request
                .code
                .clone()
                .filter(|code| !code.trim().is_empty())
                .unwrap_or_else(|| "bios.bin".to_string()),
        };
        let spec = Some(spec_from(&request, kind, Some(name.clone()))?);
        (name, spec)
    };

    // Stream the body into the library's incoming directory: same filesystem, so adopting it is a
    // rename rather than a second copy of a multi-gigabyte file.
    let incoming = hub.qemu().library().incoming_dir();
    tokio::fs::create_dir_all(&incoming)
        .await
        .map_err(|err| bad(format!("cannot create '{}': {err}", incoming.display())))?;
    let scratch = incoming.join(format!("{}-{}", uuid::Uuid::new_v4(), file_name));
    let mut file = tokio::fs::File::create(&scratch)
        .await
        .map_err(|err| bad(format!("cannot write '{}': {err}", scratch.display())))?;
    let mut stream = body.into_data_stream();
    use futures::StreamExt as _;
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| bad(format!("the upload was interrupted: {err}")))?;
        written += chunk.len() as u64;
        if let Err(err) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&scratch).await;
            return Err(bad(format!("cannot write '{}': {err}", scratch.display())));
        }
    }
    if let Err(err) = file.flush().await {
        let _ = tokio::fs::remove_file(&scratch).await;
        return Err(bad(format!("cannot write '{}': {err}", scratch.display())));
    }
    drop(file);
    if written == 0 {
        let _ = tokio::fs::remove_file(&scratch).await;
        return Err(bad("the upload was empty: send the file's bytes as the request body"));
    }

    let stored = if role == "vars" {
        if id.trim().is_empty() {
            let _ = tokio::fs::remove_file(&scratch).await;
            return Err(bad("adding the variables of a firmware item needs its id (?id=…)"));
        }
        hub.qemu()
            .library()
            .add_file(&id, "vars", &file_name, &scratch)
            .map_err(|err| {
                let _ = std::fs::remove_file(&scratch);
                bad(err)
            })?
    } else {
        let spec = spec.ok_or_else(|| bad("the upload needs a kind (base, installer, firmware)"))?;
        let media = [MediaFile { role: if kind == MediaKind::Firmware { "code" } else { "file" }, path: scratch.as_path() }];
        hub.qemu().library().add_paths(spec, &media).map_err(|err| {
            let _ = std::fs::remove_file(&scratch);
            bad(err)
        })?
    };
    let mut body = vm_head(&hub, &scope);
    body.insert("image".to_string(), image_json(hub.qemu(), &stored));
    body.insert("bytes".to_string(), serde_json::json!(written));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `PATCH /api/vm-images/{id}` — the specs an operator may correct, the **kind** included.
///
/// The kind is how a machine attaches the file, so an item one is already using keeps it unless the
/// caller forces the correction (`force: true`, like the delete's) — the refusal names the machines.
pub(crate) async fn api_update_vm_image(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<ImageRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let changes = MediaChanges {
        name: req.name.clone(),
        arch: req.arch.clone(),
        machine: req.machine.clone(),
        format: req.format.clone(),
        virtual_size: req.virtual_size.clone(),
        notes: req.notes.clone(),
        kind: req.kind.clone(),
    };
    let in_use = hub.qemu().in_use_by(&id);
    let force = req.force.unwrap_or(false);
    let item = hub.qemu().library().update(&id, changes, &in_use, force).map_err(bad)?;
    let mut body = vm_head(&hub, &scope);
    body.insert("image".to_string(), image_json(hub.qemu(), &item));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `DELETE /api/vm-images/{id}` — remove an item, refused while a machine uses it.
pub(crate) async fn api_delete_vm_image(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let force = crate::query_param(&uri, "force").map(|value| value != "false" && value != "0").unwrap_or(false);
    let in_use = hub.qemu().in_use_by(&id);
    hub.qemu().library().remove(&id, &in_use, force).map_err(bad)?;
    let mut body = vm_head(&hub, &scope);
    body.insert("image".to_string(), serde_json::json!(id));
    Ok(Json(serde_json::Value::Object(body)))
}

// --- the recipes ------------------------------------------------------------

/// The body of `POST /api/vm-recipes` and `PATCH /api/vm-recipes/{id}`.
///
/// A whole recipe, nested under `recipe` (§7.1 is a *closed schema*, so a flat body would have to
/// re-declare every field and could drift from the file's own shape). The id may be left out of a
/// create — it is derived from the name — and an edit takes it from the path, because the id is the
/// file's name and editing must not rename the file under the machines that were made from it.
#[derive(Debug, Deserialize)]
pub(crate) struct RecipeRequest {
    /// The session whose workspace owns the recipes.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The workspace id, for a caller without a session.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The recipe itself.
    pub recipe: harness_qemu::recipes::Recipe,
}

/// One recipe as the API returns it: the summary, plus the media it names that the library does not
/// have **yet** (a recipe may be written before its ISO is uploaded, §7.1 — that is a note for the
/// picker, not an error).
fn recipe_json(recipe: &harness_qemu::recipes::RecipeSummary, library: &[String]) -> serde_json::Value {
    let mut value = serde_json::to_value(recipe).unwrap_or(serde_json::Value::Null);
    let missing = [recipe.media.base.as_ref(), recipe.media.installer.as_ref()]
        .into_iter()
        .flatten()
        .filter(|id| !library.iter().any(|item| item == *id))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(object) = value.as_object_mut() {
        object.insert("missing_media".to_string(), serde_json::json!(missing));
    }
    value
}

/// The library's ids, for the "is this recipe's media here yet" note.
fn library_ids(hub: &SessionHub) -> Result<Vec<String>, ApiError> {
    Ok(hub
        .qemu()
        .library()
        .list()
        .map_err(bad)?
        .iter()
        .map(|item| item.spec.id.clone())
        .collect())
}

/// `GET /api/vm-architectures?session_id=…` — the architectures **this host's QEMU** can run.
///
/// A recipe's `arch` is derived from what `qemu-system-*` exists (§1.1), so the picker is built from
/// the discovery and not from a hand-kept list: `present` decides whether the row is offered, and the
/// binary's name in a `present: false` row is what an operator would install.
pub(crate) async fn api_vm_architectures(
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let capabilities = hub.qemu().capabilities();
    let choices = harness_qemu::platform::choices(&capabilities.present_binaries());
    let mut body = vm_head(&hub, &scope);
    body.insert(
        "architectures".to_string(),
        serde_json::to_value(&choices).unwrap_or(serde_json::Value::Null),
    );
    Ok(Json(serde_json::Value::Object(body)))
}

/// `GET /api/vm-machine-types?session_id=…&arch=…` — the `-machine` types this host's QEMU offers for
/// one architecture.
///
/// A recipe's `machine` is a board QEMU is handed (`q35`, `virt`, `raspi3b`, …), and the list comes from
/// the binary itself: `qemu-system-<arch> -machine help`, parsed and cached per architecture in the
/// manager, so the recipe dialog's Machine type field offers real boards instead of asking an operator to
/// remember one (and a typo becomes a start that fails deep inside QEMU). The host having no binary for
/// that architecture is the same sentence the architecture picker already shows.
pub(crate) async fn api_vm_machine_types(
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let arch = crate::query_param(&uri, "arch").unwrap_or_default();
    let mut body = vm_head(&hub, &scope);
    body.insert("arch".to_string(), serde_json::json!(harness_qemu::platform::normalize_arch(&arch)));
    match hub.qemu().machine_types(&arch) {
        Ok(machines) => {
            body.insert("machines".to_string(), serde_json::json!(machines));
            body.insert("error".to_string(), serde_json::Value::Null);
        }
        // Not an error: the field stays a free input, and this is the sentence that says why the list is
        // empty. A host without that QEMU is exactly the case the architecture picker refuses too.
        Err(err) => {
            body.insert("machines".to_string(), serde_json::json!([]));
            body.insert("error".to_string(), serde_json::json!(err));
        }
    }
    Ok(Json(serde_json::Value::Object(body)))
}

/// `GET /api/vm-recipes?session_id=…&arch=…` — what this harness knows how to stand up.
pub(crate) async fn api_vm_recipes(
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let filter = crate::query_param(&uri, "arch").map(|arch| harness_qemu::platform::normalize_arch(&arch));
    let recipes = hub.qemu().recipes().list().map_err(bad)?;
    let library = library_ids(&hub)?;
    let recipes: Vec<serde_json::Value> = recipes
        .iter()
        .filter(|recipe| filter.as_deref().map(|arch| arch == recipe.arch).unwrap_or(true))
        .map(|recipe| recipe_json(recipe, &library))
        .collect();
    let mut body = vm_head(&hub, &scope);
    body.insert("recipes".to_string(), serde_json::Value::Array(recipes));
    Ok(Json(serde_json::Value::Object(body)))
}

/// `GET /api/vm-recipes/{id}` — the whole recipe (`§7.1`).
pub(crate) async fn api_vm_recipe(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    let recipe = hub.qemu().recipes().get(&id).map_err(missing)?;
    let library = library_ids(&hub)?;
    let mut body = vm_head(&hub, &scope);
    body.insert(
        "recipe".to_string(),
        serde_json::to_value(&recipe).unwrap_or(serde_json::Value::Null),
    );
    body.insert(
        "missing_media".to_string(),
        serde_json::json!(recipe.missing_media(&library)),
    );
    Ok(Json(serde_json::Value::Object(body)))
}

/// `POST /api/vm-recipes` — define a recipe the operator writes (§7.1).
pub(crate) async fn api_create_vm_recipe(
    State(hub): State<SessionHub>,
    Json(req): Json<RecipeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let recipe = req.recipe.with_derived_id().map_err(bad)?;
    let saved = hub.qemu().recipes().create(&recipe).map_err(bad)?;
    let library = library_ids(&hub)?;
    let mut body = vm_head(&hub, &scope);
    body.insert(
        "recipe".to_string(),
        recipe_json(&saved.summary(), &library),
    );
    Ok(Json(serde_json::Value::Object(body)))
}

/// `PATCH /api/vm-recipes/{id}` — replace a recipe. The path's id is the file's name and wins: an
/// edit does not rename a recipe other things may point at.
pub(crate) async fn api_update_vm_recipe(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<RecipeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(&hub, req.session_id.as_deref(), req.workspace.as_deref())?;
    let mut recipe = req.recipe.with_derived_id().map_err(bad)?;
    recipe.id = id.clone();
    let saved = hub.qemu().recipes().save(&recipe).map_err(bad)?;
    let library = library_ids(&hub)?;
    let mut body = vm_head(&hub, &scope);
    body.insert(
        "recipe".to_string(),
        recipe_json(&saved.summary(), &library),
    );
    Ok(Json(serde_json::Value::Object(body)))
}

/// `DELETE /api/vm-recipes/{id}` — remove a recipe.
///
/// No `force`: a machine made from a recipe carries its own definition (§3.3), so removing the recipe
/// cannot break it, and nothing else references one.
pub(crate) async fn api_delete_vm_recipe(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<serde_json::Value>, ApiError> {
    let scope = scope(
        &hub,
        crate::query_param(&uri, "session_id").as_deref(),
        crate::query_param(&uri, "workspace").as_deref(),
    )?;
    hub.qemu().recipes().delete(&id).map_err(missing)?;
    let mut body = vm_head(&hub, &scope);
    body.insert("recipe".to_string(), serde_json::json!(id));
    Ok(Json(serde_json::Value::Object(body)))
}
