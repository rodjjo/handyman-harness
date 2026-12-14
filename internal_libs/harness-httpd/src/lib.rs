//! `harness-httpd` — hosts the offline frontend and the harness chat API.
//!
//! The built frontend (`frontend/build`) is embedded into the server binary, so
//! the server is fully self-contained and works offline (all JS/CSS are local
//! files, never linked from a CDN). The bind settings (`ip`/`port`) come from a
//! [`harness_config::Config`] reader.
//!
//! Beyond serving static files, this crate owns the conversation state and
//! exposes it to the browser over HTTP and a websocket. Unlike an earlier
//! single-conversation design, the state here is a [`SessionHub`]: a registry of
//! independent [`SessionBridge`]s, one per live conversation. The front end can
//! spawn as many sessions as it likes — in the same workspace or in different
//! ones — and each session runs on its own turn queue, so conversations proceed
//! in parallel without sharing messages.
//!
//! ```mermaid
//! flowchart LR
//!   Browser["Browser"] -->|GET /| Frontend["embedded frontend/build"]
//!   Browser -->|POST /api/chat| Chat["api/chat — enqueue a message on a session"]
//!   Browser -->|GET /api/session| State["api/session — one conversation"]
//!   Browser -->|GET /api/workspaces| WS["workspaces + sessions CRUD"]
//!   Browser -->|GET /api/dirs| FS["directory picker"]
//!   Browser -->|WS /ws| Ws["/ws — live snapshot + streaming events"]
//!   Chat --> Hub["SessionHub (many SessionBridge + harness-database)"]
//!   Ws --> Hub
//!   State --> Hub
//!   Hub --> DB["harness-database"]
//! ```
//!
//! Each [`SessionBridge`] is one shared handle to a conversation: an
//! `Arc<Mutex<Session>>` plus a `broadcast` channel. The orchestrator
//! (`harness-core`) drives each session's agent loop in its own task and writes
//! the conversation through its bridge (appending messages, emitting events);
//! the websocket reads the live stream and `/api/session` reads the snapshot.
//! Everything lives behind a per-session `Arc<Mutex<Session>>`, so reconnecting
//! at any time re-renders the whole conversation.
//!
//! The hub also owns a [`harness_database::Database`]: workspace and session
//! metadata (names, visibility, the picked root path, the last-used model) is
//! persisted there, and the orchestrator persists each session's messages after
//! **every completed message** (never while a stream is mid-flight) so parallel
//! sessions stay durable without a write on every token.

use axum::{
    body::Body,
    extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    extract::{DefaultBodyLimit, Path, State},
    http::{header, Response, StatusCode, Uri},
    routing::{delete, get, patch, post},
    Json, Router,
};

pub mod mcp;
pub mod project;
pub mod provider;
pub mod skills;
/// The VM API: the Tool box's machines and the media library behind them
/// (`specs/qemu-vms-specs.md` §2.2, §6).
pub mod vm;
pub use provider::{ProviderPool, PROVIDER_MODELS_TTL};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

use harness_client::api::{Message, ToolCall};
use harness_database::Database;
use harness_goals::{GoalSnapshot, GoalSystem, GoalView};
use harness_surface::{AttributedGoalMessage, GoalChangePayload, ImageAttachment, SeqNo, TodoItem};
use harness_jobs::{JobEvent, JobRegistry, JobView, SpillDir};
use harness_user_question::{
    AnswerReceiver, UserAnswer, UserQuestion, UserQuestionAsker, UserQuestionError,
};
use tokio::sync::oneshot;

// The per-session runtime (event log + meter + compaction + context). Kept in its
// own module and re-exported at the crate root for the orchestrator + tests.
mod bridge;
mod engine;
mod hub;
mod session;
// The listener, TLS and the plaintext door; the embedded frontend and its responses. Both were part of
// this file and are now modules of their own (see `specs/better-code-better-pratices.md`): the crate
// root keeps the facade, the shared session state and the router.
mod routes;
mod server;
mod static_files;
pub use server::{check_tls, run, serve};
pub use bridge::*;
pub use hub::*;
pub use session::*;
pub(crate) use session::next_row_id;
use static_files::serve_file;
// The operator's desktop view: the session's screen (the in-process `harness-display` server), plus
// the RFB half the browser connects to. Independent of the agent loop: no session, no tool, no model
// involvement.
pub mod display_backend;
pub use display_backend::{DesktopStatus, HarnessDisplays};
pub use engine::{EngineConfig, EngineFactory, EngineSeed, Occupancy, PrunedToolInfo, SessionEngine, DEFAULT_CONTEXT_WINDOW, SummarizerChoice};
pub use harness_compaction::CompactionPlan;
// The drive loop (`harness-core`) makes the summarization call itself, so the response→checkpoint
// mapping is part of this crate's contract with it.
pub use engine::summarization_from;

/// A long-running serve task the orchestrator spawns.
///
/// It binds the listener and serves the router until the listener is dropped
/// (which happens when the process shuts down). The error is `Box<dyn Error +
/// Send + Sync>` so the spawned task's output is `Send` (required by
/// [`tokio::spawn`]).
pub type HttpdTask = Pin<Box<dyn Future<Output = Result<(), Box<dyn Error + Send + Sync>>> + Send>>;


// ---------------------------------------------------------------------------
// Conversation state
// ---------------------------------------------------------------------------


// ---------------------------------------------------------------------------
// Session hub (many sessions, one registry)
// ---------------------------------------------------------------------------


/// The hub notifies the orchestrator by pushing each new session's
/// [`SessionTurns`] onto a channel it drains ([`SessionHub::take_notifications`]).
/// A channel (not a broadcast) is used because a `SessionTurns` carries the
/// session's turn receiver, which cannot be cloned.


// ---------------------------------------------------------------------------
// Router + serve
// ---------------------------------------------------------------------------

/// Build the axum router that serves the frontend, the chat API, the workspace /
/// session management API, the directory picker, and the websocket. The
/// [`SessionHub`] is the only state, shared by every route.
pub fn router(hub: SessionHub) -> Router {
    Router::new()
        .route("/", get(serve_file))
        // Static + SPA fallback sit *behind* the API: `.fallback` only fires
        // when no `/api/*` route matches, so the API endpoints always win
        // (a `/{*rest}` wildcard would otherwise shadow them and reject every
        // API POST with `405 Method Not Allowed`).
        .fallback(serve_file)
        .route("/api/chat", post(routes::chat::api_chat))
        .route("/api/stop", post(routes::chat::api_stop))
        .route("/api/session", get(routes::chat::api_session))
        // Older pages of a conversation: the snapshot ships a tail window, and this walks back
        // through it a page at a time (see `INITIAL_ROWS` / `PAGE_ROWS`).
        .route("/api/session/page", get(routes::chat::api_session_page))
        .route("/api/session/occupancy", get(routes::chat::api_session_occupancy))
        .route("/api/session/compaction", post(routes::chat::api_session_compaction))
        // Uploaded images the conversation renders. Content-addressed, so the file behind a name
        // never changes and the browser may cache it hard.
        .route("/api/attachments/{session}/{name}", get(routes::files::api_attachment))
        // One **image** from a session's workspace, for the conversation's `read_image` card: the
        // picture the tool loaded, resolved through the same root and path policy the tool used.
        .route("/api/sessions/{id}/file", get(routes::files::api_session_file))
        // The session's **project tree**, for the right panel's Files tab: one directory of the
        // workspace, and one file read (text, or the fact that it is an image or binary). Read-only,
        // and every path is confined to the workspace root.
        .route("/api/sessions/{id}/tree", get(routes::files::api_session_tree))
        .route("/api/sessions/{id}/text", get(routes::files::api_session_text))
        .route("/api/workspaces", get(routes::workspaces::api_list_workspaces).post(routes::workspaces::api_create_workspace))
        // The container image catalogue: every image the harness stores, so the workspace dialog can
        // offer them to allow or disallow. The **operator's** view (it is the front end's own API), and
        // read-only: pulling and removing images belong to the admin Docker port and to an image
        // administrator's session, not to this route.
        .route("/api/container-images", get(routes::containers::api_list_container_images))
        // How the operator connects a real `docker` client: the admin port, the CA to trust and the
        // client pair to present, with the line that sets it up (`specs/feature-sandboxed-containers.md`
        // §6.1). Serving the admin surface is the deployment's decision (`--docker-port`), so this says
        // `enabled: false` when it is off rather than printing a line that would not connect.
        .route("/api/container-admin", get(routes::containers::api_container_admin))
        // Where a workspace's own Docker socket is, and the `DOCKER_HOST` a command inside the sandbox
        // reaches it by — what the dialog shows so an operator can drive containers by hand.
        .route("/api/workspaces/{id}/container-socket", get(routes::containers::api_workspace_container_socket))
        // A workspace-scoped remote BuildKit builder. Creating/revealing its local Unix socket is a Build action,
        // gated by the same `containers` + `image_admin` switches as `POST /build`.
        .route(
            "/api/workspaces/{id}/buildkit",
            post(routes::containers::api_workspace_buildkit).delete(routes::containers::api_stop_workspace_buildkit),
        )
        // The BuildKit counterpart of `build prune` (`specs/buildkit-support.md` §5.6): `buildctl prune`
        // inside the workspace's daemon, under the same Build authority as starting it.
        .route(
            "/api/workspaces/{id}/buildkit/prune",
            post(routes::containers::api_prune_workspace_buildkit),
        )
        // The **Containers tab** (`specs/feature-sandboxed-containers.md` §8.2/§8.3): one session's
        // workspace containers, live, with the two controls a read-only view needs — stop and remove —
        // and the log. Every one of them is judged by the **workspace** policy the socket and the agent's
        // tools use, so the tab can do exactly what the workspace may do and nothing more (an allowed
        // image can be run, a container of another workspace is not found). The operator's own door for
        // everything else is the admin port (§6.1).
        .route("/api/containers", get(routes::containers::api_containers))
        .route("/api/containers/{id}", delete(routes::containers::api_container_remove))
        .route("/api/containers/{id}/stop", post(routes::containers::api_container_stop))
        .route("/api/containers/{id}/kill", post(routes::containers::api_container_kill))
        .route("/api/containers/{id}/logs", get(routes::containers::api_container_logs))
        // The store, from a workspace with the **image-administrator** switch on (the operator's own
        // "opt docker image admin"): pulling and removing images is what that switch is for, and the
        // policy refuses it in a sentence naming the switch otherwise.
        .route("/api/container-images/pull", post(routes::containers::api_container_image_pull))
        .route("/api/container-images/{digest}", delete(routes::containers::api_container_image_remove))
        // The **registries** the deployment can pull from (`specs/feature-sandboxed-containers.md` §8.3),
        // the settings-modal surface: a name, a URL and `${VAR}` credentials. Deployment-wide, like the
        // providers — the operator's own configuration, not a workspace's — and the secret is returned as
        // the reference that was written, never as a value (the list is read by a page).
        .route("/api/registries", get(routes::containers::api_list_registries).post(routes::containers::api_save_registry))
        .route("/api/registries/{name}", delete(routes::containers::api_delete_registry))
        .route("/api/workspaces/{id}", patch(routes::workspaces::api_rename_workspace).delete(routes::workspaces::api_delete_workspace))
        .route("/api/sessions", get(routes::sessions::api_list_sessions).post(routes::sessions::api_create_session))
        // Which sessions are working right now — the sidebar's running marks (see
        // `SessionHub::working_sessions`). Registered before the `{id}` route for the reader's sake;
        // the methods differ, so the two cannot shadow each other.
        .route("/api/sessions/working", get(routes::sessions::api_working_sessions))
        .route("/api/sessions/{id}", patch(routes::sessions::api_session_action).delete(routes::sessions::api_delete_session))
        .route("/api/sessions/{id}/fork", post(routes::sessions::api_fork_session))
        // The pending inbox: edit or drop a message that has not been picked up yet, or move a
        // queued one onto the running turn's steering list.
        .route("/api/sessions/{id}/inbox/{item}", patch(routes::chat::api_edit_inbox_item).delete(routes::chat::api_remove_inbox_item))
        .route("/api/sessions/{id}/inbox/{item}/steer", post(routes::chat::api_steer_inbox_item))
        // The user-question handshake (`ask_user_question`): the browser answers the
        // pending question, dismisses it ("Chat about it"), or toggles whether the
        // model may ask at all. `POST /api/stop` aborts a pending question too.
        .route("/api/sessions/{id}/user-question/answer", post(routes::collaboration::api_answer_user_question))
        .route("/api/sessions/{id}/user-question/cancel", post(routes::collaboration::api_cancel_user_question))
        .route("/api/sessions/{id}/user-question/enabled", post(routes::collaboration::api_set_user_questions_enabled))
        // Stop one of a session's background jobs (the UI's "Stop" on a job card).
        .route("/api/sessions/{id}/jobs/{job_id}/kill", post(routes::collaboration::api_kill_job))
        // Goal endpoints (spec §12.1). Goals are per-session: `session_id` identifies
        // the session (query param for the list, request body for mutations) and the
        // goal id is the path segment, mirroring the `/api/sessions/{id}` pattern.
        .route("/api/goals", get(routes::collaboration::api_list_goals).post(routes::collaboration::api_create_goal))
        .route("/api/goals/bulk", post(routes::collaboration::api_bulk_goals))
        .route("/api/goals/{id}", delete(routes::collaboration::api_delete_goal))
        .route("/api/goals/{id}/transition", post(routes::collaboration::api_transition_goal))
        .route("/api/dirs", get(routes::workspaces::api_list_dirs))
        // The declared providers (`models-settings.yml`): where the harness can send, how to
        // authenticate, and the models each one advertises right now.
        .route("/api/providers", get(routes::providers::api_list_providers).post(routes::providers::api_save_provider))
        .route("/api/providers/{id}", delete(routes::providers::api_delete_provider))
        // Per-model settings (`models-settings.yml`): saved context size / vision capability,
        // keyed by the provider that serves the model.
        .route("/api/models", post(routes::providers::api_save_model))
        .route("/api/models/{provider}/{id}", delete(routes::providers::api_delete_model))
        // The agent's global path restrictions (the settings modal's second tab).
        .route("/api/path-restrictions", get(routes::providers::api_get_path_restrictions).post(routes::providers::api_save_path_restrictions))
        // The agent's system prompt (the settings modal's third tab): the live one, the
        // default a reset restores, and the way to change either.
        .route("/api/system-prompt", get(routes::providers::api_get_system_prompt).post(routes::providers::api_save_system_prompt))
        // Audio transcription: the settings modal's tab (target URL and feature switch) and the
        // in-memory proxy that forwards a recording to the configured whisper.cpp server. The
        // larger body limit is the recording's; JSON routes keep axum's default.
        .route(
            "/api/transcriber-settings",
            get(routes::transcriber::api_get_transcriber_settings)
                .post(routes::transcriber::api_save_transcriber_settings),
        )
        .route(
            "/api/transcribe",
            post(routes::transcriber::api_transcribe)
                .layer(DefaultBodyLimit::max(routes::transcriber::MAX_AUDIO_BYTES)),
        )
        // The workspace skill library (the notebook's Skills tab): the inventory, the
        // the enablement toggles, the editor's saves and deletes, and the review queue for
        // the agent's proposals.
        .route("/api/mcp", get(mcp::api_mcp).post(mcp::api_save_mcp_server))
        .route("/api/mcp/{id}", delete(mcp::api_delete_mcp_server))
        .route("/api/mcp/{id}/enabled", post(mcp::api_set_mcp_enabled))
        .route("/api/mcp/{id}/reconnect", post(mcp::api_reconnect_mcp_server))
        .route("/api/mcp/{id}/refresh", post(mcp::api_refresh_mcp_server))
        .route("/api/skills", get(skills::api_skills).post(skills::api_save_skill))
        .route("/api/skills/{name}", delete(skills::api_delete_skill))
        .route("/api/skills/{name}/enabled", post(skills::api_set_skill_enabled))
        .route("/api/skills/pending/{name}/approve", post(skills::api_approve_skill))
        .route("/api/skills/pending/{name}/reject", post(skills::api_reject_skill))
        // The operator's desktop view: a status probe and the websockified VNC bridge
        // the browser's noVNC client connects to. Neither touches a session.
        .route("/api/desktop", get(routes::desktop::api_desktop).post(routes::desktop::api_start_desktop))
        // What a session's commands may reach of the host's GPU (the workspace's switch, the
        // deployment's ceiling, and what the host actually has) — see `specs/works-gpu-access-specs.md`.
        .route("/api/gpu", get(routes::desktop::api_gpu))
        // The workspace's virtual machines and the media library behind them
        // (`specs/qemu-vms-specs.md`): the machines themselves, their disks, the media library, the
        // console (REST for a poll, `/ws/vm` for the live viewer), the media, and the recipes.
        .route("/api/vms", get(vm::api_vms).post(vm::api_create_vm))
        .route("/api/vms/{id}", get(vm::api_get_vm).patch(vm::api_update_vm).delete(vm::api_delete_vm))
        .route("/api/vms/{id}/start", post(vm::api_start_vm))
        .route("/api/vms/{id}/stop", post(vm::api_stop_vm))
        .route("/api/vms/{id}/reset", post(vm::api_reset_vm))
        .route("/api/vms/{id}/disks", post(vm::api_vm_disk))
        .route("/api/vms/{id}/console", get(vm::api_vm_console_get).post(vm::api_vm_console_post))
        // A graphical machine's screen: a PNG for a caller, and a live RFB relay for a viewer
        // (`specs/qemu-vms-specs.md` §6.2).
        .route("/api/vms/{id}/screen", get(vm::api_vm_screen))
        .route("/api/vms/{id}/screenshot", get(vm::api_vm_screenshot))
        .route("/api/vm-images", get(vm::api_vm_images).post(vm::api_add_vm_image))
        .route("/api/vm-images/upload", post(vm::api_upload_vm_image))
        .route("/api/vm-images/download", post(vm::api_download_vm_image))
        .route("/api/vm-images/{id}", patch(vm::api_update_vm_image).delete(vm::api_delete_vm_image))
        .route("/api/vm-architectures", get(vm::api_vm_architectures))
        // The `-machine` types one architecture's QEMU offers, for the recipe dialog's picker.
        .route("/api/vm-machine-types", get(vm::api_vm_machine_types))
        .route("/api/vm-recipes", get(vm::api_vm_recipes).post(vm::api_create_vm_recipe))
        .route(
            "/api/vm-recipes/{id}",
            get(vm::api_vm_recipe).patch(vm::api_update_vm_recipe).delete(vm::api_delete_vm_recipe),
        )
        .route("/ws", get(routes::websocket::ws_handler))
        .route("/ws/vnc", get(routes::desktop::ws_vnc))
        .route("/ws/vm", get(vm::ws_vm))
        .route("/ws/vm-vnc", get(vm::ws_vm_vnc))
        .with_state(hub)
}


// ---------------------------------------------------------------------------
// API + websocket handlers
// ---------------------------------------------------------------------------


/// One image uploaded with a chat message.
///
/// The payload is base64 — the browser reads the file and encodes it, which keeps the request a
/// single JSON body (no multipart parsing) and means the bytes arrive exactly as the file holds
/// them. A full `data:` URL is accepted too: the prefix is stripped, and the container is decided
/// by the bytes either way, never by what the client says it is.
#[derive(Debug, Deserialize)]
pub struct UploadedImage {
    /// The image, base64-encoded (with or without a leading `data:<media type>;base64,`).
    pub data: String,
    /// The media type the browser believes it is sending. A hint for diagnostics only.
    #[serde(default)]
    pub media_type: Option<String>,
}

/// How many images one message may carry. A bound, not a policy: every image costs context, and an
/// unbounded upload is a way to fill the window (and the disk) from the composer.
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;

/// The body of `POST /api/workspaces`.
#[derive(Debug, Deserialize)]
pub struct WorkspaceRequest {
    /// The workspace display name.
    pub name: String,
    /// The picked root directory of the workspace.
    pub path: String,
    /// Whether to create that directory when it is not there. The picker asks the operator first
    /// and only then sends this; a request without it never creates anything.
    #[serde(default)]
    pub create: bool,
}

/// The body of `PATCH /api/workspaces/{id}` and `PATCH /api/sessions/{id}`.
#[derive(Debug, Deserialize)]
pub struct NameRequest {
    /// The new display name.
    #[serde(default)]
    pub name: Option<String>,
    /// For sessions: `rename` (default) or `archive`. For workspaces:
    /// `visibility` (sets `listing` / `archived`).
    #[serde(default)]
    pub action: Option<String>,
    /// For workspaces: whether this workspace's sessions may have a screen. Omitted means "leave it
    /// as it is", so the settings dialog can send only what the operator changed.
    #[serde(default)]
    pub desktop: Option<bool>,
    /// For workspaces: the size of its sessions' screens (`"1920x1080"`), validated by the API.
    /// Omitted means "leave it as it is"; `null` is **not** a way to clear it back to the default —
    /// send the default's own `WxH` (`1280x800`) if that is what the operator picked.
    #[serde(default)]
    pub geometry: Option<String>,
    /// For workspaces: whether this workspace's sessions may use the host's GPU devices. Omitted
    /// means "leave it as it is", so the settings dialog can send only what the operator changed.
    #[serde(default)]
    pub gpu: Option<bool>,
    /// For workspaces: the **environment variables** every command in it is given. Omitted means
    /// "leave them as they are"; a list **replaces** the whole set (the dialog sends what is in its
    /// table), so an emptied list is how an operator takes them all away. Each name is validated by
    /// the database: an identifier, unique, and never one of the harness's own (`SYSTEM_*`, the
    /// display's).
    #[serde(default)]
    pub env: Option<Vec<harness_database::EnvVar>>,
    /// For workspaces: whether this workspace's sessions may run virtual machines. Omitted means
    /// "leave it as it is", like every other switch here.
    #[serde(default)]
    pub vm: Option<bool>,
    /// For workspaces: whether this workspace's sessions may run **containers**
    /// (`specs/feature-sandboxed-containers.md` §7.4). Omitted means "leave it as it is".
    #[serde(default)]
    pub containers: Option<bool>,
    /// For workspaces: the images this workspace may run, as the operator writes them (a digest,
    /// `name:tag`, or `repo/*`). A list **replaces** the set; an empty list clears it, which is what
    /// puts a workspace back to "nothing allowed". Omitted means "leave it as it is".
    #[serde(default)]
    pub allowed_images: Option<Vec<harness_database::AllowedImage>>,
    /// For workspaces: whether this workspace's sessions may **manage the harness's images** (pull,
    /// push, build, remove) rather than only run the ones it is allowed. Omitted means "leave it".
    #[serde(default)]
    pub image_admin: Option<bool>,
    /// For workspaces: whether this workspace runs as the operator, with no sandbox at all
    /// (`specs/full-access-specs.md`). The stored value is one of two words — `"enabled"` or
    /// `"disabled"` — and a boolean is accepted here for symmetry with the switches above; omitted
    /// means "leave it as it is". Kept as raw JSON so a typo is refused **by name** by the hub rather
    /// than deserialized away.
    #[serde(default)]
    pub full_access: Option<serde_json::Value>,
}


/// `GET /api/workspaces` — list all workspaces.
/// The container feature's view of a workspace: its switch, its image allow list and whether it may
/// manage the store (`specs/feature-sandboxed-containers.md` §7.4).
///
/// The **database is the authority** — the dialog writes there, the file is what an upgrade reads — so
/// this is a view built from the record every time it is asked for, never a copy that could go stale
/// while an operator is ticking boxes.
impl harness_docker_admin::api::Workspaces for SessionHub {
    fn find(&self, id_or_name: &str) -> Option<harness_docker_admin::policy::WorkspaceView> {
        let workspace = self
            .list_workspaces()
            .into_iter()
            .find(|workspace| workspace.id == id_or_name || workspace.name == id_or_name)?;
        Some(container_workspace_view(&workspace))
    }

    /// Every workspace, for the prunes: the allow list of **each** is what an image prune has to keep.
    fn all(&self) -> Vec<harness_docker_admin::policy::WorkspaceView> {
        self.list_workspaces().iter().map(container_workspace_view).collect()
    }

    /// The reserved admin workspace: the one internal workspace the operator's port always acts in
    /// (`specs/feature-sandboxed-containers.md` §6.1).
    fn admin_default(&self) -> Option<harness_docker_admin::policy::WorkspaceView> {
        self.admin_workspace().map(|workspace| container_workspace_view(&workspace))
    }

    /// Allow an image the workspace itself **created** for that workspace, as a rule the settings
    /// dialog would have written.
    ///
    /// The rule goes through the store first (`AllowRule::add`), which is what records the digest a
    /// reference stood for — the same resolution the dialog's list gets — and then through
    /// `SessionHub::configure_workspace`, so a live deployment's BuildKit daemon is restarted against
    /// the new list exactly as it is when the operator edits the dialog
    /// (`specs/buildkit-support.md` §5.5). One write, one place: this cannot drift from the dialog.
    fn allow_image(&self, workspace: &str, rule: &str) -> Result<(), String> {
        let document = self
            .list_workspaces()
            .into_iter()
            .find(|candidate| candidate.id == workspace || candidate.name == workspace)
            .ok_or_else(|| format!("no workspace '{workspace}' is configured"))?;
        let added = harness_docker_images::AllowRule::add(self.container_images(), rule)?;
        let entry = harness_database::AllowedImage {
            rule: added.rule.clone(),
            digest: added.digest.as_ref().map(|digest| digest.to_string()),
        };
        let mut images = document.allowed_images;
        match images.iter_mut().find(|image| image.rule == entry.rule) {
            // Re-adding a reference re-resolves it: that is how a moved tag is accepted, the same as
            // the dialog's own `AllowList::add`.
            Some(existing) => *existing = entry,
            None => images.push(entry),
        }
        images.sort_by(|a, b| a.rule.cmp(&b.rule));
        self.configure_workspace(
            &document.id,
            WorkspaceSettings { allowed_images: Some(images), ..WorkspaceSettings::default() },
        )
        .map_err(|err| err.message)?;
        Ok(())
    }
}

/// One workspace document as the container policy sees it.
pub fn container_workspace_view(workspace: &harness_database::Workspace) -> harness_docker_admin::policy::WorkspaceView {
    let rules = workspace
        .allowed_images
        .iter()
        .filter_map(|image| {
            // A digest the operator's line recorded is parsed here; one that cannot be is **dropped**
            // with a line rather than silently granted or refused — the API validates on write, so this
            // is the read side of a hand-edited file.
            let digest = match &image.digest {
                None => None,
                Some(text) => match harness_docker_images::Digest::parse(text) {
                    Ok(digest) => Some(digest),
                    Err(err) => {
                        harness_log::warn(
                            "harness-httpd",
                            format!("workspace '{}' allows '{}': {err}", workspace.id, image.rule),
                        );
                        return None;
                    }
                },
            };
            Some(harness_docker_images::AllowRule { rule: image.rule.clone(), digest })
        })
        .collect();
    harness_docker_admin::policy::WorkspaceView {
        reference: harness_docker_containers::WorkspaceRef {
            id: workspace.id.clone(),
            root: std::path::PathBuf::from(&workspace.path),
        },
        // The **effective** switches: a full-access workspace has no containers whatever its stored
        // switches say (`specs/full-access-specs.md` §1.3), and the policy judge must refuse as it would
        // for a workspace that switched them off.
        enabled: workspace.containers_enabled(),
        image_admin: workspace.image_admin_enabled(),
        allow: harness_docker_images::AllowList { rules },
    }
}

/// Where a workspace's container socket lives and where a command finds it inside the sandbox.
pub fn container_socket_paths(db_root: &std::path::Path, workspace: &str) -> (std::path::PathBuf, String) {
    (
        harness_docker_admin::serve::socket_path(&db_root.join("runtime").join("containers"), workspace),
        CONTAINER_SOCKET_INSIDE.to_string(),
    )
}

/// The path a command's `DOCKER_HOST` names: the socket is bound into the sandbox's own `/run`, so this
/// is the **inside** path (`specs/feature-sandboxed-containers.md` §6.1).
pub const CONTAINER_SOCKET_INSIDE: &str = "/run/harness-containers.sock";


/// An `(status, body)` API error in the shape the other endpoints use.
type ApiError = (StatusCode, Json<serde_json::Value>);

/// A `{ status: "error", error }` API error body.
fn api_error(status: StatusCode, error: impl Into<String>) -> ApiError {
    (status, Json(serde_json::json!({ "status": "error", "error": error.into() })))
}


/// A `404` body for an unknown session or goal id.
fn not_found_body(what: &str) -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::NOT_FOUND, Json(serde_json::json!({ "status": "error", "error": format!("{what} not found") })))
}


// ---------------------------------------------------------------------------
// Per-model settings (`models-settings.yml`)
// ---------------------------------------------------------------------------

/// One model the provider currently exposes (best-effort, from `GET /models`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderModel {
    /// The provider's model id.
    pub id: String,
    /// The provider-declared context window, when it carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
}


/// Read a query parameter (`?key=value`) from a URI.
pub(crate) fn query_param(uri: &Uri, key: &str) -> Option<String> {
    let q = uri.query()?;
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = it.next().unwrap_or("");
        let v = it.next().unwrap_or("");
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

/// A minimal percent-decode for query values (session/workspace ids are simple,
/// but directory paths may contain a few percent-encoded bytes).
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Static frontend serving (unchanged behaviour, factored out for reuse/tests)
// ---------------------------------------------------------------------------


/// A `404 Not Found` response.
fn not_found() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .expect("valid response")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
