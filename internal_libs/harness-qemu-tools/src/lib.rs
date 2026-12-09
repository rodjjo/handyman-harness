//! The agent's virtual-machine tools (`specs/qemu-vms-specs.md` §7).
//!
//! A session in a VM-enabled workspace can stand a machine up by itself and then **work with it
//! through the tty**: create the machine, create its target disk, start it, and drive the installer
//! over the serial console — reading with a cursor so a boot log can be followed without re-reading
//! it, writing whole lines so a menu can be answered.
//!
//! **The agent creates machines and drives them; the recipe book and the media library are the
//! operator's — and the agent may read them.** `vm_image_list`, `vm_recipe_list` and `vm_recipe_show`
//! are the catalog: `vm_create` names a recipe id and `vm_start` names library media, so a machine
//! cannot be built without seeing what exists. **Writing** either book stays the operator's: no tool
//! here defines a recipe or adds media to the library, through the API and the dialogs only
//! (`§2.2`, `§2.4`, `§6.4`) — an agent that could adopt an arbitrary host path into the library, or
//! write the recipe every later machine is built from, would have authority the operator never gave
//! it. Read-only is the whole of the difference.
//!
//! Two rules shape every tool here:
//!
//! * **A tool is scoped to the caller's workspace.** The resolver is the session's own workspace (id
//!   and path), so no argument can name another workspace's machine or disk.
//! * **The switch is what decides whether the tools exist.** A workspace without `vm: true` never sees
//!   them (`harness-core` filters both the engine's list and every turn's request), because a tool
//!   that exists only to fail is worse than a tool that is not there.
//!
//! The tools do not re-implement anything: each one calls [`harness_qemu::QemuManager`] and returns its
//! answer, so the agent and the operator's UI go through exactly the same code and see the same
//! sentences.

use std::path::PathBuf;
use std::sync::Arc;

use harness_qemu::console::{ConsoleRequest, ConsoleView, ConsoleWait, Enter, ReadMode};
use harness_qemu::definition::PortMapping;
use harness_qemu::images::MediaKind;
use harness_qemu::{CreateRequest, QemuManager};
use harness_tools::{CallerContext, Tool, ToolContext, ToolError};

/// One caller's workspace: what every machine belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmWorkspace {
    /// The workspace id (`<db>/workspace_<id>/vms.yml`).
    pub id: String,
    /// The workspace's root directory (where target disks are created).
    pub path: PathBuf,
}

/// Where a session's workspace is. `None` means the session (or its workspace) cannot be read, and the
/// tool says so rather than guessing a machine.
pub type VmWorkspaceResolver = Arc<dyn Fn(&str) -> Option<VmWorkspace> + Send + Sync>;

/// One resolved tool call.
struct VmCall {
    session_id: String,
    workspace: VmWorkspace,
}

impl VmCall {
    /// Resolve the caller's session and workspace, or the sentence that says why not.
    fn resolve(
        context: &ToolContext,
        resolve: &dyn Fn(&str) -> Option<VmWorkspace>,
        tool: &str,
    ) -> Result<VmCall, ToolError> {
        let session_id = context.caller.session_id.clone().ok_or_else(|| {
            ToolError::new(tool, "this call is not scoped to a session, so it has no workspace")
        })?;
        let workspace = resolve(&session_id)
            .ok_or_else(|| ToolError::new(tool, "this session's workspace could not be read"))?;
        Ok(VmCall { session_id, workspace })
    }
}

/// A required string argument.
fn required_str(arguments: &serde_json::Value, name: &str, tool: &str) -> Result<String, ToolError> {
    arguments
        .get(name)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ToolError::new(tool, format!("{name} is required")))
}

/// The machine's screen, when the **guest is using it**: its VNC socket, or the sentence saying why not.
///
/// Every machine has a screen now (`§6.2`), so the interesting question is no longer "was one asked
/// for" but "is anything drawn on it". Three answers, each its own sentence: the machine does not
/// exist, it is not running, or it is running with a screen nothing is using (a guest that boots to a
/// serial console looks exactly like a dead display). A caller that is told the third one knows to look
/// at the Console instead; a caller handed a black rectangle would think the tool was broken.
async fn screen_socket(manager: &QemuManager, call: &VmCall, vm: &str, tool: &str) -> Result<PathBuf, ToolError> {
    manager
        .get(&call.workspace.id, &call.workspace.path, vm)
        .map_err(|err| ToolError::new(tool, err))?;
    match manager.screen_in_use(&call.workspace.id, vm).await {
        Ok(true) => Ok(manager.vnc_socket(vm)),
        Ok(false) => Err(ToolError::new(
            tool,
            format!(
                "'{vm}' is running but nothing is using its screen: the guest is not drawing to its \
                 display, so there is nothing to look at or drive yet. Use the console (`vm_console_read`) \
                 for a guest whose system writes to its serial line instead"
            ),
        )),
        Err(err) => Err(ToolError::new(tool, err)),
    }
}

/// The path a capture writes to, relative to the workspace and never outside it.
fn workspace_relative(path: &str, tool: &str) -> Result<PathBuf, ToolError> {
    let candidate = std::path::Path::new(path.trim());
    if candidate.is_absolute() || candidate.components().any(|part| matches!(part, std::path::Component::ParentDir)) {
        return Err(ToolError::new(tool, format!("{path:?} must be a path inside the workspace")));
    }
    Ok(candidate.to_path_buf())
}

/// `vm_screenshot`: one picture of a graphical machine's screen, written where the caller says.
async fn screenshot(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_screenshot";
    let vm = required_str(args, "vm", tool)?;
    let socket = screen_socket(manager, call, &vm, tool).await?;
    let requested = required_str(args, "file_path", tool)?;
    let relative = workspace_relative(&requested, tool)?;
    let scale = args.get("scale").and_then(serde_json::Value::as_f64).unwrap_or(1.0);
    if !(scale > 0.0 && scale <= 1.0) {
        return Err(ToolError::new(tool, "scale must be greater than 0 and at most 1"));
    }
    let frame = manager
        .screen()
        .capture(&vm, &socket)
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    let frame = match args.get("region").filter(|region| !region.is_null()) {
        Some(region) => {
            let region = harness_qemu::screen::parse_region(region).map_err(|err| ToolError::new(tool, err))?;
            frame.clip(region)
        }
        None => frame,
    };
    let frame = frame.resample(scale);
    let path = call.workspace.path.join(&relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ToolError::new(tool, format!("cannot create {}: {err}", parent.display()))
        })?;
    }
    let png = frame
        .to_png()
        .map_err(|err| ToolError::new(tool, format!("cannot encode the screenshot: {err}")))?;
    std::fs::write(&path, &png)
        .map_err(|err| ToolError::new(tool, format!("cannot write {}: {err}", path.display())))?;
    harness_log::info(
        "harness-qemu-tools",
        format!("vm_screenshot: {vm}: {}x{} (scale {scale}) → {} ({} bytes)", frame.width, frame.height, path.display(), png.len()),
    );
    // The same attachment block `screen_capture` returns, so the front end renders both the same way.
    text(serde_json::json!({
        "type": "image",
        "source": { "type": "file_path", "file_path": path.to_string_lossy() },
        "format": "png",
        "width": frame.width,
        "height": frame.height,
        "scale": scale,
        "source_kind": "vm_screen",
        "blank": frame.is_uniform(),
        "bytes": png.len(),
    }))
}

/// The RFB button mask bit for a button name or number (1 = left, 2 = middle, 4 = right, 8 = wheel up,
/// 16 = wheel down — the RFB convention QEMU and noVNC both use).
fn button_mask(value: Option<&serde_json::Value>, tool: &str) -> Result<u8, ToolError> {
    let Some(value) = value.filter(|value| !value.is_null()) else { return Ok(1) };
    if let Some(name) = value.as_str() {
        return match name.trim().to_ascii_lowercase().as_str() {
            "left" | "1" => Ok(1),
            "middle" | "2" => Ok(2),
            "right" | "3" => Ok(4),
            "wheelup" | "up" | "4" => Ok(8),
            "wheeldown" | "down" | "5" => Ok(16),
            other => Err(ToolError::new(tool, format!("{other:?} is not a button (left, middle, right)"))),
        };
    }
    match value.as_u64() {
        Some(1) => Ok(1),
        Some(2) => Ok(2),
        Some(3) => Ok(4),
        Some(4) => Ok(8),
        Some(5) => Ok(16),
        Some(other) => Err(ToolError::new(tool, format!("button {other} is not one of 1..5"))),
        None => Err(ToolError::new(tool, "button must be a name or a number")),
    }
}

/// `vm_pointer`: report where the pointer is, or move it.
async fn pointer(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_pointer";
    let vm = required_str(args, "vm", tool)?;
    let socket = screen_socket(manager, call, &vm, tool).await?;
    let action = required_str(args, "action", tool)?;
    let (width, height) = manager
        .screen()
        .size(&vm, &socket)
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    match action.as_str() {
        "get" => {
            let (x, y, buttons) = manager.screen().pointer_state(&vm).unwrap_or((0, 0, 0));
            text(serde_json::json!({
                "x": x,
                "y": y,
                "buttons": buttons,
                "screen": { "width": width, "height": height },
                "note": "the position this tool last set; a viewer moving the pointer is not reported back",
            }))
        }
        "move" => {
            let (mut x, mut y) = (
                optional_u64(args, "x").unwrap_or(0).min(u16::MAX as u64) as i64,
                optional_u64(args, "y").unwrap_or(0).min(u16::MAX as u64) as i64,
            );
            if args.get("relative").and_then(serde_json::Value::as_bool).unwrap_or(false) {
                let (current_x, current_y, _) = manager.screen().pointer_state(&vm).unwrap_or((0, 0, 0));
                x += current_x as i64;
                y += current_y as i64;
            }
            if args.get("clamp").and_then(serde_json::Value::as_bool).unwrap_or(true) {
                x = x.clamp(0, width.saturating_sub(1) as i64);
                y = y.clamp(0, height.saturating_sub(1) as i64);
            }
            let buttons = manager.screen().pointer_state(&vm).map(|(_, _, buttons)| buttons).unwrap_or(0);
            manager
                .screen()
                .pointer(&vm, &socket, x as u16, y as u16, buttons)
                .await
                .map_err(|err| ToolError::new(tool, err))?;
            text(serde_json::json!({ "x": x, "y": y, "screen": { "width": width, "height": height } }))
        }
        other => Err(ToolError::new(tool, format!("unknown action {other:?}: expected get or move"))),
    }
}

/// `vm_mouse`: clicks, holds, and the wheel.
async fn mouse(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_mouse";
    let vm = required_str(args, "vm", tool)?;
    let socket = screen_socket(manager, call, &vm, tool).await?;
    let action = required_str(args, "action", tool)?;
    let (width, height) = manager
        .screen()
        .size(&vm, &socket)
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    let (mut x, mut y, held) = manager.screen().pointer_state(&vm).unwrap_or((width / 2, height / 2, 0));
    if let Some(at) = args.get("at").filter(|at| !at.is_null()) {
        x = optional_u64(at, "x").unwrap_or(x as u64).min(u16::MAX as u64) as u16;
        y = optional_u64(at, "y").unwrap_or(y as u64).min(u16::MAX as u64) as u16;
        manager
            .screen()
            .pointer(&vm, &socket, x, y, held)
            .await
            .map_err(|err| ToolError::new(tool, err))?;
    }
    let mask = button_mask(args.get("button"), tool)?;
    let hold = optional_u64(args, "hold_ms").unwrap_or(40).min(5_000);
    // A plain helper rather than a closure: the event is sent several times (a click, a wheel notch),
    // and a closure that moves the arguments into its future can only be called once.
    async fn send(
        manager: &QemuManager,
        vm: &str,
        socket: &std::path::Path,
        x: u16,
        y: u16,
        buttons: u8,
    ) -> Result<(), String> {
        manager.screen().pointer(vm, socket, x, y, buttons).await
    }
    let outcome = match action.as_str() {
        "down" => send(manager, &vm, &socket, x, y, held | mask).await.map(|()| serde_json::json!({ "held": held | mask })),
        "up" => send(manager, &vm, &socket, x, y, held & !mask).await.map(|()| serde_json::json!({ "held": held & !mask })),
        "click" => {
            let count = optional_u64(args, "count").unwrap_or(1).clamp(1, 10);
            let interval = optional_u64(args, "interval_ms").unwrap_or(60).min(2_000);
            let mut answer = Ok(serde_json::json!({ "clicks": count }));
            for index in 0..count {
                if let Err(err) = send(manager, &vm, &socket, x, y, held | mask).await {
                    answer = Err(err);
                    break;
                }
                if hold > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(hold)).await;
                }
                if let Err(err) = send(manager, &vm, &socket, x, y, held & !mask).await {
                    answer = Err(err);
                    break;
                }
                if index + 1 < count && interval > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(interval)).await;
                }
            }
            answer
        }
        "scroll" => {
            let direction = optional_str(args, "direction").unwrap_or_else(|| "down".to_string());
            let wheel = match direction.as_str() {
                "up" => 8,
                "down" => 16,
                other => return Err(ToolError::new(tool, format!("unknown scroll direction {other:?}: up or down"))),
            };
            let amount = optional_u64(args, "amount").unwrap_or(1).clamp(1, 20);
            let mut answer = Ok(serde_json::json!({ "notches": amount, "direction": direction }));
            for _ in 0..amount {
                if let Err(err) = send(manager, &vm, &socket, x, y, held | wheel).await {
                    answer = Err(err);
                    break;
                }
                if let Err(err) = send(manager, &vm, &socket, x, y, held).await {
                    answer = Err(err);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            answer
        }
        other => return Err(ToolError::new(tool, format!("unknown action {other:?}: expected click, down, up or scroll"))),
    };
    outcome.map_err(|err| ToolError::new(tool, err))?;
    text(serde_json::json!({
        "action": action,
        "x": x,
        "y": y,
        "screen": { "width": width, "height": height },
    }))
}

/// `vm_keyboard`: single keys, combinations and text, on the machine's **own keyboard channel**.
///
/// The keys do not go through the screen's RFB stream (`§3.6.1`): they are injected with QEMU's
/// `input-send-event`, on the machine's control socket, into the same emulated keyboard a bootloader
/// reads. That is deliberate — it is the channel that cannot lose a keystroke, and it means this tool
/// works whatever the screen is showing: a boot menu, a serial-only guest, a display nothing has drawn
/// on yet. (The *pointer* still needs a screen: a click is a position on a framebuffer.)
async fn keyboard(manager: &Arc<QemuManager>, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_keyboard";
    let vm = required_str(args, "vm", tool)?;
    manager
        .get(&call.workspace.id, &call.workspace.path, &vm)
        .map_err(|err| ToolError::new(tool, err))?;
    let action = required_str(args, "action", tool)?;
    let clear = args.get("clear_modifiers").and_then(serde_json::Value::as_bool).unwrap_or(true);
    let mut untypeable: Vec<String> = Vec::new();
    if clear {
        // Release the four modifiers a previous combination could have left down. A combination always
        // releases its own, so this is belt and braces — and it is what the desktop tool does.
        use harness_vm_display::keys::{keysym, KeyStroke};
        let release: Vec<KeyStroke> = [keysym::CONTROL, keysym::SHIFT, keysym::ALT, keysym::SUPER]
            .into_iter()
            .map(|keysym| KeyStroke { keysym, down: false, scancode: None })
            .collect();
        let _ = type_strokes(manager, &call.workspace.id, &vm, release, tool).await;
    }
    match action.as_str() {
        "key" => {
            let keys: Vec<String> = match args.get("keys") {
                Some(serde_json::Value::String(one)) => vec![one.clone()],
                Some(serde_json::Value::Array(list)) => list
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => return Err(ToolError::new(tool, "keys is required: a key or combination like \"ctrl+shift+t\"")),
            };
            if keys.is_empty() {
                return Err(ToolError::new(tool, "keys is empty"));
            }
            let mut sent = Vec::new();
            for combination in &keys {
                let strokes = harness_vm_display::keys::combination(combination).map_err(|err| ToolError::new(tool, err))?;
                untypeable.append(&mut type_strokes(manager, &call.workspace.id, &vm, strokes, tool).await?);
                sent.push(combination.clone());
            }
            text(serde_json::json!({
                "sent": sent,
                "method_used": "qmp",
                "untypeable": untypeable,
                "note": if untypeable.is_empty() { serde_json::Value::Null } else { serde_json::json!(
                    "keys QEMU has no qcode for were not typed; send them as text where that is possible"
                ) },
            }))
        }
        "type" => {
            let text_to_type = args
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| ToolError::new(tool, "text is required for action `type`"))?;
            let delay = optional_u64(args, "delay_ms").unwrap_or(12).min(1_000);
            let (strokes, unmapped) = harness_vm_display::keys::type_text(text_to_type);
            let mut untypeable: Vec<String> = unmapped.iter().map(|character| character.to_string()).collect();
            untypeable.append(&mut type_strokes(manager, &call.workspace.id, &vm, strokes, tool).await?);
            // Saturating: one character can contribute more than one uncoded keysym (a shifted
            // character whose modifier and key both lack a qcode), so the report must not underflow.
            let typed = text_to_type.chars().count().saturating_sub(untypeable.len());
            if delay > 0 {
                // The events are already queued in order; a guest with a slow keymap appreciates the
                // pause, and a caller that wants speed sets `delay_ms: 0`.
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            text(serde_json::json!({
                "sent": typed,
                "method_used": "qmp",
                "untypeable": untypeable.iter().map(|character| character.to_string()).collect::<Vec<_>>(),
                "note": if untypeable.is_empty() { serde_json::Value::Null } else { serde_json::json!(
                    "characters outside the keymap were not typed; paste them instead"
                ) },
            }))
        }
        other => Err(ToolError::new(tool, format!("unknown action {other:?}: expected key or type"))),
    }
}

/// Inject `strokes` on the machine's control socket and name the keysyms QEMU had no qcode for.
///
/// The QMP exchange is **blocking** — connect, greet, command, answer — so it runs on the blocking pool
/// rather than holding a worker thread of the async runtime the other tools share.
async fn type_strokes(
    manager: &Arc<QemuManager>,
    workspace: &str,
    vm: &str,
    strokes: Vec<harness_vm_display::keys::KeyStroke>,
    tool: &str,
) -> Result<Vec<String>, ToolError> {
    let manager = Arc::clone(manager);
    let workspace = workspace.to_string();
    let machine = vm.to_string();
    let tool_name = tool.to_string();
    match tokio::task::spawn_blocking(move || manager.inject_input(&workspace, &machine, &strokes)).await {
        Ok(Ok(unknown)) => Ok(unknown.into_iter().map(|keysym| format!("0x{keysym:04x}")).collect()),
        Ok(Err(err)) => Err(ToolError::new(&tool_name, err)),
        Err(err) => Err(ToolError::new(&tool_name, format!("the keystroke injector stopped: {err}"))),
    }
}

/// An optional string argument.
fn optional_str(arguments: &serde_json::Value, name: &str) -> Option<String> {
    arguments
        .get(name)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// An optional integer argument.
fn optional_u64(arguments: &serde_json::Value, name: &str) -> Option<u64> {
    arguments.get(name).and_then(|value| value.as_u64())
}

/// Render an answer as the JSON text a caller reads.
fn text(value: impl serde::Serialize) -> Result<String, ToolError> {
    serde_json::to_string_pretty(&value)
        .map_err(|err| ToolError::new("vm", format!("cannot render the answer: {err}")))
}

/// One machine as the agent's tools report it: the facts an agent acts on, and **only** those.
///
/// The API's machine object is written for the operator's panel, and it is the right shape there: the
/// accelerator, the machine type, the keyboard layout, both address families, the media it was overlaid
/// from, and the network's own detail — a relay's frame and `dropped_*` counters with an object of NAT
/// totals, beside a `ports` list carrying each mapping's state again. An agent that has to read all of
/// that to answer "is this machine running, where is it, and what is it made of?" does not get a richer
/// answer, it gets one it can misread: those fields are for someone diagnosing a network, not for
/// someone who wants a shell in a guest. The tools therefore report the machine compactly, and the REST
/// surface is untouched.
///
/// `error` rides along **when there is one**: `state: "failed"` without the reason it failed is exactly
/// the kind of answer that sends an agent guessing, and the machine's own last words are that reason.
fn machine_json(status: &harness_qemu::VmStatus) -> serde_json::Value {
    let mut machine = serde_json::json!({
        "id": status.id.clone(),
        "name": status.name.clone(),
        "state": status.state.clone(),
        "tpm": status.tpm,
        // The folder inside the machine's workspace the guest mounts (`§3.8`), when there is one.
        "share": status.share.clone(),
        // The guest's address (`§4.10`) — the one thing about the network an agent connects to. The
        // mappings that make it reachable are the operator's, and `vm_create` is the tool that sets them.
        "ip": status.ip.clone(),
        "memory_mb": status.memory_mb,
        "disk_gb": status.disk_gb,
        "disk_bytes": status.disk_bytes,
    });
    if let Some(error) = status.error.as_deref() {
        machine["error"] = serde_json::json!(error);
    }
    machine
}

/// Build one tool from a body function. Keeping the bodies as plain functions (rather than closures)
/// is what keeps these tools readable: each one is a named `fn` under the call plumbing.
macro_rules! vm_tool {
    ($name:expr, $description:expr, $prompt:expr, $parameters:expr, $manager:expr, $resolve:expr, $body:path) => {{
        let manager = Arc::clone(&$manager);
        let resolve = Arc::clone(&$resolve);
        Tool::builder($name, Some($description.to_string()), $parameters)
            .short_system_prompt($prompt)
            .handler(Arc::new(move |context, arguments| {
                let manager = Arc::clone(&manager);
                let resolve = Arc::clone(&resolve);
                Box::pin(async move {
                    let call = VmCall::resolve(&context, &*resolve, $name)?;
                    $body(&manager, &call, &arguments)
                })
            }))
    }};
}

/// The same, for a body that has to be **async** — the display tools, which talk to the machine's
/// screen over a socket (`§6.2`). Kept separate rather than making all fourteen bodies async, so the
/// synchronous ones stay plain functions that are easy to read.
macro_rules! vm_async_tool {
    ($name:expr, $description:expr, $prompt:expr, $parameters:expr, $manager:expr, $resolve:expr, $body:path) => {{
        let manager = Arc::clone(&$manager);
        let resolve = Arc::clone(&$resolve);
        Tool::builder($name, Some($description.to_string()), $parameters)
            .short_system_prompt($prompt)
            .handler(Arc::new(move |context, arguments| {
                let manager = Arc::clone(&manager);
                let resolve = Arc::clone(&resolve);
                Box::pin(async move {
                    let call = VmCall::resolve(&context, &*resolve, $name)?;
                    $body(&manager, &call, &arguments).await
                })
            }))
    }};
}

/// Every machine tool, in the order the model is offered them.
pub fn vm_tools(manager: Arc<QemuManager>, resolve: VmWorkspaceResolver) -> Vec<Tool> {
    vec![
        vm_tool!(
            "vm_list",
            "List this workspace's virtual machines and what each one is doing.",
            "list the workspace's machines with `vm_list` before starting anything: it says which are running, \
             which are stopped, and why a machine cannot run on this host. Each machine is the handful of \
             facts you act on — its id, name, state, tpm, share, ip, memory and disk — not the operator's \
             panel view of it.",
            serde_json::json!({ "type": "object", "properties": {} }),
            manager,
            resolve,
            list
        ),
        vm_tool!(
            "vm_image_list",
            "List the media library: base disks, installation images and firmware.",
            "see what media the harness already has with `vm_image_list` (optionally by kind) before \
             creating a machine: `vm_start` and `vm_create` name library media by id, and the library is \
             the operator's, so an item that is not listed is not there to use.",
            serde_json::json!({
                "type": "object",
                "properties": { "kind": { "type": "string", "enum": ["base", "installer", "firmware"] } }
            }),
            manager,
            resolve,
            image_list
        ),
        vm_tool!(
            "vm_recipe_list",
            "List the recipes this harness knows: how to stand up a machine of a given architecture.",
            "prefer a recipe when you need a machine of a known platform: `vm_recipe_list` names them and \
             the media each one expects. The recipe book is the operator's: this reads it, and nothing here \
             writes it.",
            serde_json::json!({
                "type": "object",
                "properties": { "arch": { "type": "string", "description": "Only recipes for this architecture." } }
            }),
            manager,
            resolve,
            recipe_list
        ),
        vm_tool!(
            "vm_recipe_show",
            "The whole recipe: its media, firmware, resources, and the console answers it expects.",
            "read a recipe with `vm_recipe_show` before using it: it names the media to have in the library \
             and the lines an installer expects, which is what tells you whether `vm_create` can build it \
             as it stands or needs an `installer_path` of your own.",
            serde_json::json!({
                "type": "object",
                "required": ["recipe"],
                "properties": { "recipe": { "type": "string", "description": "A recipe id from `vm_recipe_list`." } }
            }),
            manager,
            resolve,
            recipe_show
        ),
        vm_tool!(
            "vm_status",
            "One machine's state, size and address.",
            "ask `vm_status` when a machine's state matters: it reports that machine's id, name, state, tpm, \
             share, ip, memory and disk, and the reason when it cannot run. There is no install phase \
             to ask about: a machine boots its disk first and falls back to its installation medium (`§1.4`).",
            serde_json::json!({
                "type": "object",
                "required": ["vm"],
                "properties": { "vm": { "type": "string", "description": "The machine id from `vm_list`." } }
            }),
            manager,
            resolve,
            status
        ),
        vm_tool!(
            "vm_start",
            "Start a machine.",
            "start a machine with `vm_start`, then read its console with `vm_console_read` — a guest usually \
             prints its boot log there. Give `share` to put a folder of the machine's **workspace** on \
             the guest's filesystem (read-write, mounted over 9p at the tag `hostshare`); it is relative \
             to the workspace, it is created at start if it is not there, and a machine that is already \
             running cannot be changed.",
            serde_json::json!({
                "type": "object",
                "required": ["vm"],
                "properties": {
                    "vm": { "type": "string" },
                    "share": { "type": "string", "description": "A folder inside this machine's workspace to share with the guest, read-write, relative to the workspace (like `share`); it is created when the machine starts, and an empty value means no share. The guest mounts it with: mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host" },
                    "installer_path": { "type": "string", "description": "An installation image inside this machine's workspace, relative to it (`isos/autoinstall.iso`), attached read-only for this start — how you boot an installer you generated or downloaded. An empty value clears it, so the machine falls back on the medium its recipe names." },
                    "wait_ms": { "type": "integer", "description": "How long to wait for the machine to prove it is alive (default 750)." }
                }
            }),
            manager,
            resolve,
            start
        ),
        vm_tool!(
            "vm_stop",
            "Stop a machine, gracefully when the guest can be.",
            "stop a machine with `vm_stop` when you are done with it: it asks the guest to shut down first, then \
             takes the process away.",
            serde_json::json!({
                "type": "object",
                "required": ["vm"],
                "properties": {
                    "vm": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "How long to wait for the guest to shut down (default 10000)." }
                }
            }),
            manager,
            resolve,
            stop
        ),
        vm_async_tool!(
            "vm_console_read",
            "Read the machine's console: its window, its last lines, or the raw stream.",
            "read the guest's tty with `vm_console_read`. The default (`mode: auto`) answers what a person \
             would see: the **window** of a full-screen program, and otherwise the **last 50 rendered lines** — \
             so a 30 kB boot log or `dmesg` comes back as a bounded tail instead of flooding you. Ask for \
             `mode: raw` when you need the bytes themselves (a cursor, `max_bytes`), `mode: screen` for the \
             window as it is now, or `mode: history` with `lines` for more of the tail. `wait_ms` waits for \
             output instead of you polling, and `until` returns as soon as that text appears. The answer says \
             `reset` when the machine started a **new session** (a reboot, a stop/start): then it is a fresh \
             boot from its beginning, never a mix of two.",
            serde_json::json!({
                "type": "object",
                "required": ["vm"],
                "properties": {
                    "vm": { "type": "string" },
                    "mode": { "type": "string", "enum": ["auto", "screen", "history", "raw"], "description": "How to render the answer: `auto` (default) is `screen` on a full-screen program and `history` otherwise; `screen` is the window as it is now; `history` is the last `lines` rendered lines; `raw` is the byte stream since your last read." },
                    "lines": { "type": "integer", "description": "`history`: how many rendered lines (default 50, max 500)." },
                    "max_bytes": { "type": "integer", "description": "`raw`: at most this many bytes (default 65536)." },
                    "ansi": { "type": "string", "enum": ["strip", "keep"], "description": "`raw` only: `strip` (default) drops the escape sequences and keeps the text; `keep` is the stream exactly as it arrived." },
                    "collapse": { "type": "boolean", "description": "Fold runs of three or more identical lines into one `… (x12)` (default true)." },
                    "wait_ms": { "type": "integer", "description": "Wait this long for output instead of answering at once (default 0: answer now)." },
                    "until": { "type": "string", "description": "Return as soon as this plain-text pattern appears in the rendered answer (with `wait_ms` as the limit)." }
                }
            }),
            manager,
            resolve,
            console_read
        ),
        vm_tool!(
            "vm_console_write",
            "Write to the guest's serial console (a login prompt, an installer's answer).",
            "answer the guest with `vm_console_write`: it types into the same tty you read. `enter: \"cr\"` \
             ends the line the way a shell's Enter does — that is what makes a command run; `lf` is for the \
             guests that want it, and `none` types the text as it comes (the default here). `keys` sends named \
             keys first (`[\"ctrl+c\"]`, `[\"up\", \"enter\"]`, `[\"f12\"]`) as the bytes a terminal sends, so you \
             do not have to inline control characters.",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "text"],
                "properties": {
                    "vm": { "type": "string" },
                    "text": { "type": "string" },
                    "enter": { "type": "string", "enum": ["cr", "lf", "none"], "description": "How the line ends: `cr` (the Enter a shell submits on), `lf`, or `none` (default)." },
                    "keys": { "type": "array", "items": { "type": "string" }, "description": "Named keys to send before the text: `ctrl+c`, `tab`, `up`, `escape`, `f5`… (`shift+tab` too)." },
                    "newline": { "type": "boolean", "description": "Deprecated spelling of `enter: \"cr\"` (default false)." }
                }
            }),
            manager,
            resolve,
            console_write
        ),
        vm_async_tool!(
            "vm_console_send",
            "Send a line to the guest's console and read the answer in one call.",
            "`vm_console_send` is the common interaction as one call: it writes the line, ends it with CR, \
             waits for the answer (until the output stops, or until `until` appears, up to `wait_ms`) and returns \
             it in the same shape as `vm_console_read`. Use it to run a shell command or answer a prompt; give \
             `until` a string the answer itself will carry (a marker, a prompt that was not there before) rather \
             than one already on the screen — the rendered text still holds what came before your line.",
            serde_json::json!({
                "type": "object",
                "required": ["vm"],
                "properties": {
                    "vm": { "type": "string" },
                    "text": { "type": "string", "description": "What to type (a whole command line)." },
                    "enter": { "type": "string", "enum": ["cr", "lf", "none"], "description": "How the line ends (default `cr`, which is what a shell runs)." },
                    "keys": { "type": "array", "items": { "type": "string" }, "description": "Named keys to send before the text (`ctrl+c`, `up`, `tab`…)." },
                    "wait_ms": { "type": "integer", "description": "How long to wait for the answer (default 15000)." },
                    "until": { "type": "string", "description": "Return as soon as this text appears in the answer." },
                    "mode": { "type": "string", "enum": ["auto", "screen", "history", "raw"], "description": "How to render the answer (default `auto`)." },
                    "lines": { "type": "integer", "description": "`history`: how many rendered lines (default 50)." }
                }
            }),
            manager,
            resolve,
            console_send
        ),
        vm_tool!(
            "vm_create",
            "Create a machine in this workspace: from a base image, an installation image, or a recipe.",
            "create a machine with `vm_create`. From a recipe (`vm_recipe_list`), it is one call for a machine \
             of a known platform; with `installer_id` (a library item the operator added) the first boot runs the \
             installer against a fresh target disk, and the console is how you answer it. The recipe book and the \
             media library belong to the operator: this tool names what already exists and never adds to either.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "image_id": { "type": "string", "description": "A library item of kind `base` (an installed system to overlay)." },
                    "installer_id": { "type": "string", "description": "A library item of kind `installer` (an ISO the first boot runs)." },
                    "installer_path": {
                        "type": "string",
                        "description": "An installation image **inside this machine's workspace**, relative to it \
                                        (`isos/autoinstall.iso`), which the first boot attaches instead of the \
                                        recipe's medium. This is how a machine installs from a medium you \
                                        downloaded or generated yourself (.iso, .img, .raw or .qcow2); it must be \
                                        in the workspace when the machine starts, not when it is created."
                    },
                    "recipe": { "type": "string", "description": "A recipe id from `vm_recipe_list`." },
                    "disk_gb": { "type": "integer" },
                    "memory_mb": { "type": "integer" },
                    "cpus": { "type": "integer" },
                    "arch": { "type": "string", "description": "Only needed when no media names one." },
                    "ports": {
                        "type": "array",
                        "description": "Host-to-guest port mappings; a bare port binds loopback.",
                        "items": { "type": "object", "properties": { "host": { "type": "string" }, "to": { "type": "integer" }, "proto": { "type": "string" } }, "required": ["host", "to"] }
                    },
                    "autostart": { "type": "boolean" },
                    "tpm": {
                        "type": "boolean",
                        "description": "Give the machine a TPM 2.0, emulated by the host's `swtpm` (off by default). \
                                        The guest sees `tpm-tis`, so this is offered for x86_64 and i386 machines, \
                                        and only where the host has `swtpm`."
                    },
                    "keyboard": {
                        "type": "string",
                        "description": "The keyboard layout the **guest** runs, as a QEMU keymap name \
                                        (`en-us`, `pt-br`, `de`, …). It is the guest's, not the viewer's: \
                                        a keystroke's character is translated through it, so an ABNT2 guest \
                                        needs `pt-br` to type `;` and `/` correctly. Absent means `en-us`."
                    },
                    "share": {
                        "type": "string",
                        "description": "A folder inside the machine's workspace to share with the guest, \
                                        read-write, relative to the workspace (like `share`); it is created \
                                        when the machine starts, and empty means no share. The guest mounts \
                                        it with: mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host"
                    }
                }
            }),
            manager,
            resolve,
            create
        ),
        vm_tool!(
            "vm_disk_create",
            "Create or replace a machine's target disk inside the workspace.",
            "give a machine its disk with `vm_disk_create`: with `base_image_id` it is an overlay of a library \
             image, without one it is an empty disk an installer fills. The machine must be stopped (or \
             `force` true).",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "size_gb"],
                "properties": {
                    "vm": { "type": "string" },
                    "size_gb": { "type": "integer" },
                    "base_image_id": { "type": "string" },
                    "force": { "type": "boolean", "description": "Replace the disk of a running machine." }
                }
            }),
            manager,
            resolve,
            disk_create
        ),
        vm_async_tool!(
            "vm_screenshot",
            "Capture a graphical machine's screen as a PNG.",
            "look at a machine's screen with `vm_screenshot`, which needs `file_path` (relative to the \
             workspace). A guest that is not drawing to its display yet (one that boots to its serial \
             console) is refused with that sentence instead of being handed an empty picture.",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "file_path"],
                "properties": {
                    "vm": { "type": "string", "description": "The machine id from `vm_list`." },
                    "file_path": {
                        "type": "string",
                        "description": "Where to write the PNG, relative to the workspace (e.g. \"shots/boot.png\"). Required."
                    },
                    "region": {
                        "type": "object",
                        "description": "Capture only this rectangle of the screen (default: all of it).",
                        "properties": { "x": { "type": "integer" }, "y": { "type": "integer" }, "width": { "type": "integer" }, "height": { "type": "integer" } },
                        "required": ["x", "y", "width", "height"]
                    },
                    "scale": { "type": "number", "description": "Scale the capture (0 < scale <= 1). 1 is full size, 0.5 is half." }
                }
            }),
            manager,
            resolve,
            screenshot
        ),
        vm_async_tool!(
            "vm_pointer",
            "Read or move a graphical machine's pointer.",
            "move the pointer with `vm_pointer` and click with `vm_mouse`, exactly like a person at the \
             screen: the coordinates are the guest screen's pixels.",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "action"],
                "properties": {
                    "vm": { "type": "string", "description": "The machine id from `vm_list`." },
                    "action": { "type": "string", "enum": ["get", "move"] },
                    "x": { "type": "integer", "description": "Target x (screen pixels, or a delta when `relative`)." },
                    "y": { "type": "integer" },
                    "relative": { "type": "boolean", "description": "Treat x/y as a movement from the current position." },
                    "clamp": { "type": "boolean", "description": "Keep the pointer on the screen (default true)." }
                }
            }),
            manager,
            resolve,
            pointer
        ),
        vm_async_tool!(
            "vm_mouse",
            "Click, hold or scroll a graphical machine's pointer.",
            "click with `vm_mouse` — it is the same absolute pointer the operator's viewer uses, so a click \
             lands where you point it.",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "action"],
                "properties": {
                    "vm": { "type": "string", "description": "The machine id from `vm_list`." },
                    "action": { "type": "string", "enum": ["click", "down", "up", "scroll"] },
                    "button": { "description": "left|middle|right or 1..8 (default left).", "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "count": { "type": "integer", "description": "Clicks to send (default 1)." },
                    "interval_ms": { "type": "integer", "description": "Delay between clicks (default 60)." },
                    "direction": { "type": "string", "enum": ["up", "down"] },
                    "amount": { "type": "integer", "description": "Wheel notches (default 1)." },
                    "at": {
                        "type": "object",
                        "description": "Move the pointer here before clicking.",
                        "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
                        "required": ["x", "y"]
                    },
                    "hold_ms": { "type": "integer", "description": "Hold each button this long before releasing." }
                }
            }),
            manager,
            resolve,
            mouse
        ),
        vm_async_tool!(
            "vm_keyboard",
            "Type text or press keys on a machine's keyboard.",
            "type with `vm_keyboard` instead of a screenshot-and-click loop when the guest has a focused \
             text field: it reports what the keymap could not type. The keys go through QEMU's own input \
             API on the machine's control socket, not through the screen, so this works at a boot menu \
             or for a guest with nothing drawn on its display yet — where `vm_pointer` needs a screen.",
            serde_json::json!({
                "type": "object",
                "required": ["vm", "action"],
                "properties": {
                    "vm": { "type": "string", "description": "The machine id from `vm_list`." },
                    "action": { "type": "string", "enum": ["key", "type"] },
                    "keys": { "description": "A key or combination: \"Return\", \"ctrl+shift+t\", or a list of them.", "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
                    "text": { "type": "string", "description": "Text to type (action `type`)." },
                    "delay_ms": { "type": "integer", "description": "Delay between characters (default 12)." },
                    "clear_modifiers": { "type": "boolean", "description": "Release held modifiers first (default true)." }
                }
            }),
            manager,
            resolve,
            keyboard
        ),
    ]
}

// --- the bodies -------------------------------------------------------------

fn list(manager: &QemuManager, call: &VmCall, _args: &serde_json::Value) -> Result<String, ToolError> {
    let vms = manager
        .list(&call.workspace.id, &call.workspace.path)
        .map_err(|err| ToolError::new("vm_list", err))?;
    let available = manager.availability();
    text(serde_json::json!({
        "workspace": call.workspace.id,
        "vms": vms.iter().map(machine_json).collect::<Vec<_>>(),
        "available": available.is_ok(),
        "reason": available.err(),
    }))
}

fn status(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let vm = required_str(args, "vm", "vm_status")?;
    let status = manager
        .get(&call.workspace.id, &call.workspace.path, &vm)
        .map_err(|err| ToolError::new("vm_status", err))?;
    text(machine_json(&status))
}

fn start(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let vm = required_str(args, "vm", "vm_start")?;
    // A shared folder named *at start* (the operator's option, and the agent's): it is part of how QEMU
    // is launched, so it is written to the stopped definition first and the machine starts with it. A
    // machine that is already running keeps its own argv, and `start` refuses it anyway.
    //
    // The distinction is deliberate, and it is the API's: **an argument that is present and empty means
    // "no share"** (it clears whatever the machine had), while **an absent argument means "leave it as
    // it is"**. `optional_str` alone collapses the two, so the presence of the key is what is tested.
    if args.get("share").is_some() {
        let share = optional_str(args, "share");
        manager
            .set_share(&call.workspace.id, &call.workspace.path, &vm, share.as_deref())
            .map_err(|err| ToolError::new("vm_start", err))?;
    }
    // An installation image named at start (`§1.4`), on exactly the same rule: present-and-empty
    // clears it (the machine falls back on the medium its recipe names), absent leaves it alone. It is
    // written to the stopped definition first, so the machine starts with the medium QEMU is handed.
    if args.get("installer_path").is_some() {
        let path = optional_str(args, "installer_path");
        manager
            .set_installer_path(&call.workspace.id, &call.workspace.path, &vm, path.as_deref())
            .map_err(|err| ToolError::new("vm_start", err))?;
    }
    let status = manager
        .start(&call.workspace.id, &call.workspace.path, &vm, optional_u64(args, "wait_ms"))
        .map_err(|err| ToolError::new("vm_start", err))?;
    text(machine_json(&status))
}

fn stop(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let vm = required_str(args, "vm", "vm_stop")?;
    let status = manager
        .stop(&call.workspace.id, &vm, optional_u64(args, "timeout_ms"))
        .map_err(|err| ToolError::new("vm_stop", err))?;
    text(machine_json(&status))
}

/// The read a console tool's arguments ask for (`specs/vm-console-specs.md` §6.1).
///
/// The mode, the window and the notes are the tool's: `auto` is what a person would see, `ansi: strip`
/// because the agent reads text (the escapes are tokens that say nothing), and the truncation notes
/// **inside** the text, because the model reads the text and not the JSON around it (`§7.3`).
fn console_request(args: &serde_json::Value, tool: &str) -> Result<ConsoleRequest, ToolError> {
    let mode = match optional_str(args, "mode") {
        Some(mode) => ReadMode::parse(&mode).map_err(|err| ToolError::new(tool, err))?,
        None => ReadMode::Auto,
    };
    let keep_ansi = match optional_str(args, "ansi").as_deref().map(str::trim) {
        None | Some("") | Some("strip") => false,
        Some("keep") => true,
        Some(other) => {
            return Err(ToolError::new(tool, format!("{other:?} is not an ansi mode (strip, keep)")))
        }
    };
    Ok(ConsoleRequest {
        mode,
        lines: optional_u64(args, "lines").unwrap_or(harness_qemu::DEFAULT_LINES as u64) as usize,
        max_bytes: optional_u64(args, "max_bytes").unwrap_or(64 * 1024) as usize,
        from: None,
        keep_ansi,
        collapse: args.get("collapse").and_then(serde_json::Value::as_bool).unwrap_or(true),
        notes: true,
    })
}

/// How long a console call waits, and for what.
fn console_wait(args: &serde_json::Value, tool: &str, default_ms: u64, settle: std::time::Duration) -> Result<ConsoleWait, ToolError> {
    let until = match optional_str(args, "until") {
        Some(pattern) if !pattern.is_empty() => Some(pattern),
        _ => None,
    };
    if let Some(pattern) = &until {
        if optional_u64(args, "wait_ms").unwrap_or(default_ms) == 0 {
            return Err(ToolError::new(
                tool,
                format!("`until: {pattern:?}` needs a `wait_ms` above zero: a pattern with no wait can only be checked once"),
            ));
        }
    }
    Ok(ConsoleWait {
        wait: std::time::Duration::from_millis(optional_u64(args, "wait_ms").unwrap_or(default_ms).min(120_000)),
        until,
        settle,
    })
}

/// The answer both the read and the send return: what the console said, and which session it was.
fn console_json(vm: &str, view: &ConsoleView) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::new();
    body.insert("vm".to_string(), serde_json::json!(vm));
    body.insert("mode".to_string(), serde_json::json!(view.mode));
    body.insert("data".to_string(), serde_json::json!(view.text));
    body.insert("cursor".to_string(), serde_json::json!(view.cursor));
    body.insert("generation".to_string(), serde_json::json!(view.generation));
    body.insert("reset".to_string(), serde_json::json!(view.reset));
    body.insert("dropped".to_string(), serde_json::json!(view.dropped));
    body.insert("more".to_string(), serde_json::json!(view.more));
    body.insert("truncated".to_string(), serde_json::json!(view.dropped || view.more));
    body.insert("alternate".to_string(), serde_json::json!(view.alternate));
    body.insert("title".to_string(), serde_json::json!(view.title));
    body.insert("rows".to_string(), serde_json::json!(view.rows));
    body.insert("cols".to_string(), serde_json::json!(view.cols));
    body.insert("lines".to_string(), serde_json::json!(view.shown_lines));
    body.insert("total_lines".to_string(), serde_json::json!(view.total_lines));
    body
}

/// The named keys a write carries, as a list (`§7.2`).
fn console_keys(args: &serde_json::Value, tool: &str) -> Result<Vec<String>, ToolError> {
    match args.get("keys") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(one)) => Ok(vec![one.clone()]),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ToolError::new(tool, "keys must be strings, like \"ctrl+c\" or \"up\""))
            })
            .collect(),
        Some(_) => Err(ToolError::new(tool, "keys must be a string or a list of strings")),
    }
}

async fn console_read(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_console_read";
    let vm = required_str(args, "vm", tool)?;
    let request = console_request(args, tool)?;
    let policy = console_wait(args, tool, 0, std::time::Duration::ZERO)?;
    if policy.is_immediate() {
        let view = manager
            .console_view(&call.workspace.id, &vm, &call.session_id, &request)
            .map_err(|err| ToolError::new(tool, err))?;
        return text(serde_json::Value::Object(console_json(&vm, &view)));
    }
    let answer = manager
        .console_wait(&call.workspace.id, &vm, &call.session_id, &request, &policy)
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    let mut body = console_json(&vm, &answer.view);
    body.insert("matched".to_string(), serde_json::json!(answer.matched));
    body.insert("timed_out".to_string(), serde_json::json!(answer.timed_out));
    text(serde_json::Value::Object(body))
}

fn console_write(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_console_write";
    let vm = required_str(args, "vm", tool)?;
    let text_arg = required_str(args, "text", tool)?;
    // `newline: true` is the old spelling of a line, and it means **CR** now (`§6.3`): the LF it used
    // to append is the bug — a shell never submitted it. Typing text with no ending stays the default.
    let enter = match optional_str(args, "enter") {
        Some(enter) if !enter.trim().is_empty() => Enter::parse(&enter).map_err(|err| ToolError::new(tool, err))?,
        _ => match args.get("newline").and_then(serde_json::Value::as_bool) {
            Some(true) => Enter::Cr,
            _ => Enter::None,
        },
    };
    let keys = console_keys(args, tool)?;
    let written = manager
        .console_write(&call.workspace.id, &vm, &text_arg, enter, &keys)
        .map_err(|err| ToolError::new(tool, err))?;
    text(serde_json::json!({
        "vm": vm,
        "written": written,
        "enter": enter.as_str(),
        "keys": keys,
    }))
}

async fn console_send(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let tool = "vm_console_send";
    let vm = required_str(args, "vm", tool)?;
    let request = console_request(args, tool)?;
    // A send that returned at once would be a write with extra steps: the default is to wait for the
    // answer, and to call it finished when the output has been **quiet** — a command's echo and its
    // output are one answer (`§6.2`). A caller that names `until` gets the wait it implies.
    let policy = console_wait(args, tool, 15_000, std::time::Duration::from_millis(700))?;
    let enter = match optional_str(args, "enter") {
        Some(enter) if !enter.trim().is_empty() => Enter::parse(&enter).map_err(|err| ToolError::new(tool, err))?,
        _ => Enter::Cr,
    };
    let keys = console_keys(args, tool)?;
    let text_arg = optional_str(args, "text").unwrap_or_default();
    let answer = manager
        .console_send(&call.workspace.id, &vm, &call.session_id, &request, &text_arg, enter, &keys, &policy)
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    let mut body = console_json(&vm, &answer.view);
    body.insert("written".to_string(), serde_json::json!(answer.written));
    body.insert("matched".to_string(), serde_json::json!(answer.matched));
    body.insert("timed_out".to_string(), serde_json::json!(answer.timed_out));
    body.insert("enter".to_string(), serde_json::json!(enter.as_str()));
    text(serde_json::Value::Object(body))
}

/// The **media library**, read-only: the ids a machine may be built from.
///
/// Listing it is what makes `vm_create`/`vm_start` usable by name — and it is also how the agent
/// notices that a recipe's medium is not in the library yet, so it can fetch or generate one into its
/// workspace and pass `installer_path` instead of guessing. Adding items is the operator's (`§2.2`).
fn image_list(manager: &QemuManager, _call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let filter = match optional_str(args, "kind") {
        Some(kind) => Some(MediaKind::parse(&kind).map_err(|err| ToolError::new("vm_image_list", err))?),
        None => None,
    };
    let items = manager.library().list().map_err(|err| ToolError::new("vm_image_list", err))?;
    let images: Vec<serde_json::Value> = items
        .iter()
        .filter(|item| filter.map(|kind| item.spec.kind == kind).unwrap_or(true))
        .map(|item| {
            serde_json::json!({
                "id": item.spec.id,
                "name": item.spec.name,
                "kind": item.spec.kind.as_str(),
                "arch": item.spec.arch,
                "format": item.spec.format,
                "size": item.size,
                "virtual_size": item.spec.virtual_size,
                "sha256": item.spec.sha256,
                "firmware": item.spec.firmware,
                "in_use_by": manager.in_use_by(&item.spec.id),
            })
        })
        .collect();
    text(serde_json::json!({ "images": images }))
}

/// The **operator's recipe book**, read-only: `vm_create` names a recipe id, and this is where the id
/// comes from. Writing the book (create/edit/delete) stays the operator's (`§2.4`, `§6.4`).
fn recipe_list(manager: &QemuManager, _call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let filter = optional_str(args, "arch").map(|arch| harness_qemu::platform::normalize_arch(&arch));
    let recipes = manager.recipes().list().map_err(|err| ToolError::new("vm_recipe_list", err))?;
    let recipes: Vec<&harness_qemu::RecipeSummary> = recipes
        .iter()
        .filter(|recipe| filter.as_deref().map(|arch| arch == recipe.arch).unwrap_or(true))
        .collect();
    text(serde_json::json!({ "recipes": recipes }))
}

/// One recipe in full: what `vm_create` will fill in, and what it will demand be in the library first.
fn recipe_show(manager: &QemuManager, _call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(args, "recipe", "vm_recipe_show")?;
    let recipe = manager.recipes().get(&id).map_err(|err| ToolError::new("vm_recipe_show", err))?;
    text(recipe)
}

fn create(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let ports: Vec<PortMapping> = match args.get("ports") {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .map_err(|err| ToolError::new("vm_create", format!("ports must be [{{host, to, proto}}]: {err}")))?,
        _ => Vec::new(),
    };
    let request = CreateRequest {
        name: optional_str(args, "name"),
        image_id: optional_str(args, "image_id"),
        installer_id: optional_str(args, "installer_id"),
        installer_path: optional_str(args, "installer_path"),
        recipe: optional_str(args, "recipe"),
        memory_mb: optional_u64(args, "memory_mb").map(|value| value as u32),
        cpus: optional_u64(args, "cpus").map(|value| value as u16),
        disk_gb: optional_u64(args, "disk_gb").map(|value| value as u32),
        ports,
        firmware: None,
        arch: optional_str(args, "arch"),
        machine: None,
        notes: None,
        autostart: args.get("autostart").and_then(|value| value.as_bool()).unwrap_or(false),
        // Accepted for compatibility and ignored: every machine has a screen (§3.6). A value that is
        // not a display mode is still refused by name, because a typo is not a choice.
        display: optional_str(args, "display"),
        tpm: args.get("tpm").and_then(|value| value.as_bool()).unwrap_or(false),
        // The shared folder (`§3.8`): a host directory the guest mounts read-write. `None` — no
        // default, no guess — means the guest has no view of the host's files.
        share: optional_str(args, "share"),
        // The guest's keyboard layout (`§3.6.1`): the agent installs the guest, so it is the one that
        // knows whether it runs ABNT2 or US — and it may declare it here.
        keyboard: optional_str(args, "keyboard"),
    };
    let status = manager
        .create(&call.workspace.id, &call.workspace.path, request)
        .map_err(|err| ToolError::new("vm_create", err))?;
    text(machine_json(&status))
}

fn disk_create(manager: &QemuManager, call: &VmCall, args: &serde_json::Value) -> Result<String, ToolError> {
    let vm = required_str(args, "vm", "vm_disk_create")?;
    let size_gb = optional_u64(args, "size_gb")
        .ok_or_else(|| ToolError::new("vm_disk_create", "size_gb is required"))? as u32;
    let base = optional_str(args, "base_image_id");
    let force = args.get("force").and_then(|value| value.as_bool()).unwrap_or(false);
    let status = manager
        .disk_create(&call.workspace.id, &call.workspace.path, &vm, size_gb, base.as_deref(), force)
        .map_err(|err| ToolError::new("vm_disk_create", err))?;
    text(machine_json(&status))
}

/// A caller context for a session (used by tests, and by an embedder that builds one by hand).
pub fn caller_for(session_id: &str) -> CallerContext {
    CallerContext::human_session(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    // The media fixtures the tests build by hand: these types are no longer used by a tool (the agent
    // has no library tool), but a test still needs to seed the library the way the operator's API does.
    use harness_qemu::images::{MediaFile, MediaKind, MediaSpec};
    use std::path::Path;

    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        // A **short** base: a machine's VNC socket is `<scratch>/…/tmp/vnc.sock`, and a unix socket path
        // is capped at `SUN_LEN` (108 bytes) — a project-relative scratch directory plus a test's own
        // name plus a pid is longer than that, and the failure surfaced as
        // *"the screen: path must be shorter than SUN_LEN"* under the full suite. The test's name is kept
        // in the directory's first characters, so a failing run is still readable.
        let short: String = name.chars().take(8).collect();
        let dir = std::env::temp_dir()
            .join("qt")
            .join(format!("{short}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    fn stub(name: &str, body: &str) -> PathBuf {
        let path = scratch(&format!("stub-{name}")).join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    /// A manager over a stub QEMU and a stub `qemu-img`, so a machine can be created here.
    fn manager(root: &Path) -> Arc<QemuManager> {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let qemu = bin.join("qemu-system-x86_64");
        // The stub answers the netdev probe the way a QEMU with the socket backend does (`§4.5`): a
        // machine cannot start on a binary that lists neither `dgram` nor `stream`, by design.
        std::fs::write(
            &qemu,
            "#!/bin/sh\n\
             if [ \"$1\" = -netdev ] && [ \"$2\" = help ]; then\n\
             \tprintf '%s\\n' 'Available netdev backend types:' dgram\n\
             \texit 0\n\
             fi\n\
             while :; do sleep 1; done\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let disk = stub(
            "qemu-img",
            "if [ \"$1\" = create ]; then last=; second=; for a in \"$@\"; do second=\"$last\"; last=\"$a\"; done; : > \"$second\"; fi",
        );
        let mut settings = harness_qemu::QemuSettings::new(root.join("db"));
        settings.qemu_dir = Some(bin);
        // Hermetic: this host may have its own QEMU in PATH, and the test asserts on the stub's.
        settings.path_lookup = false;
        settings.disk_tool = disk;
        settings.launch = harness_qemu::LaunchMode::Direct;
        settings.start_timeout = std::time::Duration::from_millis(300);
        Arc::new(QemuManager::with_settings(settings))
    }

    fn workspace(root: &Path) -> VmWorkspace {
        let path = root.join("ws");
        std::fs::create_dir_all(&path).unwrap();
        VmWorkspace { id: "ws-1".to_string(), path }
    }

    fn resolver(workspace: VmWorkspace) -> VmWorkspaceResolver {
        Arc::new(move |_session: &str| Some(workspace.clone()))
    }

    async fn call(tool: &Tool, arguments: serde_json::Value) -> Result<String, ToolError> {
        tool.spawn(
            "call".to_string(),
            arguments,
            CallerContext::human_session("session-1"),
        )
        .await
    }

    fn tool_named<'a>(tools: &'a [Tool], name: &str) -> &'a Tool {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("no tool named {name}"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_agent_can_put_a_shared_folder_on_a_machine_and_take_it_away() {
        // The agent's half of §3.8, which the operator asked about by name: `vm_create` and `vm_start`
        // take `share`, a folder **inside the workspace** named relative to it. Absent — or an explicit
        // empty string — means no share, and an empty string *at start* clears the one a machine has
        // (the API's rule), while omitting the argument leaves it alone.
        // A short scratch name: the machine's console socket lives under it, and a unix socket path is
        // capped at 107 bytes (`start` refuses a longer one by name).
        let root = scratch("sh");
        let ws = workspace(&root);
        let manager = manager(&root);
        // A base image to create from, so `vm_create` has its media.
        let base = root.join("base.qcow2");
        std::fs::write(&base, b"fixture").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "debian".to_string(),
                    name: "Debian".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: None,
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
                &[MediaFile { role: "file", path: &base }],
            )
            .expect("a base image");
        let tools = vm_tools(Arc::clone(&manager), resolver(ws.clone()));

        // Created **with** a share: the relative name is stored, and nothing is created yet.
        let created: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "shared", "image_id": "debian", "disk_gb": 4, "share": "shared/data" }),
            )
            .await
            .expect("the machine is created"),
        )
        .expect("json");
        let id = created["id"].as_str().unwrap_or_else(|| panic!("an id in {created}")).to_string();
        assert_eq!(created["share"], "shared/data", "the agent's share is stored: {created}");
        assert!(
            !ws.path.join("shared/data").exists(),
            "and created when the machine starts, not when it is defined"
        );

        // Started with a **different** share: it is written before the machine boots.
        call(tool_named(&tools, "vm_start"), serde_json::json!({ "vm": id, "share": "elsewhere" }))
            .await
            .expect("the machine starts");
        assert_eq!(manager.store(&ws.id).get(&id).unwrap().share.as_deref(), Some("elsewhere"));
        assert!(ws.path.join("elsewhere").is_dir(), "the folder exists from the start");
        call(tool_named(&tools, "vm_stop"), serde_json::json!({ "vm": id })).await.expect("stops");

        // An explicit empty string clears it; omitting the argument leaves it alone.
        call(tool_named(&tools, "vm_start"), serde_json::json!({ "vm": id, "share": "" }))
            .await
            .expect("the machine starts");
        assert_eq!(manager.store(&ws.id).get(&id).unwrap().share, None, "an empty name is no share");
        call(tool_named(&tools, "vm_stop"), serde_json::json!({ "vm": id })).await.expect("stops");
        call(tool_named(&tools, "vm_start"), serde_json::json!({ "vm": id })).await.expect("starts");
        assert_eq!(manager.store(&ws.id).get(&id).unwrap().share, None, "and an absent one changes nothing");

        // A machine created with no `share` at all has none — the default the operator asked for.
        let plain: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "plain", "image_id": "debian", "disk_gb": 4, "share": "" }),
            )
            .await
            .expect("the machine is created"),
        )
        .expect("json");
        assert_eq!(plain["share"], serde_json::Value::Null, "an empty string is no share: {plain}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_catalog_is_readable_and_the_books_stay_the_operators() {
        // `vm_create` names a recipe id and `vm_start` names library media, so the agent must be able
        // to see what exists — and **only** to see it: the media library and the recipe book are the
        // operator's, and no tool here adds to either (`§2.2`, `§2.4`, `§6.4`).
        let root = scratch("catalog");
        let tools = vm_tools(manager(&root), resolver(workspace(&root)));
        for name in ["vm_image_list", "vm_recipe_list", "vm_recipe_show"] {
            assert!(tools.iter().any(|tool| tool.name() == name), "{name} is offered");
        }
        for writer in ["vm_image_add", "vm_recipe_create", "vm_recipe_update", "vm_recipe_delete"] {
            assert!(
                !tools.iter().any(|tool| tool.name() == writer),
                "'{writer}' must not exist: writing either book is the operator's",
            );
        }

        // The lists: the recipe book seeds the shipped set on the first read, so it is never empty.
        let listed: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_recipe_list"), serde_json::json!({})).await.expect("the recipe list"))
                .expect("json");
        let recipes = listed["recipes"].as_array().expect("recipes");
        assert!(!recipes.is_empty(), "the shipped recipes are listed: {listed}");
        assert!(recipes[0].get("id").and_then(|id| id.as_str()).is_some(), "an id to pass to vm_create: {listed}");
        assert!(
            recipes.iter().all(|recipe| recipe.get("arch").is_some() && recipe.get("installed_from").is_some()),
            "each one says what it runs on and installs from: {listed}",
        );

        // The full recipe, which is what says whether its media are already in the library.
        let id = recipes[0]["id"].as_str().expect("an id").to_string();
        let shown: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_recipe_show"), serde_json::json!({ "recipe": id })).await.expect("the recipe"))
                .expect("json");
        assert_eq!(shown["id"].as_str(), Some(id.as_str()), "the whole recipe comes back: {shown}");
        assert!(shown.get("media").is_some(), "with the media it expects: {shown}");

        // The arch filter narrows the book, and a filter that matches nothing is an empty list, not an
        // error — the agent asked a question, it did not make a mistake.
        let arch = recipes[0]["arch"].as_str().expect("an arch").to_string();
        let filtered: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_recipe_list"), serde_json::json!({ "arch": arch })).await.expect("filtered"))
                .expect("json");
        assert!(filtered["recipes"].as_array().expect("recipes").iter().all(|recipe| recipe["arch"] == arch.as_str()));
        let none: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_recipe_list"), serde_json::json!({ "arch": "sparc" })).await.expect("empty"))
                .expect("json");
        assert_eq!(none["recipes"].as_array().map(Vec::len), Some(0), "no match is an empty list: {none}");

        // An unknown recipe is a sentence naming it, not a panic.
        let missing = call(tool_named(&tools, "vm_recipe_show"), serde_json::json!({ "recipe": "no-such-recipe" })).await;
        assert!(missing.is_err(), "an unknown recipe is refused");

        // The media library, read-only: this database has none, and the listing says so with an empty
        // list rather than an error. A typo in the kind is refused by name.
        let images: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_image_list"), serde_json::json!({})).await.expect("the library"))
                .expect("json");
        assert_eq!(images["images"].as_array().map(Vec::len), Some(0), "an empty library lists empty: {images}");
        assert!(
            call(tool_named(&tools, "vm_image_list"), serde_json::json!({ "kind": "floppy" })).await.is_err(),
            "an unknown kind is refused, not ignored",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_documented_tool_exists_exactly_once() {
        // The list `harness-core` filters on (`VM_TOOL_NAMES`) and the list registered here must be
        // the same list: a name in one and not the other is a tool that is filtered out forever, or a
        // tool nobody filters.
        let root = scratch("names");
        let tools = vm_tools(manager(&root), resolver(workspace(&root)));
        assert_eq!(tools.len(), harness_qemu::VM_TOOL_NAMES.len());
        for name in harness_qemu::VM_TOOL_NAMES {
            assert_eq!(
                tools.iter().filter(|tool| tool.name() == *name).count(),
                1,
                "'{name}' is registered exactly once",
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_session_without_a_workspace_is_refused_rather_than_guessing() {
        let root = scratch("no-workspace");
        let tools = vm_tools(manager(&root), Arc::new(|_session: &str| None));
        let err = call(tool_named(&tools, "vm_list"), serde_json::json!({})).await.unwrap_err();
        assert!(err.as_content().contains("workspace"), "{}", err.as_content());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_tpm_is_the_managers_answer_not_a_machine_without_one() {
        // §3.7: `vm_create`'s `tpm` field is the API's field, and this manager's host has no `swtpm`
        // (the helper is hermetic), so the answer is the sentence naming what to install — not a
        // machine that starts without the device the caller asked for.
        let root = scratch("tpm-tool");
        let manager = manager(&root);
        let tools = vm_tools(Arc::clone(&manager), resolver(workspace(&root)));
        let base = root.join("base.qcow2");
        std::fs::write(&base, b"fixture").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-base".to_string(),
                    name: "Fixture base".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: None,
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
                &[MediaFile { role: "file", path: &base }],
            )
            .unwrap();
        let err = call(
            tool_named(&tools, "vm_create"),
            serde_json::json!({ "name": "sealed", "image_id": "fixture-base", "tpm": true }),
        )
        .await
        .unwrap_err();
        assert!(err.as_content().contains("swtpm"), "{}", err.as_content());
        // And without the field the same call is a machine, so the refusal is about the TPM alone.
        let created: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "plain", "image_id": "fixture-base" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(created["tpm"], false, "{created}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn missing_arguments_are_named() {
        let root = scratch("arguments");
        let tools = vm_tools(manager(&root), resolver(workspace(&root)));
        let err = call(tool_named(&tools, "vm_start"), serde_json::json!({})).await.unwrap_err();
        assert!(err.as_content().contains("vm is required"), "{}", err.as_content());
        let err = call(tool_named(&tools, "vm_console_write"), serde_json::json!({ "vm": "x" })).await.unwrap_err();
        assert!(err.as_content().contains("text is required"), "{}", err.as_content());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_is_reported_compactly_and_a_failed_one_carries_its_reason() {
        // The operator's report: *"when an agent list a vm or get the status, some information is making
        // the agent confuse … the agent only need to know: share, state, tpm, id, ip (without ports,
        // only the ip), name, memory, disk_gb, disk_bytes."* The API keeps the operator's panel view of
        // a machine — the accelerator, the machine type, both address families, the relay's counters and
        // a row per port mapping — and these tools answer with the handful of facts an agent acts on.
        //
        // The one field that is not on that list and still rides along is `error`: `state: "failed"`
        // without the reason is exactly the kind of answer that sends an agent guessing, and the
        // machine's own last words are the reason.
        let status = harness_qemu::VmStatus {
            id: "47e7c3e0-050e-4145-ac4f-72d8b03d267f".to_string(),
            name: "ubuntu test".to_string(),
            state: "running".to_string(),
            arch: "x86_64".to_string(),
            machine: "q35".to_string(),
            created: "2026-09-21".to_string(),
            image: None,
            installer: Some("ubuntu-18-04-mini".to_string()),
            installer_path: None,
            memory_mb: 1024,
            cpus: 4,
            disk_gb: 12,
            accel: Some("kvm".to_string()),
            network: Some("socket".to_string()),
            display: "vnc".to_string(),
            tpm: true,
            share: Some("melancia".to_string()),
            keyboard: "pt-br".to_string(),
            ip: Some("10.177.0.16".to_string()),
            ip6: Some("fe80::5054:ff:fe4b:7ec4".to_string()),
            ports: Vec::new(),
            disk_bytes: 6_678_118_400,
            error: None,
            network_detail: None,
        };

        let json = machine_json(&status);
        let mut keys: Vec<&str> = json.as_object().unwrap().keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["disk_bytes", "disk_gb", "id", "ip", "memory_mb", "name", "share", "state", "tpm"],
            "the agent's nine facts, and nothing of the panel's view: {json}"
        );
        // The address is the *ip*, not a network detail with the mappings and the relay's counters; the
        // list of ports an agent might want is what `vm_create` takes, not what `vm_status` hands back.
        assert_eq!(json["ip"], "10.177.0.16");
        assert_eq!(json["share"], "melancia");
        assert_eq!(json["disk_bytes"], 6_678_118_400u64);
        for absent in ["network_detail", "ports", "ip6", "accel", "arch", "machine", "keyboard", "cpus", "display", "installer"] {
            assert!(json.get(absent).is_none(), "'{absent}' is not the agent's business: {json}");
        }

        // A failed machine says why: the state alone would be the confusion this answers.
        let mut failed = status.clone();
        failed.state = "failed".to_string();
        failed.error = Some("qemu exited 1: no bootable device".to_string());
        let json = machine_json(&failed);
        assert_eq!(json["state"], "failed");
        assert_eq!(json["error"], "qemu exited 1: no bootable device");
        // …and a machine that has not failed carries no empty `error` key at all.
        assert!(machine_json(&status).get("error").is_none());
    }

    #[tokio::test]
    async fn the_agent_creates_a_machine_and_asks_for_its_console() {
        // The agent's own sequence, in miniature: create the machine (from media the operator put in the
        // library — the agent has no tool to add any), start it, and read its tty — with a stub QEMU,
        // because this host has none.
        let root = scratch("sequence");
        let manager = manager(&root);
        let workspace = workspace(&root);
        let tools = vm_tools(Arc::clone(&manager), resolver(workspace.clone()));

        // No media yet, so a machine from the fixture base is refused by name.
        let err = call(
            tool_named(&tools, "vm_create"),
            serde_json::json!({ "name": "debian", "image_id": "nothing" }),
        )
        .await
        .unwrap_err();
        assert!(err.as_content().contains("nothing"), "{}", err.as_content());

        // With a base image in the library, the same call makes a machine and its disk.
        let base = root.join("base.qcow2");
        std::fs::write(&base, b"fixture").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-base".to_string(),
                    name: "Fixture base".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: None,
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
                &[MediaFile { role: "file", path: &base }],
            )
            .unwrap();
        let created: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "debian", "image_id": "fixture-base", "disk_gb": 4 }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["state"], "stopped");
        assert!(workspace.path.join(".harness/vms").join(&id).join("disk.qcow2").is_file());

        // Start it, list it, and read the console: the guest wrote nothing (the stub has no serial
        // line), which is an empty answer and not an error.
        let started: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_start"), serde_json::json!({ "vm": id, "wait_ms": 500 })).await.unwrap(),
        )
        .unwrap();
        assert_eq!(started["state"], "running");
        // The answer is the machine **compactly** (`machine_json`): the agent's nine facts and nothing
        // of the operator's panel view — no accelerator, no machine type, no `network_detail` with the
        // relay's counters, no `ports` list, no second address family.
        assert_eq!(
            started.as_object().map(|o| { let mut keys: Vec<&str> = o.keys().map(|k| k.as_str()).collect(); keys.sort_unstable(); keys }),
            Some(vec!["disk_bytes", "disk_gb", "id", "ip", "memory_mb", "name", "share", "state", "tpm"]),
            "{started}"
        );
        assert_eq!(started["memory_mb"], 1024);
        assert_eq!(started["disk_gb"], 4);
        let listed: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_list"), serde_json::json!({})).await.unwrap()).unwrap();
        assert_eq!(listed["vms"][0]["id"], serde_json::json!(id));
        let console: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_read"), serde_json::json!({ "vm": id })).await.unwrap(),
        )
        .unwrap();
        assert_eq!(console["data"], "");

        // Stop it: the machine goes away and the status says so.
        let stopped: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_stop"), serde_json::json!({ "vm": id, "timeout_ms": 500 })).await.unwrap(),
        )
        .unwrap();
        assert_eq!(stopped["state"], "stopped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_agent_may_read_the_books_but_not_write_them() {
        // The operator's rule, amended: the agent creates **machines**, and it has to be able to name
        // the recipe and the media a machine is built from — so the catalog is readable. **Writing**
        // either book is still the operator's, reached through the API and the dialogs: a tool to adopt
        // an arbitrary host path into the library, or to define a recipe, is authority the agent must
        // not have. Both lists (`VM_TOOL_NAMES`, what `harness-core` filters on, and the registered
        // set here) are compared generically by `every_documented_tool_exists_exactly_once`; this test
        // pins the two names that must stay out.
        let root = scratch("no-library-writers");
        let manager = manager(&root);
        let tools = vm_tools(Arc::clone(&manager), resolver(workspace(&root)));
        for forbidden in ["vm_image_add", "vm_recipe_create", "vm_recipe_update", "vm_recipe_delete"] {
            assert!(
                !tools.iter().any(|tool| tool.name() == forbidden),
                "{forbidden} must not be offered to the agent",
            );
            assert!(
                !harness_qemu::VM_TOOL_NAMES.contains(&forbidden),
                "{forbidden} must not be in VM_TOOL_NAMES",
            );
        }
        // …the catalog is readable, so `vm_create` can be given a recipe id and `vm_start` a media id.
        for readable in ["vm_image_list", "vm_recipe_list", "vm_recipe_show"] {
            assert!(
                tools.iter().any(|tool| tool.name() == readable) && harness_qemu::VM_TOOL_NAMES.contains(&readable),
                "{readable} is offered to the agent",
            );
        }
        // …and the machine tools are all still there.
        for expected in [
            "vm_list",
            "vm_status",
            "vm_start",
            "vm_stop",
            "vm_console_read",
            "vm_console_write",
            "vm_create",
            "vm_disk_create",
            "vm_screenshot",
            "vm_pointer",
            "vm_mouse",
            "vm_keyboard",
        ] {
            assert!(tools.iter().any(|tool| tool.name() == expected), "{expected} is missing");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_display_tools_capture_and_drive_a_graphical_machine() {
        // specs/qemu-vms-specs.md §6.2/§7: the agent's half of a graphical machine, over the same RFB
        // connection the operator's viewer uses — against a scripted screen, with no QEMU.
        let root = scratch("display-tools");
        let manager = manager(&root);
        let workspace = workspace(&root);
        let tools = vm_tools(Arc::clone(&manager), resolver(workspace.clone()));
        let base = root.join("base.qcow2");
        std::fs::write(&base, b"fixture").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "fixture-base".to_string(),
                    name: "Fixture base".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: None,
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
                &[MediaFile { role: "file", path: &base }],
            )
            .unwrap();

        // A graphical machine and a headless one, made through the agent's own tool.
        let created: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "screen", "image_id": "fixture-base", "disk_gb": 2, "display": "vnc" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let vm = created["id"].as_str().unwrap().to_string();
        // The screen mode is the machine's own business now: the tools report it compactly and the
        // operator's dialog is where `display` is read (`machine_json`).
        let headless: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_create"),
                serde_json::json!({ "name": "plain", "image_id": "fixture-base", "disk_gb": 2 }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let plain = headless["id"].as_str().unwrap().to_string();

        // The machine's screen, scripted: a 40x12 pattern on the socket the manager hands out.
        let width = 40u16;
        let height = 12u16;
        let pattern = harness_vm_display::testing::pattern(width, height);
        let frame = harness_vm_display::Frame::from_rgb(width, height, pattern.clone()).expect("a frame");
        let socket = manager.vnc_socket(&vm);
        let mut fake = harness_vm_display::testing::fake_vnc(&socket, frame).await.expect("the screen");

        // A machine that is not running has no screen to capture, and the tool says so rather than
        // handing back a black rectangle.
        let refused = call(
            tool_named(&tools, "vm_screenshot"),
            serde_json::json!({ "vm": plain, "file_path": "shots/plain.png" }),
        )
        .await
        .unwrap_err();
        assert!(refused.as_content().contains("is not running"), "{}", refused.as_content());

        // …but its **keyboard** is not the screen's (`§3.6.1`): the keys go on the machine's own control
        // socket, so they are typed where no display is being drawn on at all — a boot menu, a
        // serial-only guest — and the tool does not ask the screen whether it is in use.
        let plain_qmp = fake_qmp(&manager.qmp_socket(&plain)).await;
        let answer: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_keyboard"), serde_json::json!({ "vm": plain, "action": "key", "keys": "Enter" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["method_used"], "qmp");
        let typed = qmp_qcodes(&plain_qmp, 6);
        assert!(
            typed.contains(&("ret".to_string(), true)),
            "the Enter key reaches a machine with no screen drawn on: {typed:?}"
        );

        // The capture: a PNG in the workspace, plus the attachment block the front end renders.
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_screenshot"),
                serde_json::json!({ "vm": vm, "file_path": "shots/one.png" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["type"], "image");
        assert_eq!(answer["source_kind"], "vm_screen");
        assert_eq!(answer["width"], width);
        assert_eq!(answer["height"], height);
        assert_eq!(answer["blank"], false, "a screen with pixels is not blank: {answer}");
        let written = workspace.path.join("shots/one.png");
        assert!(written.is_file(), "the picture is where the caller said");
        let decoded = harness_vm_display::Frame::from_png(&std::fs::read(&written).unwrap()).expect("a PNG");
        assert_eq!(decoded.rgb, pattern, "the whole screen, pixel for pixel");

        // A region and a scale are honoured rather than ignored.
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_screenshot"),
                serde_json::json!({
                    "vm": vm, "file_path": "shots/corner.png",
                    "region": { "x": 0, "y": 0, "width": 4, "height": 2 }, "scale": 0.5
                }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!((answer["width"].as_u64(), answer["height"].as_u64()), (Some(2), Some(1)));
        let decoded = harness_vm_display::Frame::from_png(&std::fs::read(workspace.path.join("shots/corner.png")).unwrap())
            .expect("a PNG");
        // Nearest-neighbour at half size takes every other pixel: columns 0 and 2 of row 0.
        assert_eq!(decoded.rgb, vec![0, 0, 0x40, 16, 0, 0x40]);
        // A path outside the workspace is refused, and a missing one is named.
        let outside = call(
            tool_named(&tools, "vm_screenshot"),
            serde_json::json!({ "vm": vm, "file_path": "../escape.png" }),
        )
        .await
        .unwrap_err();
        assert!(outside.as_content().contains("inside the workspace"), "{}", outside.as_content());

        // Input: the pointer, the buttons and the keyboard, in RFB messages the fake records.
        let answer: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_pointer"), serde_json::json!({ "vm": vm, "action": "move", "x": 5, "y": 6 }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!((answer["x"].as_u64(), answer["y"].as_u64()), (Some(5), Some(6)));
        assert_eq!(recorded_pointer(&mut fake).await, vec![5, 0, 0, 5, 0, 6], "an absolute pointer move");
        let answer: serde_json::Value =
            serde_json::from_str(&call(tool_named(&tools, "vm_pointer"), serde_json::json!({ "vm": vm, "action": "get" })).await.unwrap())
                .unwrap();
        assert_eq!((answer["x"].as_u64(), answer["y"].as_u64()), (Some(5), Some(6)), "where we put it");
        assert_eq!(answer["screen"]["width"], width);

        // A right click at a point: move, press with the right-button bit, release.
        call(
            tool_named(&tools, "vm_mouse"),
            serde_json::json!({ "vm": vm, "action": "click", "button": "right", "at": { "x": 3, "y": 4 } }),
        )
        .await
        .unwrap();
        assert_eq!(recorded_pointer(&mut fake).await, vec![5, 0, 0, 3, 0, 4], "moved first");
        assert_eq!(recorded_pointer(&mut fake).await, vec![5, 4, 0, 3, 0, 4], "right button down (bit 3)");
        assert_eq!(recorded_pointer(&mut fake).await, vec![5, 0, 0, 3, 0, 4], "and released");

        // Typing: the shifted level is what a person's fingers do — and the keys go to the machine's
        // **own keyboard channel** (QMP `input-send-event`), not into the screen's RFB stream, so this
        // works even where nothing is drawn on the display (`§3.6.1`).
        let qmp = fake_qmp(&manager.qmp_socket(&vm)).await;
        let answer: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_keyboard"), serde_json::json!({ "vm": vm, "action": "type", "text": "Hi", "delay_ms": 0 }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["sent"], 2);
        assert_eq!(answer["method_used"], "qmp");
        let typed = qmp_qcodes(&qmp, 8);
        // `clear_modifiers` is on by default, so the four modifiers are released before the text — the
        // same belt-and-braces the desktop's keyboard tool does.
        for modifier in ["ctrl", "shift", "alt", "meta_l"] {
            assert!(typed.contains(&(modifier.to_string(), false)), "modifier {modifier} released: {typed:?}");
        }
        assert!(typed.contains(&("shift".to_string(), true)), "Shift down for the capital: {typed:?}");
        assert!(typed.contains(&("h".to_string(), true)) && typed.contains(&("i".to_string(), true)), "{typed:?}");

        // A combination: ctrl+alt+Delete, and a key nobody knows is a sentence.
        call(
            tool_named(&tools, "vm_keyboard"),
            serde_json::json!({ "vm": vm, "action": "key", "keys": "ctrl+alt+Delete" }),
        )
        .await
        .unwrap();
        let combination = qmp_qcodes(&qmp, 8);
        for qcode in ["ctrl", "alt", "delete"] {
            assert!(combination.iter().any(|(code, _)| code == qcode), "{qcode} in {combination:?}");
        }
        let refused = call(
            tool_named(&tools, "vm_keyboard"),
            serde_json::json!({ "vm": vm, "action": "key", "keys": "hyper+x" }),
        )
        .await
        .unwrap_err();
        assert!(refused.as_content().contains("not a modifier"), "{}", refused.as_content());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The next pointer event the fake recorded, as RFB bytes.
    async fn recorded_pointer(fake: &mut harness_vm_display::testing::FakeVnc) -> Vec<u8> {
        for _ in 0..16 {
            match fake.next_message(std::time::Duration::from_secs(2)).await {
                Some(message) if message.first() == Some(&5) => return message,
                Some(_) => continue,
                None => break,
            }
        }
        panic!("no pointer event reached the screen");
    }

    /// Every `(qcode, down)` the machine's control socket has been told so far.
    fn qmp_qcodes(
        received: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        at_least: usize,
    ) -> Vec<(String, bool)> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let events: Vec<(String, bool)> = received
                .lock()
                .expect("the sink")
                .iter()
                .flat_map(|call| {
                    call["arguments"]["events"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                })
                .filter_map(|event| {
                    Some((
                        event["data"]["key"]["data"].as_str()?.to_string(),
                        event["data"]["down"].as_bool()?,
                    ))
                })
                .collect();
            if events.len() >= at_least || std::time::Instant::now() > deadline {
                return events;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A QEMU control socket that answers the handshake and records every `input-send-event`.
    async fn fake_qmp(
        socket: &std::path::Path,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
        let _ = std::fs::create_dir_all(socket.parent().expect("a parent"));
        let listener = tokio::net::UnixListener::bind(socket).expect("a control socket");
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = received.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sink = sink.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
                    let (read, mut write) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    let _ = write.write_all(b"{\"QMP\":{\"version\":{}}}\n").await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let value: serde_json::Value =
                            serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
                        if value["execute"] == "input-send-event" {
                            sink.lock().expect("the sink").push(value);
                        }
                        let _ = write.write_all(b"{\"return\":{}}\n").await;
                    }
                });
            }
        });
        received
    }

    /// A toy tty on a machine's console: it **runs** a line submitted with CR (`ran: <line>`), answers
    /// `interrupted` to `Ctrl+C` (0x03), draws a window on `tui`, floods on `flood`, and ignores a bare
    /// LF — the measured behaviour of the live guest (`specs/vm-console-specs.md` §1.3).
    #[cfg(unix)]
    fn toy_tty(listener: std::os::unix::net::UnixListener) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().expect("the harness connects");
            stream.set_read_timeout(Some(std::time::Duration::from_millis(400))).unwrap();
            let mut pending = String::new();
            let mut ran = Vec::new();
            let mut buffer = [0u8; 512];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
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
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Ok(read) => {
                        for byte in &buffer[..read] {
                            match byte {
                                0x03 => {
                                    // The interrupt an installer's menu is left with.
                                    pending.clear();
                                    let _ = stream.write_all(b"\r\ninterrupted\r\n");
                                }
                                b'\r' => {
                                    let line = std::mem::take(&mut pending);
                                    let answer = match line.as_str() {
                                        "tui" => "\x1b[?1049h\x1b[2J\x1b[1;1Htop - 12:00".to_string(),
                                        "flood" => (0..40).map(|i| format!("line {i}\r\n")).collect(),
                                        other => format!("\r\nran: {other}\r\n"),
                                    };
                                    let _ = stream.write_all(answer.as_bytes());
                                    ran.push(line);
                                }
                                // A bare LF runs nothing, which is the defect of §1.3.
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

    /// A machine with a base image to create from, a running stub machine, and a toy tty on its console.
    #[cfg(unix)]
    async fn machine_with_a_tty(
        root: &Path,
        manager: &Arc<QemuManager>,
        tools: &[Tool],
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let base = root.join("base.qcow2");
        std::fs::write(&base, b"fixture").unwrap();
        manager
            .library()
            .add_paths(
                MediaSpec {
                    id: "debian".to_string(),
                    name: "Debian".to_string(),
                    kind: MediaKind::Base,
                    arch: Some("x86_64".to_string()),
                    machine: None,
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
                &[MediaFile { role: "file", path: &base }],
            )
            .expect("a base image");
        let created: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(tools, "vm_create"),
                serde_json::json!({ "name": "console", "image_id": "debian", "disk_gb": 4 }),
            )
            .await
            .expect("the machine is created"),
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        call(tool_named(tools, "vm_start"), serde_json::json!({ "vm": id })).await.expect("the machine starts");
        // The console socket is the one the harness reaches: the same runtime `/tmp` as QMP.
        let socket = manager.qmp_socket(&id).with_file_name("console.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a console socket");
        (id, toy_tty(listener))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_console_tools_answer_a_window_a_tail_or_the_stream() {
        // §6.1 to §6.3 at the tool surface, which is where the agent meets them: a flood cannot flood,
        // a TUI reads as its window, `enter` runs a line where the old LF did not, and `send` writes and
        // reads in one call.
        let root = scratch("ct");
        let ws = workspace(&root);
        let manager = manager(&root);
        let tools = vm_tools(Arc::clone(&manager), resolver(ws.clone()));
        let (id, tty) = machine_with_a_tty(&root, &manager, &tools).await;

        // A **flood** (40 lines) read with the default arguments is a bounded tail with a note saying
        // so, not 40 lines: this is the token fix (acceptance criteria 1 and 2).
        let answer: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_send"), serde_json::json!({ "vm": id, "text": "flood", "lines": 10 }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["matched"], false, "no pattern was asked for: {answer}");
        assert_eq!(answer["timed_out"], false, "the output settled: {answer}");
        let data = answer["data"].as_str().unwrap();
        assert!(data.starts_with("[console: showing the last 10 of"), "{data}");
        assert!(data.ends_with("line 39"), "{data}");
        assert_eq!(data.matches("line ").count(), 10, "ten lines, not forty: {data}");

        // A full-screen program: `auto` answers the **window**, with the alternate screen reported.
        let answer: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_send"), serde_json::json!({ "vm": id, "text": "tui" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["mode"], "screen", "a TUI is what a person would see: {answer}");
        assert_eq!(answer["alternate"], true);
        assert_eq!(answer["data"], "top - 12:00", "the window, with no escapes: {answer}");

        // `until` stops the wait as soon as the pattern is there, and says it matched.
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_console_send"),
                serde_json::json!({ "vm": id, "text": "ls", "until": "ran: ls", "mode": "history" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["matched"], true, "{answer}");
        assert!(!answer["timed_out"].as_bool().unwrap());
        assert!(answer["data"].as_str().unwrap().contains("ran: ls"), "{answer}");

        // `enter: lf` is the old defect: nothing runs. `enter: cr` is what a shell submits on.
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_console_write"),
                serde_json::json!({ "vm": id, "text": "whoami", "enter": "lf" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["enter"], "lf");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let tail: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_read"), serde_json::json!({ "vm": id, "mode": "history", "lines": 5 }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!tail["data"].as_str().unwrap().contains("ran: whoami"), "a bare LF runs nothing: {tail}");
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_console_write"),
                serde_json::json!({ "vm": id, "text": "whoami", "enter": "cr" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["enter"], "cr", "and `newline: true` means CR now: {answer}");
        std::thread::sleep(std::time::Duration::from_millis(250));
        let tail: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_read"), serde_json::json!({ "vm": id, "mode": "history", "lines": 5 }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(tail["data"].as_str().unwrap().contains("ran: whoami"), "{tail}");

        // `keys` are the bytes a terminal sends: `ctrl+c` reaches the guest as 0x03.
        let answer: serde_json::Value = serde_json::from_str(
            &call(
                tool_named(&tools, "vm_console_send"),
                serde_json::json!({ "vm": id, "keys": ["ctrl+c"], "mode": "history", "lines": 5 }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(answer["data"].as_str().unwrap().contains("interrupted"), "{answer}");

        // The **stream** is still there, with the escapes `keep`ed or `strip`ped on request.
        let kept: serde_json::Value = serde_json::from_str(
            &tool_named(&tools, "vm_console_read")
                .spawn(
                    "call".to_string(),
                    serde_json::json!({ "vm": id, "mode": "raw", "ansi": "keep" }),
                    CallerContext::human_session("session-2"),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            kept["data"].as_str().unwrap().contains("\u{1b}[?1049h"),
            "the stream is byte-for-byte on request: {kept}"
        );
        let stripped: serde_json::Value = serde_json::from_str(
            &tool_named(&tools, "vm_console_read")
                .spawn(
                    "call".to_string(),
                    serde_json::json!({ "vm": id, "mode": "raw", "ansi": "strip" }),
                    CallerContext::human_session("session-3"),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let text = stripped["data"].as_str().unwrap();
        assert!(!text.contains('\u{1b}'), "the escapes are gone by default: {text}");
        assert!(text.contains("top - 12:00"), "{text}");

        // And the session is part of the answer: a machine that was stopped and started again says so.
        let before: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_read"), serde_json::json!({ "vm": id, "mode": "history" }))
                .await
                .unwrap(),
        )
        .unwrap();
        call(tool_named(&tools, "vm_stop"), serde_json::json!({ "vm": id, "timeout_ms": 500 }))
            .await
            .expect("the machine stops");
        call(tool_named(&tools, "vm_start"), serde_json::json!({ "vm": id })).await.expect("and starts again");
        let after: serde_json::Value = serde_json::from_str(
            &call(tool_named(&tools, "vm_console_read"), serde_json::json!({ "vm": id, "mode": "history" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            after["generation"].as_u64().unwrap() > before["generation"].as_u64().unwrap(),
            "a stop and a start are a new console session: {after}"
        );
        assert_eq!(after["reset"], true, "{after}");
        assert_eq!(after["data"], "", "and the previous boot is not in it: {after}");

        tty.join().expect("the guest finishes");
        let _ = std::fs::remove_dir_all(&root);
    }
}
