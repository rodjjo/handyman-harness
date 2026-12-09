//! # harness-core
//!
//! The orchestrator of the harness. It wires together the three injected
//! subsystems, keeps the process running, and drives the agent's tool-calling
//! loop — feeding streamed chunks back to the browser through the
//! [`SessionBridge`](harness_httpd::SessionBridge).
//!
//! ## Dependency injection
//!
//! `harness-core` owns **no** concrete choice of how `harness-config`,
//! `harness-client`, or `harness-httpd` are built. Instead [`HarnessCore::create`]
//! takes three *factory* closures; the app decides how each subsystem is
//! constructed and hands `harness-core` just what it needs to manage them:
//!
//! ```text
//! core = create(
//!     make-harness-config,  // ()                -> Result<Config,   String>
//!     make-harness-client,  // (&Config)         -> OpenAiClient
//!     make-harness-httpd,   // (Config, Hub)     -> HttpdTask
//! )
//! core->add_tools(read_file_tool(...))
//! core->run()
//! ```
//!
//! ```mermaid
//! flowchart TD
//!   Browser["Browser"] -->|POST /api/chat| Hub["SessionHub"]
//!   Hub -->|enqueue| Drive["drive task (per session)"]
//!   Drive -->|drive| Client["harness-client (OpenAI agent)"]
//!   Client -->|tool_calls| Drive
//!   Drive -->|execute| Tools["harness-tools (read_file, …)"]
//!   Drive -->|append + persist| DB["harness-database"]
//!   Drive -->|append + record| Bridge["SessionBridge"]
//!   Bridge -->|snapshot/events| Ws["harness-httpd /ws"]
//!   Hub -->|list/create/delete| DB
//!   Ws -.->|browser closes| Bridge
//!   Note: each session is driven independently and in parallel; no session
//!   reads or writes another session's messages.
//! ```
//!
//! ## How the loop keeps running
//!
//! `run()` builds a [`SessionHub`](harness_httpd::SessionHub) rooted at the
//! configured database, loads any existing workspaces/sessions into it, and
//! spawns the injected HTTP server with that hub. It then drains the hub's
//! notification channel: one independent drive task is spawned per live session,
//! each reading that session's own turn queue. Every `POST /api/chat` (carrying a
//! `session_id`) enqueues a user message on the matching session; the drive task
//! streams the agent's reply to the browser over that session's websocket and
//! persists the conversation to the database **after each completed message** (
//! never mid-stream). Sessions run in parallel and never touch each other's
//! messages, so the same user can spawn as many conversations as they like.

use std::sync::Arc;

use futures::StreamExt;
use harness_client::api::{Message, ToolCall, ToolDefinition};
use harness_client::{CompletionStream, OpenAiClient, StreamChunk};
use harness_client::tools::{CallerContext, ToolRegistry};
use std::sync::Mutex;
use harness_config::Config;
use harness_database::Database;
use harness_bash_tools::{bash_tools, BashRuntime};
#[cfg(unix)]
use harness_bash_tools::{persistent_bash_tools, PtyRuntime};
use harness_filesystem_tools::{filesystem_tools, FileSystemState, ModelCapabilityResolver};
use harness_httpd::{HttpdTask, SessionBridge, SessionEngine, SessionEvent, SessionHub, ToolCallInfo};
use harness_goals::{Continuation, DriverError, GoalDecider, GoalDriver, GoalSnapshot, GoalSystemResolver, goal_tools};
use harness_tools::Tool;
use std::path::PathBuf;

/// An orchestrator built from injected factories.
///
/// Construct it with [`HarnessCore::create`], register tools with
/// [`HarnessCore::add_tools`], and start it with [`HarnessCore::run`].
pub struct HarnessCore {
    config: Config,
    /// The harness's **one** tool registry. Every provider client the pool builds borrows it, so
    /// the tools are registered once and a session reaches the same toolset whichever provider it
    /// runs on.
    registry: Arc<Mutex<ToolRegistry>>,
    /// Every declared provider's client (built over `registry`) and model registry. A turn resolves
    /// its transport here from the session's own route, which is what lets sessions on different
    /// providers run in parallel.
    pool: Arc<harness_httpd::ProviderPool>,
    /// The hub that owns every live session, its persistence, and the turn
    /// queue the drive tasks drain. Built from the configured database directory.
    hub: SessionHub,
    /// Builds the goal decision backend for **one turn**, from the session's resolved client and
    /// model.
    ///
    /// A factory rather than a single shared instance: a decision is a model call, so it has to go
    /// to the provider the session runs on. The drive loop is the only place that knows the route,
    /// so it builds the decider there and the round driver keeps calling a plain
    /// [`GoalDecider`].
    decider_factory: Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
    /// The injected factory that produces the HTTP server task. Consumed by
    /// [`HarnessCore::run`]; kept as a boxed `FnOnce` so `harness-core` stays
    /// agnostic about how `harness-httpd` is built.
    httpd_factory: Box<dyn FnOnce(Config, SessionHub) -> HttpdTask + Send>,
}

/// How long a `failOnStartupError` server is given to reach its first connection outcome
/// before harness startup is refused.
pub const MCP_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The MCP bridge's view of the harness tool registry: the one place bridged tools are
/// registered into and withdrawn from.
struct ClientToolSink {
    registry: Arc<Mutex<ToolRegistry>>,
}

impl harness_mcp::McpToolSink for ClientToolSink {
    fn register(&self, tool: Tool) -> Result<(), String> {
        let name = tool.name().to_string();
        let result = self.registry.lock().expect("tool registry poisoned").register(tool);
        if result.is_ok() {
            harness_log::info("harness-core", format!("registered tool '{name}' (MCP bridge)"));
        }
        result
    }

    fn unregister(&self, name: &str) -> bool {
        let removed = self.registry.lock().expect("tool registry poisoned").unregister(name).is_some();
        if removed {
            harness_log::info("harness-core", format!("unregistered tool '{name}' (MCP bridge)"));
        }
        removed
    }
}

/// The tool definitions currently in `registry`, for the provider's request envelope.
/// The tool schemas one session's model is offered.
///
/// The registry is deployment-wide, but a workspace's settings decide what its sessions may use: a
/// workspace with the desktop switched off is not offered the screen tools
/// ([`harness_display_tools::SCREEN_TOOL_NAMES`]) — no screen is started for it, so they could only
/// fail, and a tool that exists only to fail is worse than a tool that is not there; one with the
/// `vm` switch off is not offered the machine tools; one without `containers` is not offered the
/// container tools; and one that is not an **image administrator** is not offered the store-facing
/// ones (`specs/feature-sandboxed-containers.md` §8.4). Everything else — bash, files, jobs, goals —
/// is identical in both cases.
///
/// Filtered as JSON because the wire shape *is* what the model sees, which keeps the decision here
/// rather than in a second copy of the tool schema.
fn session_tool_schemas(registry: &Arc<Mutex<ToolRegistry>>, database: &Database, workspace: &str) -> String {
    // The **effective** switches (`specs/full-access-specs.md` §1.3): a full-access workspace is
    // offered none of the screen, machine, container or store tools, whatever its stored switches say.
    let (desktop, vm, containers, image_admin) = match database.get_workspace(workspace) {
        Ok(workspace) => (
            workspace.desktop_enabled(),
            workspace.vm_enabled(),
            workspace.containers_enabled(),
            workspace.image_admin_enabled(),
        ),
        Err(_) => (true, false, false, false),
    };
    filter_workspace_tools(registry_tool_definitions(registry), desktop, vm, containers, image_admin)
}

/// The tool definitions a session's model may see: without a desktop, no screen tools; without the
/// `vm` switch, no machine tools; without `containers`, no container tools; and without
/// `image_admin`, no store-facing tools.
///
/// Applied both where an engine is built and on every turn's request — the turn loop re-reads the
/// registry each round (MCP servers publish and withdraw tools while a session runs), and the request
/// carries that list, so the rule has to be applied to what is actually sent. The live probe caught
/// exactly that: filtering only the meter's copy left the provider's list untouched.
fn filter_workspace_tool_definitions(
    tools: Vec<ToolDefinition>,
    desktop: bool,
    vm: bool,
    containers: bool,
    image_admin: bool,
) -> Vec<ToolDefinition> {
    if desktop && vm && containers && image_admin {
        return tools;
    }
    tools
        .into_iter()
        .filter(|tool| {
            let name = tool.name();
            // A workspace's own switches decide what its sessions are offered: no desktop means the
            // screen tools could only fail, no `vm` means the machine tools have nothing to reach
            // (`specs/qemu-vms-specs.md` §7), and no `containers` means there is no socket for the
            // container tools to reach either (`specs/feature-sandboxed-containers.md` §8.4).
            if !desktop && harness_display_tools::SCREEN_TOOL_NAMES.contains(&name) {
                return false;
            }
            if !vm && harness_qemu::VM_TOOL_NAMES.contains(&name) {
                return false;
            }
            // The store-facing tools are a second grant, not a subset of the first: running a
            // container and changing what every workspace may run are different powers (§7.4), so a
            // container workspace that is not an administrator still sees none of them.
            if !image_admin && harness_docker_tools::IMAGE_TOOL_NAMES.contains(&name) {
                return false;
            }
            if !containers && harness_docker_tools::TOOL_NAMES.contains(&name) {
                return false;
            }
            true
        })
        .collect()
}

/// Wait for the operator's stop: `SIGINT` (Ctrl-C) or `SIGTERM` (a service manager, `docker stop`).
///
/// `SIGTERM` matters as much as Ctrl-C: a harness run under systemd or a container is stopped that way,
/// and a process that only watches `SIGINT` dies without stopping the machines it started.
#[cfg(unix)]
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        // Without a SIGTERM handler, Ctrl-C is still a stop.
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return "interrupt";
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "interrupt",
        _ = terminate.recv() => "termination signal",
    }
}

/// Off unix there is no `SIGTERM` to watch.
#[cfg(not(unix))]
async fn shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "interrupt"
}

/// [`filter_workspace_tool_definitions`] as the JSON the wire carries.
fn filter_workspace_tools(tools: Vec<ToolDefinition>, desktop: bool, vm: bool, containers: bool, image_admin: bool) -> String {
    let tools = filter_workspace_tool_definitions(tools, desktop, vm, containers, image_admin);
    serde_json::to_string(&tools).unwrap_or_default()
}

fn registry_tool_definitions(registry: &Arc<Mutex<ToolRegistry>>) -> Vec<ToolDefinition> {
    registry
        .lock()
        .expect("tool registry poisoned")
        .iter()
        .map(harness_client::tools::ToolWire::to_tool_definition)
        .collect()
}

/// Model-name substrings that declare vision input capability (spec §3.4). Matched
/// case-insensitively as substrings of the configured model name.
const VISION_MODEL_MARKERS: &[&str] = &[
    "vision",
    "gpt-4o",
    "gpt-4-turbo",
    "gpt-4.1",
    "gemini",
    "claude-3.5",
    "claude-3-opus",
    "nano",
];

/// Whether a session's configured model route declares vision input capability
/// (spec §3.4). The harness tracks a session only by its model *name* (there is no
/// per-route capability metadata yet), so this encodes the policy directly: a route
/// declares vision only when its name matches one of the known multimodal models
/// above. It is deny-by-default and lives in a single place, so reconfiguring which
/// routes are vision-capable is a one-line change once routes carry richer metadata.
fn vision_model(model: &str) -> bool {
    let candidate = model.to_ascii_lowercase();
    VISION_MODEL_MARKERS.iter().any(|marker| candidate.contains(marker))
}

/// Whether a session's model route declares vision input — the one policy, asked by both the
/// `read_image` tool (through a resolver) and the request path (which decides whether an uploaded
/// image can be sent or has to be replaced by a note).
fn session_accepts_images(hub: &SessionHub, session_id: &str) -> bool {
    let Some(bridge) = hub.get_bridge(session_id) else {
        return false;
    };
    // Per-model settings are keyed by (**provider**, model), so the question is asked about the
    // exact route the turn will run on. A session with no route cannot run at all, so it is gated
    // off rather than measured against some other provider's same-named model.
    let (Some(provider), Some(model)) = (bridge.provider(), bridge.model()) else {
        return false;
    };
    hub.model_vision(&provider, &model).unwrap_or_else(|| vision_model(&model))
}

/// Prepare one transcript message for the wire.
///
/// Two things happen here, and nowhere else:
///
/// * an attached image (a *file reference* in the transcript) is inlined as the `data:` URL the
///   provider expects, and
/// * when the session's route declares **no vision**, the images are replaced by a note instead of
///   being sent. The note is part of the text the model reads, so it can say "I cannot see the
///   image" rather than silently answering about something it never received — the same wording
///   the MCP bridge uses for a tool-returned image.
fn prepare_outgoing(message: Message, vision: bool) -> Message {
    if message.images.is_empty() {
        return message;
    }
    if !vision {
        if message.images.is_empty() {
            return message;
        }
        let omitted = message.images.len();
        let note = format!(
            "[{omitted} attached image{} omitted: the current model route does not declare vision input capability]",
            if omitted == 1 { "" } else { "s" },
        );
        let text = match message.content.as_deref() {
            Some(text) if !text.trim().is_empty() => format!("{text}\n\n{note}"),
            _ => note,
        };
        return Message { content: Some(text), images: Vec::new(), ..message };
    }
    message.inline_images().unwrap_or(message)
}

/// Report an image that reached a request without being inlined.
///
/// The serializer cannot know whether it is rendering a request or a snapshot, so the check lives
/// where a request is actually built: an un-inlined image there means the model was sent a message
/// whose picture is missing, which is worth a loud line rather than a silent omission.
fn warn_uninlined_images(messages: &[Message], where_: &str) {
    let unlined: usize = messages.iter().map(|message| message.images.iter().filter(|part| part.url().is_none()).count()).sum();
    if unlined > 0 {
        harness_log::warn(
            "harness-core",
            format!("{unlined} image(s) reached the {where_} request without being inlined; they are not being sent"),
        );
    }
}

/// One message of a summarization prompt: any attached image becomes a line of text.
///
/// The checkpoint should record that an image was part of the span (a later reader of the summary
/// needs to know the conversation was about a picture), and it must not carry the bytes: the
/// summarizer is asked for a text checkpoint, and the pixels would cost context for nothing.
fn summarizer_message(message: &Message) -> Message {
    if message.images.is_empty() {
        return message.clone();
    }
    let described: Vec<String> = message
        .images
        .iter()
        .map(|part| match part {
            harness_client::api::ImagePart::File { path, media_type, width, height, .. } => {
                let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                format!("[image attached: {name} ({media_type}, {width}×{height})]")
            }
            harness_client::api::ImagePart::DataUrl(_) => "[image attached]".to_string(),
        })
        .collect();
    let text = match message.content.as_deref() {
        Some(text) if !text.trim().is_empty() => format!("{text}\n\n{}", described.join("\n")),
        _ => described.join("\n"),
    };
    Message { content: Some(text), images: Vec::new(), ..message.clone() }
}

/// The context window a session's model is measured against for a turn.
///
/// The hub owns the resolution — the operator's `--force-ctx-size`, then the model's
/// saved `models-settings.yml` entry (for the session's override, or for the
/// configured default model when it has none), then the provider-advertised window,
/// then the built-in default — so the engine, the snapshot and the front end's
/// denominator can never disagree.
fn effective_context_window(_config: &Config, hub: &SessionHub, provider: Option<&str>, model: Option<&str>) -> u64 {
    hub.resolved_context_window(provider, model)
}

/// The deployment's `web_fetch` policy, assembled from the resolved configuration.
///
/// The URL ceiling and the markup-nesting ceiling are not deployment tunables: the first is part
/// of the tool's contract with the model, the second is a liveness property of the converter (a
/// deeply nested document must be omitted, not walked). Both therefore come from the capability's
/// own defaults, and the four that *are* tunable come from configuration — which is why this
/// lives here, in the one crate that depends on both.
pub fn webfetch_limits(config: &harness_config::Config) -> harness_webfetch_tools::FetchLimits {
    harness_webfetch_tools::FetchLimits {
        timeout: std::time::Duration::from_millis(config.fetch_timeout_ms()),
        max_output_chars: config.fetch_max_output_chars(),
        max_response_bytes: config.fetch_max_response_bytes(),
        max_body_chars: config.fetch_max_body_chars(),
        max_redirects: config.fetch_max_redirects(),
        user_agent: config.fetch_user_agent().to_string(),
        ..harness_webfetch_tools::FetchLimits::default()
    }
}

/// Start a session's screen for a screen tool that needs it, and say why when it cannot.
///
/// The tools are the agent's way to look at and drive a session, and the spec's rule is that they
/// start the screen rather than answer "no screen" (§15.4). A failure is **not** fatal here: the
/// caller reports the real reason next (the tool's own "no screen" message, or the workspace's
/// switch), so this only logs.
fn start_screen_if_needed(hub: &harness_httpd::SessionHub, session_id: &str) -> bool {
    if hub.displays().running(session_id) {
        return false;
    }
    // A workspace with the desktop disabled is not a failure: nothing is started, and the caller's
    // next step (the tool's "no screen" answer, or a command with no `DISPLAY`) says so. Checking
    // here keeps the log free of one warning per tool call for a switch the operator chose.
    let status = hub.desktop_status(session_id);
    if !status.available {
        harness_log::debug(
            "harness-core",
            format!(
                "display tools: session {session_id} has no desktop: {}",
                status.reason.unwrap_or_else(|| "not available".to_string())
            ),
        );
        return false;
    }
    match hub.start_desktop(session_id) {
        Ok(()) => {
            harness_log::info(
                "harness-core",
                format!("display tools: started session {session_id}'s screen because a tool needed it"),
            );
            true
        }
        Err(reason) => {
            harness_log::warn(
                "harness-core",
                format!("display tools: could not start session {session_id}'s screen: {reason}"),
            );
            false
        }
    }
}

/// Mint (when it is not there yet) the client pair the admin port requires, and describe how to use it.
///
/// The CA is read from wherever the server's certificate lives — one authority for the whole
/// deployment — and the pair is written to `<db>/docker-admin`, never in the CA directory: that
/// directory holds the CA's **private** key, and an operator who hands out the client pair must not be
/// handing out the ability to mint more certificates. Minting is on demand and once: the file is the
/// operator's, so an existing pair is kept rather than rotated under a client that already works.
pub fn container_admin_endpoint(
    config: &Config,
    port: u16,
) -> Result<harness_docker_admin::api::AdminEndpoint, String> {
    let ca_dir = config
        .tls_cert_path()
        .parent()
        .ok_or_else(|| format!("the TLS certificate {} has no directory", config.tls_cert_path().display()))?;
    // The pair is the operator's file once it exists: a second start must not rotate it out from under
    // a `docker` context that already works. Only a **missing** pair is minted — and a half-written one
    // (a certificate with no key, say) is refused with the sentence `harness-tls` writes for it, rather
    // than served as if it worked.
    let client_dir = config.database_dir().join("docker-admin");
    let cert = client_dir.join(harness_tls::DEFAULT_CLIENT_CERT_FILE);
    let key = client_dir.join(harness_tls::DEFAULT_CLIENT_KEY_FILE);
    if !(cert.is_file() && key.is_file()) {
        harness_tls::generate_client_into(
            ca_dir,
            &client_dir,
            "docker-admin",
            harness_tls::DEFAULT_CLIENT_DAYS,
            false,
        )?;
    }
    let ca = ca_dir.join(harness_tls::DEFAULT_CA_FILE);
    let host = match config.ip() {
        // A client cannot connect *to* the unspecified address; the operator's own host is what they
        // mean, and it is where their `docker` client runs.
        "0.0.0.0" | "::" | "[::]" => "localhost".to_string(),
        ip => ip.to_string(),
    };
    Ok(harness_docker_admin::api::AdminEndpoint {
        port,
        host: host.clone(),
        ca: ca.to_string_lossy().into_owned(),
        cert: cert.to_string_lossy().into_owned(),
        key: key.to_string_lossy().into_owned(),
        context_command: format!(
            "docker context create harness --docker host=tcp://{host}:{port},ca={},cert={},key={}",
            ca.display(),
            cert.display(),
            key.display(),
        ),
    })
}

/// Serve the **container admin port** (`specs/feature-sandboxed-containers.md` §6.1), when the
/// deployment named one.
///
/// A second listener, on its own port, speaking the Docker API and nothing else, mutual-TLS with a
/// client certificate from the harness's own CA: exposing the front-end API must never expose full
/// container control, and the certificate *is* the authorization — there is no token to leak. `Err` is
/// a deployment that asked for the surface and cannot have it, which is a refusal to start rather than
/// a port that silently is not there.
async fn start_container_admin_port(hub: &SessionHub, config: &Config) -> Result<(), String> {
    let Some(manager) = hub.container_manager().cloned() else {
        return Err("this build has no container manager, so there is nothing for --docker-port to serve".to_string());
    };
    // The endpoint was built (and the client pair minted) when the deployment was created: this only
    // has to serve it, so the port the operator was told about is the port that listens.
    let endpoint = hub
        .container_admin()
        .cloned()
        .ok_or_else(|| "no container admin endpoint was built for this deployment".to_string())?;
    let port = endpoint.port;
    let tls = harness_tls::server_config_requiring_client(
        config.tls_cert_path(),
        config.tls_key_path(),
        std::path::Path::new(&endpoint.ca),
    )?;
    let admin = Arc::new(harness_docker_admin::api::Admin::new(
        manager,
        // The hub **is** the workspace store the admin surface reads: the same records the dialog
        // writes, so a workspace's switch and allow list cannot differ between the two doors.
        Arc::new(hub.clone()),
        harness_docker_admin::policy::Surface::Admin,
        None,
    )
    // The **real BuildKit path** on the operator's port (`specs/buildkit-support.md` §4): `/_ping`
    // advertises `Builder-Version: 2`, and `POST /grpc`/`POST /session` proxy to the reserved admin
    // workspace's own rootless `buildkitd`.
    .with_buildkit(hub.buildkit_supervisor_arc(), hub.buildkit_enabled())
    // A build's base image: the store first, then (unless `--no-buildkit-pull-through`) the registries
    // the operator configured (`specs/buildkit-support.md` §5.5).
    .with_buildkit_pull_through(hub.buildkit_pull_through()));
    let listener = tokio::net::TcpListener::bind(format!("{}:{port}", config.ip()))
        .await
        .map_err(|err| format!("cannot bind the container admin port {}:{port}: {err}", config.ip()))?;
    let app = harness_docker_admin::api::router(admin);
    harness_log::info(
        "harness-core",
        format!(
            "container admin port listening on {}:{port} (mutual TLS; client certificate {})",
            config.ip(),
            endpoint.cert
        ),
    );
    tokio::spawn(async move {
        if let Err(err) = harness_docker_admin::serve::serve_admin(listener, Arc::new(tls), app).await {
            harness_log::warn("harness-core", format!("the container admin port stopped: {err}"));
        }
    });
    Ok(())
}

/// The workspace network as the shell sees it (`specs/qemu-vms-specs.md` §4.11): the one place
/// where a session and the deployment's network hub are both visible, which is why the trait lives
/// in `harness-bash-tools` and this adapter lives here.
///
/// A free function because the tests wire the **same** access the deployment does: a test that
/// cannot get an address through this is a test of a deployment that cannot run a command.
pub(crate) fn session_network(hub: SessionHub) -> Arc<dyn harness_bash_tools::vmnet::VmNetwork> {
struct Access {
    hub: SessionHub,
}
impl harness_bash_tools::vmnet::VmNetwork for Access {
    fn reserve(&self, session_id: &str) -> Result<harness_bash_tools::vmnet::ReservedPeer, String> {
        // **Every** command joins: the sandbox is the default, always. The workspace's `vm`
        // switch decides whether the agent may *run* machines, not whether a shell gets an
        // isolated network — a workspace with no machines still gets one, with the internet
        // through the relay and no route to this host. A deployment that wants the host's
        // network cannot be chosen away: there is one mode.
        let workspace = self
            .hub
            .workspace_for_session(session_id)
            .ok_or_else(|| format!("session '{session_id}' has no workspace to reach machines in"))?;
        // A **unique** name per command, because a workspace's peers must be able to tell two
        // shells apart: every command used to answer to `shell`, so a container resolving it got
        // whichever entry the directory happened to hold. `cmd-<8 hex>` is stable for the life
        // of the command (the lease, the entry and the answer all name the same peer) and short
        // enough to type, and it is reported to the agent so it can hand it on.
        let name = format!("cmd-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let reserved = self.hub.qemu_manager().network().reserve_local_peer(&name)?;
        Ok(harness_bash_tools::vmnet::ReservedPeer {
            id: reserved.id,
            ip: reserved.ip,
            ip6: reserved.ip6,
            mac: reserved.mac,
            prefix: reserved.prefix,
            gateway: reserved.gateway,
            workspace: workspace.id.clone(),
            name,
        })
    }

    fn attach(&self, peer: &harness_bash_tools::vmnet::ReservedPeer, tap: std::fs::File) -> Result<(), String> {
        let local = harness_qemu::LocalPeer {
            id: peer.id.clone(),
            ip: peer.ip,
            ip6: peer.ip6,
            mac: peer.mac,
            prefix: peer.prefix,
            gateway: peer.gateway,
        };
        self.hub
            .qemu_manager()
            .network()
            .attach_local_peer(&local, &peer.workspace, &peer.name, harness_qemu::Conduit::tap(tap))
            .map(|_| ())
    }

    fn detach(&self, peer: &harness_bash_tools::vmnet::ReservedPeer) {
        let local = harness_qemu::LocalPeer {
            id: peer.id.clone(),
            ip: peer.ip,
            ip6: peer.ip6,
            mac: peer.mac,
            prefix: peer.prefix,
            gateway: peer.gateway,
        };
        self.hub.qemu_manager().network().detach_local_peer(&local);
    }
}
Arc::new(Access { hub })
}

impl HarnessCore {
    /// Build an orchestrator from the injected factories.
    ///
    /// - `make_config` produces the resolved [`Config`] (or an error string);
    /// - `make_httpd` builds the [`HttpdTask`] for `harness-httpd`, given the
    ///   owned config and a [`SessionHub`];
    /// - `make_goal_decider` builds the [`GoalDecider`] for **one turn**, from the
    ///   client and model that turn runs on (an *interface*, never the transport —
    ///   the app wires a real completion call here).
    ///
    /// There is deliberately no `make_client`: the harness keeps **no default model** and no
    /// single provider. The providers are an operator setting (`models-settings.yml`), and the
    /// [`ProviderPool`](harness_httpd::ProviderPool) built here resolves each session's transport
    /// from its own route.
    ///
    /// This immediately runs `make_config`, so any error surfaces here rather than lazily during
    /// [`HarnessCore::run`]. The [`SessionHub`] (and its database, at `config.database_dir()`) is
    /// built here and later handed to the http server so both share one set of live sessions.
    pub fn create<C, HF>(
        make_config: C,
        make_httpd: HF,
        decider_factory: Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
    ) -> Result<Self, String>
    where
        C: FnOnce() -> Result<Config, String>,
        HF: FnOnce(Config, SessionHub) -> HttpdTask + Send + 'static,
    {
        let config = make_config()?;
        // The GPU ceiling is the deployment's; a workspace's switch can only reach what it allows. A
        // typo fails the boot here, where the operator can read the sentence, rather than silently
        // narrowing (or widening) what a workspace may be granted.
        let gpu_ceiling = harness_sandbox::gpu::parse_classes(config.gpu_classes())
            .map_err(|reason| format!("--gpu-classes: {reason}"))?;
        // The machine manager: where QEMU is, which accelerator a machine may use, which network, and
        // what happens to running machines when the harness exits. A typo in any of the three words
        // fails the boot here, where the operator reads the sentence (`specs/qemu-vms-specs.md` §0.2).
        let qemu = {
            let mut settings = harness_qemu::QemuSettings::new(config.database_dir().to_path_buf());
            settings.qemu_dir = config.qemu_dir().map(std::path::Path::to_path_buf);
            settings.accel = harness_qemu::AccelChoice::parse(config.vm_accel())
                .map_err(|reason| format!("--vm-accel: {reason}"))?;
            settings.shutdown = harness_qemu::ShutdownChoice::parse(config.vm_shutdown())
                .map_err(|reason| format!("--vm-shutdown: {reason}"))?;
            // The machines' own network: the private subnet, who may reach whom, and how long a lease
            // lasts (`specs/qemu-vms-specs.md` §4.2).
            let (subnet, prefix) = harness_qemu::parse_subnet(config.vm_subnet())
                .map_err(|reason| format!("--vm-subnet: {reason}"))?;
            settings.network_settings.subnet = subnet;
            settings.network_settings.prefix = prefix;
            let (subnet6, prefix6) = harness_qemu::parse_subnet6(config.vm_subnet6())
                .map_err(|reason| format!("--vm-subnet6: {reason}"))?;
            settings.network_settings.subnet6 = subnet6;
            settings.network_settings.prefix6 = prefix6;
            settings.network_settings.isolation = harness_qemu::Isolation::parse(config.vm_isolation())
                .map_err(|reason| format!("--vm-isolation: {reason}"))?;
            Arc::new(harness_qemu::QemuManager::with_settings(settings))
        };
        // The server has no plaintext mode, so a deployment without a usable certificate cannot
        // serve at all. Checked here — before sessions are loaded, tools registered or a screen
        // started — so the process fails with the sentence that names the helper, instead of coming
        // up healthy and serving nothing.
        harness_httpd::check_tls(&config)?;
        // …and the workspace network, which is not optional either: every element of a workspace
        // joins it (a command, a container, a machine), and a command is refused rather than run
        // outside it. A host that cannot offer it cannot run the deployment, so it is said here
        // once, naming the host's problem, instead of failing every shell that is ever asked for.
        harness_bash_tools::vmnet::check_workspace_network().map_err(|reason| {
            format!(
                "this deployment runs its elements on the workspace network and has no fallback, \
                 but the host cannot provide it: {reason}"
            )
        })?;
        let db = Database::new(config.database_dir()).map_err(|e| e.to_string())?;
        // One tool registry for the whole deployment. Every provider's client borrows it, so a
        // tool registered once is reachable on every provider.
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let pool = Arc::new(harness_httpd::ProviderPool::new(db.clone(), Arc::clone(&registry)));
        // The workspace-instruction policy every session discovers its `AGENTS.md`
        // family with: the operator's byte budget plus the spec's defaults (root
        // markers, candidate names, and the user-global `$HOME` scope).
        let instructions = harness_context::InstructionsConfig {
            max_bytes: config.instructions_max_bytes(),
            ..harness_context::InstructionsConfig::default()
        };
        // The engine prices the *real* request envelope: the configured system
        // prompt plus the tool schemas the client exposes (read lazily, because
        // sessions are registered after the tools are). Without them the token meter
        // priced a placeholder prompt and no tools at all, so the status bar's
        // occupancy — and the compaction trigger that rides on it — under-counted the
        // prompt by thousands of tokens.
        let prompt = config.system_prompt().to_string();
        // The list a model is offered, per session: a workspace whose desktop is switched off does
        // not get the screen tools (`harness-display-tools`'s `SCREEN_TOOL_NAMES`). They could only
        // fail there — no screen is started for such a workspace — and a tool that exists only to
        // fail is worse than a tool that is not there. Everything else is untouched.
        let tool_schemas: Arc<dyn Fn(&harness_httpd::EngineSeed) -> String + Send + Sync> = {
            let registry = Arc::clone(&registry);
            let database = db.clone();
            Arc::new(move |seed: &harness_httpd::EngineSeed| {
                session_tool_schemas(&registry, &database, &seed.workspace)
            })
        };
        // The **container manager** (`specs/feature-sandboxed-containers.md` §9): the lifecycle, the
        // runtime and the network, one per deployment, as the machine manager is. The runtime is the
        // `harness-container-exec` binary that sits beside this one, and the network is the machines'
        // own hub — a container is a peer of the workspace, not a network of its own (`§5`).
        let containers = {
            let store = harness_docker_images::ImageStore::new(config.database_dir().join("container-images"));
            let runtime = Arc::new(
                harness_docker_containers::ProcessRuntime::beside_the_harness()
                    .map_err(|reason| format!("--containers: {reason}"))?,
            );
            let manager = harness_docker_containers::ContainerManager::new(
                config.database_dir().join("runtime").join("containers"),
                store,
                runtime,
            )
            .with_uid_range(config.container_uid_range())
            .with_network(Arc::new(harness_docker_network::HubNetwork::new(Arc::clone(qemu.network()))));
            Arc::new(manager)
        };
        let mut hub = SessionHub::new(
            db,
            // `--force-ctx-size` (when set) is applied here, at the one place every
            // session's engine is built, so it covers every model and session.
            SessionEngine::engine_factory(
                config.force_ctx_size(),
                instructions,
                prompt,
                tool_schemas,
                // Compaction's Stage 2 summarizes through the **session's own** provider and
                // model, like every other request. Without a real summarizer the engine's stub
                // answer would be refused — the head dropped, not compressed.
                harness_httpd::SummarizerChoice::Pool { pool: Arc::clone(&pool) },
            ),
        )
        // The providers the hub resolves a session's transport and window from, the operator's
        // forced window, and the prompt a reset falls back to (a custom prompt saved from the
        // settings modal already won when the hub loaded, and stays in force).
        .with_provider_pool(Arc::clone(&pool))
        .with_forced_context_window(config.force_ctx_size())
        .with_system_prompt(config.system_prompt())
        // What a session's `GET /api/gpu` reports as reachable, and the ceiling a workspace switch is
        // capped by.
        .with_gpu_classes(gpu_ceiling.clone())
        // The machines: one manager for the deployment, reachable by the workspaces whose `vm` switch
        // is on (`specs/qemu-vms-specs.md`). Built here so the API, the tools and the console all go
        // through the same one.
        .with_qemu(Arc::clone(&qemu))
        // The containers: the same shape, for the workspaces whose `containers` switch is on.
        .with_containers(Arc::clone(&containers))
        // The real BuildKit builder is the deployment's **default** build path
        // (`specs/buildkit-support.md` §7); `--no-buildkit` turns the endpoint off, leaving the legacy
        // Dockerfile engine.
        .with_buildkit_enabled(config.buildkit())
        // A build's base image: the workspace store first, then (unless `--no-buildkit-pull-through`) the
        // registries the operator configured (`specs/buildkit-support.md` §5.5).
        .with_buildkit_pull_through(config.buildkit_pull_through());
        // The **admin port** (`specs/feature-sandboxed-containers.md` §6.1), when the operator named
        // one. The client pair is minted here, once, rather than at the first request: the deployment
        // either has the surface it was asked for, or it refuses to start with a sentence saying why.
        if let Some(docker_port) = config.docker_port() {
            hub = hub.with_container_admin(container_admin_endpoint(&config, docker_port)?);
        }
        // One line at startup, because it says what a session's screen *is*: a thread of this
        // process, with no external program involved. (It used to name the selected backend; there
        // is only one now.)
        harness_log::info(
            "harness-core",
            format!(
                "gpu: workspace switches may reach {} (--gpu-classes), off for every workspace until one \
                 is switched on",
                if gpu_ceiling.is_empty() { "nothing".to_string() } else { harness_sandbox::gpu::classes_to_flag(&gpu_ceiling) },
            ),
        );
        harness_log::info(
            "harness-core",
            format!(
                "vm: workspace switches may run QEMU machines (accelerator {}, the socket conduit on {} and \
                 {}, isolation {}), off for every workspace until one is switched on; {}",
                config.vm_accel(),
                config.vm_subnet(),
                config.vm_subnet6(),
                config.vm_isolation(),
                match config.qemu_dir() {
                    Some(dir) => format!("QEMU is looked for in {}", dir.display()),
                    None => "QEMU is looked for on PATH".to_string(),
                },
            ),
        );
        harness_log::info(
            "harness-core",
            format!(
                "display: sessions are served in-process by harness-display{}",
                match std::env::var("HARNESS_DESKTOP_GEOMETRY") {
                    Ok(geometry) => format!(" (HARNESS_DESKTOP_GEOMETRY={geometry})"),
                    Err(_) => String::new(),
                },
            ),
        );
        Ok(HarnessCore { config, registry, pool, hub, decider_factory, httpd_factory: Box::new(make_httpd) })
    }

    /// Register the tools the agent may call.
    ///
    /// Returns an error (as a string) if a tool name is already registered.
    pub fn add_tools(&mut self, tools: Vec<Tool>) -> Result<(), String> {
        for tool in tools {
            let name = tool.name().to_string();
            self.registry.lock().expect("tool registry poisoned").register(tool)?;
            harness_log::info("harness-core", format!("registered tool '{name}'"));
        }
        Ok(())
    }

    /// Register the model-facing goal tools (`create_goal`, `get_goal`,
    /// `update_goal`) so the model discovers and can call them.
    ///
    /// The tools share one resolver built from a clone of the live hub, so each
    /// call resolves the *session's* goal system from the caller's `session_id`.
    /// A mutation from one session's turn therefore lands in that session's goal
    /// registry — never another session's, and never a single shared registry —
    /// while the three tool definitions are registered once for every session.
    pub fn add_goal_tools(&mut self) -> Result<(), String> {
        let hub = self.hub.clone();
        let resolver: GoalSystemResolver = Arc::new(move |session_id: &str| hub.get_bridge(session_id).map(|bridge| bridge.goals_system()));
        self.add_tools(goal_tools(resolver))
    }

    /// Register the agent's task-list tool (`todo_write`).
    ///
    /// The tool resolves the caller's session through the hub (exactly like the goal
    /// tools) and hands it one validated whole list; the session appends the durable
    /// `todo/write` snapshot and broadcasts the new list. `allow_parallel_in_progress` is
    /// the deployment's concurrency discipline, reflected both in the description the
    /// model reads and in the runtime check.
    pub fn add_todo_tools(&mut self, allow_parallel_in_progress: bool) -> Result<(), String> {
        let hub = self.hub.clone();
        let resolver: harness_todo_tools::TodoWriterResolver = Arc::new(move |session_id: &str| {
            hub.get_bridge(session_id)
                .map(|bridge| Arc::new(bridge) as Arc<dyn harness_todo_tools::TodoWriter>)
        });
        self.add_tools(harness_todo_tools::todo_tools(resolver, allow_parallel_in_progress))
    }

    /// Register the agent's **skill** tools (`skill`, `skill_suggest`).
    ///
    /// Skills are **global**: one library, one enablement, available to every session
    /// whatever workspace it works in. There is therefore no per-session (or per-workspace)
    /// resolution here — the tools hold the hub's one catalog — and an agent proposal can
    /// still only ever be staged for review.
    pub fn add_skill_tools(&mut self) -> Result<(), String> {
        let catalog = self.hub.skill_catalog();
        self.add_tools(harness_skills::skill_tools((*catalog).clone()))
    }

    /// Register the web-fetch tool (`web_fetch`).
    ///
    /// One URL per call, fetched over the SSRF-guarded, address-pinned transport in
    /// [`harness_webfetch_tools`] and returned as sanitized Markdown under an untrusted-content
    /// banner. The deployment's bounds arrive as [`harness_webfetch_tools::FetchLimits`] — the
    /// model's schema has a single `url` argument and no tunables — and a deployment that set
    /// them to garbage still gets a working tool, because every limit has a documented default.
    pub fn add_webfetch_tools(&mut self, limits: harness_webfetch_tools::FetchLimits) -> Result<(), String> {
        self.add_tools(harness_webfetch_tools::http_webfetch_tools(limits))
    }

    /// Register the model-facing user-question tool (`ask_user_question`).
    ///
    /// The tool resolves the caller's session through the hub (like the goal and todo
    /// tools) and hands it one validated batch; the session parks the question, pushes
    /// it to the connected browser, and hands back the channel the tool awaits. The
    /// await is what suspends the turn — no request reaches the model server while the
    /// user decides — and it resolves when the browser answers (`POST
    /// /api/sessions/{id}/user-question/answer`), dismisses the prompt, or the turn is
    /// stopped. Registering the tool changes nothing about any other tool: a session
    /// whose user switched questions off, or that has no browser attached, simply gets
    /// a taxonomy error instead of a suspended turn.
    pub fn add_user_question_tools(&mut self) -> Result<(), String> {
        let hub = self.hub.clone();
        let resolver: harness_user_question::UserQuestionAskerResolver = Arc::new(move |session_id: &str| {
            hub.get_bridge(session_id)
                .map(|bridge| Arc::new(bridge) as Arc<dyn harness_user_question::UserQuestionAsker>)
        });
        self.add_tools(harness_user_question::user_question_tools(resolver))
    }

    /// Register the session-scoped filesystem tools (`read`, `write`, `edit`) so the
    /// model discovers and can call them.
    ///
    /// The tools share one [`FileSystemState`] built once here and captured by every
    /// tool handler, so each call resolves the *session's* observation record from the
    /// caller's `session_id` — exactly like the goal tools resolve the session's goal
    /// system. The read-before-write / CAS-version policy (see
    /// `harness_filesystem_tools`) is therefore enforced per session and per tracked
    /// file, never leaking state between sessions.
    pub fn add_filesystem_tools(&mut self) -> Result<(), String> {
        let file_state = FileSystemState::new();
        // `read_image` (spec §3.4) resolves, per caller session, whether the model
        // route declares vision input capability. The resolver is the *same* policy the MCP
        // bridge uses for a bridged image block, built once here and cloned into every handler.
        let capability = self.vision_capability();
        // The sandbox's **built-in home rule** is resolved per session: it exists because a sandboxed
        // command must not read a person's documents, and a workspace that runs as the operator has no
        // sandbox to have it (`specs/full-access-specs.md` §2.8). The policy handle beside it is the
        // operator's own `path-restrictions.yml`, and it travels unchanged — the two are different
        // questions, and the file is called *path restrictions*.
        let private_homes: harness_filesystem_tools::PrivateHomesResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| !hub.workspace_full_access(session_id))
        };
        self.add_tools(filesystem_tools(file_state, capability, self.hub.path_policy(), private_homes))
    }

    /// Whether a caller's session runs a model route that declares vision input.
    ///
    /// One policy for the whole harness: the operator's saved per-model setting first (so a
    /// route the built-in markers do not know can be declared), then the name-marker heuristic.
    /// `read_image` and a bridged MCP image block therefore agree about what the route can take.
    fn vision_capability(&self) -> ModelCapabilityResolver {
        let hub = self.hub.clone();
        Arc::new(move |session_id: &str| session_accepts_images(&hub, session_id))
    }

    /// Register and **start** the MCP bridge (`harness-mcp`).
    ///
    /// The server declarations are the operator's, in `mcp-servers.yml`; each one the bridge
    /// connects to publishes its tools into this client's registry under
    /// `mcp__<serverName>__<toolName>`, so the model calls them like any other native tool and
    /// the tool array of the next request carries them.
    ///
    /// Two startup guarantees from the spec are enforced here, before the HTTP server is up:
    ///
    /// * a configuration whose *set-wide* rules are broken (two servers sharing an id or a
    ///   namespace, which would make routing ambiguous) refuses to start;
    /// * a server declared `failOnStartupError` must reach its first connection outcome — a
    ///   server that does not declare the flag is never waited for, so optional tools being
    ///   down cannot stop the harness.
    pub async fn add_mcp_tools(&mut self) -> Result<(), String> {
        let runtime = self.hub.mcp();
        let fatal = runtime.fatal_issues();
        if !fatal.is_empty() {
            let reasons: Vec<String> = fatal.iter().map(|issue| format!("{}: {}", issue.id, issue.message)).collect();
            return Err(format!("MCP configuration is ambiguous and cannot be routed: {}", reasons.join("; ")));
        }
        let sink: Arc<dyn harness_mcp::McpToolSink> =
            Arc::new(ClientToolSink { registry: Arc::clone(&self.registry) });
        let vision: harness_mcp::VisionResolver = {
            let capability = self.vision_capability();
            Arc::new(move |session_id: &str| capability(session_id))
        };
        runtime.attach(sink, vision);
        let failures = runtime.await_startup(MCP_STARTUP_TIMEOUT).await;
        if !failures.is_empty() {
            let reasons: Vec<String> = failures.iter().map(|err| err.to_string()).collect();
            return Err(format!("MCP startup failed: {}", reasons.join("; ")));
        }
        Ok(())
    }

    /// Register the shell tool (`bash`) so the model can execute commands in an
    /// isolated `bash -c` subshell.
    ///
    /// A single [`BashRuntime`] is built once here and captured by the handler; the
    /// session's workspace `root` (resolved from the caller's `session_id`) sets the
    /// subshell's working directory and the `SYSTEM_WORKSPACE_ROOT` env var (spec §7).
    /// Background dispatch transfers process management to `ctx.jobs`; the job sink is
    /// `None` until a background job provider is wired, so `run_in_background` reports
    /// `BACKGROUND_UNAVAILABLE` (spec §8).
    pub fn add_bash_tools(&mut self) -> Result<(), String> {
        self.add_bash_tools_with_background(self.config.background_jobs())
    }

    /// Register the shell family with background execution explicitly on or off.
    ///
    /// A deployment that turns background jobs off still registers `bash` (foreground
    /// only) and the three job tools — the latter then report `NO_CONTROLLER` — so the
    /// model's tool list does not silently change shape between deployments.
    pub fn add_bash_tools_with_background(&mut self, background: bool) -> Result<(), String> {
        // Both shell modalities run under the deployment's live path policy (Landlock via
        // the `harness-sandbox-exec` wrapper); the handle is shared with the settings API.
        let policy = self.hub.path_policy();
        // One resolver, built from the hub: a background dispatch resolves the *caller's*
        // session registry, exactly like the goal/todo/question tools resolve their state.
        // The registry belongs to the session (its bridge), so a job's id, output, and
        // lifetime are fenced to the session that started it.
        let jobs: harness_jobs::JobRegistryResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| hub.get_bridge(session_id).map(|bridge| bridge.jobs()))
        };
        // Where the harness's virtual screen is, when it is up. A shell that inherited the
        // harness's own DISPLAY (a terminal in the operator's desktop session) would put
        // the agent's windows on the operator's real screen; with this, a command the
        // agent runs shows up in the browser's desktop view instead. The value is the one
        // the desktop manager resolved and cached, so every part of the app agrees.
        let display: harness_bash_tools::DisplayResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                // A full-access workspace has no session screen, and must have none: its commands are
                // on the operator's desktop, which is what the mode is for
                // (`specs/full-access-specs.md` §2.4). Nothing is injected, so `DISPLAY` is simply
                // whatever the harness process has.
                if hub.workspace_full_access(session_id) {
                    return None;
                }
                // A command's window has exactly one place to go — the session's own screen — so the
                // screen is **started for the command** when it is not up yet. The alternative is what
                // happened in the field: with no session display, the shell inherited the operator's
                // `DISPLAY`, the model read `:1` out of `env` and ran `env DISPLAY=:1
                // gnome-calculator`, and the window opened on the real desktop.
                start_screen_if_needed(&hub, session_id);
                let status = hub.desktop_status(session_id);
                // The screen is the session's own (`:0`, in its namespaces), so the shell needs
                // the session's cookie too: without it the server refuses the client, and on a
                // host that serves `:0` itself the cookie is what stops the wrong attach.
                status.running.then(|| harness_bash_tools::DisplayInfo {
                    display: status.display,
                    xauthority: Some(std::path::PathBuf::from(status.xauthority)),
                })
            })
        };
        // The session's private `/tmp` and `/dev/shm` appear only while its virtual screen is
        // up: the desktop pair creates the directories, and this resolver reports them back
        // (`specs/new-feature-fs-redirection.md` §6). No screen, no redirection — a command
        // then sees the host's `/tmp` under the same Landlock rules as before.
        let runtime_dirs = {
            let database = self.hub.database();
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                // A full-access command is in the host's namespaces, so it has the host's `/tmp` and
                // `/dev/shm`; the session's own pair is never created for it (§2.4) and is not bound.
                if hub.workspace_full_access(session_id) {
                    return None;
                }
                let root = database.session_runtime_dir(session_id);
                let (tmp, shm) = (root.join("tmp"), root.join("shm"));
                (tmp.is_dir() && shm.is_dir()).then_some(harness_bash_tools::SessionRuntime { tmp, shm })
            }) as harness_bash_tools::SessionRuntimeResolver
        };
        // The GPU, resolved per command: the workspace's switch (a property of the session) capped by
        // the deployment's ceiling. A workspace with the switch off gets an empty list, which is what
        // makes `harness-sandbox-exec` bind no device node at all — and, because the profile is built
        // per call, a command keeps what it was started with while the next one sees the new value.
        let gpu_classes: harness_bash_tools::GpuClassesResolver = {
            let hub = self.hub.clone();
            // The ceiling the hub was built with (`HarnessCore::create` set it from `--gpu-classes`).
            let ceiling = hub.gpu_classes().to_vec();
            Arc::new(move |session_id: &str| {
                if ceiling.is_empty() || !hub.workspace_gpu(session_id) {
                    Vec::new()
                } else {
                    ceiling.clone()
                }
            })
        };
        // The **workspace's own environment variables**, resolved from the session: what the operator
        // wrote in its settings, with `${VAR}` standing for a variable of *this* process — the
        // environment the harness was started with, which is how a deployment's proxy, registry or
        // token reaches a workspace's commands without being written into a file. The lookup is the
        // live process environment (not the sanitized one a command gets), because that is what the
        // operator means by it, and the value is then deliberately handed to commands of that
        // workspace: `GITHUB_TOKEN=${GITHUB_TOKEN}` is the operator saying so.
        let workspace_env: harness_bash_tools::WorkspaceEnvResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                let Some(workspace) = hub.workspace_for_session(session_id) else {
                    return Vec::new();
                };
                workspace
                    .env
                    .iter()
                    .filter(|variable| !harness_database::is_reserved_env_name(&variable.name))
                    .map(|variable| {
                        (variable.name.clone(), harness_database::interpolate(&variable.value, |name| std::env::var(name).ok()))
                    })
                    .collect()
            })
        };
        // One network, stated once: every command is a peer of its workspace's network, which is what
        // makes a workspace's shells, containers and machines reach each other and nothing else on this
        // host (`specs/qemu-vms-specs.md` §4.11). There is no switch and no fallback — the host check
        // above refuses to start a deployment that cannot provide it.
        harness_log::info(
            "harness-bash-tools",
            "shell commands join their workspace's network (10.177.0.0/16): their peers are that workspace's machines and \
             containers, the internet arrives through the relay, and the host's own network is refused",
        );
        // `DOCKER_HOST`: a session's commands are told where its workspace's container socket is, and
        // only when that workspace has the switch on — the resolver is asked per session, so a workspace
        // that is turned on later needs no restart (`specs/feature-sandboxed-containers.md` §6.1).
        let container_sockets: harness_bash_tools::ContainerSocketResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                let workspace = hub.workspace_for_session(session_id)?;
                // Full access supersedes the container switch (`specs/full-access-specs.md` §2.7): no
                // socket is built for such a workspace, so its commands get no `DOCKER_HOST` either.
                if !workspace.containers_enabled() {
                    return None;
                }
                let (host, inside) = harness_httpd::container_socket_paths(hub.database().root(), &workspace.id);
                Some(harness_sandbox::exec::SocketGrant { host, inside })
            })
        };
        // Whether a session's workspace runs as the operator: the one read that turns the wrapper off
        // for every modality (`specs/full-access-specs.md` §2.10). It is a resolver rather than a
        // runtime-wide flag because it is a **workspace** property, and the operator can change it
        // while the deployment runs.
        let full_access: harness_bash_tools::FullAccessResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| hub.workspace_full_access(session_id))
        };
        let runtime = BashRuntime::new(background, Some(jobs.clone()))
            .with_policy(policy.clone())
            .with_container_socket(container_sockets)
            .with_vm_network(self.vm_network_access())
            .with_display(display.clone())
            .with_session_runtime(Arc::clone(&runtime_dirs))
            .with_gpu_classes(Arc::clone(&gpu_classes))
            .with_full_access(Arc::clone(&full_access))
            .with_workspace_env(Arc::clone(&workspace_env));
        let mut tools = bash_tools(runtime);
        // Also register the persistent shell tool (spec §4.2): one long-lived PTY shell
        // per agent session, so `cd`/exports survive between calls.
        #[cfg(unix)]
        tools.extend(persistent_bash_tools(
            PtyRuntime::new()
                .with_policy(policy)
                .with_vm_network(self.vm_network_access())
                .with_display(display)
                .with_session_runtime(runtime_dirs)
                .with_gpu_classes(gpu_classes)
                .with_full_access(full_access)
                .with_workspace_env(workspace_env),
        ));
        // …and the background-job companion tools (spec §2.2–§2.4).
        tools.extend(harness_jobs::job_tools(jobs));
        // The agent's screen tools (spec `harness-display` §15). `screen_capture` reads the session's
        // own framebuffer — the one the harness owns and the operator is watching — so it needs no
        // screenshot program and no client process.
        //
        // A call against a session whose screen is not running starts it, exactly as the input tools
        // below do (§15.4: "a tool call against a session whose screen is not running starts it …
        // rather than failing with 'no screen'"). Without this, an agent's first look at a session
        // the operator never opened the Desktop tab for answered "no screen" — and, because the
        // shell only gets `DISPLAY` once the screen is up, the application it was asked to open could
        // not have started either.
        tools.push(harness_display_tools::screen_capture_tool({
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                let just_started = start_screen_if_needed(&hub, session_id);
                hub.displays().capture(session_id).map(|frame| harness_display_tools::Screen { frame, just_started })
            })
        }));
        // The input tools drive the session's own producer, starting the screen first if it is not
        // up.
        let input: harness_display_tools::SessionInputResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                start_screen_if_needed(&hub, session_id);
                let input = hub.displays().input(session_id)?;
                let (width, height) = hub.displays().size(session_id)?;
                harness_log::debug(
                    "harness-core",
                    format!("display tools: session {session_id}: input handle for {width}x{height}"),
                );
                Some(harness_display_tools::SessionInput { input, width, height })
            })
        };
        tools.push(harness_display_tools::pointer_tool(Arc::clone(&input)));
        tools.push(harness_display_tools::mouse_tool(Arc::clone(&input)));
        tools.push(harness_display_tools::keyboard_tool(input));
        self.add_tools(tools)
    }

    /// Register the agent's virtual-machine tools (`specs/qemu-vms-specs.md` §7).
    ///
    /// Registered for every deployment, like the screen tools: **which workspace may use them is the
    /// workspace's own `vm` switch**, applied when a session's tool list is built (and on every turn's
    /// request, because the list a request carries is what the model sees). A session in a workspace
    /// that has not switched machines on never sees them.
    /// The machines' network, as the shell sees it (`specs/qemu-vms-specs.md` §4.11).
    ///
    /// This is the one place where a session and the machines' network are both visible, which is why
    /// the trait lives in `harness-bash-tools` and the implementation lives here: the shell asks for an
    /// address, and this resolves *which* workspace's machines that is.
    fn vm_network_access(&self) -> Arc<dyn harness_bash_tools::vmnet::VmNetwork> {
        session_network(self.hub.clone())
    }

    pub fn add_vm_tools(&mut self) -> Result<(), String> {
        let manager = self.hub.qemu_manager();
        let resolve: harness_qemu_tools::VmWorkspaceResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                hub.workspace_for_session(session_id).map(|workspace| harness_qemu_tools::VmWorkspace {
                    id: workspace.id,
                    path: std::path::PathBuf::from(workspace.path),
                })
            })
        };
        self.add_tools(harness_qemu_tools::vm_tools(manager, resolve))
    }

    /// Register the agent's container tools (`specs/feature-sandboxed-containers.md` §8.4).
    ///
    /// Both sets are registered in the deployment-wide registry and then **filtered per workspace**
    /// ([`filter_workspace_tool_definitions`]): a workspace with `containers: true` sees the nine, and
    /// only an **image administrator** sees the four store-facing ones (§7.4). Registering them
    /// unconditionally is what lets an operator turn a switch on while a session is live and have the
    /// tool appear on the next round — the registry is re-read every turn.
    ///
    /// Nothing is registered when the deployment has no container manager (the feature is off): a tool
    /// with no manager would only fail.
    pub fn add_container_tools(&mut self) -> Result<(), String> {
        let Some(manager) = self.hub.container_manager().cloned() else {
            return Ok(());
        };
        let resolve: harness_docker_tools::ContainerWorkspaceResolver = {
            let hub = self.hub.clone();
            Arc::new(move |session_id: &str| {
                hub.workspace_for_session(session_id)
                    .map(|workspace| harness_httpd::container_workspace_view(&workspace))
            })
        };
        let mut tools = harness_docker_tools::container_tools(Arc::clone(&manager), Arc::clone(&resolve));
        // The image tools may **change a workspace's allow list**: an image administrator's own pull or
        // build is allowed for the workspace that did it, once the image is really in the store. The
        // hub is the one implementation of that write — the same one the Docker API's doors reach.
        let workspaces: Arc<dyn harness_docker_admin::api::Workspaces> = Arc::new(self.hub.clone());
        tools.extend(harness_docker_tools::image_tools(manager, resolve, workspaces));
        self.add_tools(tools)
    }

    /// The names of the currently registered tools.
    pub fn tool_names(&self) -> Vec<String> {
        self.registry.lock().expect("tool registry poisoned").names()
    }

    /// The tools' section of the system prompt: what each registered tool says about when
    /// to use it instead of the shell equivalent (see
    /// [`OpenAiClient::tool_system_prompt`]). `None` when no tool declares any.
    pub fn tool_system_prompt(&self) -> Option<String> {
        self.registry.lock().expect("tool registry poisoned").system_prompt_section()
    }
    /// Run the orchestrator to completion.
    ///
    /// This loads any existing workspaces/sessions, spawns the injected HTTP
    /// server over the shared hub, then spawns one independent drive task per
    /// live session. Each task drains its own turn queue and drives that session
    /// through the agent in parallel with every other. It keeps running even if
    /// a browser disconnects (the conversation lives in the hub, not the page).
    pub async fn run(self) -> Result<(), String> {
        // Consume our parts.
        let HarnessCore { config, registry: _, pool, hub, decider_factory, httpd_factory } = self;

        // Bring up every existing session so its drive task starts at once.
        load_existing(&hub);

        // The **admin port** (`specs/feature-sandboxed-containers.md` §6.1), when the deployment named
        // one: the operator's `docker` client and nothing else. It is refused rather than degraded when
        // it cannot be served — an operator who asked for the surface must not get a harness that
        // quietly is not there — and it comes **before** the workspace sockets so a deployment that
        // cannot have its own door leaves nothing half-open behind it.
        if config.docker_port().is_some() {
            start_container_admin_port(&hub, &config).await?;
        }

        // The containers, before the first request is served (`specs/feature-sandboxed-containers.md`
        // §9.4): the start-up sweep clears whatever a previous run left — a `kill -9` cannot run its own
        // shutdown — and then every workspace whose `containers` switch is on gets its socket. Images and
        // volumes are untouched by the sweep: they are not in the runtime folder.
        if let Some(manager) = hub.container_manager() {
            match manager.sweep_at_start_up() {
                Ok(sweep) if sweep.containers > 0 => harness_log::info(
                    "harness-core",
                    format!(
                        "containers: cleaned up {} container(s) from a previous run (images and volumes are untouched)",
                        sweep.containers
                    ),
                ),
                Ok(_) => {}
                Err(err) => harness_log::warn("harness-core", format!("containers: the start-up sweep failed: {err}")),
            }
            // The reserved admin workspace (`§6.1`), **after** the sweep: the sweep deletes the whole
            // container runtime tree, so a socket bound before it would be unlinked while its listener
            // lived on. The loop below then serves this workspace's socket like any other.
            match hub.ensure_admin_workspace() {
                Ok(workspace) => harness_log::info(
                    "harness-core",
                    format!(
                        "containers: the admin surface's workspace is '{}' ({}), its own internal one; a docker \
                         client on that port always acts in it",
                        workspace.name, workspace.id
                    ),
                ),
                Err(err) => harness_log::warn(
                    "harness-core",
                    format!("containers: the reserved admin workspace could not be prepared: {err}"),
                ),
            }
            for workspace in hub.list_workspaces() {
                // Effective, so a full-access workspace is not given a door it must not have
                // (`specs/full-access-specs.md` §2.7).
                if !workspace.containers_enabled() {
                    continue;
                }
                if let Err(err) = hub.start_container_socket(&workspace.id) {
                    harness_log::warn(
                        "harness-core",
                        format!("containers: workspace '{}' has the switch on but no socket: {err}", workspace.name),
                    );
                }
            }
        } else {
            harness_log::info(
                "harness-core",
                "containers: no manager in this build; a workspace's container switch has nothing to reach",
            );
        }

        // Start the injected HTTP server. It owns an owned config + the hub, so
        // it outlives this function independently and serves all sessions.
        let httpd_config = config.clone();
        let httpd_task = httpd_factory(httpd_config, hub.clone());
        tokio::spawn(httpd_task);
        harness_log::info("harness-core", "httpd spawned; driving sessions");

        // The virtual screen is per session and starts **lazily**: a session's `/tmp` and
        // `/dev/shm` exist exactly while its screen does, and an idle harness should not keep an X
        // server (or a temporary area) alive for every session it knows about. The Desktop tab asks for one (`POST /api/desktop`), which is also the moment
        // the session's redirected directories come into being.

        // A background job runs in its own process group, so it does not die with this process; a
        // machine is a sandbox wrapper, a namespace init and QEMU. On a graceful stop, tear every
        // session's jobs down, the desktop, **and the machines** — a machine outliving the harness
        // holds its target disk (`--vm-shutdown leave` is the operator asking for exactly that, and it
        // is the manager's `Drop` that honours it), and a leaked QEMU keeps a core busy for ever.
        // Both `SIGINT` (Ctrl-C) and `SIGTERM` (`docker stop`, systemd) count as a stop.
        {
            let hub = hub.clone();
            tokio::spawn(async move {
                let signal = shutdown_signal().await;
                harness_log::info(
                    "harness-core",
                    format!("{signal} received; stopping the machines, background jobs and the desktop"),
                );
                let stopped = hub.qemu_manager().stop_all();
                if stopped > 0 {
                    harness_log::info("harness-core", format!("stopped {stopped} machine(s) with the harness"));
                }
                // The containers go too, and completely: SIGTERM, a grace period, SIGKILL, the peers
                // released and the runtime directory deleted (`§9.4`). A container that outlived the
                // harness would be a process nothing owns — its namespaces are held by the harness's own
                // child — and the next start would sweep it anyway.
                if let Some(manager) = hub.container_manager() {
                    match manager.sweep_at_shutdown() {
                        Ok(sweep) if sweep.containers > 0 => harness_log::info(
                            "harness-core",
                            format!("stopped and removed {} container(s) with the harness", sweep.containers),
                        ),
                        Ok(_) => {}
                        Err(err) => harness_log::warn("harness-core", format!("containers: the shutdown sweep failed: {err}")),
                    }
                }
                // The per-workspace BuildKit daemons go too: they are RootlessKit processes, and one that
                // outlives the harness keeps its workspace's state lock, which makes the **next** start
                // fail — reported to a `docker build` as "booting a buildx builder container", with
                // nothing about the cause (`specs/buildkit-support.md` §5).
                hub.stop_all_buildkit();
                hub.stop_all_displays();
                hub.shutdown_jobs();
                std::process::exit(130);
            });
        }

        // One drive task per live session (existing, or created via the API
        // afterwards). Each drains its own turn queue, so sessions run
        // independently and in parallel.
        let mut notifications = hub.take_notifications();
        while let Some(turns) = notifications.recv().await {
            spawn_drive(hub.clone(), Arc::clone(&pool), config.clone(), Arc::clone(&decider_factory), turns);
        }
        harness_log::info("harness-core", "all session turn queues closed, shutting down");
        Ok(())
    }

    /// The live session ids currently being driven (useful for tests/debug).
    pub fn session_ids(&self) -> Vec<String> {
        self.hub.live_ids()
    }
}

/// Load every workspace and its sessions from the database and bring each session
/// up live. `register_live` pushes each onto the hub's notification channel, so
/// the drive loop in [`HarnessCore::run`] starts a task for each of them.
///
/// A session that was left with **pending inbox work** is woken as it is loaded. The inbox is
/// durable and the process simply ended — often mid-turn, because the operator stops and restarts
/// the harness while a long tool round runs — so without this the messages they handed over would
/// be restored to the screen and then sit there unread: the drive task parks on an empty turn queue
/// and only the *next* thing the operator types would drain them. A **held** inbox is the
/// exception: a stop keeps the queue deliberately, and a restart must not run it.
fn load_existing(hub: &SessionHub) {
    let workspaces = hub.list_workspaces();
    harness_log::info("harness-core", format!("loading {} workspace(s)", workspaces.len()));
    for workspace in workspaces {
        let sessions = hub.list_sessions(&workspace.id);
        for s in sessions {
            // `register_live` replays the persisted event log into a fresh engine,
            // which derives the transcript and rebuilds the visible rows, then
            // brings the session up live (notifying the drive loop).
            let id = hub.register_live(s);
            let Some(bridge) = hub.get_bridge(&id) else {
                continue;
            };
            let inbox = bridge.inbox();
            if !inbox.has_pending() || inbox.held {
                continue;
            }
            harness_log::info(
                "harness-core",
                format!(
                    "session {id} came back with {} pending message(s); waking it to drain them",
                    inbox.next_step.len() + inbox.next_turn.len(),
                ),
            );
            if let Err(err) = hub.wake_inbox(&id) {
                harness_log::warn("harness-core", format!("could not wake {id} for its pending messages: {err}"));
            }
        }
    }
}

/// The transport and model one session's turn runs on: its provider's client, and its model.
///
/// `None` when the session has no route yet — no provider, no model, or a provider that has since
/// been deleted. The harness keeps no default model, so that is a turn that must be refused (with a
/// sentence the operator can act on) rather than sent somewhere arbitrary.
fn session_client(
    hub: &SessionHub,
    pool: &Arc<harness_httpd::ProviderPool>,
    id: &str,
) -> Option<(Arc<OpenAiClient>, String)> {
    let bridge = hub.get_bridge(id)?;
    let provider = bridge.provider()?;
    let model = bridge.model()?;
    let client = pool.client_for(&provider)?;
    Some((client, model))
}

/// Spawn the drive task for one session. It reads that session's own turn queue
/// and drives each turn through the agent until the queue closes.
fn spawn_drive(
    hub: SessionHub,
    pool: Arc<harness_httpd::ProviderPool>,
    config: Config,
    decider_factory: Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
    turns: harness_httpd::SessionTurns,
) {
    let harness_httpd::SessionTurns { id, mut rx } = turns;
    tokio::spawn(async move {
        harness_log::info("harness-core", format!("driving session {id}"));
        // How many turns this session has been woken for without any user input
        // (spec §4.5 Step 3): the budget that keeps an agent from building forever on
        // its own. Any user-authored message resets it.
        let mut spent_wakes: u32 = 0;
        // One re-drive timer per session (see `schedule_goal_redrive`), armed after every request
        // this task handles so an Active goal is never left without a wake-up.
        let redrive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        while let Some(request) = rx.recv().await {
            match request {
                harness_httpd::TurnRequest::Inbox => {
                    harness_log::info("harness-core", format!("session {id} inbox work received"));
                    spent_wakes = 0;
                    match session_client(&hub, &pool, &id) {
                        Some((client, model)) => {
                            let decider = decider_factory(&client, &model);
                            drive_inbox(&hub, &client, &config, &id, decider).await;
                        }
                        None => harness_log::warn(
                            "harness-core",
                            format!("session {id} has no model route: pick a provider and a model; its inbox waits"),
                        ),
                    }
                }
                // A goal became drivable while the session was idle: drive it without
                // waiting for a user message.
                harness_httpd::TurnRequest::Goals => {
                    harness_log::info("harness-core", format!("session {id} goal drive requested"));
                    match session_client(&hub, &pool, &id) {
                        Some((client, model)) => {
                            let decider = decider_factory(&client, &model);
                            drive_goal_drive(&hub, &client, &config, &id, decider).await;
                        }
                        None => harness_log::warn(
                            "harness-core",
                            format!("session {id} has no model route: pick a provider and a model; its goals wait"),
                        ),
                    }
                }
                // A background job settled while the session was idle. The notice is
                // already queued on the session; the `deliver_job_notices` call below
                // turns it into a turn (within the wake budget). This arm exists purely
                // to wake this task, which is otherwise parked on `rx.recv()`.
                harness_httpd::TurnRequest::Notice => {
                    harness_log::info("harness-core", format!("session {id} background-job notice received"));
                }
                // The operator asked for one manual compaction pass (*Compress context*). It runs
                // here — the same place the automatic pass runs, so the summarizer's model call
                // happens with the engine unlocked and the live "deep diving" view reaches the
                // browser — and then the session **stops**: the request asked for a compaction, not
                // for work, so no job notice is injected and no turn is driven. A goal that is still
                // Active is the watchdog's business, exactly as after every other request.
                harness_httpd::TurnRequest::Compact => {
                    harness_log::info("harness-core", format!("session {id} manual compaction requested"));
                    match session_client(&hub, &pool, &id) {
                        Some((client, model)) => {
                            let bridge = hub.get_bridge(&id);
                            if let Some(bridge) = bridge {
                                let (abort_tx, mut abort_rx) = tokio::sync::mpsc::unbounded_channel();
                                bridge.attach_abort(abort_tx);
                                // Forced: the operator asked *now*, so the pressure threshold the
                                // automatic pass waits for does not apply.
                                let run = compact_context(&client, &bridge, &model, true, &mut abort_rx).await;
                                match &run {
                                    CompactionRun::Stopped => harness_log::info(
                                        "harness-core",
                                        "manual compaction: stopped by the user before it committed",
                                    ),
                                    CompactionRun::NothingToDo => harness_log::info(
                                        "harness-core",
                                        "manual compaction: nothing to compact (the context already fits what the policy retains)",
                                    ),
                                    CompactionRun::Compacted => {
                                        harness_log::info("harness-core", "manual compaction: a checkpoint was committed")
                                    }
                                    CompactionRun::Refused(reason) => {
                                        harness_log::warn("harness-core", format!("manual compaction: nothing was compressed: {reason}"))
                                    }
                                }
                                // The operator asked for this from the sidebar, so the answer belongs
                                // in the conversation and not only in the log: a pass that ran and
                                // compressed nothing used to end silently, which reads exactly like a
                                // pass that did its job. A committed checkpoint needs no row — the
                                // checkpoint node itself is the news.
                                if let Some(reason) = run.refusal() {
                                    bridge.record(SessionEvent::Error {
                                        message: format!("The context was not compressed: {reason}."),
                                    });
                                }
                            }
                        }
                        None => {
                            let message = "The context was not compressed: this session has no model route — pick a provider and a model.";
                            harness_log::warn("harness-core", format!("session {id} manual compaction refused: no model route"));
                            if let Some(bridge) = hub.get_bridge(&id) {
                                bridge.record(SessionEvent::Error { message: message.to_string() });
                            }
                        }
                    }
                    schedule_goal_redrive(&hub, &id, &redrive);
                    continue;
                }
            }
            deliver_job_notices(&hub, &pool, &config, &id, &decider_factory, &mut spent_wakes).await;
            // Whatever that request did, a goal that is still drivable gets another go: every drive
            // path can end with one (a monitor that could not be read, a driver error, a turn whose
            // rounds ran out while the goal stayed open), and the operator must never be left looking
            // at an Active badge with nothing running.
            schedule_goal_redrive(&hub, &id, &redrive);
        }
        harness_log::info("harness-core", format!("session {id} turn queue closed"));
    });
}

/// Deliver background-job completion notices to an idle agent (spec §4.5, Lane 2).
///
/// The anti-busy-polling contract says the model must not spin on `job_output`; the
/// harness instead opens a follow-up turn carrying the notice. The loop is bounded by
/// the deployment's `max_consecutive_wakes`: whenever a job settles during one of these
/// turns, the next iteration picks it up, but never more than the budget allows — the
/// rest wait in the session's inbox for the next user message (spec §4.5 Step 3).
async fn deliver_job_notices(
    hub: &SessionHub,
    pool: &Arc<harness_httpd::ProviderPool>,
    config: &Config,
    id: &str,
    decider_factory: &Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
    spent_wakes: &mut u32,
) {
    let Some(bridge) = hub.get_bridge(id) else {
        return;
    };
    let budget = config.max_consecutive_wakes();
    loop {
        // **A stopped session stays stopped.** The hold a Stop sets covers job notices as well as
        // queued messages: a stop also takes the session's screen away, so an application the
        // session started dies with it and its settle is the first notice to arrive — delivering
        // that here would start the turn the operator just stopped (and, live, put the desktop
        // straight back up). The notice is kept; the instruction that releases the hold delivers it.
        if bridge.inbox_held() {
            return;
        }
        if !bridge.has_notices() {
            return;
        }
        if *spent_wakes >= budget {
            harness_log::info(
                "harness-core",
                format!("background-job notice held back on {id}: the {budget} consecutive-wake budget is spent"),
            );
            return;
        }
        let notices = bridge.take_notices();
        if notices.is_empty() {
            return;
        }
        *spent_wakes += 1;
        harness_log::info(
            "harness-core",
            format!("waking idle session {id} for {} background job notice(s)", notices.len()),
        );
        drive_session(hub, pool, config, id, notices.join("\n"), Vec::new(), Arc::clone(decider_factory)).await;
    }
}

/// Drive a single session's turn: the thin entry point shared by every session.
///
/// This is a **step loop** over the session's [`SessionEngine`]: the turn is
/// bracketed by `TurnStart`/`TurnEnd`, each streamed round by a `StepStart`, and
/// streamed rounds run the context through the [`SessionEngine`] the bridge backs
/// — folding usage into the meter and compacting when the context is over
/// pressure. After the user's turn finishes, the goal round driver takes over and
/// drives autonomous continuation turns (see [`drive_autonomous_turns`]).
async fn drive_session(
    hub: &SessionHub,
    pool: &Arc<harness_httpd::ProviderPool>,
    config: &Config,
    id: &str,
    text: String,
    images: Vec<harness_surface::ImageAttachment>,
    decider_factory: Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
) {
    // If the session was removed (e.g. its workspace was deleted) mid-flight,
    // there is nothing to drive.
    let bridge = match hub.get_bridge(id) {
        Some(bridge) => bridge,
        None => {
            harness_log::info("harness-core", format!("session {id} no longer live; skipping turn"));
            return;
        }
    };
    // The session's **route**: its provider's transport and its model. No route means no turn —
    // the harness has no default model to fall back to, so the turn is refused with a sentence the
    // operator can act on rather than sent somewhere arbitrary.
    let Some((client, model)) = session_client(hub, pool, id) else {
        harness_log::warn(
            "harness-core",
            format!("session {id} has no model route: pick a provider and a model before sending"),
        );
        bridge.append_turn_start();
        bridge.record(SessionEvent::Error {
            message: "Pick a provider and a model before sending: the harness has no default model.".to_string(),
        });
        bridge.append_turn_errored();
        let _ = hub.persist(id);
        return;
    };
    // The decider is a model call too, so it goes to the same provider this turn runs on.
    let decider = decider_factory(&client, &model);
    // Build a round driver over this session's goal system + the decider.
    // A goal is autonomous work the model can create (via `create_goal`); once the
    // user's turn finishes, the driver drives it across turns until it completes,
    // blocks, or is paused (safety bounds live in `GoalDriver::run_round`).
    let driver = GoalDriver::new(bridge.goals_system(), decider);
    // A direct drive (a settled job's notice, say) is not inbox work: it opens one turn with the
    // message the caller supplied, so it cannot disturb a queue the operator is still editing.
    let claimed = vec![harness_surface::PendingMessage {
        id: format!("direct-{}", harness_surface::SurfaceUuid::new_v4()),
        text,
        images,
        source: harness_surface::PendingSource::Context,
    }];
    drive_autonomous_turns(hub, &client, config, id, &bridge, claimed, &driver).await;
}

/// The outcome of driving one user turn.
enum RoundOutcome {
    /// The agent asked for tool calls; execute them and run the next round.
    More,
    /// The turn finished (plain content, a clean stream end, or an error).
    /// [`finish_turn`] maps this to the right `TurnEnd`.
    Done,
    /// The user stopped the turn mid-flight.
    Stopped,
    /// A transport/tool error aborted the turn before it produced a reply.
    Error,
    /// The provider's **body stopped mid-answer** (`error decoding response body`): the request
    /// was opened and never finished, so it is the same class as a socket that was never reached.
    /// `drive_loop` reports it, waits on the retry schedule, and opens the round again — so it
    /// never reaches [`finish_turn`].
    Retry(harness_client::ClientError),
}

/// What a turn opens with: the user's message (a direct human turn) or an attributed
/// goal continuation (an autonomous round).
enum Opening {
    /// The messages claimed from the durable inbox for this turn's first boundary.
    ///
    /// Steering messages are claimed first, then exactly one queued prompt (see
    /// [`harness_surface::InboxState::claim_splices`]). Each is appended as an ordinary user node,
    /// so the pending inbox stays a *schedule* and the transcript stays the record.
    Claimed(Vec<harness_surface::PendingMessage>),
    /// A goal continuation prompt, folded as an attributed user message.
    Attributed(Continuation),
}

impl From<Continuation> for Opening {
    fn from(cont: Continuation) -> Self {
        Opening::Attributed(cont)
    }
}

/// Drive the user's turn, then keep driving continuation turns while an autonomous
/// goal asks for another (see [`drive_goal_turns`]).
async fn drive_autonomous_turns(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    bridge: &SessionBridge,
    claimed: Vec<harness_surface::PendingMessage>,
    driver: &GoalDriver<Arc<dyn GoalDecider + Send + Sync>>,
) -> RoundOutcome {
    // The claimed messages are a direct human turn: the model may create goals, and (once
    // the turn completes) the driver takes over autonomous rounds for them. The caller
    // carries the session's workspace root so the filesystem/shell tools resolve paths
    // inside that workspace (created/set through the workspace API).
    let outcome = drive_claimed(hub, client, config, id, bridge, claimed).await;
    // Persist any goal change the turn produced (e.g. a model `create_goal`) — as a log event
    // *and* to the session file: a goal that exists only in memory is lost by the next restart,
    // which is worse than one that never appeared.
    bridge.persist_goals();
    let _ = hub.persist(id);
    // An explicit stop halts the whole drive: the user asked the agent to stop, so do
    // not immediately start autonomous goal rounds on top of it.
    if matches!(outcome, RoundOutcome::Stopped) {
        harness_log::info("harness-core", "turn stopped by user request; not starting goal rounds");
        return outcome;
    }
    drive_goal_turns(hub, client, config, id, bridge, driver).await;
    outcome
}

/// Drive one claimed inbox batch as a direct human turn, without starting any goal round.
///
/// The inbox **is** the queue: the caller decides what runs after the batch — another claimed
/// prompt, or the autonomous goals.
async fn drive_claimed(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    bridge: &SessionBridge,
    claimed: Vec<harness_surface::PendingMessage>,
) -> RoundOutcome {
    let caller = CallerContext::human_session(id).with_workspace_root(session_workspace_root(hub, id));
    drive_turn(hub, client, config, id, bridge, caller, Opening::Claimed(claimed)).await
}

/// Drive every pending prompt in the inbox — one per turn, in order, steering first — without
/// starting a goal round. Returns `true` when a turn was **stopped**, so the caller stops the whole
/// drive rather than continuing into autonomous work.
///
/// This is what makes operator input outrank a goal: a message that was queued (or handed over)
/// before a goal was resumed is written first, so it runs first.
async fn drain_pending_inbox(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    bridge: &SessionBridge,
) -> bool {
    loop {
        let claimed = bridge.inbox_claim(harness_surface::InboxTarget::NextTurn);
        if claimed.is_empty() {
            return false;
        }
        let outcome = drive_claimed(hub, client, config, id, bridge, claimed).await;
        bridge.persist_goals();
        let _ = hub.persist(id);
        if matches!(outcome, RoundOutcome::Stopped) {
            harness_log::info("harness-core", "a pending prompt was stopped; not starting goal rounds");
            return true;
        }
    }
}

/// Drive the session's queued prompts, one turn each, until none is left.
///
/// The durable inbox **is** the queue: a wake only says "there is work". Claiming one queued prompt
/// per turn (plus every steering message) is what preserves the order — steering is claimed at the
/// boundary before the queued prompt, so a steer can never be overtaken. A stopped turn ends the
/// drain: the operator asked for stop, and the rest of the queue waits for a new instruction.
async fn drive_inbox(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    decider: Arc<dyn GoalDecider + Send + Sync>,
) {
    let Some(bridge) = hub.get_bridge(id) else {
        harness_log::info("harness-core", format!("session {id} no longer live; skipping inbox drive"));
        return;
    };
    loop {
        let claimed = bridge.inbox_claim(harness_surface::InboxTarget::NextTurn);
        if claimed.is_empty() {
            return;
        }
        let driver = GoalDriver::new(bridge.goals_system(), decider.clone());
        let outcome = drive_autonomous_turns(hub, client, config, id, &bridge, claimed, &driver).await;
        if matches!(outcome, RoundOutcome::Stopped) {
            return;
        }
    }
}

/// Drive the autonomous goals of an idle session, with **no** user turn.
///
/// This is the "inject the goal whenever the conversation is idle" path: a goal that
/// becomes drivable (created or resumed) while nothing else is running wakes the
/// session through [`harness_httpd::TurnRequest::Goals`], and the driver turns it into
/// an attributed continuation turn. When no goal is drivable the call is a no-op.
async fn drive_goal_drive(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    decider: Arc<dyn GoalDecider + Send + Sync>,
) {
    let Some(bridge) = hub.get_bridge(id) else {
        harness_log::info("harness-core", format!("session {id} no longer live; skipping goal drive"));
        return;
    };
    let driver = GoalDriver::new(bridge.goals_system(), decider);
    drive_goal_turns(hub, client, config, id, &bridge, &driver).await;
}

/// Keep driving continuation turns while an autonomous goal asks for another.
///
/// The driver injects each continuation as the next turn's opening user message (an
/// attributed node) and reuses the single-turn [`drive_loop`] per turn. A decision
/// that continues drives again; on Complete/Blocked the driver returns a wrap-up
/// continuation (one final turn to summarize) and then the goal is no longer
/// drivable, so the loop stops. Safety bounds (armed check, round-limit fence,
/// blocker resistance) are enforced inside [`GoalDriver::run_round`].
/// How many consecutive rounds that drive no turn are tolerated before the autonomous
/// drive gives up. A round can neither drive nor finish a goal when it could not be
/// evaluated at all (a decider reply that did not parse, say); retrying keeps a flaky
/// model from silently abandoning an active goal, and the cap keeps a persistently
/// broken decider from spinning.
const MAX_UNDRIVEN_GOAL_ROUNDS: u32 = 3;

/// How long a session with a drivable goal waits before the harness picks the goal up again.
///
/// A drive ends in two states that leave an **Active** goal undriven: a round that could neither
/// drive nor finish the goal [`MAX_UNDRIVEN_GOAL_ROUNDS`] times (a monitor reply that does not parse),
/// and a driver failure. Both used to park the goal until something else happened to wake the session —
/// a resume, a new goal, a user message, a job notice — which is how an operator ends up looking at an
/// Active badge with the agent doing nothing, reading like a goal that was really completed.
///
/// This is that wake-up, and it is slow on purpose: an attempt **is** a goal round (the round is
/// counted before the monitor answers), so a monitor that cannot be read must not spin, and a goal
/// whose round budget matters must not burn it in seconds. Pausing the goal or stopping the session
/// still ends it: the timer re-checks before it wakes anything.
const GOAL_REDRIVE_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// Make sure a session with a **drivable** goal is woken again, at most once per
/// [`GOAL_REDRIVE_DELAY`].
///
/// `pending` is the drive task's own flag: one timer per session, so a drive that ends repeatedly
/// (every request re-runs this check) cannot pile up wakes. The timer re-checks the goal's phase when
/// it fires — a goal the operator paused, completed or stopped in the meantime must not be driven, and
/// waking it would also release a stop's hold on the inbox.
fn schedule_goal_redrive(hub: &SessionHub, id: &str, pending: &Arc<std::sync::atomic::AtomicBool>) {
    schedule_goal_redrive_in(hub, id, pending, GOAL_REDRIVE_DELAY);
}

/// [`schedule_goal_redrive`] with the delay spelled out, so a test can watch the wake without waiting
/// a minute for it.
fn schedule_goal_redrive_in(
    hub: &SessionHub,
    id: &str,
    pending: &Arc<std::sync::atomic::AtomicBool>,
    delay: std::time::Duration,
) {
    let Some(bridge) = hub.get_bridge(id) else {
        return;
    };
    // Nothing to wake: a paused, completed, blocked or disarmed goal is not the harness's work.
    if !has_drivable_goal(&bridge) {
        return;
    }
    if pending.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let hub = hub.clone();
    let id = id.to_string();
    let flag = Arc::clone(pending);
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
        let Some(bridge) = hub.get_bridge(&id) else {
            return;
        };
        if !has_drivable_goal(&bridge) {
            return;
        }
        harness_log::info(
            "harness-core",
            format!("an active goal is still waiting to be driven; waking session {id} for it"),
        );
        if let Err(err) = hub.enqueue_goal_drive(&id) {
            harness_log::warn("harness-core", format!("could not wake {id} for its active goal: {err}"));
        }
    });
}

/// Whether any Active + armed goal remains to be driven.
fn has_drivable_goal(bridge: &SessionBridge) -> bool {
    bridge
        .goals()
        .iter()
        .any(|g| g.phase == harness_surface::GoalPhase::Active && g.activated)
}

async fn drive_goal_turns(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    bridge: &SessionBridge,
    driver: &GoalDriver<Arc<dyn GoalDecider + Send + Sync>>,
) {
    let mut round = 0u64;
    let mut undriven = 0u32;
    loop {
        // The operator's messages come first. Anything still pending — a queued prompt, a steer a
        // stop pushed back onto the queue, a message handed over while the last round ran — is
        // drained (one prompt per turn, in order, steering first) before another autonomous round
        // starts. A goal that ran ahead of them would be the "I resumed it and my message waited"
        // report; a stop inside the drain ends the drive, exactly like a stop inside a round.
        if drain_pending_inbox(hub, client, config, id, bridge).await {
            return;
        }
        round += 1;
        let decision = drive_goal_round(bridge, driver, round).await;
        // The decision is itself a goal mutation (a round tick, a completion, a block, a pause):
        // write it to the log **and** the session file before the turn it drives.
        bridge.persist_goals();
        let _ = hub.persist(id);
        match decision {
            Ok(Some(continuation)) => {
                undriven = 0;
                let outcome = drive_turn(
                    hub,
                    client,
                    config,
                    id,
                    bridge,
                    caller_for(hub, id, &continuation),
                    Opening::Attributed(continuation),
                )
                .await;
                bridge.persist_goals();
                let _ = hub.persist(id);
                // A stop during a goal round halts the autonomous drive as well. The
                // goal stays Active, so the next wake-up (a new goal, a resume, or a
                // user turn) picks the work back up.
                if matches!(outcome, RoundOutcome::Stopped) {
                    harness_log::info("harness-core", "goal round stopped by user request");
                    return;
                }
            }
            Ok(None) => {
                // The round neither drove a turn nor finished a goal. If a goal is still
                // active the round simply could not be evaluated, so the active goal must
                // be re-driven rather than left sitting idle forever.
                if has_drivable_goal(bridge) && undriven < MAX_UNDRIVEN_GOAL_ROUNDS {
                    undriven += 1;
                    harness_log::warn(
                        "harness-core",
                        format!(
                            "an active goal was not driven this round (attempt {undriven}/{MAX_UNDRIVEN_GOAL_ROUNDS}); re-injecting it"
                        ),
                    );
                    continue;
                }
                break;
            }
            Err(err) => {
                harness_log::warn("harness-core", format!("goal round failed: {err}; stopping autonomous drive"));
                break;
            }
        }
    }
}

/// Drive one turn: begin it, fold the opening (the user's message for a human turn,
/// an attributed continuation for an autonomous round), persist the boundary, then
/// run the single-turn [`drive_loop`] and map its outcome to a turn-end.
async fn drive_turn(
    hub: &SessionHub,
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    bridge: &SessionBridge,
    caller: CallerContext,
    opening: Opening,
) -> RoundOutcome {
    // Attach an abort sender for *this* turn, so `/api/stop` can stop just this turn
    // (never an earlier or one that has not started). The matching receiver is polled
    // alongside the stream: a stop there stops driving the stream, and dropping the
    // stream cancels the agent request. The receiver is dropped when this function
    // returns, so a stop once the turn is idle is a no-op.
    let (abort_tx, mut abort_rx) = tokio::sync::mpsc::unbounded_channel();
    bridge.attach_abort(abort_tx);

    // Turn boundary + the opening. Steps and the streamed rounds come after (see
    // [`drive_loop`]); compaction, usage, and the surface are all observed by the
    // [`SessionEngine`] the bridge backs.
    bridge.append_turn_start();
    // The durable instruction baseline comes *before* the turn's opening message, so
    // the model reads the workspace rules ahead of the request that needs them. It is
    // appended only once per session (or again if a compaction summarized it away),
    // which keeps the provider's cached prefix stable.
    bridge.ensure_instruction_baseline();
    match opening {
        Opening::Claimed(messages) => {
            for message in messages {
                if message.images.is_empty() {
                    bridge.append_user(message.text)
                } else {
                    bridge.append_user_with_images(message.text, message.images)
                }
            }
        }
        Opening::Attributed(cont) => bridge.append_attributed_goal_message(cont.into()),
    }
    // Persist the turn boundary + opening immediately.
    let _ = hub.persist(id);

    let outcome = drive_loop(client, config, id, hub, bridge, &mut abort_rx, &caller).await;
    finish_turn(bridge, &outcome);
    outcome
}

/// Run one autonomous round for the first drivable (Active + armed) goal, returning
/// the continuation to drive next. On Complete/Blocked it returns a wrap-up
/// continuation so the model can summarize the outcome before the turn ends; when no
/// goal is drivable it returns `None` and the autonomous drive stops.
async fn drive_goal_round(
    bridge: &SessionBridge,
    driver: &GoalDriver<Arc<dyn GoalDecider + Send + Sync>>,
    round: u64,
) -> Result<Option<Continuation>, DriverError> {
    // Find the first drivable goal. Restored/forked goals load Disarmed and never
    // drive (Invariant #5); a paused or blocked goal does not drive either.
    for goal in bridge.goals() {
        if goal.phase != harness_surface::GoalPhase::Active || !goal.activated {
            continue;
        }
        let goal_id = &goal.goal_id;
        let (summary, latest) = conversation_context(bridge);
        match driver.run_round(goal_id, round, 0, &summary, &latest) {
            Ok(result) => {
                // Persist any state change the round produced (round tick, complete,
                // block, pause, edit — every lifecycle transition and round tick).
                bridge.persist_goals();
                if let Some(snap) = driver.system().get(goal_id) {
                    if matches!(
                        snap.phase,
                        harness_surface::GoalPhase::Complete | harness_surface::GoalPhase::Blocked
                    ) {
                        // Wrap-up: force a final summary of the outcome before the turn ends.
                        return Ok(Some(wrap_up_continuation(&snap, round)));
                    }
                }
                return Ok(result.continuation);
            }
            // The goal vanished (deleted mid-turn); try the next drivable one.
            Err(DriverError::NotFound(_)) => continue,
            // A real failure (decider/transport); stop driving rather than spin.
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// The caller context for a continuation/wrap-up turn: scoped to the driving goal, so
/// the goal tools allow the model to act only on that goal (and a background caller
/// could not).
fn caller_for(hub: &SessionHub, id: &str, cont: &Continuation) -> CallerContext {
    CallerContext::agent(id.to_string(), cont.goal_id.clone(), cont.revision).with_workspace_root(session_workspace_root(hub, id))
}

/// The base directory for a session's tools: its workspace's `path` (created through the
/// workspace API), or `None` when the session or its workspace is unknown.
fn session_workspace_root(hub: &SessionHub, session_id: &str) -> Option<PathBuf> {
    let workspace_id = hub.snapshot(session_id)?.workspace;
    hub.workspace_path(&workspace_id).map(PathBuf::from)
}

/// The deferred wrap-up directive injected after a goal completes or blocks: it forces
/// the model to summarize the outcome for the user before the turn ends.
fn wrap_up_continuation(snap: &GoalSnapshot, round: u64) -> Continuation {
    let verb = if snap.phase == harness_surface::GoalPhase::Blocked {
        "is blocked"
    } else {
        "is complete"
    };
    let reason = snap
        .blocker
        .as_ref()
        .map(|(_, message)| format!(" ({message})"))
        .unwrap_or_default();
    Continuation {
        text: format!(
            "[GOAL WRAP-UP] goal {} {}{} — summarize the outcome for the user.",
            snap.goal_id, verb, reason
        ),
        goal_id: snap.goal_id.clone(),
        revision: snap.revision,
        round,
        turn: 0,
        step: 0,
    }
}

/// Derive the conversation summary and latest meaningful turn the decider consumes.
/// `latest_turn` is the most recent non-empty message content; `conversation_summary`
/// is the joined transcript (kept short so a long conversation does not dominate the
/// decision call).
fn conversation_context(bridge: &SessionBridge) -> (String, String) {
    let mut summary = String::new();
    let mut latest = String::new();
    for msg in bridge.messages() {
        if let Some(content) = msg.content.filter(|c| !c.trim().is_empty()) {
            if !summary.is_empty() {
                summary.push('\n');
            }
            summary.push_str(&content);
            latest = content.clone();
        }
    }
    (truncate(&summary, 2000), latest)
}

/// Truncate a string to `max` bytes, appending an ellipsis when shortened.
fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        format!("{}…", &text[..max])
    }
}

/// Map the terminal [`RoundOutcome`] to the matching turn-end on the surface.
fn finish_turn(bridge: &SessionBridge, outcome: &RoundOutcome) {
    match outcome {
        RoundOutcome::Done => bridge.append_turn_finished(),
        RoundOutcome::Stopped => bridge.append_turn_stopped(),
        RoundOutcome::Error => bridge.append_turn_errored(),
        RoundOutcome::More => unreachable!("drive_loop only returns a terminal outcome"),
        RoundOutcome::Retry(_) => unreachable!("drive_loop retries a body that stopped mid-answer itself"),
    }
}

/// What a **full-access** session's model is told about the mode it is running in.
///
/// The sandbox is what made a wrong path, a broad `rm` or a command that touched the host
/// *survivable*; with it off, the model is the operator's own user on the operator's own machine.
/// The tool list carries the *absence* of the sandboxed tools, but an absence is a hint, not an
/// instruction — so the prompt names the mode, says what is no longer fenced, and asks for the
/// caution the mode requires. It is the same fact the operator sees as `Danger - full access mode`
/// in the conversation header.
///
/// Kept in one place (rather than the operator's editable prompt) because it is a fact about the
/// session, not a preference: a deployment must not be able to run full access with the warning
/// switched off by an empty prompt.
const FULL_ACCESS_NOTICE: &str = "\
FULL ACCESS — this workspace runs as the operator. The sandbox is off for it: commands run as your own \
user on the host, with the host's environment, its network, its devices and its files. Nothing is fenced \
in — a path outside the workspace is not refused, a destructive command is not stopped, a mistyped path \
is a real path, and the processes you see are the operator's. Check what a path is before you write to \
it, prefer the narrowest command that answers the question, keep changes inside the session workspace \
unless the operator asked otherwise, and never delete or overwrite anything you have not read.";

/// The system prompt for one turn, assembled from its parts:
///
/// 1. the **fixed** prompt — the operator's own, or the harness's built-in one;
/// 2. the **mode notice** — for a workspace that runs as the operator, what that means and the
///    caution it asks for ([`FULL_ACCESS_NOTICE`]); nothing at all for a sandboxed one;
/// 3. the **tool** guidance — [`OpenAiClient::tool_system_prompt_where`], one short line per tool
///    the session is actually offered, saying what to use it for instead of the shell equivalent;
/// 4. the **skills catalog** — the name and one-line description of every skill this
///    workspace enabled. This is the whole of the *progressive disclosure*: the model learns
///    that a procedure exists and how to fetch it, without the procedure itself riding in
///    the prompt. A workspace with nothing enabled adds nothing;
/// 5. the **workspace** line — the directory the agent works in, so relative paths have a
///    known home;
/// 6. the **date** line — the system's local date, spelled out in English
///    ([`harness_context::today_sentence`]): `Today is September 13, 2026 (system local time).`
///    It is the one part here that changes — once a day, so the provider's cached prefix
///    survives every step of a day and is rebuilt once at midnight. A session can run for
///    weeks, and the model must not have to guess what "today" means.
///
/// Parts are separated by a blank line and an empty part is skipped entirely, so a
/// deployment whose tools declare nothing (and whose workspace enables no skills) sends
/// exactly the fixed prompt plus the date.
fn compose_system_prompt(
    fixed: &str,
    full_access: bool,
    tool_guidance: Option<&str>,
    skills_catalog: Option<&str>,
    workspace_root: Option<&std::path::Path>,
    date_line: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let fixed = fixed.trim();
    if !fixed.is_empty() {
        parts.push(fixed.to_string());
    }
    // Straight after the operator's own words: the mode colors everything below it — what the
    // command path is, which tools exist, and how carefully a path has to be chosen.
    if full_access {
        parts.push(FULL_ACCESS_NOTICE.to_string());
    }
    if let Some(guidance) = tool_guidance.map(str::trim).filter(|text| !text.is_empty()) {
        parts.push(guidance.to_string());
    }
    if let Some(catalog) = skills_catalog.map(str::trim).filter(|text| !text.is_empty()) {
        parts.push(catalog.to_string());
    }
    if let Some(root) = workspace_root {
        parts.push(format!(
            "Your working directory is the session workspace {}: create and edit files there, and resolve relative paths against it.",
            root.display()
        ));
    }
    // Last, and after the workspace line: it is the one part that is a *fact about now* rather
    // than an instruction, and keeping it at the end leaves every part above it byte-identical.
    if let Some(date) = date_line.map(str::trim).filter(|text| !text.is_empty()) {
        parts.push(date.to_string());
    }
    parts.join("\n\n")
}

/// The step loop for one turn: per streamed round, begin a `Step`, compact if
/// the context is over pressure, then stream until the round ends. Returns the
/// terminal [`RoundOutcome`]; `More` is never returned to the caller (it loops).
async fn drive_loop(
    client: &OpenAiClient,
    config: &Config,
    id: &str,
    hub: &SessionHub,
    bridge: &SessionBridge,
    mut abort_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    caller: &CallerContext,
) -> RoundOutcome {
    // The system prompt is injected on every request but never stored in the
    // conversation (so it never renders in the browser). It has six parts: the operator's
    // fixed prompt (read from the hub at the start of each turn, so one saved in the
    // settings modal lands on the next request), the notice a full-access workspace adds,
    // the line each **offered** tool contributes about when to use it, the catalog of
    // enabled skills, where the session's workspace is, and the date line the system reports
    // (see `compose_system_prompt`). The session's own copy is updated with the composed text,
    // because that copy is what the occupancy meter, the compaction envelope and the persisted
    // request header quote.
    //
    // The workspace's switches are read **before** the prompt is composed, because two of its parts
    // depend on them: the mode notice, and which tool lines belong in it. The list is re-read every
    // round, so the rule is applied here — to the list the request carries, not only to the copy the
    // meter prices.
    let desktop = hub.workspace_allows_desktop(id);
    let vm = hub.workspace_vm(id);
    let containers = hub.workspace_containers(id);
    let image_admin = hub.workspace_image_admin(id);
    let full_access = hub.workspace_full_access(id);
    // The tools the model may call (re-read each round as they can change). The engine prices the
    // *real* envelope before the header is written: an engine is built once, but the registry can
    // change afterwards (MCP servers connect asynchronously and publish or withdraw tools), and the
    // occupancy meter plus the compaction trigger must see what is actually sent.
    let tools = Some(filter_workspace_tool_definitions(
        client.registered_tools(),
        desktop,
        vm,
        containers,
        image_admin,
    ));
    let offered: std::collections::HashSet<&str> = tools
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|definition| definition.name())
        .collect();
    // **The prose half follows the same decision as the schemas**: a line naming a tool this session
    // is not offered is an instruction to call something that is not there. The names come from the
    // filtered list itself, so the two halves cannot drift apart.
    let tool_guidance = client.tool_system_prompt_where(|name| offered.contains(name));
    // The enabled skills — the library is global, so every session sees the same catalog.
    // Read per turn, so a toggle, an edit or an approval lands on the *next* turn — and the
    // block is stable within a turn, which keeps the provider's cached prefix intact while
    // it works.
    let skills_catalog = hub.skill_catalog().catalog_block();
    let system_prompt = compose_system_prompt(
        &hub.system_prompt(),
        full_access,
        tool_guidance.as_deref(),
        skills_catalog.as_deref(),
        caller.workspace_root.as_deref(),
        // The date, as this machine states it (local timezone, system locale format), read from
        // the session's own clock so it agrees with the temporal anchor.
        Some(harness_context::today_sentence(bridge.now_utc()).as_str()),
    );
    let tool_schemas = serde_json::to_string(tools.as_deref().unwrap_or(&[])).unwrap_or_default();
    bridge.set_tool_schemas(tool_schemas);
    bridge.set_system_prompt(system_prompt.clone());

    // This session's route. `drive_session` refuses a turn without one, so by the time the loop
    // runs both halves are set — reading them again here keeps the loop honest about what it sends.
    let provider = bridge.provider();
    let Some(model) = bridge.model() else {
        bridge.record(SessionEvent::Error {
            message: "Pick a provider and a model before sending: the harness has no default model.".to_string(),
        });
        return RoundOutcome::Error;
    };

    // The window this turn's pressure is measured against. Applied per turn so a
    // settings change (or a new model) lands on the next turn.
    bridge.set_context_window(effective_context_window(config, hub, provider.as_deref(), Some(model.as_str())));

    // Provider-overflow recovery. The pressure projection is a heuristic; when the provider's own
    // tokenizer disagrees and refuses the request as too large, the refusal — not the estimate — is
    // the signal to squeeze the context and try the round again. Bounded by the policy so a context
    // that genuinely cannot fit (one message larger than the window) ends the turn with an error
    // instead of looping.
    let max_overflow_retries = bridge.max_overflow_retries();
    let mut overflow_retries = 0u32;
    let mut force_compaction = false;
    // How many times this turn's request has been **opened and then cut short mid-answer**. The
    // connect retry keeps its own counter inside `retry_request`; a stream that dies after the
    // headers is retried here, on the same schedule, so a provider that connects and then drops
    // the body repeatedly still backs off (5 s, 10 s, 20 s, then a minute each time).
    let mut stream_failures = 0u32;

    loop {
        // A stop may have landed during the previous round — e.g. while tools
        // ran, when neither `stream.next()` nor `abort_rx` was being polled by
        // the select. If so, don't start another generation round; finalize.
        if abort_rx.try_recv().is_ok() {
            harness_log::info("harness-core", "turn stopped by user request (before next round)");
            bridge.record(SessionEvent::Stopped);
            return RoundOutcome::Stopped;
        }

        // Step boundary: steering that arrived while the previous round was in flight joins this
        // round's request. A message that arrives *after* the final response is handled by the
        // turn-stopping re-read, so whichever moment it lands, it still gets a round.
        if claim_steering_into_transcript(bridge) {
            let _ = hub.persist(id);
        }

        // Step boundary, then the pre-step checks: project the dynamic runtime
        // telemetry onto the surface, anchor the step with a temporal message,
        // and compact the log (deterministically when under threshold) *before*
        // streaming so the request sees the up-to-date context.
        bridge.append_step_start();
        let _ = bridge.project_dynamic(None);
        let _ = bridge.anchor_step();
        // Compaction, in two halves so the summarization model call never holds the engine lock.
        // `begin` prunes and plans (fast), the call happens here in the async task — raced against
        // the turn's stop signal, because a summary of a large context can take minutes — and
        // `finish` commits under the lock again. A retry after an overflow forces the pass even
        // though the heuristic says the context fits; the operator's own *Compress context* does the
        // same from outside a turn (`TurnRequest::Compact`).
        let forced = std::mem::take(&mut force_compaction);
        if let CompactionRun::Stopped = compact_context(client, bridge, &model, forced, &mut abort_rx).await {
            bridge.record(SessionEvent::Stopped);
            return RoundOutcome::Stopped;
        }
        // Compaction may have summarized the baseline away, and the previous round's
        // file tools may have crossed directories carrying their own instructions:
        // reconcile both *before* the request is built, so the model sees them now.
        bridge.ensure_instruction_baseline();
        bridge.reconcile_instructions();
        // Background jobs that settled while this turn was working (spec §4.5, Lane 1):
        // the notice is injected as a user message *now*, so the model reads it before
        // its next request and the turn cannot finish without it being evaluated. An
        // agent that goes idle afterwards is woken by `deliver_job_notices` instead.
        for notice in bridge.take_notices() {
            harness_log::info("harness-core", "injecting a background-job completion notice into the running turn");
            bridge.append_user(notice);
        }

        let mut messages = Vec::with_capacity(1 + bridge.messages().len());
        messages.push(Message::system(system_prompt.as_str()));
        // Attached images become OpenAI multimodal content parts here — with the session's vision
        // capability deciding whether they can go at all (see `prepare_outgoing`).
        let vision = session_accepts_images(hub, id);
        messages.extend(bridge.messages().into_iter().map(|message| prepare_outgoing(message, vision)));
        warn_uninlined_images(&messages, "agent");

        // The provider's request, retried while the failure is a **connection** failure
        // (`harness_client::retry`: 5 s, 10 s, 20 s, then a minute each time). The `select!` is what
        // makes that safe: a **Stop** drops the attempt and the wait with it, so the operator is not
        // left waiting out a minute, and every wait is reported — a turn that is being retried says so
        // in the composing view instead of looking frozen.
        let opened = tokio::select! {
            biased;
            _ = abort_rx.recv() => {
                harness_log::info("harness-core", "turn stopped while a provider request was in flight");
                bridge.record(SessionEvent::Stopped);
                return RoundOutcome::Stopped;
            }
            opened = harness_client::retry_request(
                harness_client::RetrySchedule::default(),
                || client.stream_with_model(&messages, tools.clone(), model.as_str()),
                |err, attempt, delay| report_provider_retry(bridge, err, attempt, delay, false),
            ) => opened,
        };
        let stream = match opened {
            Ok(stream) => stream,
            // The provider refused the request as too large. Its tokenizer is the authority, so
            // squeeze the context (a *forced* pass: the estimate said it fit) and retry the round
            // with the compacted transcript, up to the policy's budget.
            Err(err) if err.is_context_overflow() && overflow_retries < max_overflow_retries => {
                overflow_retries += 1;
                force_compaction = true;
                harness_log::warn(
                    "harness-core",
                    format!("the provider rejected the request as too large ({err}); compacting and retrying (retry {overflow_retries}/{max_overflow_retries})"),
                );
                continue;
            }
            Err(err) => {
                harness_log::error("harness-core", format!("agent request failed: {err}"));
                bridge.record(SessionEvent::Error { message: err.to_string() });
                return RoundOutcome::Error;
            }
        };

        match drain_round(client, stream, id, hub, &bridge, &mut abort_rx, caller).await {
            // The agent asked for tool calls; loop again with their results.
            RoundOutcome::More => continue,
            // The provider's body stopped mid-answer. The request was opened and never finished,
            // so this is the connect failure's twin: report the wait, discard the partial attempt,
            // and open the round again — on the same schedule, with the same Stop escape (a stop
            // during the wait abandons it at once instead of after a minute).
            RoundOutcome::Retry(err) => {
                stream_failures += 1;
                let delay = harness_client::RetrySchedule::default().delay(stream_failures);
                report_provider_retry(&bridge, &err, stream_failures, delay, true);
                let stopped = tokio::select! {
                    biased;
                    _ = abort_rx.recv() => true,
                    _ = tokio::time::sleep(delay) => false,
                };
                if stopped {
                    harness_log::info("harness-core", "turn stopped while a provider retry was waiting");
                    bridge.record(SessionEvent::Stopped);
                    return RoundOutcome::Stopped;
                }
                continue;
            }
            // The turn is over (finished, errored, or stopped) — do not loop.
            outcome => return outcome,
        }
    }
}

/// How a compaction summarization call ended.
enum SummaryOutcome {
    /// The model wrote a checkpoint.
    Written {
        /// The consolidated checkpoint text, as the model wrote it.
        text: String,
        /// The provider's token usage for the call, when the stream reported it.
        usage: Option<harness_client::api::Usage>,
    },
    /// The user stopped the turn while the checkpoint was being written.
    Stopped,
    /// The call failed, or produced nothing usable. The plan is abandoned.
    Failed(String),
}

/// Make the summarization call for `plan`, streaming it into the session's live view.
///
/// The call is deliberately **streamed**: a checkpoint of a large context is tens of seconds of
/// generation, and the drive loop is the only place that can show the operator what is happening
/// while it runs. Every content fragment is handed to [`SessionBridge::note_compaction_progress`]
/// (which broadcasts it and keeps the accumulated text for the snapshot), so the browser watches
/// the harness compress its own context instead of a transcript that has stopped moving.
///
/// It is also raced against the turn's stop signal, chunk by chunk: a stop during a long summary
/// abandons the plan (releasing the compaction lock, shadowing nothing) rather than waiting it out.
///
/// Tell the operator (and the log) that a provider request is going to be tried again.
///
/// One function, so the turn's own request and compaction's summarizer say the same thing: the composing
/// view gets a [`SessionEvent::ProviderRetry`] — metadata, never a row, because a turn that is going to
/// be retried has not failed — and the log gets the same sentence with the error, which is what an
/// operator debugging a provider reads afterwards.
///
/// `discard_partial` marks the one case that is not a request which never arrived: a stream that
/// **stopped mid-answer**. The attempt had already streamed part of a reply, which is not this turn's
/// answer, so the session drops those live rows and the retried answer is the only one on screen.
/// A connect failure that produced nothing passes `false` and changes nothing.
fn report_provider_retry(
    bridge: &SessionBridge,
    err: &harness_client::ClientError,
    attempt: u32,
    delay: std::time::Duration,
    discard_partial: bool,
) {
    let delay_ms = delay.as_millis().min(u64::MAX as u128) as u64;
    harness_log::warn(
        "harness-core",
        format!(
            "the provider could not be reached (attempt {attempt}): {err}; retrying in {}s",
            delay.as_secs_f32()
        ),
    );
    bridge.record(SessionEvent::ProviderRetry { attempt, delay_ms, error: err.to_string(), discard_partial });
}

/// What one compaction pass did (see [`compact_context`]).
///
/// The distinction that matters to a **manual** caller is between a checkpoint that landed and one
/// that did not: the operator asked for the context to be compressed, and "the pass ran" is not the
/// same answer as "the context is smaller now". Every way a pass can end without committing is
/// therefore its own case, carrying the reason.
enum CompactionRun {
    /// The session was **stopped** while the summary was being written: the plan was aborted, so the
    /// log is untouched and the caller decides what a stop means for it.
    Stopped,
    /// Nothing to do: the policy's retain budget already covers the whole context (a small
    /// conversation), so there is no head worth shadowing. A forced pass asks for one anyway, and
    /// this is the honest answer — not a failure.
    NothingToDo,
    /// A checkpoint was committed: the context really is smaller.
    Compacted,
    /// The pass committed **nothing**, with the reason (planning refused, the summarizer failed, or
    /// the summary was not smaller than what it replaced). The context is unchanged.
    Refused(String),
}

impl CompactionRun {
    /// The sentence a **manual** caller gets when the pass did not compress anything, if it did not.
    fn refusal(&self) -> Option<&str> {
        match self {
            CompactionRun::Refused(reason) => Some(reason),
            CompactionRun::NothingToDo => Some("the conversation is small enough that a checkpoint would not shrink it, so there is nothing to compress"),
            _ => None,
        }
    }

    /// Whether a checkpoint landed.
    fn committed(&self) -> bool {
        matches!(self, CompactionRun::Compacted)
    }
}

/// Run **one compaction pass**: plan under the engine lock, summarize in this async task (raced
/// against the session's stop signal, because a summary of a large context can take minutes), then
/// commit under the lock again.
///
/// `forced` bypasses the pressure threshold: the drive loop forces a pass after the provider refused
/// a request as too large, and the operator's *Compress context* forces one whenever they ask. A pass
/// with nothing to summarize (a context that already fits what the policy retains) is
/// [`CompactionRun::NothingToDo`], not an error.
async fn compact_context(
    client: &OpenAiClient,
    bridge: &SessionBridge,
    model: &str,
    forced: bool,
    abort_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) -> CompactionRun {
    let prep = if forced { bridge.begin_compaction_forced() } else { bridge.begin_compaction() };
    match prep {
        // `Empty` is the engine saying the retained tail already covers everything there is: the
        // automatic pass never asks in that state (the threshold gates it), but a *manual* one does.
        Err(harness_compaction::CompactionError::Empty) => CompactionRun::NothingToDo,
        Err(err) => {
            harness_log::warn("harness-core", format!("compaction planning failed: {err}"));
            CompactionRun::Refused(err.to_string())
        }
        Ok(None) => CompactionRun::NothingToDo,
        Ok(Some(plan)) => {
            // What the plan decided: how many nodes go into the checkpoint out of how many the
            // transcript holds, against the retain budget. A pass that shrinks nothing is almost
            // always visible here — a head that was too small to summarize into something smaller.
            harness_log::info(
                "harness-core",
                format!(
                    "compacting: summarizing {} of {} node(s) ({} heuristic tokens) into a checkpoint (retain budget {} of a {}-token window)",
                    plan.span_len(),
                    plan.nodes_total(),
                    plan.shadowed_price(),
                    plan.retain_budget(),
                    plan.context_window(),
                ),
            );
            let summarizer_model = model.to_string();
            match summarize_with_progress(client, bridge, &plan, &summarizer_model, abort_rx).await {
                SummaryOutcome::Stopped => {
                    bridge.abort_compaction(plan, "the turn was stopped while the context was being compacted");
                    CompactionRun::Stopped
                }
                SummaryOutcome::Failed(reason) => {
                    harness_log::warn("harness-core", format!("compaction summarization failed: {reason}"));
                    bridge.abort_compaction(plan, &reason);
                    CompactionRun::Refused(reason)
                }
                SummaryOutcome::Written { text, usage } => {
                    let summarization = harness_compaction::Summarization {
                        text,
                        provider: client.base_url().to_string(),
                        model: summarizer_model,
                        max_tokens: plan.max_tokens,
                        usage,
                    };
                    match bridge.finish_compaction(plan, summarization) {
                        Ok(()) => CompactionRun::Compacted,
                        Err(err) => {
                            harness_log::warn("harness-core", format!("compaction commit failed: {err}"));
                            CompactionRun::Refused(err.to_string())
                        }
                    }
                }
            }
        }
    }
}

/// No tools are sent: the summarizer is asked for prose, and the schemas would only bloat the
/// prompt (and invite a tool call instead of a checkpoint).
async fn summarize_with_progress(
    client: &OpenAiClient,
    bridge: &SessionBridge,
    plan: &harness_httpd::CompactionPlan,
    model: &str,
    abort_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) -> SummaryOutcome {
    // The shadowed span is a slice of the transcript, so a message in it may carry an image
    // *file reference*. A summarizer does not need the pixels — and its prompt is built by the
    // compaction engine, which has no request builder to inline them with — so each image becomes
    // a line of text: the checkpoint still records that there was an image (and how big), without
    // shipping it. Left alone, the reference would reach the wire un-inlined and be dropped.
    let prompt: Vec<Message> = plan.prompt.iter().map(summarizer_message).collect();
    warn_uninlined_images(&prompt, "summarization");
    let mut stream = tokio::select! {
        biased;
        _ = abort_rx.recv() => return SummaryOutcome::Stopped,
        // The same retry rule as the turn's own request (`harness_client::retry`), and the same
        // `select!`: a stop abandons the attempt, or the wait before the next one, at once.
        opened = harness_client::retry_request(
            harness_client::RetrySchedule::default(),
            || client.stream_with_model_and_budget(&prompt, Some(Vec::new()), Some(plan.max_tokens), model),
            |err, attempt, delay| report_provider_retry(bridge, err, attempt, delay, false),
        ) => {
            match opened {
                Ok(stream) => stream,
                Err(err) => return SummaryOutcome::Failed(err.to_string()),
            }
        }
    };

    let mut text = String::new();
    let mut usage = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = abort_rx.recv() => return SummaryOutcome::Stopped,
            chunk = stream.next() => chunk,
        };
        match next {
            // The stream ended (with or without a `Done` marker): whatever the model wrote is
            // the checkpoint. `commit` refuses an empty one.
            None => break,
            Some(Ok(StreamChunk::Done)) => break,
            Some(Ok(StreamChunk::Error(err))) => return SummaryOutcome::Failed(err),
            Some(Ok(StreamChunk::Content(fragment))) => {
                text.push_str(&fragment);
                bridge.note_compaction_progress(&fragment);
            }
            // Reasoning is not the checkpoint, but it *is* the model working on it. The
            // operator-facing view wants to know the model is thinking about what to keep, so
            // count it towards the live feedback under a different label.
            Some(Ok(StreamChunk::Thinking(fragment))) => bridge.note_compaction_thinking(&fragment),
            // A summarizer has no tools; if the model asks for one anyway, its (never executed)
            // arguments are not the checkpoint, so they are shown as progress and dropped.
            Some(Ok(StreamChunk::ToolCall { arguments, .. })) => {
                if let Some(fragment) = arguments {
                    bridge.note_compaction_progress(&fragment);
                }
            }
            Some(Ok(StreamChunk::Finish { content, usage: reported, .. })) => {
                usage = reported;
                // Content the provider sent only in the finish chunk (an endpoint that buffers
                // the whole answer) still belongs to the checkpoint.
                if let Some(extra) = content {
                    text.push_str(&extra);
                    bridge.note_compaction_progress(&extra);
                }
            }
            Some(Err(err)) => return SummaryOutcome::Failed(err.to_string()),
        }
    }
    if text.trim().is_empty() {
        return SummaryOutcome::Failed("the summarizer produced an empty checkpoint".to_string());
    }
    SummaryOutcome::Written { text, usage }
}

/// Feed one streamed round to the browser, folding usage into the meter.
///
/// Forwards thinking / content / tool-call chunks as events, and — when the
/// round ends by requesting tool calls — executes them, records the results,
/// and returns `More` so the caller loops again. When the round ends with plain
/// content it records the assistant reply and returns `Done`.
///
/// Every chunk is forwarded with [`SessionBridge::record`] rather than merely
/// `emit`ted: the event is also folded into the session's visible `rows`, so
/// the conversation — including the thinking/content that is still streaming —
/// is persisted. A page reloaded mid-stream (or opened in another tab) then
/// re-renders that exact conversation from the snapshot instead of losing it.
///
/// The provider's token usage for the round (the `Finish` chunk's `usage`) is the
/// Anchor-and-Delta anchor point: it is `observe`d when the round ends, then
/// folded into the cumulative projection by [`SessionBridge::commit_usage`].
/// Persist the thinking accumulated so far as one durable phase, clearing it.
///
/// Called at every non-thinking chunk and at the round's end, so each contiguous
/// thinking phase becomes exactly one log event rather than one per token.
fn flush_thinking(bridge: &SessionBridge, acc: &mut String) {
    if !acc.is_empty() {
        bridge.append_thinking(std::mem::take(acc));
    }
}

/// Take any steering that arrived while the current request was in flight, append it to the
/// transcript, and report whether a further round must run.
///
/// This is the *turn-stopping* boundary. A turn must not close while its inbox still holds
/// steering, or a message the operator sent a moment before the answer landed would be silently
/// deferred to a new turn — the exact "I clicked send now and nothing happened" case. The reply is
/// already in the transcript, so the steered message follows it, which is the order a reader
/// expects. Queued prompts are deliberately *not* taken here: they belong to their own turn.
fn claim_steering_into_transcript(bridge: &SessionBridge) -> bool {
    let claimed = bridge.inbox_claim(harness_surface::InboxTarget::NextStep);
    if claimed.is_empty() {
        return false;
    }
    harness_log::info("harness-core", format!("turn kept open for {} steering message(s)", claimed.len()));
    for message in claimed {
        if message.images.is_empty() {
            bridge.append_user(message.text)
        } else {
            bridge.append_user_with_images(message.text, message.images)
        }
    }
    true
}

async fn drain_round(
    client: &OpenAiClient,
    mut stream: CompletionStream,
    id: &str,
    hub: &SessionHub,
    bridge: &SessionBridge,
    abort_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    caller: &CallerContext,
) -> RoundOutcome {
    // Accumulate content that was not streamed as deltas (the Finish chunk's
    // trailing content). We emit Content deltas live and fold in the rest.
    let mut acc_content = String::new();
    // Thinking deltas are folded into the live row as they arrive, but persisted as one
    // durable event per contiguous phase (see `flush_thinking`), so a restore can
    // re-render the reasoning without one log event per token.
    let mut acc_thinking = String::new();

    loop {
        // Two things can happen next: the next stream chunk, or a stop request
        // for this turn. Poll both with `select!` so an in-flight generation is
        // interrupted the instant the user hits stop. Every chunk the stream
        // produced *before* the stop is recorded, so the partial thinking/content
        // is treated as complete even though streaming was interrupted.
        tokio::select! {
            // The stream produced its next chunk.
            maybe_chunk = stream.next() => match maybe_chunk {
                // The stream closed without a Finish chunk (transport ended).
                None => {
                    flush_thinking(bridge, &mut acc_thinking);
                    if claim_steering_into_transcript(bridge) {
                        let _ = hub.persist(id);
                        // Another *round* of this turn, not another chunk of this stream.
                        return RoundOutcome::More;
                    }
                    bridge.record(SessionEvent::TurnComplete);
                    return RoundOutcome::Done;
                }
                Some(Ok(StreamChunk::Done)) => {
                    flush_thinking(bridge, &mut acc_thinking);
                    if claim_steering_into_transcript(bridge) {
                        let _ = hub.persist(id);
                        // Another *round* of this turn, not another chunk of this stream.
                        return RoundOutcome::More;
                    }
                    bridge.record(SessionEvent::TurnComplete);
                    return RoundOutcome::Done;
                }
                Some(Ok(StreamChunk::Error(err))) => {
                    flush_thinking(bridge, &mut acc_thinking);
                    harness_log::error("harness-core", format!("stream error: {err}"));
                    bridge.record(SessionEvent::Error { message: err });
                    return RoundOutcome::Error;
                }
                Some(Ok(StreamChunk::Content(text))) => {
                    // The thinking phase (if any) ended here: persist it before the reply.
                    flush_thinking(bridge, &mut acc_thinking);
                    if !text.is_empty() {
                        acc_content.push_str(&text);
                        bridge.record(SessionEvent::Content { text });
                    }
                }
                Some(Ok(StreamChunk::Thinking(text))) => {
                    if !text.is_empty() {
                        acc_thinking.push_str(&text);
                        bridge.record(SessionEvent::Thinking { text });
                    }
                }
                Some(Ok(StreamChunk::ToolCall { index, id, name, arguments })) => {
                    flush_thinking(bridge, &mut acc_thinking);
                    bridge.record(SessionEvent::ToolCall { index, call_id: id.unwrap_or_default(), name, arguments: arguments.unwrap_or_default() });
                }
                Some(Ok(StreamChunk::Finish { index: _, finish_reason: _, content, tool_calls, usage })) => {
                    // The provider's token usage for this round is the Anchor-and-Delta
                    // anchor point; it is folded into the cumulative projection once the
                    // round finishes by `commit_usage`.
                    bridge.observe_usage(usage.as_ref());
                    // Persist the round's reasoning *before* the assistant node, so the
                    // restored rows keep thinking ahead of the reply.
                    flush_thinking(bridge, &mut acc_thinking);

                    if let Some(extra) = content {
                        // `extra` is the trailing content that was *not* streamed as
                        // deltas above. Store the full text first, then emit it live
                        // so the websocket stream matches the snapshot.
                        acc_content.push_str(&extra);
                        if !extra.is_empty() {
                            bridge.record(SessionEvent::Content { text: extra });
                        }
                    }

                    match tool_calls {
                        Some(mut calls) => {
                            // The model's arguments are repaired **before** they are stored. An
                            // agent server validates the arguments string of every assistant tool
                            // call when the transcript is sent back, so persisting a malformed one
                            // would make every later request in this session fail (llama.cpp
                            // answers 500 "Failed to parse tool call arguments as JSON"). Storing
                            // valid JSON keeps the conversation usable.
                            //
                            // The outcomes go to `execute`, which also **tells the model** what it
                            // got wrong: a repaired call runs and its result carries a notice, and
                            // a call that could not be repaired is refused with an explanation
                            // instead of running. Repairing silently would leave the model writing
                            // the same broken JSON on the next call.
                            let outcomes = harness_client::normalize_tool_calls(&mut calls);
                            let malformed = outcomes.iter().filter(|outcome| outcome.is_malformed()).count();
                            if malformed > 0 {
                                harness_log::warn(
                                    "harness-core",
                                    format!(
                                        "the model emitted {malformed} tool call(s) whose arguments were not valid JSON; repaired or refused them and told the model"
                                    ),
                                );
                            }
                            harness_log::info(
                                "harness-core",
                                format!("agent requested {} tool call(s)", calls.len()),
                            );
                            // Record the assistant turn that requested the calls.
                            bridge.append_message(Message::assistant_tool_calls(calls.clone()));
                            let _ = hub.persist(id);
                            bridge.record(SessionEvent::ToolCalls { calls: tool_calls_info(&calls) });

                            // Execute the tools and fold each result into the
                            // surface (the durable log + visible rows). A stop that
                            // lands while they run aborts whatever is still running —
                            // killing the command — and ends the turn here, rather than
                            // waiting out a tool that may never return.
                            let (results, stopped) = execute(client, &calls, &outcomes, caller, abort_rx).await;
                            // The file tools that succeeded touched their paths: hand
                            // them to the context engine so the next step reconciles the
                            // workspace instructions of the directories they crossed.
                            for path in touched_file_paths(&calls, &results) {
                                bridge.note_touched_file(path);
                            }
                            for (call_id, content) in results {
                                // Presentation metadata the tool recorded while it ran (the applied
                                // diff of an edit, say). It rides with the result to the browser and
                                // is persisted with it; the model-facing content is untouched.
                                let meta = client.take_tool_meta(&call_id);
                                bridge.append_tool_result_with_meta(call_id.clone(), content.clone(), meta);
                            }
                            // Fold this round's usage into the cumulative projection
                            // and persist it, so a restart replays the same totals.
                            bridge.commit_usage();
                            let _ = hub.persist(id);
                            if stopped {
                                harness_log::info("harness-core", "turn stopped by user request (during tool execution)");
                                // Same visible outcome as a stop during streaming: the
                                // browser's Stop control goes back to Send.
                                bridge.record(SessionEvent::Stopped);
                                return RoundOutcome::Stopped;
                            }
                            return RoundOutcome::More; // loop again with the results
                        }
                        None => {
                            if !acc_content.is_empty() {
                                bridge.append_message(Message::assistant(Some(acc_content.clone())));
                            }
                            // Fold this round's usage into the cumulative projection,
                            // then persist the assistant message *and* its usage
                            // together, so a restart replays both.
                            bridge.commit_usage();
                            let _ = hub.persist(id);
                            // Turn-stopping re-read: steering that arrived while this final request
                            // was being answered still gets a round — the reply above is already in
                            // the transcript, so the steered message follows it.
                            if claim_steering_into_transcript(bridge) {
                                let _ = hub.persist(id);
                                // Another *round* of this turn, not another chunk of this stream.
                                return RoundOutcome::More;
                            }
                            bridge.record(SessionEvent::TurnComplete);
                            return RoundOutcome::Done;
                        }
                    }
                }
                Some(Err(err)) if err.is_retryable() => {
                    // The answer stopped mid-flight: the provider sent headers and part of the
                    // body, then the connection died (reqwest's `error decoding response body`).
                    // That is not an answer, so the round is opened again by `drive_loop` — and
                    // the partial attempt is *discarded*, not reported: its live rows go with the
                    // `ProviderRetry{discard_partial}` the caller records, and its thinking is not
                    // persisted, so the retried answer is the only one on screen.
                    return RoundOutcome::Retry(err);
                }
                Some(Err(err)) => {
                    flush_thinking(bridge, &mut acc_thinking);
                    harness_log::error("harness-core", format!("stream error: {err}"));
                    bridge.record(SessionEvent::Error { message: err.to_string() });
                    return RoundOutcome::Error;
                }
            },
            // A stop was requested for this turn.
            _ = abort_rx.recv() => {
                harness_log::info("harness-core", "turn stopped by user request");
                // The partial thinking/content so far is already recorded as a row, so
                // it counts as complete — persist the thinking phase too. Dropping
                // `stream` here cancels the agent request, and the turn is marked
                // stopped.
                flush_thinking(bridge, &mut acc_thinking);
                bridge.record(SessionEvent::Stopped);
                return RoundOutcome::Stopped;
            }
        }
    }
}

/// Execute a batch of tool calls, surfacing structural errors as synthetic
/// per-call results so the loop can continue past a failed tool. The results are
/// folded into the visible rows and durable log by the caller
/// (`SessionBridge::append_tool_result`).
///
/// `outcomes` is index-aligned with `calls` (from `harness_client::normalize_tool_calls`): it is
/// what tells [`OpenAiClient::execute_tool_calls_until_stopped_with_feedback`] which calls the
/// model got wrong, so a repaired call's result carries a notice and an unrepairable call is
/// refused with an explanation instead of running.
///
/// The returned flag says the user **stopped** the turn while the tools ran: whatever they
/// produced is still returned (a question released by the stop yields `ASK_ABORTED`), but
/// the caller finishes the turn as *stopped* instead of looping into another round — and a
/// tool that was still running was aborted, killing the command it had started.
async fn execute(
    client: &OpenAiClient,
    calls: &[ToolCall],
    outcomes: &[harness_client::ArgumentsOutcome],
    caller: &CallerContext,
    abort_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) -> (Vec<(String, String)>, bool) {
    match client.execute_tool_calls_until_stopped_with_feedback(calls, outcomes, caller, abort_rx).await {
        Ok(outcome) => outcome,
        Err(err) => {
            harness_log::error("harness-core", format!("tool batch failed: {err}"));
            let results = calls
                .iter()
                .map(|call| (call.id.clone(), format!("tool error: {err}")))
                .collect();
            (results, false)
        }
    }
}

/// The `file_path`s of the **successful** `read`/`write`/`edit` calls in a tool
/// batch. A failed call touched nothing, so only its error-free siblings count.
///
/// The paths are the raw tool arguments (absolute or workspace-relative); the
/// context engine resolves a relative one against the session's working directory.
fn touched_file_paths(calls: &[ToolCall], results: &[(String, String)]) -> Vec<String> {
    let failed = |content: &str| content.starts_with("Error running tool ") || content.starts_with("tool error:");
    calls
        .iter()
        .filter(|call| matches!(call.function.name.as_str(), "read" | "write" | "edit"))
        .filter(|call| {
            results
                .iter()
                .find(|(id, _)| *id == call.id)
                .map(|(_, content)| !failed(content))
                .unwrap_or(false)
        })
        .filter_map(|call| {
            let args = serde_json::from_str::<serde_json::Value>(&call.function.arguments).ok()?;
            // The tool schemas name a file `file_path`; a call that used the family's alias
            // instead still touched the file, so it counts here too.
            ["file_path", "path"].iter().find_map(|key| args.get(*key)?.as_str().map(str::to_string))
        })
        .collect()
}

/// Build the per-call tool-call info for a streamed round, tagging each with its
/// index so the frontend renders the calls in order.
fn tool_calls_info(calls: &[ToolCall]) -> Vec<ToolCallInfo> {
    calls
        .iter()
        .enumerate()
        .map(|(i, call)| {
            let mut info = ToolCallInfo::from(call);
            info.index = i;
            info
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_config::{Config, ConfigArgs};
    use harness_tools::{Tool, ToolHandler};

    // --- instruction touch extraction (workspace `AGENTS.md`) ----------------

    fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
        use harness_client::api::FunctionCall;
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: arguments.into() },
        }
    }

    #[test]
    fn a_sessions_declared_vision_follows_its_own_route() {
        // The capability question is asked about the exact route the turn runs on — the session's
        // provider *and* model — because `models-settings.yml` is keyed by both. A session with no
        // route cannot run at all, so it is gated off rather than measured against some other
        // provider's same-named model.
        let dir = std::env::temp_dir().join(format!("harness-vision-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        db.upsert_provider(harness_database::Provider {
            id: "local".into(),
            name: "Local".into(),
            base_url: "http://127.0.0.1:1234/v1".into(),
            api_key: None,
        })
        .unwrap();
        db.upsert_model_setting(harness_database::ModelSetting {
            provider: "local".into(),
            id: "local-multimodal".into(),
            context_length: Some(81000),
            vision: Some(true),
        })
        .unwrap();
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = hub.register_live(harness_database::Session {
            id: "vision-config".into(),
            workspace: "ws".into(),
            name: "vision-config".into(),
            model: Some("local-multimodal".into()),
            provider: Some("local".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        });

        // The window and the capability are the *same* question asked of the same route, so they
        // cannot disagree about which model a turn runs on.
        assert_eq!(
            hub.resolved_context_window(Some("local"), Some("local-multimodal")),
            81000,
            "the route's saved window"
        );
        assert!(session_accepts_images(&hub, &session), "the route declares vision");

        // A route with no declaration and no marker: the same policy says no.
        hub.get_bridge(&session).unwrap().set_model(Some("some-text-only-route".into()));
        assert!(!session_accepts_images(&hub, &session));
        // …and a route the operator declared capable is honoured.
        hub.upsert_model_setting(harness_database::ModelSetting {
            provider: "local".into(),
            id: "some-text-only-route".into(),
            context_length: None,
            vision: Some(true),
        })
        .unwrap();
        assert!(session_accepts_images(&hub, &session));

        // Half a route is no route: the question is refused rather than guessed.
        hub.get_bridge(&session).unwrap().set_provider(None);
        assert!(!session_accepts_images(&hub, &session));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_summarization_prompt_describes_an_image_instead_of_shipping_it() {
        // The other place a transcript message is serialized is the summarization prompt, which is
        // built by the compaction engine — no request builder, so a file reference there would reach
        // the wire un-inlined and be dropped. The checkpoint still has to record that the span
        // contained an image.
        let message = Message::user("describe the image!").with_images(vec![harness_client::api::ImagePart::file(
            "/db/attachments/s1/abc123.png",
            "image/png",
            1080,
            397,
            244_499,
        )]);
        let described = summarizer_message(&message);
        assert!(described.images.is_empty(), "no image bytes go to a text summarizer");
        let text = described.content.unwrap();
        assert!(text.starts_with("describe the image!"), "{text}");
        assert!(text.contains("[image attached: abc123.png (image/png, 1080×397)]"), "{text}");

        // A message with no image is passed through unchanged, and an inlined (data URL) part is
        // described without leaking the payload.
        let plain = Message::user("just text");
        assert_eq!(summarizer_message(&plain), plain);
        let inlined = Message::user("look").with_images(vec![harness_client::api::ImagePart::data_url("data:image/png;base64,AAAA")]);
        let described = summarizer_message(&inlined);
        assert_eq!(described.content.as_deref(), Some("look\n\n[image attached]"));
        let only = summarizer_message(&Message::user("").with_images(vec![harness_client::api::ImagePart::data_url("data:image/png;base64,AA")]));
        assert_eq!(only.content.as_deref(), Some("[image attached]"));
    }

    #[test]
    fn an_attached_image_is_inlined_for_a_vision_route_and_explained_for_a_blind_one() {
        // The request builder decides the two things that happen to an attachment: it becomes the
        // `data:` URL the provider expects, or — when the route cannot see — it is replaced by a
        // sentence the model can act on ("I cannot see the image") instead of vanishing silently.
        let dir = std::env::temp_dir().join(format!("harness-vision-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, [0x89, b'P', b'N', b'G']).unwrap();

        let attached = Message::user("what is in this?").with_images(vec![harness_client::api::ImagePart::file(&path, "image/png", 4, 4, 4)]);

        let wired = prepare_outgoing(attached.clone(), true);
        assert_eq!(wired.images.len(), 1);
        assert_eq!(wired.images[0].url(), Some("data:image/png;base64,iVBORw=="));
        assert_eq!(wired.content.as_deref(), Some("what is in this?"));

        let blind = prepare_outgoing(attached, false);
        assert!(blind.images.is_empty(), "no image bytes go to a route that cannot read them");
        let text = blind.content.unwrap();
        assert!(text.starts_with("what is in this?"), "{text}");
        assert!(text.contains("1 attached image omitted"), "{text}");
        assert!(text.contains("does not declare vision"), "{text}");

        // Several images are counted, and an image-only message still says something.
        let two = Message::user("").with_images(vec![
            harness_client::api::ImagePart::file(&path, "image/png", 4, 4, 4),
            harness_client::api::ImagePart::file(&path, "image/png", 4, 4, 4),
        ]);
        let blind = prepare_outgoing(two, false);
        assert!(blind.content.unwrap().contains("2 attached images omitted"));

        // A message with no images is passed through untouched, whatever the route can do.
        let plain = Message::user("just text");
        assert_eq!(prepare_outgoing(plain.clone(), false), plain);
        assert_eq!(prepare_outgoing(plain.clone(), true), plain);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touched_file_paths_reads_only_successful_file_tool_calls() {
        let calls = vec![
            tool_call("c1", "read", r#"{"file_path":"src/main.rs"}"#),
            tool_call("c2", "write", r#"{"file_path":"packages/server/AGENTS.md","content":"x"}"#),
            // A call that named the path with the family's alias touched the same file.
            tool_call("c4", "read", r#"{"path":"src/alias.rs"}"#),
            tool_call("c3", "edit", r#"{"file_path":"missing.rs"}"#),
            tool_call("c5", "bash", r#"{"command":"ls"}"#),
            // …but a file tool whose arguments carry no path at all is not a touch.
            tool_call("c6", "read", r#"{"file":"note.rs"}"#),
        ];
        let results = vec![
            ("c1".to_string(), "1\tfn main() {}".to_string()),
            ("c2".to_string(), "Wrote 1 byte to packages/server/AGENTS.md".to_string()),
            // A failed edit touched nothing.
            ("c3".to_string(), "Error running tool 'edit': FS_NOT_OBSERVED".to_string()),
            ("c4".to_string(), "1\tfn main() {}".to_string()),
            ("c5".to_string(), "src".to_string()),
            ("c6".to_string(), "x".to_string()),
        ];
        assert_eq!(
            touched_file_paths(&calls, &results),
            vec!["src/main.rs".to_string(), "packages/server/AGENTS.md".to_string(), "src/alias.rs".to_string()],
        );

        // A batch that failed wholesale (`tool error: …`) yields nothing.
        let wholesale = vec![("c1".to_string(), "tool error: transport".to_string())];
        assert!(touched_file_paths(&calls[..1], &wholesale).is_empty());
        // No results at all (or no paths) is never a panic.
        assert!(touched_file_paths(&calls, &[]).is_empty());
    }

    // --- vision capability policy (spec §3.4) -------------------------------

    #[test]
    fn vision_model_declares_capability_for_known_multimodal_routes() {
        assert!(vision_model("gpt-4o"), "gpt-4o is vision-capable");
        assert!(vision_model("GPT-4O-MINI"), "matching is case-insensitive");
        assert!(vision_model("gemini-1.5-pro"), "gemini route is vision-capable");
        assert!(vision_model("claude-3.5-sonnet"), "claude-3.5 route is vision-capable");
    }

    #[test]
    fn vision_model_denies_unknown_and_absent_routes() {
        assert!(!vision_model("gpt-3.5-turbo"), "a text-only route is not vision-capable");
        assert!(!vision_model(""), "an empty model name declares nothing");
    }

    // --- per-model context window resolution ---------------------------------

    #[test]
    fn effective_context_window_prefers_force_then_the_routes_saved_setting() {
        let dir = std::env::temp_dir().join(format!("harness-core-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        db.upsert_model_setting(harness_database::ModelSetting {
            provider: "local".into(),
            id: "local".into(),
            context_length: Some(4096),
            vision: None,
        })
        .unwrap();
        let hub = SessionHub::new(db, SessionEngine::default_factory()).with_forced_context_window(None);

        let config = test_config();
        // A saved `models-settings.yml` entry supplies the window for its exact route...
        assert_eq!(effective_context_window(&config, &hub, Some("local"), Some("local")), 4096);
        // ...and the *same* model id on another provider does not inherit it: provider + model is
        // the key, because two providers may serve a model with the same id.
        assert_eq!(
            hub.resolved_context_window(Some("other"), Some("local")),
            harness_httpd::DEFAULT_CONTEXT_WINDOW
        );
        // An unknown model falls back to the built-in default...
        assert_eq!(
            effective_context_window(&config, &hub, Some("local"), Some("unknown")),
            harness_httpd::DEFAULT_CONTEXT_WINDOW
        );
        // ...and so does half a route: with no provider and model there is nothing to look up.
        // The turn is refused elsewhere; the window is simply the default.
        assert_eq!(hub.resolved_context_window(None, None), harness_httpd::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(hub.resolved_context_window(Some("local"), None), harness_httpd::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(hub.resolved_context_window(None, Some("local")), harness_httpd::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            hub.resolved_context_window(Some("  "), Some("  ")),
            harness_httpd::DEFAULT_CONTEXT_WINDOW,
            "blank halves are no halves"
        );

        // `--force-ctx-size` overrides everything, including a saved entry.
        let forced = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory())
            .with_forced_context_window(Some(1234));
        assert_eq!(forced.resolved_context_window(Some("local"), Some("local")), 1234);
        assert_eq!(forced.resolved_context_window(Some("local"), Some("unknown")), 1234);
        assert_eq!(forced.resolved_context_window(None, None), 1234);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ConfigArgs` with every field unset, for tests that only override one value.
    fn args_for_test() -> ConfigArgs {
        let (tls_cert, tls_key) = test_tls_pair();
        ConfigArgs {
            ip: None,
            port: None,
            docker_port: None,
            container_uid_range: None,
            no_buildkit: None,
            no_buildkit_pull_through: None,
            tls_cert: Some(tls_cert.to_string_lossy().into_owned()),
            tls_key: Some(tls_key.to_string_lossy().into_owned()),
            gpu_classes: None,
            qemu_dir: None,
            vm_accel: None,
            vm_shutdown: None,
            vm_subnet: None,
            vm_subnet6: None,
            vm_isolation: None,
            force_ctx_size: None,
            allow_parallel_in_progress: None,
            no_background_jobs: None,
            max_consecutive_wakes: None,
            instructions_max_bytes: None,
            no_fetch: None,
            fetch_timeout_ms: None,
            fetch_max_output_chars: None,
            fetch_max_response_bytes: None,
            fetch_max_body_chars: None,
            fetch_max_redirects: None,
            fetch_user_agent: None,
            database_dir: None,
            system_prompt: None,
            log_level: None,
            config_path: format!("temp/core-test-{}.yml", std::process::id()),
        }
    }

    #[test]
    fn the_system_prompt_joins_the_fixed_tool_and_workspace_parts() {
        let workspace = std::path::Path::new("/home/me/ws");
        let composed = compose_system_prompt(
            "Be terse.",
            false,
            Some("Use the provided harness tool calls as described;\n- `read`: use it."),
            Some("<system-reminder>\n<available_skills>\n- `deploy`: Ship it.\n</available_skills>\n</system-reminder>"),
            Some(workspace),
            Some("Today is September 13, 2026 (system local time)."),
        );
        let parts: Vec<&str> = composed.split("\n\n").collect();
        assert_eq!(parts.len(), 5, "{composed}");
        assert_eq!(parts[0], "Be terse.");
        assert!(parts[1].contains("- `read`: use it."));
        assert!(parts[2].contains("<available_skills>"), "the catalog rides in the prompt: {composed}");
        assert!(parts[3].contains("/home/me/ws"), "the workspace line names the directory: {composed}");
        assert_eq!(parts[4], "Today is September 13, 2026 (system local time).", "the date is last: {composed}");
        // The date is appended, never woven in: every part above it is byte-identical to what
        // the prompt carried before there was a date line at all.
        let without_date = compose_system_prompt(
            "Be terse.",
            false,
            Some("Use the provided harness tool calls as described;\n- `read`: use it."),
            Some("<system-reminder>\n<available_skills>\n- `deploy`: Ship it.\n</available_skills>\n</system-reminder>"),
            Some(workspace),
            None,
        );
        assert_eq!(composed.strip_suffix(&format!("\n\n{}", parts[4])), Some(without_date.as_str()));

        // Empty parts are skipped, so a deployment with nothing to add keeps the prompt it
        // always had (no stray blank sections from a blank custom prompt or a tool set that
        // declares no guidance).
        assert_eq!(compose_system_prompt("Be terse.", false, None, None, None, None), "Be terse.");
        assert_eq!(compose_system_prompt("  ", false, Some("  "), None, None, None), "");
        assert_eq!(
            compose_system_prompt("", false, None, None, Some(workspace), None).split("\n\n").count(),
            1,
            "only the workspace line remains",
        );
        // A workspace with no enabled skills contributes no catalog part at all.
        assert_eq!(
            compose_system_prompt("Be terse.", false, None, None, None, None),
            compose_system_prompt("Be terse.", false, None, Some(""), None, None),
        );
        // A date with no other part still composes, and a blank date line adds nothing at all.
        assert_eq!(compose_system_prompt("", false, None, None, None, Some("Today is X.")), "Today is X.");
        assert_eq!(compose_system_prompt("Be terse.", false, None, None, None, Some("  ")), "Be terse.");

        // **A full-access workspace is told what it is.** The mode notice rides straight after the
        // operator's own prompt — before the tool lines it changes the meaning of — and it is not
        // something an empty custom prompt can switch off.
        let dangerous = compose_system_prompt(
            "Be terse.",
            true,
            Some("- `read`: use it."),
            None,
            Some(workspace),
            Some("Today is September 13, 2026 (system local time)."),
        );
        let parts: Vec<&str> = dangerous.split("\n\n").collect();
        assert_eq!(parts.len(), 5, "{dangerous}");
        assert_eq!(parts[0], "Be terse.");
        assert!(parts[1].starts_with("FULL ACCESS"), "the mode is named first: {dangerous}");
        assert!(parts[1].contains("runs as the operator"), "{dangerous}");
        assert!(parts[1].contains("not refused") && parts[1].contains("not stopped"), "what is no longer fenced: {dangerous}");
        assert!(parts[1].contains("never delete or overwrite anything you have not read"), "the caution asked for: {dangerous}");
        assert!(parts[2].contains("- `read`: use it."), "{dangerous}");
        // …and the notice survives an operator who cleared their own prompt.
        let bare = compose_system_prompt("", true, None, None, None, None);
        assert_eq!(bare, FULL_ACCESS_NOTICE, "the notice is not a preference: {bare}");
    }

    #[test]
    fn registered_tools_contribute_their_guidance_to_the_prompt() {
        // The wiring, end to end: the tools the app registers declare how they should be
        // used, and the client exposes that as one section for the request.
        let mut core = HarnessCore::create(
            || Ok(test_config()),
            noop_httpd,
            decider_factory(&[]),
        )
        .expect("core");
        core.add_filesystem_tools().expect("filesystem tools");
        core.add_bash_tools().expect("bash tools");

        let section = core.tool_system_prompt().expect("the tools declare guidance");
        assert!(section.contains("instead of `cat`"), "read prefers itself over cat: {section}");
        assert!(section.contains("instead of `echo >`"), "write prefers itself over echo: {section}");
        assert!(section.contains("shell only for what the other tools cannot do"), "bash is scoped: {section}");
        assert!(section.contains("- `glob`:"), "every declaring tool is listed: {section}");
    }

    /// A config resolved from a path that cannot exist, so tests get pure
    /// defaults regardless of any on-disk config file.
    fn test_config() -> Config {
        Config::from_args(args_for_test()).expect("valid configuration")
    }

    /// The certificate pair every test core is built with.
    ///
    /// The server is TLS-only, so `HarnessCore::create` refuses a configuration whose pair does not
    /// load. One pair is generated for the whole test process (into `temp/`, never `/tmp`) and shared:
    /// the tests read it and never rotate it.
    fn test_tls_pair() -> (std::path::PathBuf, std::path::PathBuf) {
        static PAIR: std::sync::OnceLock<(std::path::PathBuf, std::path::PathBuf)> = std::sync::OnceLock::new();
        PAIR.get_or_init(|| {
            let dir = std::path::PathBuf::from("temp").join("harness-core-tls");
            let generated =
                harness_tls::generate(&dir, &[], harness_tls::DEFAULT_LEAF_DAYS, true).expect("a test pair");
            (generated.cert, generated.key)
        })
        .clone()
    }

    fn noop_httpd(_config: Config, _hub: SessionHub) -> HttpdTask {
        Box::pin(async { Ok(()) as Result<(), Box<dyn std::error::Error + Send + Sync>> })
    }

    /// Declare the scripted agent as provider `test` in the hub's own database and return the pool
    /// the turn resolves through, over the `registry` the test's client shares — so a tool
    /// registered on that client is the tool the turn's provider client sees, exactly as one shared
    /// registry works in production.
    fn attach_provider(
        hub: &SessionHub,
        addr: impl std::fmt::Display,
        registry: &Arc<Mutex<ToolRegistry>>,
    ) -> Arc<harness_httpd::ProviderPool> {
        let db = hub.database();
        db.upsert_provider(harness_database::Provider {
            id: "test".into(),
            name: "Test".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: None,
        })
        .expect("the test provider is declared");
        Arc::new(harness_httpd::ProviderPool::new(db, Arc::clone(registry)))
    }

    /// A scripted [`GoalDecider`] for the goal-orchestration tests. Each call returns
    /// the next payload in order and defaults to `continue` once exhausted, so a test
    /// can drive a goal through `continue`→`continue`→`complete` and assert the
    /// orchestration drove the matching turns and then stopped.
    struct ScriptedDecider {
        payloads: std::sync::Mutex<std::collections::VecDeque<String>>,
    }

    impl ScriptedDecider {
        fn new(payloads: Vec<String>) -> Self {
            ScriptedDecider { payloads: std::sync::Mutex::new(payloads.into_iter().collect()) }
        }
    }

    impl GoalDecider for ScriptedDecider {
        fn complete_decision(&self, _goal: &GoalSnapshot, _summary: &str, _latest: &str) -> Result<String, DriverError> {
            let mut queue = self.payloads.lock().expect("payload mutex");
            // Accept a bare verdict token (e.g. `continue`) or a full decision JSON object;
            // `parse_decision` requires JSON, so wrap a bare token into `{"decision":...}`.
            let payload = queue.pop_front().unwrap_or_else(|| "continue".to_string());
            Ok(if payload.starts_with('{') {
                payload
            } else {
                format!(r#"{{"decision":"{}"}}"#, payload)
            })
        }
    }

    /// A monitor that is entirely unavailable: every call fails. Used to prove a
    /// goal's first round runs **without** waiting on (or being stopped by) the
    /// objective monitor.
    struct FailingDecider;

    impl GoalDecider for FailingDecider {
        fn complete_decision(&self, _goal: &GoalSnapshot, _summary: &str, _latest: &str) -> Result<String, DriverError> {
            Err(DriverError::Decider("monitor unavailable in test".to_string()))
        }
    }

    /// Build a goal-decider factory for `HarnessCore::create` that returns `payloads`
    /// in order (defaulting to `continue`), as the app's real factory would.
    /// A goal-decider **factory** of the shape `HarnessCore::create` takes: it ignores the client
    /// and model and returns the same scripted decider every turn.
    fn decider_factory(
        payloads: &[&str],
    ) -> Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync> {
        let owned: Vec<String> = payloads.iter().map(|p| p.to_string()).collect();
        Arc::new(move |_client: &Arc<OpenAiClient>, _model: &str| {
            Arc::new(ScriptedDecider::new(owned.clone())) as Arc<dyn GoalDecider + Send + Sync>
        })
    }

    /// Build a shared scripted decider to hand to `drive_session` directly (bypassing
    /// `HarnessCore::create`).
    fn arc_decider(payloads: &[&str]) -> Arc<dyn GoalDecider + Send + Sync> {
        Arc::new(ScriptedDecider::new(payloads.iter().map(|p| p.to_string()).collect()))
    }

    /// Create an **Active + armed** goal — the shape the agent's own goals start in.
    /// A goal added by a user starts Paused, so the tests that drive one resume it here.
    fn active_goal(bridge: &SessionBridge, objective: &str, max_goal_rounds: u64) -> harness_goals::GoalSnapshot {
        let snap = bridge.create_goal(objective, max_goal_rounds);
        bridge
            .goals_system()
            .set_goal(harness_goals::GoalCommand::Resume { goal_id: snap.goal_id.clone(), revision: snap.revision })
            .expect("resume the freshly added goal");
        snap
    }

    fn echo_tool() -> Tool {
        let handler: ToolHandler = std::sync::Arc::new(move |_ctx, args| Box::pin(async move { Ok::<_, harness_tools::ToolError>(args.to_string()) }));
        Tool::builder("echo", None, serde_json::json!({ "type": "object" })).handler(handler)
    }

    #[test]
    fn create_builds_and_add_tools_registers() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_tools(vec![echo_tool()]).expect("register echo");
        assert!(core.tool_names().contains(&"echo".to_string()));
        // A duplicate is rejected.
        assert!(core.add_tools(vec![echo_tool()]).is_err());
    }

    /// The whole offer-list of a full-access workspace, in one test
    /// (`specs/full-access-specs.md` §2.6, §2.7, §8): every surface that exists because of the sandbox
    /// is gone — the screen, the machines (catalog included), the containers and the store — while the
    /// tools that were never sandboxed stay, and a sandboxed workspace of the same shape still has all
    /// of them (the pair, so a filter that withdrew them for everybody cannot pass).
    /// The wiring, end to end through the tool the deployment registers: a workspace record with
    /// `full_access: enabled` reaches the `bash` tool's runtime as "spawn this directly", with **no
    /// workspace network wired at all** — the half the offer-list test beside it cannot see, and the
    /// one a forgotten `.with_full_access(...)` in `add_bash_tools` would break silently
    /// (`specs/full-access-specs.md` §2.1, §2.2, §2.10).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_runtime_add_bash_tools_wires_runs_a_full_access_workspaces_commands_unwrapped() {
        let dir = std::path::PathBuf::from("temp").join(format!("harness-full-access-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        // The **same** directory the core's hub owns: a workspace record on disk is what its resolvers
        // read per call, so the record has to be written where the deployment looks for it.
        let db = Database::new(&dir).expect("db");
        let root = dir.join("ws");
        let workspace = db
            .create_workspace_with_root("danger", &root.to_string_lossy(), true)
            .expect("workspace");
        db.configure_workspace(
            &workspace.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("enabled"),
        )
        .expect("full access on");
        let session = db.create_session(&workspace.id, "chat").expect("session");

        let mut core = core_with_database(&dir);
        core.add_bash_tools_with_background(false).expect("the shell tools register");
        // `unregister` hands the tool over by value (a `Tool` is not `Clone`: its handler is shared and
        // its state is not), so the registry lock is not held across the command.
        let bash = core
            .registry
            .lock()
            .expect("tool registry")
            .unregister(harness_bash_tools::BASH_TOOL_NAME)
            .expect("the bash tool");
        let caller = CallerContext::human_session(&session.id).with_workspace_root(Some(root.clone()));
        let out = bash
            .spawn(
                "call-1".to_string(),
                serde_json::json!({ "command": "readlink /proc/self/ns/pid", "description": "where am I" }),
                caller,
            )
            .await
            .expect("the command runs with no workspace network wired");
        let ours = std::fs::read_link("/proc/self/ns/pid").expect("our own pid namespace");
        assert_eq!(
            out.trim(),
            ours.to_string_lossy(),
            "the workspace's mode reached the runtime: the command is in this process's PID namespace"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_access_workspace_is_offered_none_of_the_sandboxs_surfaces() {
        let dir = std::env::temp_dir().join(format!("harness-full-access-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        let sandboxed = db.create_workspace("sandboxed", "/sandboxed").expect("workspace");
        let danger = db.create_workspace("danger", "/danger").expect("workspace");
        // Everything on for both, so the only difference between them is the mode.
        for id in [&sandboxed.id, &danger.id] {
            db.configure_workspace(id, None, Some(true), None, Some(true), Some(true), Some(true), None, Some(true), None, None)
                .expect("every switch on");
        }
        db.configure_workspace(&danger.id, None, None, None, None, None, None, None, None, None, Some("enabled"))
            .expect("full access on");

        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_bash_tools_with_background(true).expect("the shell, screen and job tools register");
        core.add_filesystem_tools().expect("the file tools register");
        core.add_vm_tools().expect("the machine tools register");
        core.add_container_tools().expect("the container tools register");
        core.add_goal_tools().expect("the goal tools register");
        core.add_skill_tools().expect("the skill tools register");
        core.add_webfetch_tools(webfetch_limits(&test_config())).expect("the web tools register");
        let registry = Arc::clone(&core.registry);

        let names = |workspace: &str| -> Vec<String> {
            let schemas = session_tool_schemas(&registry, &db, workspace);
            serde_json::from_str::<Vec<serde_json::Value>>(&schemas)
                .expect("the schemas are json")
                .into_iter()
                .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        let with = names(&sandboxed.id);
        let without = names(&danger.id);

        // The four families the sandbox owns are not offered, whatever the stored switches say — the
        // machine catalog included, because a list that exists to build a machine has nothing to build.
        for family in [
            harness_display_tools::SCREEN_TOOL_NAMES,
            harness_qemu::VM_TOOL_NAMES,
            &harness_docker_tools::TOOL_NAMES,
            &harness_docker_tools::IMAGE_TOOL_NAMES,
        ] {
            for tool in family {
                assert!(with.iter().any(|name| name == tool), "'{tool}' is offered to the sandboxed workspace: {with:?}");
                assert!(!without.iter().any(|name| name == tool), "'{tool}' must not be offered with full access: {without:?}");
            }
        }
        // …and the tools that were never sandboxed are all still there.
        for tool in [
            harness_bash_tools::BASH_TOOL_NAME,
            harness_bash_tools::PERSISTENT_BASH_TOOL_NAME,
            "read",
            "write",
            "edit",
        ] {
            assert!(without.iter().any(|name| name == tool), "'{tool}' stays: {without:?}");
        }
        assert!(
            without.iter().any(|name| name.contains("web")),
            "the web tools never belonged to the sandbox: {without:?}"
        );
        // …and the difference is **exactly** those families: no other tool is withdrawn with them, which
        // is the half a "filter everything" bug would fail.
        let lost: Vec<&String> = with.iter().filter(|name| !without.contains(name)).collect();
        let expected = harness_display_tools::SCREEN_TOOL_NAMES.len()
            + harness_qemu::VM_TOOL_NAMES.len()
            + harness_docker_tools::TOOL_NAMES.len()
            + harness_docker_tools::IMAGE_TOOL_NAMES.len();
        assert_eq!(lost.len(), expected, "the difference is exactly the sandbox's families: {lost:?}");

        // **The prose half follows the same decision.** A prompt line naming a tool the request does
        // not carry is an instruction to call something that is not there — so the section is built
        // for the tools the session is *offered*, and every family the mode withdrew is gone from it.
        let guidance = |offered: &[String]| -> String {
            registry
                .lock()
                .expect("tool registry")
                .system_prompt_section_where(|name| offered.iter().any(|offered| offered == name))
                .expect("the tools declare guidance")
        };
        let sandboxed_guidance = guidance(&with);
        let danger_guidance = guidance(&without);
        for family in [
            harness_display_tools::SCREEN_TOOL_NAMES,
            harness_qemu::VM_TOOL_NAMES,
            &harness_docker_tools::TOOL_NAMES,
            &harness_docker_tools::IMAGE_TOOL_NAMES,
        ] {
            for tool in family {
                assert!(
                    sandboxed_guidance.contains(&format!("- `{tool}`:")),
                    "'{tool}' is described to the sandboxed workspace: {sandboxed_guidance}"
                );
                assert!(
                    !danger_guidance.contains(&format!("- `{tool}`:")),
                    "'{tool}' must not be described with full access: {danger_guidance}"
                );
            }
        }
        for tool in ["read", "write", "edit", harness_bash_tools::BASH_TOOL_NAME] {
            assert!(
                danger_guidance.contains(&format!("- `{tool}`:")),
                "'{tool}' keeps its line: {danger_guidance}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_without_a_desktop_is_not_offered_the_screen_tools() {
        // The switch reaches the model's own tool list: a workspace with the desktop off is offered
        // no screen tools at all, and everything else is untouched.
        let dir = std::env::temp_dir().join(format!("harness-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        let plain = db.create_workspace("plain", "/plain").expect("workspace"); // off by default
        let desk = db.create_workspace("desk", "/desk").expect("workspace");
        db.configure_workspace(&desk.id, None, Some(true), None, None, None, None, None, None, None, None).expect("the switch turns on");

        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_bash_tools_with_background(true).expect("the tools register");
        let registry = Arc::clone(&core.registry);

        let names = |workspace: &str| -> Vec<String> {
            let schemas = session_tool_schemas(&registry, &db, workspace);
            serde_json::from_str::<Vec<serde_json::Value>>(&schemas)
                .expect("the schemas are json")
                .into_iter()
                .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        let without = names(&plain.id);
        let with = names(&desk.id);
        for tool in harness_display_tools::SCREEN_TOOL_NAMES {
            assert!(!without.iter().any(|name| name == tool), "{tool} is not offered without a desktop: {without:?}");
            assert!(with.iter().any(|name| name == tool), "{tool} is offered with one: {with:?}");
        }
        // The rest of the list is the same list: only the screen tools are governed by the switch.
        let only_screen_tools: Vec<&String> =
            with.iter().filter(|name| !without.contains(name)).collect();
        assert_eq!(
            only_screen_tools.len(),
            harness_display_tools::SCREEN_TOOL_NAMES.len(),
            "the difference is exactly the screen tools: {only_screen_tools:?}"
        );
        assert!(without.iter().any(|name| name == harness_bash_tools::BASH_TOOL_NAME), "bash is still there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_without_the_vm_switch_is_not_offered_the_machine_tools() {
        // The fourth switch, with the same rule as the desktop's: a workspace that has not turned
        // machines on is offered none of the `vm_*` tools, and a workspace that has is offered all of
        // them (`specs/qemu-vms-specs.md` §7).
        let dir = std::env::temp_dir().join(format!("harness-vm-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        let plain = db.create_workspace("plain", "/plain").expect("workspace"); // off by default
        let machines = db.create_workspace("machines", "/machines").expect("workspace");
        db.configure_workspace(&machines.id, None, None, None, None, Some(true), None, None, None, None, None).expect("the vm switch turns on");

        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_vm_tools().expect("the machine tools register");
        let registry = Arc::clone(&core.registry);

        let names = |workspace: &str| -> Vec<String> {
            let schemas = session_tool_schemas(&registry, &db, workspace);
            serde_json::from_str::<Vec<serde_json::Value>>(&schemas)
                .expect("the schemas are json")
                .into_iter()
                .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        let without = names(&plain.id);
        let with = names(&machines.id);
        for tool in harness_qemu::VM_TOOL_NAMES {
            assert!(!without.iter().any(|name| name == tool), "{tool} is not offered without the switch: {without:?}");
            assert!(with.iter().any(|name| name == tool), "{tool} is offered with it: {with:?}");
        }
        // Only the machine tools differ: the screen tools are there in both, because the workspace's
        // desktop switch is a different attribute.
        let only_machine_tools: Vec<&String> = with.iter().filter(|name| !without.contains(name)).collect();
        assert_eq!(
            only_machine_tools.len(),
            harness_qemu::VM_TOOL_NAMES.len(),
            "the difference is exactly the machine tools: {only_machine_tools:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_without_the_container_switch_is_not_offered_the_container_tools() {
        // The container switch reaches the model's own tool list exactly as the machines' does
        // (`specs/feature-sandboxed-containers.md` §8.4): a workspace that has not turned containers
        // on is offered none of the nine, and a workspace that has is offered all of them.
        let dir = std::env::temp_dir().join(format!("harness-container-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        let plain = db.create_workspace("plain", "/plain").expect("workspace"); // off by default
        let boxes = db.create_workspace("boxes", "/boxes").expect("workspace");
        db.configure_workspace(&boxes.id, None, None, None, None, None, Some(true), None, None, None, None)
            .expect("the container switch turns on");

        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_container_tools().expect("the container tools register");
        let registry = Arc::clone(&core.registry);

        let names = |workspace: &str| -> Vec<String> {
            let schemas = session_tool_schemas(&registry, &db, workspace);
            serde_json::from_str::<Vec<serde_json::Value>>(&schemas)
                .expect("the schemas are json")
                .into_iter()
                .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        let without = names(&plain.id);
        let with = names(&boxes.id);
        for tool in harness_docker_tools::TOOL_NAMES {
            assert!(!without.iter().any(|name| name == tool), "{tool} is not offered without the switch: {without:?}");
            assert!(with.iter().any(|name| name == tool), "{tool} is offered with it: {with:?}");
        }
        // The store-facing tools belong to the **second** switch: a container workspace that is not an
        // image administrator still sees none of them (§7.4).
        for tool in harness_docker_tools::IMAGE_TOOL_NAMES {
            assert!(!without.iter().any(|name| name == tool), "{tool} is not offered without containers: {without:?}");
            assert!(!with.iter().any(|name| name == tool), "{tool} is not offered without image administration: {with:?}");
        }
        let only_container_tools: Vec<&String> = with.iter().filter(|name| !without.contains(name)).collect();
        assert_eq!(
            only_container_tools.len(),
            harness_docker_tools::TOOL_NAMES.len(),
            "the difference is exactly the nine container tools: {only_container_tools:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_image_administrator_is_offered_the_store_tools() {
        // The two container grants are independent (§7.4): both workspaces here may run containers,
        // and only the one the operator marked as an image administrator is offered the four
        // store-facing tools. Running an image and changing what every workspace may run are different
        // powers, so the second switch is what moves the tools, and nothing else does.
        let dir = std::env::temp_dir().join(format!("harness-image-admin-schemas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::new(&dir).expect("db");
        let runner = db.create_workspace("runner", "/runner").expect("workspace");
        let keeper = db.create_workspace("keeper", "/keeper").expect("workspace");
        for id in [&runner.id, &keeper.id] {
            db.configure_workspace(id, None, None, None, None, None, Some(true), None, None, None, None)
                .expect("both may run containers");
        }
        db.configure_workspace(&keeper.id, None, None, None, None, None, None, None, Some(true), None, None)
            .expect("the image-administrator switch turns on");

        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_container_tools().expect("the container tools register");
        let registry = Arc::clone(&core.registry);

        let names = |workspace: &str| -> Vec<String> {
            let schemas = session_tool_schemas(&registry, &db, workspace);
            serde_json::from_str::<Vec<serde_json::Value>>(&schemas)
                .expect("the schemas are json")
                .into_iter()
                .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        let ordinary = names(&runner.id);
        let admin = names(&keeper.id);
        for tool in harness_docker_tools::TOOL_NAMES {
            assert!(ordinary.iter().any(|name| name == tool), "{tool} is offered to an ordinary container workspace: {ordinary:?}");
        }
        for tool in harness_docker_tools::IMAGE_TOOL_NAMES {
            assert!(
                !ordinary.iter().any(|name| name == tool),
                "{tool} is not offered to an ordinary container workspace: {ordinary:?}"
            );
            assert!(admin.iter().any(|name| name == tool), "{tool} is offered to an image administrator: {admin:?}");
        }
        // And the difference is exactly those four: an administrator is not offered a *different*
        // nine, it is offered the same nine and the store on top.
        let only_store_tools: Vec<&String> = admin.iter().filter(|name| !ordinary.contains(name)).collect();
        assert_eq!(
            only_store_tools.len(),
            harness_docker_tools::IMAGE_TOOL_NAMES.len(),
            "the difference is exactly the four store-facing tools: {only_store_tools:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_container_admin_endpoint_mints_a_client_pair_and_prints_the_context_line() {
        // What `--docker-port` gives an operator (`specs/feature-sandboxed-containers.md` §6.1): a
        // client pair signed by the deployment's own CA, and the line that points a `docker` context at
        // the port. The pair is a file on disk the operator may already be using, so a second call keeps
        // it rather than rotating it.
        let dir = std::path::PathBuf::from("temp").join(format!("harness-admin-endpoint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let (cert, key) = test_tls_pair();
        let config = Config::from_args(ConfigArgs {
            ip: Some("127.0.0.1".to_string()),
            docker_port: Some(2376),
            tls_cert: Some(cert.to_string_lossy().into_owned()),
            tls_key: Some(key.to_string_lossy().into_owned()),
            database_dir: Some(dir.to_string_lossy().into_owned()),
            config_path: dir.join("config.yml").to_string_lossy().into_owned(),
            ..args_for_test()
        })
        .expect("valid");

        let endpoint = container_admin_endpoint(&config, 2376).expect("the client pair is minted");
        assert_eq!(endpoint.port, 2376);
        assert_eq!(endpoint.host, "127.0.0.1");
        assert!(std::path::Path::new(&endpoint.cert).is_file(), "the certificate is written");
        assert!(std::path::Path::new(&endpoint.key).is_file(), "and its key");
        assert!(
            endpoint.cert.contains("docker-admin"),
            "the pair lands in the admin directory, not beside the server's: {}",
            endpoint.cert
        );
        assert!(
            !std::path::Path::new(&endpoint.cert).with_file_name("ca-key.pem").exists(),
            "the CA's private key is never copied to where the client pair lives"
        );
        assert!(
            endpoint.context_command.contains("host=tcp://127.0.0.1:2376"),
            "the line names the real address: {}",
            endpoint.context_command
        );
        assert!(
            endpoint.context_command.contains(&endpoint.cert) && endpoint.context_command.contains(&endpoint.ca),
            "and the real paths: {}",
            endpoint.context_command
        );

        // Minted once: the second call keeps the pair the operator may already have in a context.
        let first = std::fs::read_to_string(&endpoint.cert).expect("the certificate");
        let again = container_admin_endpoint(&config, 2376).expect("kept");
        assert_eq!(std::fs::read_to_string(&again.cert).expect("the certificate"), first, "an existing pair is kept");
        assert_eq!(again.cert, endpoint.cert);

        // A deployment bound to every interface is named by an address a client can actually connect
        // to: `0.0.0.0` is what it listens on, never what an operator types.
        let every = Config::from_args(ConfigArgs {
            ip: Some("0.0.0.0".to_string()),
            docker_port: Some(2376),
            tls_cert: Some(cert.to_string_lossy().into_owned()),
            tls_key: Some(key.to_string_lossy().into_owned()),
            database_dir: Some(dir.to_string_lossy().into_owned()),
            config_path: dir.join("config.yml").to_string_lossy().into_owned(),
            ..args_for_test()
        })
        .expect("valid");
        let endpoint = container_admin_endpoint(&every, 2376).expect("minted");
        assert_eq!(endpoint.host, "localhost");
        assert!(endpoint.context_command.contains("host=tcp://localhost:2376"), "{}", endpoint.context_command);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_goal_tools_registers_the_three_goal_tools() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        // The three goal tools register without colliding with the filesystem tool.
        core.add_tools(vec![echo_tool()]).expect("register echo");
        core.add_goal_tools().expect("register goal tools");
        for expected in [
            harness_goals::CREATE_GOAL_TOOL_NAME,
            harness_goals::GET_GOAL_TOOL_NAME,
            harness_goals::UPDATE_GOAL_TOOL_NAME,
        ] {
            assert!(
                core.tool_names().contains(&expected.to_string()),
                "goal tool {expected} not registered: {:?}",
                core.tool_names(),
            );
        }
        // Registering twice still detects the duplicate.
        assert!(core.add_goal_tools().is_err());
    }

    #[test]
    fn add_todo_tools_registers_the_todo_write_tool() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_todo_tools(false).expect("register todo tools");
        assert!(
            core.tool_names().contains(&harness_todo_tools::TODO_WRITE_TOOL_NAME.to_string()),
            "todo tool not registered: {:?}",
            core.tool_names(),
        );
        // Registering twice still detects the duplicate.
        assert!(core.add_todo_tools(false).is_err());
    }

    #[test]
    fn add_user_question_tools_registers_the_ask_tool() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_user_question_tools().expect("register user-question tools");
        assert!(
            core.tool_names().contains(&harness_user_question::ASK_USER_QUESTION_TOOL_NAME.to_string()),
            "ask tool not registered: {:?}",
            core.tool_names(),
        );
        // Registering twice still detects the duplicate.
        assert!(core.add_user_question_tools().is_err());
    }

    #[test]
    fn add_skill_tools_registers_the_loader_and_the_proposer() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_skill_tools().expect("register skill tools");
        let names = core.tool_names();
        // Both halves of the capability: reading a skill, and proposing one. Neither is
        // useful without the other — a loader with no proposer never grows a library, and a
        // proposer with no loader stages proposals nothing can use.
        assert!(names.contains(&"skill".to_string()), "loader not registered: {names:?}");
        assert!(names.contains(&"skill_suggest".to_string()), "proposer not registered: {names:?}");
        // Registering twice still detects the duplicate.
        assert!(core.add_skill_tools().is_err());
    }

    /// A scratch database directory for the MCP startup tests (never the deployment's own:
    /// these tests write `mcp-servers.yml`).
    fn mcp_scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-core-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A core over a database directory of our own.
    fn core_with_database(dir: &std::path::Path) -> HarnessCore {
        let mut args = args_for_test();
        args.database_dir = Some(dir.to_string_lossy().to_string());
        let config = Config::from_args(args).expect("valid configuration");
        HarnessCore::create(move || Ok(config), noop_httpd, decider_factory(&[])).expect("core")
    }

    /// Write a declaration the way an operator's file would look (YAML, hand-editable).
    fn declare(dir: &std::path::Path, text: &str) {
        std::fs::write(dir.join("mcp-servers.yml"), text).expect("write");
    }

    #[tokio::test]
    async fn add_mcp_tools_with_no_declarations_registers_nothing() {
        let dir = mcp_scratch("empty");
        let mut core = core_with_database(&dir);
        core.add_mcp_tools().await.expect("nothing declared is nothing to do");
        assert!(core.tool_names().is_empty(), "{:?}", core.tool_names());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_mcp_tools_refuses_an_ambiguous_configuration() {
        let dir = mcp_scratch("ambiguous");
        // Two servers sharing a namespace would make every bridged name ambiguous, so the
        // harness refuses to start rather than routing a call to the wrong server (spec §4.3).
        declare(
            &dir,
            "servers:\n  - id: one\n    serverName: shared\n    transport: stdio\n    command: 'true'\n  - id: two\n    serverName: shared\n    transport: stdio\n    command: 'true'\n",
        );
        let mut core = core_with_database(&dir);
        let err = core.add_mcp_tools().await.unwrap_err();
        assert!(err.contains("duplicate serverName 'shared'"), "{err}");
        assert!(err.contains("ambiguous"), "{err}");
        assert!(core.tool_names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_server_that_declares_fail_on_startup_error_refuses_startup() {
        let dir = mcp_scratch("required-server");
        // A command that cannot exist: the failure is deterministic and needs no network.
        declare(
            &dir,
            "servers:\n  - id: required\n    serverName: required\n    transport: stdio\n    command: /nonexistent/mcp-server\n    failOnStartupError: true\n",
        );
        let mut core = core_with_database(&dir);
        let err = core.add_mcp_tools().await.unwrap_err();
        assert!(err.contains("MCP startup failed"), "{err}");
        assert!(err.contains("required"), "{err}");
        assert!(core.tool_names().is_empty());

        // The same server without the flag is optional: the harness starts, the server is
        // reported as failed in the MCP tab, and no tool is registered.
        declare(
            &dir,
            "servers:\n  - id: required\n    serverName: required\n    transport: stdio\n    command: /nonexistent/mcp-server\n",
        );
        let mut core = core_with_database(&dir);
        core.add_mcp_tools().await.expect("an optional server may be down");
        assert!(core.tool_names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_webfetch_tools_registers_the_fetch_tool() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        assert!(
            !core.tool_names().contains(&harness_webfetch_tools::WEB_FETCH_TOOL_NAME.to_string()),
            "a deployment has to ask for the fetch tool",
        );
        core.add_webfetch_tools(webfetch_limits(&test_config())).expect("register web_fetch");
        assert!(
            core.tool_names().contains(&harness_webfetch_tools::WEB_FETCH_TOOL_NAME.to_string()),
            "web_fetch not registered: {:?}",
            core.tool_names(),
        );
    }

    #[test]
    fn the_documented_fetch_defaults_are_one_table() {
        // `harness-config` owns the numbers (it cannot depend on a capability crate that depends
        // on `harness-client`, which depends on `harness-config`), and the capability owns the
        // limits; this is the assertion that keeps the two tables from drifting apart.
        let defaults = harness_webfetch_tools::FetchLimits::default();
        assert_eq!(harness_config::DEFAULT_FETCH_TIMEOUT_MS, defaults.timeout.as_millis() as u64);
        assert_eq!(harness_config::DEFAULT_FETCH_MAX_OUTPUT_CHARS, defaults.max_output_chars);
        assert_eq!(harness_config::DEFAULT_FETCH_MAX_RESPONSE_BYTES, defaults.max_response_bytes);
        assert_eq!(harness_config::DEFAULT_FETCH_MAX_BODY_CHARS, defaults.max_body_chars);
        assert_eq!(harness_config::DEFAULT_FETCH_MAX_REDIRECTS, defaults.max_redirects);
        assert_eq!(harness_config::DEFAULT_FETCH_USER_AGENT, defaults.user_agent);
        // The two bounds that are not deployment tunables keep the capability's values.
        let configured = webfetch_limits(&test_config());
        assert_eq!(configured.max_url_chars, defaults.max_url_chars);
        assert_eq!(configured.max_nesting_depth, defaults.max_nesting_depth);
    }

    #[test]
    fn add_bash_tools_registers_the_bash_tool() {
        let mut core = HarnessCore::create(|| Ok(test_config()), noop_httpd, decider_factory(&[])).expect("core");
        core.add_bash_tools().expect("register bash tool");
        assert!(
            core.tool_names().contains(&harness_bash_tools::BASH_TOOL_NAME.to_string()),
            "bash tool not registered: {:?}",
            core.tool_names(),
        );
        // The persistent shell tool is registered alongside the one-shot tool (unix).
        #[cfg(unix)]
        assert!(
            core.tool_names().contains(&harness_bash_tools::PERSISTENT_BASH_TOOL_NAME.to_string()),
            "persistent bash tool not registered: {:?}",
            core.tool_names(),
        );
        // The background-job companions come with the family (spec §2.2–§2.4).
        for tool in [
            harness_jobs::JOB_OUTPUT_TOOL_NAME,
            harness_jobs::JOB_LIST_TOOL_NAME,
            harness_jobs::JOB_KILL_TOOL_NAME,
        ] {
            assert!(
                core.tool_names().contains(&tool.to_string()),
                "{tool} not registered: {:?}",
                core.tool_names(),
            );
        }
        // Registering twice still detects the duplicate.
        assert!(core.add_bash_tools().is_err());
    }

    #[test]
    fn background_jobs_can_be_switched_off_by_the_deployment() {
        // The config's off switch reaches the runtime: `bash` stays registered (and the
        // job companions too), so only the behaviour changes — `run_in_background` then
        // fails with BACKGROUND_DISABLED.
        let mut core = HarnessCore::create(
            || Ok(Config::from_args(ConfigArgs { no_background_jobs: Some(true), ..args_for_test() }).expect("valid")),
            noop_httpd,
            decider_factory(&[]),
        )
        .expect("core");
        core.add_bash_tools().expect("register the shell family");
        assert!(core.tool_names().contains(&harness_bash_tools::BASH_TOOL_NAME.to_string()));
        assert!(core.tool_names().contains(&harness_jobs::JOB_LIST_TOOL_NAME.to_string()));
    }

    #[test]
    fn create_reports_config_errors() {
        let core = HarnessCore::create(
            || Err("bad config".to_string()),
            noop_httpd,
            decider_factory(&[]),
        );
        // `HarnessCore` holds a `FnOnce` factory, which is not `Debug`, so match on
        // the error rather than unwrapping it.
        assert!(matches!(core, Err(ref e) if e == "bad config"));
    }

    // --- Step-loop integration tests --------------------------------------
    //
    // Drive the real `drive_session` step loop against a scripted fake agent and a
    // real [`SessionEngine`], and assert the seven-step lifecycle landed in the
    // event log: `TurnStart` -> the user's `StepStart` -> the assistant tool call
    // + tool result -> a second `StepStart` -> the final content -> `TurnEnd`.

    use axum::{extract::State, http::StatusCode, response::{IntoResponse, Response}, routing::post, Json, Router};

    /// One scripted request/response pair. Matching on request shape means an
    /// orchestrator regression (wrong order) surfaces as a loud HTTP 500 rather
    /// than a silent hang. Each response is emitted as ordered SSE frames
    /// (`data: {...}`) — a tool-call delta followed by its finish, or a content
    /// delta followed by its finish — the shape the streamed
    /// (`stream_with_model`) client path parses (it reads `delta`, not a full
    /// `message`).
    #[derive(Clone)]
    struct ScriptedStep {
        match_last_role: Option<String>,
        // When set, the request must contain *some* message with this role
        // anywhere in its transcript (e.g. a tool result) — the temporal anchor
        // injected at each step boundary becomes the last user message, so a
        // last-role match alone would no longer distinguish the steps.
        contains_role: Option<String>,
        // When set, the request must contain this text somewhere. Used to prove an
        // injected background-job notice really reached the model.
        contains_text: Option<String>,
        frames: Vec<serde_json::Value>,
    }

    #[derive(Clone)]
    struct ScriptedAgent {
        steps: std::sync::Arc<std::sync::Mutex<Vec<ScriptedStep>>>,
        cursor: std::sync::Arc<std::sync::Mutex<usize>>,
        /// A one-shot HTTP refusal served before the first scripted step. Scripts a provider that
        /// rejects a request (e.g. a context-overflow 400) once.
        refusal: std::sync::Arc<std::sync::Mutex<Option<(u16, serde_json::Value)>>>,
        /// How many requests the agent has answered, so a test can prove a retry happened.
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// A one-shot callback run just before the next response is served — how a test makes
        /// something happen **while a request is in flight** (steering a message into the inbox).
        on_serve: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>>,
        /// Answer the **next** request with a body that stops mid-answer: one SSE frame, then the
        /// connection dies. This is the operator's `http error: error decoding response body`, and
        /// the script is *not* consumed, so the retry is served the real answer.
        truncate_next: std::sync::Arc<std::sync::Mutex<bool>>,
    }

    impl ScriptedAgent {
        fn new(steps: Vec<ScriptedStep>) -> Self {
            ScriptedAgent {
                steps: std::sync::Arc::new(std::sync::Mutex::new(steps)),
                cursor: std::sync::Arc::new(std::sync::Mutex::new(0usize)),
                refusal: std::sync::Arc::new(std::sync::Mutex::new(None)),
                requests: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                on_serve: std::sync::Arc::new(std::sync::Mutex::new(None)),
                truncate_next: std::sync::Arc::new(std::sync::Mutex::new(false)),
            }
        }

        /// Run `hook` once, just before the next scripted response is served.
        fn on_next_request(self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
            *self.on_serve.lock().expect("hook mutex") = Some(hook);
            self
        }

        /// Answer the **first** request with `status`/`body` instead of the script, then serve the
        /// steps normally. The drive loop's overflow recovery is what a refusal like this exercises.
        fn with_refusal(self, status: u16, body: serde_json::Value) -> Self {
            *self.refusal.lock().expect("refusal mutex") = Some((status, body));
            self
        }

        /// Answer the **first** request with an answer that stops mid-body: one content frame, then
        /// the connection dies. The script survives, so the retried request gets it.
        fn with_truncated_answer(self) -> Self {
            *self.truncate_next.lock().expect("truncate mutex") = true;
            self
        }

        /// A handle to the request counter (kept across `spawn`, which consumes the agent).
        fn counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
            self.requests.clone()
        }

        fn matches(step: &ScriptedStep, body: &serde_json::Value) -> bool {
            let empty: Vec<serde_json::Value> = Vec::new();
            let messages = body.get("messages").and_then(|m| m.as_array()).unwrap_or(&empty);
            if let Some(expected) = &step.match_last_role {
                let last = messages.last().and_then(|m| m.get("role")).and_then(|r| r.as_str());
                if last != Some(expected.as_str()) {
                    return false;
                }
            }
            if let Some(role) = &step.contains_role {
                let has = messages.iter().any(|m| m.get("role").and_then(|r| r.as_str()) == Some(role.as_str()));
                if !has {
                    return false;
                }
            }
            if let Some(text) = &step.contains_text {
                let raw = body.to_string();
                if !raw.contains(text.as_str()) {
                    return false;
                }
            }
            true
        }

        fn body(step: &ScriptedStep) -> String {
            let mut out = String::new();
            for frame in &step.frames {
                out.push_str("data: ");
                out.push_str(&frame.to_string());
                out.push('\n');
            }
            out.push_str("data: [DONE]\n");
            out
        }

        async fn handle(State(state): State<Self>, body: String) -> Response {
            state.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some((status, body)) = state.refusal.lock().expect("refusal mutex").take() {
                let status = axum::http::StatusCode::from_u16(status).expect("a valid status");
                return (status, Json(body)).into_response();
            }
            if let Some(hook) = state.on_serve.lock().expect("hook mutex").take() {
                hook();
            }
            if std::mem::take(&mut *state.truncate_next.lock().expect("truncate mutex")) {
                // An answer that stops mid-body: one SSE frame, a moment to read it, then the
                // connection dies. The script is *not* consumed, so the retried request is served
                // the real step.
                let frame = serde_json::json!({ "choices": [ { "delta": { "content": "half an answer" } } ] });
                let head = futures::stream::once(async move {
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(format!("data: {frame}\n\n")))
                });
                let tail = futures::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    Err(std::io::Error::new(std::io::ErrorKind::Other, "the provider dropped the connection mid-answer"))
                });
                return (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    axum::body::Body::from_stream(futures::StreamExt::chain(head, tail)),
                )
                    .into_response();
            }
            let cursor = *state.cursor.lock().expect("cursor mutex");
            let steps = state.steps.lock().expect("steps mutex");
            if cursor >= steps.len() {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "agent out of scripted responses" }))).into_response();
            }
            if !ScriptedAgent::matches(&steps[cursor], &serde_json::from_str(&body).unwrap_or_default()) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "scripted step did not match the request" }))).into_response();
            }
            *state.cursor.lock().expect("cursor mutex") += 1;
            (StatusCode::OK, [("content-type", "text/event-stream")], Self::body(&steps[cursor])).into_response()
        }

        /// Bind an ephemeral loopback listener and serve the script on it.
        async fn spawn(self) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            self.serve(listener);
            addr
        }

        /// [`ScriptedAgent::spawn`] on an address the test chose: how a test makes the **first**
        /// attempt fail at the transport (nothing is listening yet) and the next one work — the
        /// harness is pointed at the address before the provider is up.
        async fn spawn_at(self, addr: std::net::SocketAddr) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind(addr).await.expect("bind the chosen address");
            self.serve(listener);
            addr
        }

        /// Serve the script on an already-bound listener.
        fn serve(self, listener: tokio::net::TcpListener) {
            tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, Router::new().route("/v1/chat/completions", post(Self::handle)).with_state(self)).await {
                    eprintln!("fake agent server error: {e}");
                }
            });
        }
    }

    /// A tool-call delta followed by its finish: the streamed client reads the
    /// `delta.tool_calls`, accumulates them, and reports the finished calls.
    fn tool_calls_frames(call_id: &str, tool_name: &str, arguments: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({
                "choices": [ { "delta": { "tool_calls": [ { "index": 0, "id": call_id, "type": "function",
                    "function": { "name": tool_name, "arguments": arguments } } ] } } ] }),
            serde_json::json!({ "choices": [ { "index": 0, "finish_reason": "tool_calls" } ] }),
        ]
    }

    /// Register the session-scoped goal tools on a directly-built test client, so a
    /// scripted agent can close a goal the way the real one does: by calling
    /// `update_goal` (the objective monitor only *asks* it to verify).
    fn register_goal_tools(client: &OpenAiClient, hub: &SessionHub) {
        let hub = hub.clone();
        let resolver: harness_goals::GoalSystemResolver =
            Arc::new(move |sid: &str| hub.get_bridge(sid).map(|bridge| bridge.goals_system()));
        for tool in harness_goals::goal_tools(resolver) {
            client.register(tool).expect("register goal tool");
        }
    }

    /// The frames of an agent closing a goal with the `update_goal` tool.
    fn complete_goal_frames(goal_id: &str) -> Vec<serde_json::Value> {
        tool_calls_frames(
            "call_goal",
            harness_goals::UPDATE_GOAL_TOOL_NAME,
            &format!(r#"{{"goal_id":"{goal_id}","action":"complete"}}"#),
        )
    }

    /// Register the session-scoped user-question tool on a directly-built test client,
    /// so a scripted agent can pause a turn to ask the user (the real asker seam).
    fn register_user_question_tool(client: &OpenAiClient, hub: &SessionHub) {
        let hub = hub.clone();
        let resolver: harness_user_question::UserQuestionAskerResolver = Arc::new(move |sid: &str| {
            hub.get_bridge(sid).map(|bridge| Arc::new(bridge) as Arc<dyn harness_user_question::UserQuestionAsker>)
        });
        for tool in harness_user_question::user_question_tools(resolver) {
            client.register(tool).expect("register user-question tool");
        }
    }

    /// The frames of an agent asking the user one single-choice question.
    fn ask_frames(id: &str) -> Vec<serde_json::Value> {
        let arguments = format!(
            r#"{{"questions":[{{"id":"{id}","question":"Proceed?","options":[{{"label":"Yes"}},{{"label":"No"}}]}}]}}"#
        );
        tool_calls_frames("call_ask", harness_user_question::ASK_USER_QUESTION_TOOL_NAME, &arguments)
    }

    /// A **manual** compaction pass (`TurnRequest::Compact`) compresses a context the automatic
    /// threshold would leave alone.
    ///
    /// The operator's *Compress context* is exactly this: one forced pass, now, on an idle session —
    /// and after it the session is idle still, because the request asked for a compaction and not for
    /// work. The automatic pass is the *unforced* half of the same function, and it must still do
    /// nothing while the context is under the threshold: both directions are asserted here.
    #[tokio::test]
    async fn a_manual_compaction_pass_compacts_below_the_threshold_and_drives_no_turn() {
        use harness_client::api::FunctionCall;

        let dir = std::env::temp_dir().join(format!("harness-core-manual-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = harness_database::Database::new(&dir).expect("db");
        let ws = db.create_workspace("proj", "/proj").expect("workspace");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = hub.create_session(&ws.id, "chat").expect("session");
        let bridge = hub.get_bridge(&session.id).expect("bridge");
        // A window whose retain budget is small enough that a modest conversation still has a head to
        // summarize, while the pressure threshold (0.8 of the window) is **not** reached: that is the
        // state only a forced pass compacts.
        bridge.set_context_window(1000);
        for i in 0..4 {
            bridge.append_user(format!("question {i} {}", "padding ".repeat(20)));
            bridge.append_assistant(
                None,
                Some(vec![harness_client::api::ToolCall {
                    id: format!("call_{i}"),
                    kind: "function".into(),
                    function: FunctionCall { name: "f".into(), arguments: "{}".into() },
                }]),
            );
            bridge.append_tool_result(format!("call_{i}"), "result ".repeat(30));
        }
        // The pass summarizes through the **session's own client** (one model call, streamed), so the
        // test gives it a scripted provider that answers with a checkpoint.
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames("a compact checkpoint of the head"),
        }]);
        let addr = agent.spawn().await;
        let pool = attach_provider(&hub, &addr, &registry);
        let client = pool.client_for("test").expect("client");
        // The abort channel a manual pass is raced against (the same one a turn uses): nothing sends
        // on it here, so the summary runs to completion.
        let (_stop_tx, mut abort_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        // Unforced (what the turn loop asks under pressure): nothing to do, no checkpoint — which is
        // also the proof that this fixture sits **under** the automatic threshold.
        assert!(matches!(
            compact_context(&client, &bridge, "test-model", false, &mut abort_rx).await,
            CompactionRun::NothingToDo
        ));
        assert!(
            !bridge.events().iter().any(|event| matches!(event, harness_surface::Event::CompactionSummary { .. })),
            "an unforced pass under the threshold commits nothing"
        );

        // Forced (the operator's own request): the checkpoint lands, and nothing was driven.
        assert!(matches!(
            compact_context(&client, &bridge, "test-model", true, &mut abort_rx).await,
            CompactionRun::Compacted
        ));
        assert!(
            bridge.events().iter().any(|event| matches!(event, harness_surface::Event::CompactionSummary { .. })),
            "the manual pass committed the checkpoint: {:?}",
            bridge.events().iter().map(|event| format!("{event:?}").split(' ').next().unwrap_or("").to_string()).collect::<Vec<_>>()
        );
        assert!(!bridge.sending(), "the pass drove no turn");
        // …and the summary is now the tail of what the model is sent, i.e. the context really shrank.
        assert!(
            bridge.messages().iter().any(|message| message.content.as_deref().unwrap_or("").contains("<compacted-summary>")),
            "the checkpoint is part of the transcript"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A manual pass that summarizes into something **no smaller** than what it replaces compresses
    /// nothing, and says so.
    ///
    /// This is the failure the operator hit: the pass ran, the model answered, the commit refused
    /// the summary for being no smaller than the range — and the harness still reported that a
    /// checkpoint had been committed, so *Compress context* looked like it had worked. The outcome
    /// now carries the refusal, which the drive task turns into a row the operator can read.
    #[tokio::test]
    async fn a_manual_pass_whose_summary_does_not_shrink_reports_a_refusal() {
        let dir = std::env::temp_dir().join(format!("harness-core-manual-refusal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = harness_database::Database::new(&dir).expect("db");
        let ws = db.create_workspace("proj", "/proj").expect("workspace");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = hub.create_session(&ws.id, "chat").expect("session");
        let bridge = hub.get_bridge(&session.id).expect("bridge");
        bridge.set_context_window(1000);
        for i in 0..4 {
            bridge.append_user(format!("question {i} {}", "padding ".repeat(20)));
            bridge.append_tool_result(format!("call_{i}"), "result ".repeat(30));
        }
        // The summarizer answers with something *larger* than the head it was given — a real
        // outcome: a model that echoes or expands instead of condensing.
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames(&"expanded ".repeat(4_000)),
        }]);
        let addr = agent.spawn().await;
        let pool = attach_provider(&hub, &addr, &registry);
        let client = pool.client_for("test").expect("client");
        let (_stop_tx, mut abort_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let run = compact_context(&client, &bridge, "test-model", true, &mut abort_rx).await;
        let reason = run.refusal().unwrap_or("").to_string();
        assert!(run.refusal().is_some(), "the pass compressed nothing, so it must say so");
        assert!(reason.contains("not smaller"), "the reason names why: {reason}");
        assert!(!run.committed(), "nothing was committed");
        assert!(
            !bridge.events().iter().any(|event| matches!(event, harness_surface::Event::CompactionSummary { .. })),
            "a refused summary shadows nothing"
        );
        assert!(!bridge.sending(), "the pass drove no turn");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live session plus one Active goal, ready for an autonomous drive.
    fn goal_session(tag: &str, objective: &str) -> (SessionHub, SessionBridge, String, harness_goals::GoalSnapshot) {
        let db_dir = std::env::temp_dir().join(format!("harness-core-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        // The workspace has to exist for the session to persist (a stop writes the paused goal
        // to the session file).
        let _ = db.create_workspace("ws", "/tmp/ws");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: tag.to_string(),
            workspace: "ws".into(),
            name: tag.to_string(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let goal = active_goal(&bridge, objective, 5);
        bridge.persist_goals();
        (hub, bridge, id, goal)
    }

    /// Park the test until the goal round's question is registered (or fail).
    async fn wait_for_question(bridge: &SessionBridge) -> harness_httpd::PendingQuestionView {
        for _ in 0..400 {
            if let Some(pending) = bridge.pending_question() {
                return pending;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the goal round never asked the user");
    }

    /// The last tool result content recorded on the session's log.
    fn last_tool_result(events: &[harness_surface::Event]) -> Option<String> {
        events.iter().rev().find_map(|event| match event {
            harness_surface::Event::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
    }

    /// The recorded tool result for one call id.
    fn tool_result_for(events: &[harness_surface::Event], call_id: &str) -> Option<String> {
        events.iter().find_map(|event| match event {
            harness_surface::Event::ToolResult { tool_call_id, content, .. } if tool_call_id == call_id => {
                Some(content.clone())
            }
            _ => None,
        })
    }

    fn content_frames(text: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({ "choices": [ { "delta": { "content": text } } ] }),
            serde_json::json!({ "choices": [ { "index": 0, "finish_reason": "stop" } ] }),
        ]
    }

    fn count_kind(events: &[harness_surface::Event], kind: &str) -> usize {
        events
            .iter()
            .filter(|e| {
                let observed = match e {
                    harness_surface::Event::TurnStart { .. } => "TurnStart",
                    harness_surface::Event::StepStart { .. } => "StepStart",
                    harness_surface::Event::ToolResult { .. } => "ToolResult",
                    harness_surface::Event::TurnEnd { .. } => "TurnEnd",
                    harness_surface::Event::UserMessage { .. } => "UserMessage",
                    harness_surface::Event::AssistantMessage { .. } => "AssistantMessage",
                    _ => "other",
                };
                observed == kind
            })
            .count()
    }

    /// Drive one tool-calling turn through the real step loop and assert the
    /// seven-step lifecycle landed in the event log (turn/step boundaries, the
    /// assistant tool call, its result, and a completed `TurnEnd`).
    #[tokio::test]
    async fn turn_runs_the_seven_step_lifecycle() {
        let args = serde_json::to_string(&serde_json::json!({ "path": "x" })).expect("serialize arguments");
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-1", "echo", &args) },
            ScriptedStep { match_last_role: None, contains_role: Some("tool".to_string()), contains_text: None, frames: content_frames("Read the file.") },
        ]);
        let addr = agent.spawn().await;

        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        client.register(echo_tool()).expect("register echo tool");

        let db_dir = std::env::temp_dir().join(format!("harness-core-step-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let session = harness_database::Session {
            id: "step-test".into(),
            workspace: "ws".into(),
            name: "Step Test".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        drive_session(&hub, &pool, &test_config(), &id, "Read the file.".to_string(), Vec::new(), decider_factory(&[])).await;

        let events = bridge.events();
        assert_eq!(count_kind(&events, "TurnStart"), 1, "exactly one TurnStart");
        assert_eq!(count_kind(&events, "StepStart"), 2, "one StepStart per streamed step");
        // The user's message plus the temporal anchor injected at the second step.
        assert_eq!(count_kind(&events, "UserMessage"), 2, "the user's message + the temporal anchor");
        assert_eq!(count_kind(&events, "ToolResult"), 1, "the executed tool's result");
        assert_eq!(count_kind(&events, "TurnEnd"), 1, "exactly one TurnEnd");
        assert!(
            events.iter().any(|e| matches!(e, harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Completed, .. })),
            "the turn completed"
        );

        // The derived transcript is the full conversation, in order: the user's
        // message, the assistant's tool request, the tool result, the temporal
        // anchor injected at the start of step 2 (after step 1's result), and the
        // final reply.
        let msgs = bridge.snapshot().messages;
        assert_eq!(msgs.len(), 5, "user + assistant(tool_calls) + tool_result + temporal anchor + assistant(content)");
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content.as_deref(), Some("Read the file."), "the user's message is first");
        assert_eq!(msgs[1].role, "assistant", "the second message is the assistant tool request");
        assert!(msgs[1].tool_calls.is_some(), "the assistant message carries the tool call");
        assert_eq!(msgs[2].role, "tool", "the third message is the tool result");
        assert_eq!(msgs[3].role, "user", "the temporal anchor is a user message after step 1's result");
        assert!(msgs[3].content.as_deref().unwrap_or("").contains("Elapsed since the preceding step"), "the temporal anchor message");
        assert_eq!(msgs[4].role, "assistant", "the fifth message is the final reply");
        assert_eq!(msgs[4].content.as_deref(), Some("Read the file."));

        // Every streamed chunk was folded into a visible row.
        assert!(!bridge.snapshot().rows.is_empty(), "streamed rows were folded");
    }

    /// A provider that **cannot be reached** is retried, and the turn survives.
    ///
    /// The operator's report: `http error: error sending request for url
    /// (https://api.example.com/v1/chat/completions)` ended a turn, because the harness made exactly
    /// one attempt. A provider that is briefly down is not a failed turn — the harness waits 5 s, then
    /// 10, then 20, then a minute each time (`harness_client::retry`), and every wait is reported to the
    /// composing view. This test points the client at a port **nothing is listening on**, brings the
    /// provider up while the harness is waiting out its first interval, and asserts the turn completed
    /// and that the provider was asked exactly once (the failed attempt never reached it).
    #[tokio::test]
    async fn a_provider_that_cannot_be_reached_is_retried_until_it_answers() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = probe.local_addr().expect("the address");
        drop(probe);

        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames("Answered after the retry."),
        }]);
        let requests = agent.counter();

        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));

        let db_dir = std::env::temp_dir().join(format!("harness-core-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let session = harness_database::Session {
            id: "retry-test".into(),
            workspace: "ws".into(),
            name: "Retry Test".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        let started = std::time::Instant::now();
        let config = test_config();
        tokio::join!(
            drive_session(&hub, &pool, &config, &id, "hello".to_string(), Vec::new(), decider_factory(&[])),
            async {
                // The provider comes up while the harness is waiting out its first interval.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                agent.spawn_at(addr).await;
            },
        );
        let elapsed = started.elapsed();

        let events = bridge.events();
        assert!(
            events.iter().any(|e| matches!(
                e,
                harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Completed, .. }
            )),
            "the turn completed after the retry instead of ending blocked: {events:?}"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the provider answered exactly one request: the refused attempts never reached it"
        );
        assert!(
            elapsed >= std::time::Duration::from_secs(5),
            "the harness waited its first interval before trying again (took {elapsed:?})"
        );
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A provider whose **body stops mid-answer** used to end the turn with the operator's
    /// `http error: error decoding response body`. It is the same class as a socket that was never
    /// reached — the model never finished answering — so the round is opened again: the turn
    /// completes with the second attempt's answer, and the half-written first attempt is neither in
    /// the transcript nor on screen.
    #[tokio::test]
    async fn a_stream_that_stops_mid_answer_is_retried_instead_of_ending_the_turn() {
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames("The whole answer, on the second attempt."),
        }])
        .with_truncated_answer();
        let requests = agent.counter();
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));

        let db_dir = std::env::temp_dir().join(format!("harness-core-stream-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let session = harness_database::Session {
            id: "stream-retry-test".into(),
            workspace: "ws".into(),
            name: "Stream Retry Test".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        let started = std::time::Instant::now();
        let config = test_config();
        drive_session(&hub, &pool, &config, &id, "hello".to_string(), Vec::new(), decider_factory(&[])).await;
        let elapsed = started.elapsed();

        let events = bridge.events();
        assert!(
            events.iter().any(|e| matches!(
                e,
                harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Completed, .. }
            )),
            "the turn completed after the retry instead of ending blocked: {events:?}"
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2, "the provider was asked again");
        assert!(
            elapsed >= std::time::Duration::from_secs(5),
            "the harness waited its first interval before reopening the request (took {elapsed:?})"
        );

        // The dead attempt is nowhere: not in the durable transcript the model reads, and not in
        // the live rows the operator sees (the `ProviderRetry{discard_partial}` dropped them).
        let snapshot = bridge.snapshot();
        assert!(
            snapshot.messages.iter().any(|m| m.role == "assistant" && m.content.as_deref() == Some("The whole answer, on the second attempt.")),
            "the second attempt's answer is the reply: {:?}",
            snapshot.messages
        );
        assert!(
            !snapshot.messages.iter().any(|m| m.content.as_deref().is_some_and(|text| text.contains("half an answer"))),
            "the half-written attempt is not in the transcript: {:?}",
            snapshot.messages
        );
        assert!(
            !snapshot
                .rows
                .iter()
                .any(|view| matches!(&view.row, harness_httpd::MessageRow::Content { text, .. } if text.contains("half an answer"))),
            "nor on screen: {:?}",
            snapshot.rows
        );
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A provider that refuses a request as too large is **recoverable**: the drive loop must
    /// squeeze the context and retry the round instead of surfacing the provider's 400 as a broken
    /// turn. The budget comes from the compaction policy, so the retry is bounded.
    ///
    /// Before the fix the refusal was a generic `AgentStatus(400…)` (llama.cpp's wording did not
    /// match the overflow phrases) and nothing consumed `ContextOverflow` at all, so a full context
    /// ended the turn with an error row.
    #[tokio::test]
    async fn a_provider_overflow_is_retried_instead_of_breaking_the_turn() {
        let overflow = serde_json::json!({
            "error": {
                "code": 400,
                "message": "request (206474 tokens) exceeds the available context size (100096 tokens), try increasing it",
                "type": "exceed_context_size_error",
                "n_prompt_tokens": 206474,
                "n_ctx": 100096
            }
        });
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames("Recovered after the retry."),
        }])
        .with_refusal(400, overflow);
        let requests = agent.counter();
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));

        let db_dir = std::env::temp_dir().join(format!("harness-core-overflow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let session = harness_database::Session {
            id: "overflow-test".into(),
            workspace: "ws".into(),
            name: "Overflow Test".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        drive_session(&hub, &pool, &test_config(), &id, "continue".to_string(), Vec::new(), decider_factory(&[])).await;

        let events = bridge.events();
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the refused request is retried exactly once"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Completed, .. }
            )),
            "the turn completed after the retry instead of ending blocked: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Blocked, .. }
            )),
            "an overflow that recovered must not block the turn"
        );
        let replies: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                harness_surface::Event::AssistantMessage { content: Some(text), .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(replies.iter().any(|text| text.contains("Recovered after the retry")), "{replies:?}");
    }

    /// A steering message that arrives **while the final request is in flight** must still get a
    /// round: the turn does not close while its inbox holds steering.
    ///
    /// This is the whole "Send now" contract. Before the inbox existed, a message sent during a turn
    /// could only ever start a *new* turn after the current one finished — which is not what the
    /// operator asked for, and not what the reference implementation does.
    #[tokio::test]
    async fn steering_that_arrives_during_the_final_request_keeps_the_turn_open() {
        use harness_surface::{InboxTarget, PendingMessage, PendingSource};
        let db_dir = std::env::temp_dir().join(format!("harness-core-steer-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "steer-race".into(),
            workspace: "ws".into(),
            name: "Steer Race".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        // The agent steers into the inbox as the first request is being served — the message is in
        // flight, exactly like a "Send now" click while the model is answering.
        let steering = bridge.clone();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fired_hook = fired.clone();
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("First reply.") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("Second reply.") },
        ])
        .on_next_request(std::sync::Arc::new(move || {
            fired_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            steering.inbox_append(
                InboxTarget::NextStep,
                PendingMessage {
                    id: "steer-1".into(),
                    text: "one more thing".into(),
                    images: Vec::new(),
                    source: PendingSource::User,
                },
            );
        }));
        let requests = agent.counter();
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);

        drive_session(&hub, &pool, &test_config(), &id, "do the work".to_string(), Vec::new(), decider_factory(&[])).await;

        assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "the in-flight hook ran");
        assert_eq!(bridge.inbox().next_step.len(), 0, "the re-read claimed the steering");
        let messages = bridge.snapshot().messages;
        // The step boundary injects a temporal anchor as a user node; it is not the operator's.
        let shape: Vec<(String, String)> = messages
            .iter()
            .filter(|m| !m.content.as_deref().unwrap_or("").starts_with("Time sampled while preparing"))
            .map(|m| (m.role.clone(), m.content.clone().unwrap_or_default()))
            .collect();
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2, "the steering got a round of its own");
        assert_eq!(
            shape,
            vec![
                ("user".into(), "do the work".into()),
                ("assistant".into(), "First reply.".into()),
                ("user".into(), "one more thing".into()),
                ("assistant".into(), "Second reply.".into()),
            ],
            "the steering message follows the reply it arrived during, and is answered in the same turn"
        );
        let events = bridge.events();
        assert!(events.iter().any(|e| matches!(e, harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Completed, .. })));
        // Claimed, not pending: the inbox is empty again.
        assert!(!bridge.inbox().has_pending());
    }

    /// The durable inbox **is** the queue: a bare wake drains it one queued prompt per turn, and
    /// steering is claimed first, so it can never be overtaken.
    #[tokio::test]
    async fn the_inbox_is_drained_one_queued_prompt_per_turn_with_steering_first() {
        use harness_surface::{InboxTarget, PendingMessage, PendingSource};
        let db_dir = std::env::temp_dir().join(format!("harness-core-inbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "inbox-drain".into(),
            workspace: "ws".into(),
            name: "Inbox Drain".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let pending = |id: &str, text: &str| PendingMessage {
            id: id.into(),
            text: text.into(),
            images: Vec::new(),
            source: PendingSource::User,
        };
        bridge.inbox_append(InboxTarget::NextStep, pending("s1", "steer first"));
        bridge.inbox_append(InboxTarget::NextTurn, pending("q1", "queued one"));
        bridge.inbox_append(InboxTarget::NextTurn, pending("q2", "queued two"));

        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("ok one") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("ok two") },
        ]);
        let requests = agent.counter();
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);

        drive_inbox(&hub, &client, &test_config(), &id, arc_decider(&[])).await;

        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2, "two queued turns, one prompt each");
        assert!(!bridge.inbox().has_pending(), "the queue drained");
        let messages = bridge.snapshot().messages;
        // The step boundary injects a temporal anchor as a user node; it is not the operator's.
        let shape: Vec<(String, String)> = messages
            .iter()
            .filter(|m| !m.content.as_deref().unwrap_or("").starts_with("Time sampled while preparing"))
            .map(|m| (m.role.clone(), m.content.clone().unwrap_or_default()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("user".into(), "steer first".into()),
                ("user".into(), "queued one".into()),
                ("assistant".into(), "ok one".into()),
                ("user".into(), "queued two".into()),
                ("assistant".into(), "ok two".into()),
            ],
            "steering is claimed before the queued prompt, and the second queued prompt waits for its own turn"
        );
    }

    /// A session the operator left messages in **wakes itself** when the harness comes back.
    ///
    /// This is the other half of the reported bug. The inbox is durable, so a message handed over
    /// while the agent was in a long tool round is still there after a restart — but nothing woke
    /// the restored session's drive task, so the row sat on screen, unread, until the operator typed
    /// something else. Loading a session with pending work now queues that wake, and the ordinary
    /// drain does the rest: the message becomes a transcript node and gets its own turn.
    #[tokio::test]
    async fn a_restored_session_with_pending_messages_wakes_itself() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-restore-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        // The first process: the operator hands a message over while the agent is busy — the hub's
        // own method is what `POST /api/chat` calls, and it writes the session as it takes it.
        let (workspace_id, session_id) = {
            let db = harness_database::Database::new(&db_dir).expect("db");
            let hub = SessionHub::new(db, SessionEngine::default_factory());
            let ws = hub.create_workspace("proj", "/proj").expect("workspace");
            let session = hub.create_session(&ws.id, "chat").expect("session");
            hub.enqueue_turn(&session.id, "queued while the agent was busy".to_string(), Some("test".into()), Some("test-model".into())).expect("handed over");
            (ws.id, session.id)
        };

        // The restart: a second hub over the same directory, then the startup load.
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let mut notifications = hub.take_notifications();
        load_existing(&hub);

        let turns = notifications.try_recv().expect("the restored session is brought up live");
        assert_eq!(turns.id, session_id);
        let mut rx = turns.rx;
        assert_eq!(
            rx.try_recv().expect("the pending message wakes its own session"),
            harness_httpd::TurnRequest::Inbox
        );
        assert!(rx.try_recv().is_err(), "one wake, not a storm");

        // …and that wake is the whole fix: the drive task drains the restored message itself.
        assert_eq!(hub.list_sessions(&workspace_id).len(), 1, "the session came from the file");
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: Some("queued while the agent was busy".to_string()),
            frames: content_frames("Answered the restored message."),
        }]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);
        drive_inbox(&hub, &client, &test_config(), &turns.id, arc_decider(&[])).await;

        let bridge = hub.get_bridge(&turns.id).expect("bridge");
        assert!(
            bridge
                .snapshot()
                .messages
                .iter()
                .any(|m| m.role == "user" && m.content.as_deref() == Some("queued while the agent was busy")),
            "the restored message became a transcript node: {:?}",
            bridge.snapshot().messages
        );
        assert!(!bridge.inbox().has_pending(), "and it is no longer pending");
    }

    /// A **held** inbox is the exception: a stop keeps the queue on purpose, so coming back up must
    /// not run it — and a session with nothing pending is not woken either (no empty turns).
    #[test]
    fn a_restored_held_or_empty_inbox_starts_nothing() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-restore-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        {
            let db = harness_database::Database::new(&db_dir).expect("db");
            let hub = SessionHub::new(db, SessionEngine::default_factory());
            let ws = hub.create_workspace("proj", "/proj").expect("workspace");
            let held = hub.create_session(&ws.id, "held").expect("session");
            hub.enqueue_turn(&held.id, "held across the restart".to_string(), Some("test".into()), Some("test-model".into())).expect("handed over");
            // A stop: the hold is durable, and the message waits for the operator's next instruction.
            hub.get_bridge(&held.id).expect("bridge").hold_inbox();
            hub.persist(&held.id).expect("persisted");
            hub.create_session(&ws.id, "quiet").expect("session");
        }

        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let mut notifications = hub.take_notifications();
        load_existing(&hub);

        let mut woken = Vec::new();
        while let Ok(mut turns) = notifications.try_recv() {
            if turns.rx.try_recv().is_ok() {
                woken.push(turns.id);
            }
        }
        assert!(woken.is_empty(), "a held queue and an empty one start nothing, but woke {woken:?}");
    }

    /// Operator input **outranks a goal round**: a prompt waiting in the inbox is drained — as its
    /// own turn, in order — before the first autonomous round starts, and before every later one.
    ///
    /// This is the resumed-session report: messages queued (or pushed back by a stop) were still
    /// waiting while the goal the operator had just activated ran ahead of them.
    #[tokio::test]
    async fn pending_messages_are_drained_before_a_goal_round() {
        use harness_surface::{InboxTarget, PendingMessage, PendingSource};
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "goal-pending".into(),
            workspace: "ws".into(),
            name: "Goal Pending".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let goal = active_goal(&bridge, "the autonomous work", 5);
        bridge.persist_goals();
        // What the operator wrote — and was still holding — when the goal was resumed.
        bridge.inbox_append(
            InboxTarget::NextTurn,
            PendingMessage { id: "q1".into(), text: "the operator's message".into(), images: Vec::new(), source: PendingSource::User },
        );

        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("answered the operator") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal.goal_id) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("goal done") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        drive_goal_drive(&hub, &client, &test_config(), &id, arc_decider(&["continue"])).await;

        // The operator's prompt opened the conversation: the goal's continuation only follows it.
        let events = bridge.events();
        let first_node = events.iter().find(|e| {
            matches!(
                e,
                harness_surface::Event::UserMessage { .. } | harness_surface::Event::AttributedGoalMessage { .. }
            )
        });
        assert!(
            matches!(first_node, Some(harness_surface::Event::UserMessage { text, .. }) if text == "the operator's message"),
            "the pending prompt ran first, not the goal: {first_node:?}",
        );
        let shape: Vec<(String, String)> = bridge
            .snapshot()
            .messages
            .iter()
            .filter(|m| !m.content.as_deref().unwrap_or("").starts_with("Time sampled while preparing"))
            .map(|m| (m.role.clone(), m.content.clone().unwrap_or_default()))
            .collect();
        let first_reply = shape.iter().position(|(role, text)| role == "assistant" && text == "answered the operator");
        let goal_node = shape.iter().position(|(_, text)| text.contains("autonomous work"));
        assert!(first_reply.is_some(), "the operator's message was answered: {shape:?}");
        assert!(
            goal_node.is_some_and(|at| at > first_reply.unwrap()),
            "the goal round came after the operator's message: {shape:?}"
        );
        assert!(!bridge.inbox().has_pending(), "the queue drained");
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A **held** inbox (a stop) starts no turn at all — not even when the wake for a message that
    /// was handed over before the stop arrives — and the operator's next instruction releases it.
    ///
    /// This is the server half of "stop means stopped": without it the wake behind an already
    /// delivered message would drain the queue the moment the stopped turn unwound.
    #[tokio::test]
    async fn a_held_inbox_starts_no_turn_until_the_operator_asks_again() {
        use harness_surface::{InboxTarget, PendingMessage, PendingSource};
        let db_dir = std::env::temp_dir().join(format!("harness-core-inbox-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "inbox-held".into(),
            workspace: "ws".into(),
            name: "Inbox Held".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        bridge.inbox_append(
            InboxTarget::NextTurn,
            PendingMessage { id: "q1".into(), text: "after the stop".into(), images: Vec::new(), source: PendingSource::User },
        );

        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: None,
            frames: content_frames("resumed"),
        }]);
        let requests = agent.counter();
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);

        // Stopped: the wake runs, finds a held inbox, and does nothing.
        bridge.hold_inbox();
        drive_inbox(&hub, &client, &test_config(), &id, arc_decider(&[])).await;
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0, "a held queue starts no turn");
        assert_eq!(bridge.inbox().next_turn.len(), 1, "the message is still the operator's");

        // The operator asks for work again: the same message runs.
        assert!(bridge.release_inbox());
        drive_inbox(&hub, &client, &test_config(), &id, arc_decider(&[])).await;
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1, "released, it runs");
        assert!(!bridge.inbox().has_pending());
    }

    /// Drive a session with an active goal through the goal cycle: the user's turn
    /// completes, the driver takes over and drives the goal's **first round
    /// immediately** (no monitor round-trip), a `continue` verdict drives a second
    /// work turn, and then the monitor's `complete` verdict buys a **review** turn —
    /// where the agent closes the goal itself with `update_goal`. The monitor never
    /// completes a goal.
    #[tokio::test]
    async fn drive_goal_cycle_continues_then_reviews_and_the_agent_completes() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "goal-test".into(),
            workspace: "ws".into(),
            name: "Goal Test".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let goal = active_goal(&bridge, "do the thing", 5);

        // The scripted agent answers five requests: the user's turn, the unconditional
        // first goal round, the monitor-`continue` round, the review turn (where it
        // completes the goal with the tool), and the reply after the tool result.
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("Work on the thing.") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("Working on it.") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("Still working on it.") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal.goal_id) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("It is done and verified.") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        // The monitor is consulted from the goal's second round: continue, then ask
        // for a review.
        let decider = decider_factory(&["continue", "complete"]);
        drive_session(&hub, &pool, &test_config(), &id, "Work on the thing.".to_string(), Vec::new(), decider).await;

        let events = bridge.events();
        // The user's turn, the first (unconditional) goal round, the continue round and
        // the review turn.
        assert_eq!(count_kind(&events, "TurnStart"), 4, "user turn + first goal round + continue round + review turn");
        assert_eq!(count_kind(&events, "TurnEnd"), 4, "each turn ends");
        let attributed: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                harness_surface::Event::AttributedGoalMessage { msg, .. } => Some(msg.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(attributed.len(), 3, "the first round, a continuation and then a review: {attributed:?}");
        assert!(attributed[0].starts_with("[GOAL CONTINUE]"), "{}", attributed[0]);
        assert!(attributed[1].starts_with("[GOAL CONTINUE]"), "{}", attributed[1]);
        assert!(attributed[2].starts_with("[GOAL REVIEW]"), "{}", attributed[2]);
        assert!(
            !events.iter().any(|e| matches!(e, harness_surface::Event::AttributedGoalMessage { msg, .. } if msg.text.contains("[GOAL WRAP-UP]"))),
            "the monitor's verdict never becomes a wrap-up: the agent closes the goal itself",
        );

        // The agent's tool call is what completed it.
        assert!(
            events.iter().any(|e| matches!(e, harness_surface::Event::ToolResult { .. })),
            "the update_goal call ran",
        );
        let finished = bridge.goals_system().get(&goal.goal_id).expect("the finished goal is still readable");
        assert_eq!(finished.phase, harness_surface::GoalPhase::Complete, "the agent completed the goal");
        assert_eq!(finished.rounds_started, 3, "the first round, a continuation and the review were driven");
        assert!(bridge.goals().is_empty(), "a completed goal is no longer exposed as work");
    }

    /// With several active goals, the orchestration exposes and drives exactly **one at
    /// a time**, in the order the goals were added (FIFO): each goal is worked and closed
    /// by the agent before the next one is considered. A goal's first round starts
    /// immediately (no monitor round-trip), so the next goal begins as soon as the
    /// previous one completes.
    #[tokio::test]
    async fn multiple_active_goals_are_driven_one_at_a_time_in_creation_order() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-multigoal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "multi-goal".into(),
            workspace: "ws".into(),
            name: "Multi Goal".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        // Three active goals, added in a known order.
        let goals: Vec<String> = ["first goal", "second goal", "third goal"]
            .iter()
            .map(|objective| active_goal(&bridge, objective, 5).goal_id)
            .collect();
        bridge.persist_goals();

        // Per goal: the unconditional first round, the monitor-`continue` round that
        // closes it with the tool, and the reply after the tool result — plus the user's
        // opening turn.
        let mut steps = vec![ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("start") }];
        for goal_id in &goals {
            steps.push(ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working on it") });
            steps.push(ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(goal_id) });
            steps.push(ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done and verified") });
        }
        let agent = ScriptedAgent::new(steps);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        // The monitor is consulted once per goal (its second round); it continues, and
        // the agent closes the goal itself with `update_goal`.
        let decider = decider_factory(&["continue", "continue", "continue"]);
        drive_session(&hub, &pool, &test_config(), &id, "start".to_string(), Vec::new(), decider).await;

        // The attributed continuation nodes record which goal each round was about, in
        // order and never interleaved.
        let driven: Vec<String> = bridge
            .events()
            .iter()
            .filter_map(|e| match e {
                harness_surface::Event::AttributedGoalMessage { msg, .. } => Some(msg.goal_id.clone()),
                _ => None,
            })
            .collect();
        let mut order: Vec<String> = Vec::new();
        for goal_id in &driven {
            if order.last() != Some(goal_id) {
                order.push(goal_id.clone());
            }
        }
        assert_eq!(order, goals, "active goals are driven FIFO, one at a time");
        assert_eq!(driven.len(), goals.len() * 2, "each goal gets an unconditional first round and a monitored one");

        // Every goal was closed by the agent, so none is left as live work.
        assert!(bridge.goals().is_empty(), "completed goals are removed from the exposed list");
        let system = bridge.goals_system();
        for goal_id in &goals {
            let snap = system.get(goal_id).expect("the finished goal is still readable");
            assert_eq!(snap.phase, harness_surface::GoalPhase::Complete, "{goal_id} completed");
        }
    }

    /// The agent does not have to remember a goal id: `get_goal` with **no** argument is its
    /// goal list — exactly the one Active goal — and the very next call closes that goal.
    /// Driven through the real tool dispatch and the real caller context, so the id the list
    /// hands back is the id the authority guard accepts.
    #[tokio::test]
    async fn the_agent_lists_its_one_active_goal_and_completes_what_the_list_returned() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "goal-list".into(),
            workspace: "ws".into(),
            name: "Goal List".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        // Two goals: one Active in front, one the user left Paused behind it.
        let goal = active_goal(&bridge, "the objective in front of me", 5);
        let waiting = bridge.create_goal("a goal the user has not resumed", 5);
        assert_eq!(waiting.phase, harness_surface::GoalPhase::Paused);

        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-list", "get_goal", "{}") },
            ScriptedStep {
                match_last_role: None,
                contains_role: None,
                contains_text: None,
                frames: tool_calls_frames(
                    "call-close",
                    "update_goal",
                    &serde_json::json!({ "goal_id": goal.goal_id, "action": "complete" }).to_string(),
                ),
            },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done and verified") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        drive_goal_drive(&hub, &client, &test_config(), &id, arc_decider(&[])).await;

        // The list named exactly the Active goal — not the Paused one.
        let listed = tool_result_for(&bridge.events(), "call-list").expect("the list tool answered");
        assert!(listed.contains(&goal.goal_id), "the active goal is listed: {listed}");
        assert!(listed.contains("the objective in front of me"), "…by objective: {listed}");
        assert!(!listed.contains(&waiting.goal_id), "the Paused goal is not listed: {listed}");
        // …and completing what it returned closed that goal, leaving the Paused one alone.
        assert_eq!(
            bridge.goals_system().get(&goal.goal_id).expect("the goal").phase,
            harness_surface::GoalPhase::Complete,
            "the goal the list named was completed",
        );
        assert_eq!(
            bridge.goals_system().get(&waiting.goal_id).expect("the paused goal").phase,
            harness_surface::GoalPhase::Paused,
            "the goal nobody resumed is untouched",
        );
    }

    /// Send one JSON request through the front API and return `(status, body)`, the way a
    /// browser drives the harness.
    async fn goal_request(
        app: &axum::Router,
        method: axum::http::Method,
        uri: &str,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt as _;
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .expect("build the request"),
            )
            .await
            .expect("the router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("read the body");
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    /// The operator's shutdown ritual, end to end through the front API: two goals are
    /// added and **resumed**, the process is shut down mid-flight, a fresh harness comes
    /// up over the same database — and both goals come back **Paused**. Each one is then
    /// resumed by the operator and driven to completion on its own, in the order it was
    /// added, with the other goal untouched while it runs.
    #[tokio::test]
    async fn a_restart_returns_goals_paused_and_resuming_them_finishes_them_one_by_one() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));

        // --- the first harness process: two goals the operator added and resumed ---
        let hub1 = SessionHub::new(harness_database::Database::new(&db_dir).expect("db"), SessionEngine::default_factory());
        let ws = hub1.create_workspace("proj", "/proj").expect("workspace");
        let session = hub1.create_session(&ws.id, "chat").expect("session");
        let id = session.id.clone();
        {
            // The route a session runs on names a provider the deployment **declares**: a resume is
            // refused otherwise (`no_model_route`) exactly as the drive could not build a client for
            // it, so the test declares `test` before pointing the session at it.
            hub1.database()
                .upsert_provider(harness_database::Provider {
                    id: "test".into(),
                    name: "Test".into(),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    api_key: None,
                })
                .expect("the test provider is declared");
            let bridge = hub1.get_bridge(&id).expect("bridge");
            bridge.set_provider(Some("test".into()));
            bridge.set_model(Some("test-model".into()));
        }
        let app1 = harness_httpd::router(hub1.clone());
        let mut goal_ids = Vec::new();
        for objective in ["the first objective", "the second objective"] {
            let (status, body) = goal_request(
                &app1,
                axum::http::Method::POST,
                "/api/goals",
                serde_json::json!({ "session_id": id, "objective": objective }),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "the goal was created: {body}");
            assert_eq!(body["phase"], "paused", "a user-added goal starts Paused: {body}");
            goal_ids.push(body["goal_id"].as_str().expect("a goal id").to_string());
        }
        // The operator resumes both: this is the state the shutdown interrupts.
        for goal_id in &goal_ids {
            let (status, body) = goal_request(
                &app1,
                axum::http::Method::POST,
                &format!("/api/goals/{goal_id}/transition"),
                serde_json::json!({ "session_id": id, "action": "resume" }),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "the goal was resumed: {body}");
            assert_eq!(body["phase"], "active", "resuming makes the goal Active: {body}");
        }
        assert_eq!(hub1.get_bridge(&id).expect("bridge").goals().len(), 2, "two live goals are on the panel");
        drop(app1);

        // --- the shutdown: the process goes away and a fresh one loads the same database ---
        drop(hub1);
        let hub2 = SessionHub::new(harness_database::Database::new(&db_dir).expect("db"), SessionEngine::default_factory());
        let notifications = hub2.take_notifications();
        drop(notifications);
        load_existing(&hub2);

        // The goals came back, and they came back **Paused** and disarmed: nothing runs
        // until the operator resumes them again.
        let restored = hub2.get_bridge(&id).expect("the session came back");
        let goals = restored.goals();
        assert_eq!(
            goals.iter().map(|g| g.objective.as_str()).collect::<Vec<_>>(),
            ["the first objective", "the second objective"],
            "both goals survived the restart, in the order they were added",
        );
        for goal in &goals {
            assert_eq!(goal.phase, harness_surface::GoalPhase::Paused, "{} came back Paused", goal.objective);
            assert!(!goal.activated, "{} came back disarmed: boot never re-launches a goal", goal.objective);
        }

        // --- the operator resumes the first goal and the harness drives it ---
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working on the first") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal_ids[0]) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("the first is done") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working on the second") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal_ids[1]) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("the second is done") },
        ]);
        let addr = agent.spawn().await;
        let pool = attach_provider(&hub2, &addr, &registry);
        let client = pool.client_for("test").expect("client");
        register_goal_tools(&client, &hub2);
        let decider = arc_decider(&["continue", "continue"]);

        let app2 = harness_httpd::router(hub2.clone());
        let (status, body) = goal_request(
            &app2,
            axum::http::Method::POST,
            &format!("/api/goals/{}/transition", goal_ids[0]),
            serde_json::json!({ "session_id": id, "action": "resume" }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "the restored goal resumed: {body}");
        // The resume enqueues the drive; in `run()` the session's own task picks it up,
        // which is what this call stands in for.
        drive_goal_drive(&hub2, &client, &test_config(), &id, Arc::clone(&decider)).await;

        let system = restored.goals_system();
        assert_eq!(
            system.get(&goal_ids[0]).expect("the first goal").phase,
            harness_surface::GoalPhase::Complete,
            "the resumed goal was driven and completed",
        );
        assert_eq!(
            system.get(&goal_ids[1]).expect("the second goal").phase,
            harness_surface::GoalPhase::Paused,
            "the goal nobody resumed was not driven",
        );
        assert_eq!(
            system.get(&goal_ids[1]).expect("the second goal").rounds_started,
            0,
            "…not even a round of it",
        );

        // --- the operator resumes the second goal, and it runs once the first is done ---
        let (status, body) = goal_request(
            &app2,
            axum::http::Method::POST,
            &format!("/api/goals/{}/transition", goal_ids[1]),
            serde_json::json!({ "session_id": id, "action": "resume" }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "the second goal resumed: {body}");
        drive_goal_drive(&hub2, &client, &test_config(), &id, Arc::clone(&decider)).await;

        for goal_id in &goal_ids {
            let snap = system.get(goal_id).expect("the finished goal is still readable");
            assert_eq!(snap.phase, harness_surface::GoalPhase::Complete, "{goal_id} was completed");
        }

        // The rounds were driven one goal at a time, in the order the goals were added and
        // never interleaved — the second goal's first round only starts after the first
        // goal is closed.
        let driven: Vec<String> = restored
            .events()
            .iter()
            .filter_map(|e| match e {
                harness_surface::Event::AttributedGoalMessage { msg, .. } => Some(msg.goal_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            driven,
            vec![
                goal_ids[0].clone(),
                goal_ids[0].clone(),
                goal_ids[1].clone(),
                goal_ids[1].clone(),
            ],
            "each goal got its first round and its monitored round, one goal at a time",
        );

        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// Goals are independent of the user turn: a goal that becomes drivable while the
    /// session is idle drives on its own — no user message is folded in, the goal
    /// itself is the opening — and the agent closes it with the tool.
    #[tokio::test]
    async fn an_idle_session_drives_a_goal_without_a_user_turn() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "idle-goal".into(),
            workspace: "ws".into(),
            name: "Idle Goal".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        // The user sets a goal (it starts Paused) and sends no message at all; they
        // resume it, which is what makes it drivable.
        let goal = active_goal(&bridge, "do the thing", 5);
        bridge.persist_goals();

        // The unconditional first round, then the monitor-`continue` round that closes
        // it with the tool, then the reply after the tool result.
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working on it") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal.goal_id) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done and verified") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        let decider = arc_decider(&["continue"]);
        drive_goal_drive(&hub, &client, &test_config(), &id, decider).await;

        let events = bridge.events();
        // The goal itself opened the conversation: the first conversation node is the
        // attributed goal message. (The engine's own temporal/telemetry injections also
        // arrive as `UserMessage` events, so presence of those is expected — a *human*
        // message is what must be absent.)
        let first_node = events.iter().find(|e| {
            matches!(
                e,
                harness_surface::Event::UserMessage { .. } | harness_surface::Event::AttributedGoalMessage { .. }
            )
        });
        assert!(
            matches!(first_node, Some(harness_surface::Event::AttributedGoalMessage { .. })),
            "the goal opened the conversation, not a user message: {first_node:?}",
        );
        assert_eq!(count_kind(&events, "TurnStart"), 2, "the unconditional first round + the monitored continue round");
        // The agent completed it through the tool, so it is gone from the exposed list.
        assert!(bridge.goals().is_empty(), "the completed goal is removed");
        let finished = bridge.goals_system().get(&goal.goal_id).expect("the finished goal is readable");
        assert_eq!(finished.phase, harness_surface::GoalPhase::Complete, "the agent completed the goal");
        assert_eq!(finished.rounds_started, 2, "the goal rounds were driven without a user turn");
    }

    /// A goal round that asks the user parks the **whole drive** until the question is
    /// answered: an open question is not polled, so no further round runs, no decider
    /// call is made, and nothing reaches the model server. Answering resumes the same
    /// round, which then finishes the goal normally.
    #[tokio::test]
    async fn a_goal_round_that_asks_the_user_parks_the_drive_until_answered() {
        let (hub, bridge, id, goal) = goal_session("goal-ask", "ask before doing the thing");
        // A connected browser: without a subscriber the tool refuses with `NO_PROVIDER`
        // instead of parking, so the subscription is what makes this a real wait.
        let _browser = bridge.events_rx();

        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: ask_frames("proceed") },
            ScriptedStep { contains_text: None,
                match_last_role: None,
                contains_role: Some("tool".to_string()),
                frames: complete_goal_frames(&goal.goal_id),
            },
            ScriptedStep { contains_text: None,
                match_last_role: None,
                contains_role: Some("tool".to_string()),
                frames: content_frames("done and verified"),
            },
        ]);
        let addr = agent.spawn().await;
        let decider = arc_decider(&["continue"]);
        let (task_hub, task_id) = (hub.clone(), id.clone());
        let drive = tokio::spawn(async move {
            let registry = Arc::new(Mutex::new(ToolRegistry::new()));
            let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
            register_goal_tools(&client, &task_hub);
            register_user_question_tool(&client, &task_hub);
            drive_goal_drive(&task_hub, &client, &test_config(), &task_id, decider).await;
        });

        let pending = wait_for_question(&bridge).await;
        assert_eq!(pending.questions[0].id, "proceed");
        // Parked: the drive is sitting inside the round's tool call, so nothing has
        // advanced — and the wait has not consumed another round.
        assert!(!drive.is_finished(), "the drive is parked on the question");
        let parked = bridge.goals_system().get(&goal.goal_id).expect("goal");
        assert_eq!(parked.phase, harness_surface::GoalPhase::Active);
        assert_eq!(parked.rounds_started, 1, "waiting for the user costs no extra round");

        bridge
            .resolve_question(vec![harness_user_question::UserAnswer {
                id: "proceed".into(),
                selected: vec!["Yes".into()],
                custom: None,
            }])
            .expect("the answer resolves the pending question");
        drive.await.expect("the drive completes once answered");

        // The same round continued: the model read the canonical compact tool result and
        // closed the goal through its own tool call.
        assert_eq!(
            bridge.goals_system().get(&goal.goal_id).expect("goal").phase,
            harness_surface::GoalPhase::Complete,
        );
        let events = bridge.events();
        assert_eq!(
            tool_result_for(&events, "call_ask").as_deref(),
            Some(r#"{"answers":[{"id":"proceed","selected":["Yes"]}]}"#),
        );
        assert_eq!(count_kind(&events, "TurnStart"), 1, "the question does not split the turn");
    }

    /// "Stop generation" while a goal round waits on the user: the question resolves
    /// with `ASK_ABORTED`, the round's turn ends stopped and the autonomous drive halts —
    /// but the goal stays Active and armed, so the next wake-up resumes it.
    #[tokio::test]
    async fn stopping_a_goal_round_that_waits_on_the_user_halts_the_drive_and_pauses_the_goal() {
        let (hub, bridge, id, goal) = goal_session("goal-ask-stop", "stop while asking");
        let _browser = bridge.events_rx();
        // Only the asking step: a second request would be a bug (the stop must land
        // before the loop issues another round), and the scripted agent would 500.
        let agent = ScriptedAgent::new(vec![ScriptedStep { contains_text: None,
            match_last_role: None,
            contains_role: None,
            frames: ask_frames("proceed"),
        }]);
        let addr = agent.spawn().await;
        let decider = arc_decider(&["continue"]);
        let (task_hub, task_id) = (hub.clone(), id.clone());
        let drive = tokio::spawn(async move {
            let registry = Arc::new(Mutex::new(ToolRegistry::new()));
            let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
            register_goal_tools(&client, &task_hub);
            register_user_question_tool(&client, &task_hub);
            drive_goal_drive(&task_hub, &client, &test_config(), &task_id, decider).await;
        });

        wait_for_question(&bridge).await;
        // The user-facing stop (what the composer's Stop button posts) — not the lower-level
        // bridge signal — so this pins what the browser actually causes.
        hub.stop(&id);
        drive.await.expect("the drive returns after the stop");

        let events = bridge.events();
        assert!(
            last_tool_result(&events).expect("the tool result").contains("ASK_ABORTED"),
            "the waiting tool call is released with ASK_ABORTED: {:?}",
            last_tool_result(&events),
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                harness_surface::Event::TurnEnd { reason: harness_surface::TurnEndReason::Aborted, .. }
            )),
            "the round's turn ends stopped",
        );
        // The goal survives a stop — and it is **Paused**: the user told the session to stop, so
        // the work it was driving waits for an explicit Resume instead of being picked back up
        // by the next user turn. (`activated` lives on the view, not the snapshot.)
        let view = bridge
            .goals()
            .into_iter()
            .find(|goal_view| goal_view.goal_id == goal.goal_id)
            .expect("the goal is still live after the stop");
        assert_eq!(view.phase, harness_surface::GoalPhase::Paused, "a stop pauses the goal it was driving");
        assert!(!view.activated, "pausing disarms, so nothing drives it until a resume");
        assert_eq!(
            bridge.goals_system().get(&goal.goal_id).expect("snapshot").rounds_started,
            1,
        );
    }

    /// A live session with no goal, for the background-job notice tests.
    fn live_session(tag: &str) -> (SessionHub, SessionBridge, String) {
        let db_dir = std::env::temp_dir().join(format!("harness-core-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: tag.to_string(),
            workspace: "ws".into(),
            name: tag.to_string(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        (hub, bridge, id)
    }

    /// Wait until `ready` holds, or fail the test naming what never happened.
    async fn wait_until(label: &str, mut ready: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if ready() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for: {label}");
    }

    /// **Stop** while a `bash` call is running must end the turn promptly and leave the session able
    /// to continue — all through the front API.
    ///
    /// This is the second half of the reported symptom. The first half (a one-shot command that
    /// never returned despite `timeoutMs`) is pinned in `harness-bash-tools`; this one drives the
    /// real axum router, so it covers what the browser actually calls: `POST /api/chat` starts a
    /// turn whose model calls `bash` with a 90-second budget, `POST /api/stop` interrupts it while
    /// the command is running, and a second `POST /api/chat` must still produce a turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_during_a_long_bash_call_leaves_the_session_able_to_continue() {
        use tower::ServiceExt as _;

        // The command announces itself on disk, so the test can wait for it to be *running* before
        // stopping, and then sleeps far past the test.
        let args = serde_json::to_string(&serde_json::json!({
            "command": "touch started.marker; sleep 120",
            "description": "a long job the operator will stop",
            "timeoutMs": 90000,
        }))
        .expect("serialize arguments");
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-bash", "bash", &args) },
            // The turn *after* the stop: a plain reply, which is what proves the session continued.
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: Some("carry on".to_string()), frames: content_frames("continued after the stop") },
        ]);
        let requests = agent.counter();
        let addr = agent.spawn().await;

        // A real workspace on disk: the shell runs inside it, and `touch` needs it writable.
        let dir = std::env::temp_dir().join(format!("harness-core-stop-bash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("workspace dir");
        let db_dir = std::env::temp_dir().join(format!("harness-core-stop-bash-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);

        let hub = SessionHub::new(harness_database::Database::new(&db_dir).expect("db"), SessionEngine::default_factory());
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        // Register the real `bash` tool on the shared registry, exactly as `add_bash_tools` does.
        let runtime = harness_bash_tools::BashRuntime::new(false, None)
            .with_policy(hub.path_policy())
            .with_vm_network(session_network(hub.clone()));
        for tool in harness_bash_tools::bash_tools(runtime) {
            client.register(tool).expect("register bash");
        }
        let pool = attach_provider(&hub, &addr, &registry);
        let hub = hub.with_provider_pool(Arc::clone(&pool));

        // A live session with a route, and a drive task over it (what `run()` spawns per session).
        let mut notifications = hub.take_notifications();
        let ws = hub.create_workspace("proj", &dir.to_string_lossy()).expect("workspace");
        let session = hub.create_session(&ws.id, "chat").expect("session");
        let id = session.id.clone();
        let bridge = hub.get_bridge(&id).expect("bridge");
        bridge.set_provider(Some("test".into()));
        bridge.set_model(Some("test-model".into()));
        let turns = notifications.recv().await.expect("the live session's turn queue");
        spawn_drive(hub.clone(), Arc::clone(&pool), test_config(), decider_factory(&[]), turns);

        // The front API, exactly as the browser calls it.
        let app = harness_httpd::router(hub.clone());
        let post = |uri: &'static str, body: serde_json::Value| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        axum::http::Request::builder()
                            .method(axum::http::Method::POST)
                            .uri(uri)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(body.to_string()))
                            .expect("build the request"),
                    )
                    .await
                    .expect("the router answers");
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("read the body");
                (status, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default())
            }
        };

        // 1. The operator asks for work; the model calls `bash` with a 90-second budget.
        let (status, body) = post("/api/chat", serde_json::json!({ "session_id": id, "message": "start the long job" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["status"], "accepted", "{body}");
        wait_until("the bash command to be running", || dir.join("started.marker").exists()).await;
        assert!(hub.snapshot(&id).expect("session").sending, "the turn is in flight while the command runs");

        // 2. Stop it through the front API while the command is still running.
        let stopped = std::time::Instant::now();
        let (status, body) = post("/api/stop", serde_json::json!({ "session_id": id })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["status"], "stopping", "{body}");
        wait_until("the stopped turn to end", || !hub.snapshot(&id).expect("session").sending).await;
        assert!(
            stopped.elapsed() < std::time::Duration::from_secs(30),
            "the stop ended the turn promptly rather than waiting out the command: {:?}",
            stopped.elapsed()
        );
        assert!(
            !dir.join("finished.marker").exists(),
            "the command never reached its end (the turn did not wait for it)"
        );

        // 3. The session still works: the next message runs a turn to completion.
        let (status, body) = post("/api/chat", serde_json::json!({ "session_id": id, "message": "carry on" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["status"], "accepted", "{body}");
        wait_until("the follow-up turn's reply", || {
            hub.snapshot(&id).expect("session").rows.iter().any(|view| {
                matches!(&view.row, harness_httpd::MessageRow::Content { text, .. } if text.contains("continued after the stop"))
            })
        })
        .await;
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the provider saw the stopped turn and the one after it"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A **restart in the middle of a `bash` call** must leave the session resumable.
    ///
    /// The companion of `a_stop_during_a_long_bash_call_…`: there the turn was interrupted through
    /// the API, here the **server itself goes away** while the command runs (killed, not stopped),
    /// and the harness comes back over the same database. What has to hold is that the operator can
    /// pick the conversation up: the restored session still knows its route, is not stuck "running",
    /// and takes a new message to a finished turn.
    ///
    /// The crash is simulated by aborting the drive task, which is the closest an in-process test
    /// gets to a `SIGKILL` — it does run the group-kill guard on the way out, so the *orphaned
    /// command* half of a real kill is not what this pins (see the report).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_restart_during_a_long_bash_call_still_resumes_the_session() {
        use tower::ServiceExt as _;

        // Turn 1: the model calls `bash` with a 90-second budget; the command announces itself and
        // then sleeps far past the test. Turn 2 (after the restart): a plain reply.
        let args = serde_json::to_string(&serde_json::json!({
            "command": "touch started.marker; sleep 120",
            "description": "a long job the server dies under",
            "timeoutMs": 90000,
        }))
        .expect("serialize arguments");
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-bash", "bash", &args) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: Some("carry on".to_string()), frames: content_frames("resumed after the restart") },
        ]);
        let requests = agent.counter();
        let addr = agent.spawn().await;

        let dir = std::env::temp_dir().join(format!("harness-core-restart-bash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("workspace dir");
        let db_dir = std::env::temp_dir().join(format!("harness-core-restart-bash-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);

        // One shared tool registry, so both "processes" reach the same tools.
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let policy = harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new());
        // --- the first harness process: a session whose turn is interrupted by the "kill" ---
        let hub1 = SessionHub::new(harness_database::Database::new(&db_dir).expect("db"), SessionEngine::default_factory());
        // The network comes from the deployment's hub — the same relay both "processes" share — so
        // the runtime is built once the first process exists.
        let runtime = harness_bash_tools::BashRuntime::new(false, None)
            .with_policy(policy)
            .with_vm_network(session_network(hub1.clone()));
        for tool in harness_bash_tools::bash_tools(runtime) {
            registry.lock().expect("registry").register(tool).expect("register bash");
        }

        let ws = hub1.create_workspace("proj", &dir.to_string_lossy()).expect("workspace");
        let session = hub1.create_session(&ws.id, "chat").expect("session");
        let id = session.id.clone();
        {
            let bridge = hub1.get_bridge(&id).expect("bridge");
            bridge.set_provider(Some("test".into()));
            bridge.set_model(Some("test-model".into()));
        }
        let pool1 = attach_provider(&hub1, &addr, &registry);
        let client1 = pool1.client_for("test").expect("client");
        let drive1 = tokio::spawn({
            let hub = hub1.clone();
            let id = id.clone();
            async move { drive_inbox(&hub, &client1, &test_config(), &id, arc_decider(&[])).await }
        });
        // Kick the turn off exactly as `/api/chat` does.
        hub1.enqueue_turn(&id, "start the long job".into(), None, None).expect("enqueue");
        hub1.wake_inbox(&id).expect("wake");
        wait_until("the bash command to be running", || dir.join("started.marker").exists()).await;

        // The kill: the drive task goes away mid-command, and so does the hub that owned it.
        drive1.abort();
        let _ = drive1.await;
        drop(hub1);

        // --- the restart: a fresh hub over the same database, exactly as `run()` loads it ---
        let hub2 = SessionHub::new(harness_database::Database::new(&db_dir).expect("db"), SessionEngine::default_factory());
        let notifications = hub2.take_notifications();
        drop(notifications);
        load_existing(&hub2);
        let pool2 = attach_provider(&hub2, &addr, &registry);
        let client2 = pool2.client_for("test").expect("client");
        let hub2 = hub2.with_provider_pool(Arc::clone(&pool2));

        // The restored session knows where it was: its route came back from the session file, so the
        // operator does not have to pick a provider and a model again.
        let restored = hub2.snapshot(&id).expect("the session came back");
        assert_eq!(restored.provider.as_deref(), Some("test"), "the route survived the restart");
        assert_eq!(restored.model.as_deref(), Some("test-model"));
        assert!(!restored.sending, "a session that came back from a crash is not stuck running");
        assert!(
            restored.rows.iter().any(|view| matches!(&view.row, harness_httpd::MessageRow::User { text, .. } if text.contains("start the long job"))),
            "the message that opened the interrupted turn is still in the conversation",
        );

        // --- resume through the front API ---
        let app = harness_httpd::router(hub2.clone());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/chat")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "session_id": id, "message": "carry on" }).to_string(),
                    ))
                    .expect("build the request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        // The enqueued message is driven by the session's own task, as it is in `run()`.
        drive_inbox(&hub2, &client2, &test_config(), &id, arc_decider(&[])).await;

        wait_until("the resumed turn's reply", || {
            hub2.snapshot(&id).expect("session").rows.iter().any(|view| {
                matches!(&view.row, harness_httpd::MessageRow::Content { text, .. } if text.contains("resumed after the restart"))
            })
        })
        .await;
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2, "the provider saw the interrupted turn and the resumed one");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A `bash -c` job spec, the shape the bash tool hands the registry.
    fn job_spec(command: &str) -> harness_jobs::JobSpec {
        harness_jobs::JobSpec {
            kind: harness_jobs::BASH_JOB_KIND.to_string(),
            label: "build something".to_string(),
            command: command.to_string(),
            program: std::path::PathBuf::from("/bin/bash"),
            args: vec!["-c".to_string(), command.to_string()],
            cwd: std::env::temp_dir(),
            env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
        }
    }

    /// Start a job on the session and wait until its settle notice is queued.
    async fn settle_a_job(bridge: &SessionBridge) -> String {
        let id = bridge.jobs().start(job_spec("echo built it")).expect("start the job");
        let job = bridge.jobs().get(&id).expect("job");
        assert!(job.wait_terminal(std::time::Duration::from_secs(30)).await.is_terminal(), "the job settled");
        for _ in 0..400 {
            if bridge.has_notices() {
                return id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the settle notice was never queued");
    }

    /// Lane 2 (spec §4.5): a job that settles while the agent is idle opens one follow-up
    /// turn carrying the notice. The scripted agent *requires* the notice text in the
    /// request, so a missing injection fails the test loudly rather than silently passing.
    #[tokio::test]
    async fn a_settled_job_wakes_an_idle_session_with_its_notice() {
        let (hub, bridge, id) = live_session("job-wake");
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: Some("background job bash-1 (bash: echo built it) finished [status: completed, exit 0]".to_string()),
            frames: content_frames("the build finished; I checked the output"),
        }]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);

        let job_id = settle_a_job(&bridge).await;
        assert_eq!(job_id, "bash-1");

        let mut spent_wakes = 0;
        let decider = decider_factory(&[]);
        deliver_job_notices(&hub, &pool, &test_config(), &id, &decider, &mut spent_wakes).await;

        assert_eq!(spent_wakes, 1, "exactly one autonomous wake");
        assert!(!bridge.has_notices(), "the notice was delivered");
        let events = bridge.events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                harness_surface::Event::UserMessage { text, .. } if text.contains("background job bash-1")
            )),
            "the notice is a durable user node the model read",
        );
        assert_eq!(count_kind(&events, "TurnStart"), 1, "one wake turn");
        // The agent's reply is in the conversation (so the user sees what happened).
        assert!(
            bridge.snapshot().rows.iter().any(|view| matches!(view.row, harness_httpd::MessageRow::Content { .. })),
            "the wake turn produced a reply",
        );
    }

    /// A **stopped** session is not woken by a job settling.
    ///
    /// A stop holds the inbox *and* stops the session's screen, so an application the session
    /// started as a background job dies with the screen and its settle is the first thing to arrive
    /// afterwards. Delivering that notice would start the very turn the operator stopped — and,
    /// found live, put the desktop straight back up. The notice waits with the queue and goes out
    /// with the instruction that releases the hold.
    #[tokio::test]
    async fn a_settled_job_does_not_wake_a_stopped_session() {
        let (hub, bridge, id) = live_session("job-wake-held");
        // One step, for the notice once it is *released*. A request before that would consume it and
        // fail the test on the wake count rather than silently pass.
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: Some("background job bash-1".to_string()),
            frames: content_frames("the app died with its screen; nothing to do"),
        }]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);

        // The operator stops the session, and the job settles behind the stop.
        bridge.hold_inbox();
        let _job = settle_a_job(&bridge).await;

        let mut spent_wakes = 0;
        let decider = decider_factory(&[]);
        deliver_job_notices(&hub, &pool, &test_config(), &id, &decider, &mut spent_wakes).await;
        assert_eq!(spent_wakes, 0, "a stopped session is not woken by a job settling");
        assert!(bridge.has_notices(), "the notice waits with the queue");
        assert_eq!(count_kind(&bridge.events(), "TurnStart"), 0, "no turn ran");

        // The operator asks for work again: the notice goes out with it.
        assert!(bridge.release_inbox());
        deliver_job_notices(&hub, &pool, &test_config(), &id, &decider, &mut spent_wakes).await;
        assert_eq!(spent_wakes, 1, "released, the notice is delivered");
        assert!(!bridge.has_notices());
    }

    /// The wake budget (spec §4.5 Step 3): with the budget spent, a notice is held back —
    /// and then delivered passively at the next user turn instead of waking the agent.
    #[tokio::test]
    async fn an_exhausted_wake_budget_holds_the_notice_for_the_next_user_turn() {
        let (hub, bridge, id) = live_session("job-budget");
        // The agent only ever answers one request: the *user* turn. With the budget at
        // zero there must be no wake request at all (which would 500 on an empty script).
        let agent = ScriptedAgent::new(vec![ScriptedStep {
            match_last_role: None,
            contains_role: None,
            contains_text: Some("background job bash-1".to_string()),
            frames: content_frames("read the build result"),
        }]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let _client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let pool = attach_provider(&hub, &addr, &registry);

        settle_a_job(&bridge).await;
        let config = Config::from_args(ConfigArgs { max_consecutive_wakes: Some(0), ..args_for_test() }).expect("valid");
        let mut spent_wakes = 0;
        let decider = decider_factory(&[]);
        deliver_job_notices(&hub, &pool, &config, &id, &decider, &mut spent_wakes).await;
        assert_eq!(spent_wakes, 0, "an exhausted budget opens no turn");
        assert!(bridge.has_notices(), "the notice waits for the user");

        // The next user turn injects it before the request is built (Lane 1), so the
        // scripted agent — which requires the notice text — is satisfied.
        drive_session(&hub, &pool, &config, &id, "any news?".to_string(), Vec::new(), decider).await;
        assert!(!bridge.has_notices(), "the queued notice was delivered with the user turn");
        let events = bridge.events();
        assert!(
            events.iter().filter(|event| matches!(
                event,
                harness_surface::Event::UserMessage { text, .. } if text.contains("background job bash-1")
            )).count() == 1,
            "the notice is injected exactly once",
        );
    }

    /// Regression: a goal's first round must start the agent **immediately**, without
    /// waiting on the objective monitor. The driver used to consult the (real-model,
    /// seconds-long) monitor before the first work turn, so every goal a user added —
    /// and every queued goal picked up when the previous one completed — sat idle for a
    /// whole extra model round-trip. Here the monitor is unavailable on every call, yet
    /// the agent still starts on the freshly drivable goal; only the *second* round is
    /// stopped by the failing monitor.
    #[tokio::test]
    async fn the_first_goal_round_starts_without_waiting_on_the_monitor() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "goal-first".into(),
            workspace: "ws".into(),
            name: "Goal First".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let goal = active_goal(&bridge, "start right away", 5);
        bridge.persist_goals();

        // The agent answers the one unconditional work turn; the second round's monitor
        // call fails, so the turn is the only one.
        let agent = ScriptedAgent::new(vec![ScriptedStep { contains_text: None,
            match_last_role: None,
            contains_role: None,
            frames: content_frames("already working"),
        }]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        drive_goal_drive(&hub, &client, &test_config(), &id, Arc::new(FailingDecider)).await;

        // The work turn ran even though the monitor was unavailable.
        let contents: Vec<String> = bridge
            .snapshot()
            .rows
            .iter()
            .filter_map(|view| match &view.row {
                harness_httpd::MessageRow::Content { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(contents.iter().any(|c| c.contains("already working")), "the agent started: {contents:?}");
        // Exactly one turn started: the unconditional first round. The failed monitor
        // round was counted (a round starts before the verdict) but drove nothing.
        assert_eq!(count_kind(&bridge.events(), "TurnStart"), 1, "only the first goal round drove a turn");
        let snap = bridge.goals_system().get(&goal.goal_id).expect("the goal is still readable");
        assert_eq!(snap.phase, harness_surface::GoalPhase::Active, "the goal is still active, waiting for the next wake-up");
    }

    /// An **Active** goal is never left without a wake-up.
    ///
    /// The drive gives up in two states that used to leave the goal parked for ever: a monitor reply
    /// that does not parse ([`MAX_UNDRIVEN_GOAL_ROUNDS`] attempts) and a driver failure. The operator's
    /// report was exactly that — *"I saw a goal active and the agent doing nothing like it was
    /// completed"* — because the badge said Active while nothing was scheduled to drive it. The watchdog
    /// re-wakes the session, and it must do so **only** while the goal is really drivable: a goal the
    /// operator paused, completed or stopped must not be woken (and waking would also release a stop's
    /// hold on the inbox).
    #[tokio::test]
    async fn an_active_goal_is_woken_again_and_a_paused_one_is_left_alone() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-watchdog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        // Take the turn queue **before** registering, so this test can watch what the watchdog wakes.
        let mut notifications = hub.take_notifications();
        let session = harness_database::Session {
            id: "goal-watchdog".into(),
            workspace: "ws".into(),
            name: "Watchdog".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let turns = notifications.recv().await.expect("the session's turn queue");
        assert_eq!(turns.id, id);
        let bridge = hub.get_bridge(&id).expect("bridge");
        // `active_goal` arms the goal (a resume), so the snapshot has to be re-read before it is used
        // as a CAS revision.
        let created = active_goal(&bridge, "keep working", 10);
        let goal = bridge.goals_system().get(&created.goal_id).expect("the armed goal");
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // A **second** arming while one timer is in flight does not add a second timer: the flag says
        // one is already pending.
        schedule_goal_redrive_in(&hub, &id, &pending, std::time::Duration::from_millis(80));
        schedule_goal_redrive_in(&hub, &id, &pending, std::time::Duration::from_millis(80));
        let mut turns = turns;
        let woken = tokio::time::timeout(std::time::Duration::from_secs(5), turns.rx.recv())
            .await
            .expect("the watchdog wakes the session")
            .expect("the queue is open");
        assert!(
            matches!(woken, harness_httpd::TurnRequest::Goals),
            "the wake is a goal drive, not a user turn"
        );
        assert!(
            !pending.load(std::sync::atomic::Ordering::SeqCst),
            "the flag is cleared when the timer fires, so the next drive can arm another"
        );

        // Paused: nothing is owed to the goal, so the watchdog does not wake anything.
        bridge.goals_system().pause(&goal.goal_id, goal.revision).expect("pause");
        schedule_goal_redrive_in(&hub, &id, &pending, std::time::Duration::from_millis(40));
        let slept = tokio::time::timeout(std::time::Duration::from_millis(400), turns.rx.recv()).await;
        assert!(slept.is_err(), "a paused goal must not be woken: {slept:?}");
        assert!(!pending.load(std::sync::atomic::Ordering::SeqCst), "and no timer is left pending");

        // Resumed: drivable again, so the wake comes back.
        let paused = bridge.goals_system().get(&goal.goal_id).expect("the goal");
        bridge
            .goals_system()
            .set_goal(harness_goals::GoalCommand::Resume { goal_id: paused.goal_id.clone(), revision: paused.revision })
            .expect("resume");
        schedule_goal_redrive_in(&hub, &id, &pending, std::time::Duration::from_millis(40));
        let woken = tokio::time::timeout(std::time::Duration::from_secs(5), turns.rx.recv())
            .await
            .expect("a resumed goal is woken again")
            .expect("the queue is open");
        assert!(matches!(woken, harness_httpd::TurnRequest::Goals), "{woken:?}");
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A decider reply that does not parse must not silently abandon an active goal:
    /// the goal stays Active, so the drive re-injects it instead of leaving the
    /// conversation idle forever.
    #[tokio::test]
    async fn an_unparsed_decision_does_not_abandon_an_active_goal() {
        let db_dir = std::env::temp_dir().join(format!("harness-core-goal-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let session = harness_database::Session {
            id: "goal-retry".into(),
            workspace: "ws".into(),
            name: "Goal Retry".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");
        let goal = active_goal(&bridge, "finish the thing", 5);
        bridge.persist_goals();

        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working") },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: complete_goal_frames(&goal.goal_id) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done and verified") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        let _pool = attach_provider(&hub, &addr, &registry);
        register_goal_tools(&client, &hub);

        // The monitor's first verdict (on the goal's second round; the first round is
        // unconditional) is unparseable — the shape a chatty model returns. The drive
        // must retry rather than stop, and the later verdicts see the work through.
        let decider = arc_decider(&["I think we are done here.", "continue", "complete"]);
        drive_goal_drive(&hub, &client, &test_config(), &id, decider).await;

        assert!(bridge.goals().is_empty(), "the goal completed despite the unusable first verdict");
        let finished = bridge.goals_system().get(&goal.goal_id).expect("the finished goal is readable");
        assert_eq!(finished.phase, harness_surface::GoalPhase::Complete, "the agent completed the goal");
    }

    /// The read-before-write policy, driven through the real step loop end-to-end:
    /// an agent that jumps straight to `edit`-ing a file it never read is fenced by
    /// the policy, and the underlying file is left untouched.
    #[tokio::test]
    async fn edit_requires_reading_first_end_to_end() {
        let dir = std::env::temp_dir().join(format!("fs-policy-neg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("sandbox dir");
        std::fs::write(dir.join("note.txt"), "hello world").expect("seed file");
        let edit_args = serde_json::to_string(&serde_json::json!({
            "file_path": "note.txt",
            "old_string": "hello",
            "new_string": "goodbye",
        }))
        .expect("serialize");

        // The agent never reads first: it asks to edit the file directly.
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-edit", "edit", &edit_args) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        for fs_tool in filesystem_tools(
            FileSystemState::new(),
            Arc::new(|_| true),
            harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new()),
            Arc::new(|_| true),
        ) {
            client.register(fs_tool).expect("register fs tool");
        }

        let db_dir = std::env::temp_dir().join(format!("fs-policy-negdb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        // The tools resolve their base directory from the session's workspace `path`
        // (set through the workspace API), so create the workspace pointing at `dir`.
        let workspace = hub.create_workspace("ws", &dir.to_string_lossy()).expect("workspace");
        let session = harness_database::Session {
            id: "fs-neg".into(),
            workspace: workspace.id,
            name: "FS Neg".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        drive_session(&hub, &pool, &test_config(), &id, "Edit note.txt.".to_string(), Vec::new(), decider_factory(&[])).await;

        let tool_contents: Vec<String> = bridge
            .snapshot()
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(tool_contents.len(), 1, "the edit produced one tool result");
        assert!(tool_contents[0].contains("reading"), "an unread file is fenced by the read-before-write policy: {}", tool_contents[0]);
        assert!(tool_contents[0].contains("note.txt"), "the error names the file: {}", tool_contents[0]);
        // The rejected edit never reached disk.
        assert_eq!(std::fs::read_to_string(dir.join("note.txt")).unwrap(), "hello world", "the fenced edit left the file untouched");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// A goal the **agent** creates with `create_goal` must reach a watching browser without a
    /// reload: the tool writes the session's goal registry, and the orchestrator has to persist +
    /// broadcast the resulting `GoalChange` — the panel only has the snapshot otherwise.
    #[tokio::test]
    async fn an_agent_created_goal_is_broadcast_live_without_a_reload() {
        let args = serde_json::to_string(&serde_json::json!({ "objective": "Ship the release", "max_goal_rounds": 3 }))
            .expect("serialize");
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-goal", harness_goals::CREATE_GOAL_TOOL_NAME, &args) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("working on it") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));

        let db_dir = std::env::temp_dir().join(format!("goal-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let workspace = hub.create_workspace("ws", "/ws").expect("workspace");
        let workspace_id = workspace.id.clone();
        let session = harness_database::Session {
            id: "goal-live".into(),
            workspace: workspace.id,
            name: "Goal Live".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        // The goal tools resolve the session's registry exactly as `add_goal_tools` wires them.
        let resolver_hub = hub.clone();
        let resolver: harness_goals::GoalSystemResolver =
            std::sync::Arc::new(move |session_id: &str| resolver_hub.get_bridge(session_id).map(|b| b.goals_system()));
        for tool in harness_goals::goal_tools(resolver) {
            client.register(tool).expect("register goal tool");
        }

        // Watch the live channel the websocket forwards.
        let mut live = bridge.events_rx();
        drive_session(&hub, &pool, &test_config(), &id, "Start on the release.".to_string(), Vec::new(), decider_factory(&[])).await;

        let created = bridge
            .snapshot()
            .goals
            .into_iter()
            .find(|g| g.objective == "Ship the release")
            .expect("the agent's goal was created");
        // **Live** means before the turn ends, not merely eventually: the tool result is the step
        // that flushes the goal diff, so the change must precede the `TurnEnd` on the same stream.
        // Reported from the front end: a goal the agent created was invisible until the whole turn —
        // which for an agent that keeps working is minutes — had finished.
        let mut changes = Vec::new();
        let mut goal_at = None;
        let mut turn_end_at = None;
        let mut seen = 0usize;
        while let Ok(event) = live.try_recv() {
            match &event {
                harness_httpd::SessionEvent::GoalChange { change } => {
                    if change.goal_id == created.goal_id && change.phase == harness_surface::GoalPhase::Active {
                        goal_at = goal_at.or(Some(seen));
                    }
                    changes.push(change.clone());
                }
                harness_httpd::SessionEvent::TurnEnd { .. } => turn_end_at = turn_end_at.or(Some(seen)),
                _ => {}
            }
            seen += 1;
        }
        assert!(
            changes.iter().any(|change| change.goal_id == created.goal_id && change.phase == harness_surface::GoalPhase::Active),
            "the agent's goal was broadcast live (a browser must not need a reload): {changes:?}"
        );
        assert!(
            matches!((goal_at, turn_end_at), (Some(goal), Some(end)) if goal < end),
            "the goal change is streamed **in the turn that caused it**, before its `TurnEnd` \
             (goal at {goal_at:?}, turn end at {turn_end_at:?})"
        );

        // …and it is on disk, not just in memory: a restart must not drop a goal the *agent*
        // created. Reopen the same database and look at the saved session.
        let reopened = SessionHub::new(
            harness_database::Database::new(&db_dir).expect("db"),
            SessionEngine::default_factory(),
        );
        let stored = reopened
            .list_sessions(&workspace_id)
            .into_iter()
            .find(|s| s.id == id)
            .expect("the session was saved");
        assert!(
            stored.events.iter().any(|e| matches!(
                e,
                harness_surface::Event::GoalChange { change, .. } if change.objective == "Ship the release"
            )),
            "the agent's goal reached the session file"
        );
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// The read-before-write policy works the right way end-to-end: a `read` records
    /// the observation, so a follow-up `edit` on the same file is allowed and applies
    /// its change.
    #[tokio::test]
    async fn read_then_edit_succeeds_end_to_end() {
        let dir = std::env::temp_dir().join(format!("fs-policy-pos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("sandbox dir");
        std::fs::write(dir.join("note.txt"), "hello world").expect("seed file");
        let read_args = serde_json::to_string(&serde_json::json!({ "file_path": "note.txt" })).expect("serialize read args");
        let edit_args = serde_json::to_string(&serde_json::json!({
            "file_path": "note.txt",
            "old_string": "hello",
            "new_string": "goodbye",
        }))
        .expect("serialize edit args");

        // Read first, then edit the same file: two tool calls before the reply.
        let agent = ScriptedAgent::new(vec![
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-read", "read", &read_args) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: tool_calls_frames("call-edit", "edit", &edit_args) },
            ScriptedStep { match_last_role: None, contains_role: None, contains_text: None, frames: content_frames("done") },
        ]);
        let addr = agent.spawn().await;
        let registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let client = Arc::new(OpenAiClient::new(format!("http://{addr}/v1")).with_shared_registry(Arc::clone(&registry)));
        for fs_tool in filesystem_tools(
            FileSystemState::new(),
            Arc::new(|_| true),
            harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new()),
            Arc::new(|_| true),
        ) {
            client.register(fs_tool).expect("register fs tool");
        }

        let db_dir = std::env::temp_dir().join(format!("fs-policy-posdb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_dir);
        let db = harness_database::Database::new(&db_dir).expect("db");
        let hub = SessionHub::new(db, SessionEngine::default_factory());
        let pool = attach_provider(&hub, &addr, &registry);
        let workspace = hub.create_workspace("ws", &dir.to_string_lossy()).expect("workspace");
        let session = harness_database::Session {
            id: "fs-pos".into(),
            workspace: workspace.id,
            name: "FS Pos".into(),
            model: Some("test-model".into()),
            provider: Some("test".into()),
            created: harness_database::today(),
            messages: Vec::new(),
            events: Vec::new(),
            visibility: harness_database::VISIBILITY_LISTING.to_string(),
        };
        let id = hub.register_live(session);
        let bridge = hub.get_bridge(&id).expect("bridge");

        drive_session(&hub, &pool, &test_config(), &id, "Edit note.txt.".to_string(), Vec::new(), decider_factory(&[])).await;

        let tool_contents: Vec<String> = bridge
            .snapshot()
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(tool_contents.len(), 2, "the read and the edit each produced a tool result");
        assert!(tool_contents[0].contains("hello world"), "the read returned the file contents: {}", tool_contents[0]);
        assert!(tool_contents[1].contains("updated successfully"), "the edit was applied after the read: {}", tool_contents[1]);
        assert_eq!(std::fs::read_to_string(dir.join("note.txt")).unwrap(), "goodbye world", "the edit replaced the expected text");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&db_dir);
    }
}
