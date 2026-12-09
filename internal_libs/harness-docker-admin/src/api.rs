//! The **Docker API subset**, over the manager and the store, behind [`crate::policy::decide`].
//!
//! One router serves both surfaces: the admin port (`Surface::Admin`) and a workspace's unix socket
//! (`Surface::Workspace`), and the only thing that differs is the policy it is given and where the
//! workspace comes from — the operator's port always acts in the reserved admin workspace, a workspace
//! socket *is* one.
//!
//! What the handlers do beyond the policy is the part a client actually feels: they parse the Docker
//! request into the facts a policy needs (collecting the fields that would escape the workspace as
//! **sentences**), answer in the shapes the CLI reads, and turn every refusal into
//! `{"message": "…"}` — because the Docker client prints `message` verbatim, so our sentences reach the
//! person who asked.

mod build;
mod buildkit_proxy;
mod buildkit_session;
mod containers;
mod errors;
mod events;
mod exec;
mod images;
mod logs;
mod prune;
mod query;
mod stats;
mod volumes;

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use base64::Engine as _;
use harness_docker_containers::{normalize_name, ContainerManager, CreateRequest, VolumeMount, WorkspaceRef};
use harness_docker_images::{AllowList, Digest, ImageRef, Resolution};
/// A field the Docker client may send as **`null`**, which is not the same as omitting it.
///
/// One implementation for the whole feature, in `harness-docker-images::json`, because the dialect fact
/// is Docker's rather than this handler's: a **create request** carries `"Env":null`, `"Labels":null`,
/// `"Binds":null` and an **image configuration** carries `"Entrypoint":null` (`ubuntu:22.04`), and both
/// were refused with the same *"invalid type: null, expected a sequence"* until they were read this way.
use harness_docker_images::json::null_default;
use serde::Deserialize;
use serde_json::json;

use crate::policy::{decide, Action, Decision, Surface, WorkspaceView};
use build::*;
use containers::*;
use errors::*;
use events::*;
use exec::*;
use images::*;
use logs::*;
use prune::*;
use query::*;
use stats::*;
use volumes::*;

/// How long a stop waits between SIGTERM and SIGKILL when the client does not say.
const DEFAULT_STOP_GRACE: Duration = Duration::from_secs(10);

/// Where a workspace comes from: the deployment's workspace store. The admin surface names one per
/// request; a workspace socket is given its own when it is bound.
pub trait Workspaces: Send + Sync {
    /// The workspace with this id (a uuid), or with its name.
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView>;

    /// Every workspace in the deployment.
    ///
    /// A **prune** needs them all: the store behind it is shared, and an image another workspace's allow
    /// list names is a promise this deployment made, not free space. There is no default implementation on
    /// purpose — a surface that cannot answer must say so rather than prune blind.
    fn all(&self) -> Vec<WorkspaceView>;

    /// The workspace the **admin surface** uses when a client names none: the deployment's reserved
    /// admin workspace (`specs/feature-sandboxed-containers.md` §6.1).
    ///
    /// The default — `None` — keeps the older behaviour: a header-less admin request is refused with
    /// the sentence that says the deployment has no reserved admin workspace. A deployment that keeps the reserved
    /// workspace answers with it, which is what lets an operator's `docker` drive containers without
    /// a custom header.
    fn admin_default(&self) -> Option<WorkspaceView> {
        None
    }

    /// Record one **allow rule** for a workspace, persisted, answering why not when it cannot.
    ///
    /// This is what an image administrator's own pull, build, load or commit needs. The workspace did
    /// the work and the image is in the store, so making the operator retype the reference in the
    /// settings dialog before the image can run is busywork with a footgun in it — the dialog is a
    /// *second* switch, and forgetting it looks exactly like the feature not working. The rule is the
    /// text the operator would have written (`busybox:1.36`, or a digest for an untagged build), and
    /// the implementation resolves it against the store the way the dialog's rules are resolved, so a
    /// reference records the digest it stood for.
    ///
    /// A surface that cannot change a workspace refuses (the default), and the caller reports that as
    /// a **note** rather than failing: the image really is in the store either way.
    fn allow_image(&self, workspace: &str, _rule: &str) -> Result<(), String> {
        Err(format!("this surface cannot change workspace '{workspace}'"))
    }
}

/// Allow the image(s) a workspace just **created** for that workspace, and answer the note a caller
/// puts in its answer.
///
/// Only an **image administrator** gets this: it is the workspace the operator already trusted with
/// the store, and every door here is gated on that switch, so the image it just pulled or built is
/// runnable in it right away. A workspace that is not one is told what it always was — the operator
/// decides — because its pull or build was refused before it got here.
pub fn allow_the_images_it_created(
    workspaces: &dyn Workspaces,
    workspace: &WorkspaceView,
    rules: &[String],
) -> String {
    if !workspace.image_admin {
        return "the image is in the store; a workspace may run it only when it is on that workspace's allowed list"
            .to_string();
    }
    let mut allowed: Vec<&str> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    for rule in rules {
        match workspaces.allow_image(&workspace.reference.id, rule) {
            Ok(()) => allowed.push(rule),
            Err(reason) => refused.push(format!("'{rule}': {reason}")),
        }
    }
    if refused.is_empty() {
        return match allowed.as_slice() {
            [] => "nothing new was stored, so there was nothing to allow".to_string(),
            [one] => format!(
                "the image is in the store and allowed for this workspace ('{one}'), so it can run here right away"
            ),
            many => format!(
                "the images are in the store and allowed for this workspace ({}), so they can run here right away",
                many.join(", ")
            ),
        };
    }
    let why = refused.join("; ");
    if allowed.is_empty() {
        format!(
            "the image is in the store, but it could not be added to this workspace's allowed list ({why}); allow it in the \
             workspace's settings to run it"
        )
    } else {
        format!(
            "the image is in the store and allowed for this workspace ({}), but {} could not be added; allow that one in the \
             workspace's settings to run it",
            allowed.join(", "),
            why
        )
    }
}

/// [`allow_the_images_it_created`] for the common case: one image, named by the reference the client
/// used (or by its digest, when it named no tag).
pub fn allow_the_image_it_created(workspaces: &dyn Workspaces, workspace: &WorkspaceView, rule: &str) -> String {
    allow_the_images_it_created(workspaces, workspace, &[rule.to_string()])
}

/// What the front end says about the deployment's **admin port** (`specs/feature-sandboxed-containers.md`
/// §6.1), so an operator gets the `docker context create` line with the deployment's real paths.
///
/// `None` anywhere this is carried means the deployment serves no admin port: `/api/container-admin`
/// answers `{ "enabled": false }` rather than a line that would not work.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AdminEndpoint {
    /// The port the admin listener is bound to.
    pub port: u16,
    /// The host a client should name. The unspecified address is never one to connect to, so a
    /// deployment bound to every interface is named by the address its operator would use.
    pub host: String,
    /// The CA a client trusts (the deployment's own CA file).
    pub ca: String,
    /// The client certificate the admin port accepts.
    pub cert: String,
    /// Its private key.
    pub key: String,
    /// The one-line setup, exactly what the operator pastes.
    pub context_command: String,
}

/// What the server needs: the manager, the workspaces, and which surface it is.
pub struct Admin {
    pub manager: Arc<ContainerManager>,
    pub workspaces: Arc<dyn Workspaces>,
    pub surface: Surface,
    /// The workspace a workspace socket belongs to. `None` on the admin surface, which names one per
    /// request instead.
    pub workspace: Option<String>,
    /// The `exec`s a client created and has not finished: the Docker API's two-step handshake
    /// (`POST /containers/{id}/exec`, then `POST /exec/{id}/start`), which is the only shape
    /// `docker exec` speaks.
    execs: Mutex<BTreeMap<String, PendingExec>>,
    /// Whether a build may pull a base image the store does not hold (`--no-buildkit-pull-through`).
    /// The store is the daemon's registry mirror either way, so it is the first source.
    buildkit_pull_through: bool,
    /// The per-workspace BuildKit supervisor the **h2c hijacks** (`POST /grpc`, `POST /session`) reach.
    /// `None` on an embedder that did not supply one; `buildkit_enabled` is the deployment's
    /// `--buildkit` switch (on by default), and both together decide whether `/_ping` advertises
    /// `Builder-Version: 2` and whether the hijacks proxy to a daemon.
    buildkit: Option<Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor>>,
    buildkit_enabled: bool,
}

/// One `exec` between its creation and its end, as the API needs to remember it.
///
/// The **workspace view** is kept, not just its id: the start is judged by the same policy the create
/// was, with the same switch and the same allow list, so an operator who turns the feature off in
/// between gets a refusal rather than a command in a container they have just disowned.
struct PendingExec {
    container: String,
    reference: WorkspaceRef,
    view: WorkspaceView,
    command: Vec<String>,
    /// `NAME=value` pairs the client passed (`docker exec -e`), applied over the container's own
    /// environment when the command runs.
    env: Vec<String>,
    tty: bool,
    /// The helper process's pid, once it is running — what a `resize` is addressed to.
    helper: Option<u32>,
    /// How it ended, once it has: what `GET /exec/{id}/json` answers with.
    exit: Option<i32>,
    started: bool,
}

impl Admin {
    /// One deployment's admin surface.
    pub fn new(
        manager: Arc<ContainerManager>,
        workspaces: Arc<dyn Workspaces>,
        surface: Surface,
        workspace: Option<String>,
    ) -> Admin {
        Admin {
            manager,
            workspaces,
            surface,
            workspace,
            execs: Mutex::new(BTreeMap::new()),
            buildkit: None,
            buildkit_enabled: false,
            buildkit_pull_through: true,
        }
    }

    /// Give the deployment its **BuildKit supervisor** and say whether that path is switched on
    /// (`specs/buildkit-support.md`): the one call the app makes so `/_ping` can advertise BuildKit and
    /// `POST /grpc`/`POST /session` can proxy to a workspace's rootless daemon. Without it (an embedder
    /// or a test) the surface stays exactly what it was: `Builder-Version: 1` and a refusal.
    pub fn with_buildkit(
        mut self,
        supervisor: Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor>,
        enabled: bool,
    ) -> Admin {
        self.buildkit = Some(supervisor);
        self.buildkit_enabled = enabled;
        self
    }

    /// Say whether a build may pull a base image the **store does not hold** (`specs/buildkit-support.md`
    /// §5.5). Either way the store is the daemon's registry mirror and therefore the first source; on a
    /// miss this decides between the registries the operator configured and a sentence.
    pub fn with_buildkit_pull_through(mut self, pull_through: bool) -> Admin {
        self.buildkit_pull_through = pull_through;
        self
    }

    /// Whether this deployment serves the real BuildKit path. `/_ping` says `Builder-Version: 2` when
    /// it does, which is what makes a `docker` client take the daemon's BuildKit route.
    pub fn buildkit_enabled(&self) -> bool {
        self.buildkit_enabled
    }

    /// Start (or reuse) one workspace's rootless BuildKit daemon and answer its endpoint, with the
    /// **store bridge** the Build API route uses too (`specs/buildkit-support.md` §5.5): the daemon's
    /// `FROM` comes from the harness's own store and the upstream registries are blocked for it.
    ///
    /// This is where the h2c hijacks get their address. It is deliberately the *same* supervisor the
    /// front-end route uses, so a build started with `docker build` and one started from the Containers
    /// tab share one daemon, one cache and one socket.
    pub(crate) fn ensure_buildkit(
        &self,
        view: &WorkspaceView,
    ) -> Result<harness_docker_build::buildkit::BuildKitEndpoint, String> {
        if !self.buildkit_enabled {
            return Err(
                "BuildKit is turned off for this deployment (`--no-buildkit`, RDH_BUILDKIT=false, or \
                 `buildkit: false`), so `/_ping` answers `Builder-Version: 1` and a plain `docker build` \
                 falls back to a buildx builder container this harness never runs. Turn BuildKit back on \
                 — it is the default (`--buildkit`, RDH_BUILDKIT=true, `buildkit: true`) — and a plain \
                 `docker build -f <Dockerfile> .` is served by this API itself"
                    .to_string(),
            );
        }
        let Some(supervisor) = &self.buildkit else {
            return Err("this deployment was built without the BuildKit supervisor".to_string());
        };
        let bridge = harness_docker_build::buildkit::BuildKitBridge {
            store: self.manager.store().clone(),
            allow: view.allow.clone(),
            pull_through: self.buildkit_pull_through,
        };
        supervisor.start_workspace(&view.reference.root, Some(&bridge))
    }
}

impl Admin {
    /// The workspace a request is for.
    ///
    /// **The surface decides, and only the surface.** A workspace socket is its own workspace — a
    /// container a command in that workspace asks for belongs to it (requirement 11), and the client
    /// cannot name another. The **operator's port** always acts in the deployment's reserved **admin
    /// workspace** (§6.1): one internal workspace, created at start-up and not listed, which is what makes
    /// a plain `docker` on that port work with nothing to configure.
    ///
    /// The `x-harness-workspace` header this used to read is **refused by name** rather than ignored: it
    /// cannot work where it matters anyway (buildx's own client, which every BuildKit call comes from,
    /// never forwards a custom header — measured), and a client that names a workspace and silently gets
    /// another one is the worst of both. A workspace is reached through **its own socket**, which is what
    /// a command in that workspace and the agent's container tools already use.
    fn workspace_for(&self, headers: &HeaderMap) -> Result<WorkspaceView, Response> {
        match self.surface {
            Surface::Workspace => {
                let id = self.workspace.clone().ok_or_else(|| {
                    refusal("this socket does not belong to a workspace; a container socket is bound per workspace")
                })?;
                self.workspaces.find(&id).ok_or_else(|| {
                    not_found(&format!("no workspace '{id}' is configured; this socket belongs to one that is gone"))
                })
            }
            Surface::Admin => {
                if let Some(wanted) = headers.get("x-harness-workspace").and_then(|value| value.to_str().ok()) {
                    return Err(bad_request(&format!(
                        "this port always acts in the deployment's reserved admin workspace, so the \
                         x-harness-workspace header ('{wanted}') is not read any more; a workspace is reached through \
                         its own container socket, which is what a command in it and the agent's container tools use"
                    )));
                }
                self.workspaces.admin_default().ok_or_else(|| {
                    bad_request(
                        "this deployment has no reserved admin workspace, so the operator's port has nothing to act \
                         in; start the harness so it can create one",
                    )
                })
            }
        }
    }

    /// Whether this is the **operator's port** (`Surface::Admin`) rather than a workspace socket.
    pub(crate) fn is_admin_surface(&self) -> bool {
        self.surface == Surface::Admin
    }

    /// The note a door adds to its answer after the workspace **created** an image: the image was
    /// allowed for the workspace that made it, when that workspace may administer images.
    pub(crate) fn note_the_created_image(&self, workspace: &WorkspaceView, rule: &str) -> String {
        allow_the_image_it_created(self.workspaces.as_ref(), workspace, rule)
    }

    /// Whether a **path bind** may leave a workspace root.
    ///
    /// The **operator's port** is the operator: a `-v /anywhere:/x` on it may name any host path, whichever
    /// workspace the request belongs to (and it is always the reserved admin workspace it acts in). A
    /// **workspace socket** is the workspace, so its binds are
    /// confined to its own root — which is where the boundary matters, because that is the surface a
    /// sandboxed command and the agent's own `container_create` reach
    /// (`specs/feature-sandboxed-containers.md` §7.3).
    pub(crate) fn binds_may_leave_the_workspace(&self) -> bool {
        self.is_admin_surface()
    }

    /// The allow list of a workspace, resolved against the store — what the policy is given.
    fn resolution(&self, workspace: &WorkspaceView) -> Result<Resolution, Response> {
        workspace
            .allow
            .resolve(self.manager.store())
            .map_err(|err| internal(&format!("cannot resolve the workspace's allowed images: {err}")))
    }

    /// Run one action through the policy, answering the refusal when it is refused.
    fn judge(&self, workspace: &WorkspaceView, action: &Action) -> Result<(), Response> {
        let resolution = self.resolution(workspace)?;
        match decide(self.surface, Some(workspace), &resolution, action) {
            Decision::Allowed => Ok(()),
            Decision::Refused(sentence) => Err(refusal(&sentence)),
        }
    }
}

/// The API version we answer, and the oldest we still speak. A `docker` client reads these from
/// `/_ping` and its own default, whichever is lower — which is what keeps a v29 client (whose default is
/// far ahead of us) talking the subset we actually serve.
pub const API_VERSION: &str = "1.43";
pub const MIN_API_VERSION: &str = "1.24";

/// The router both surfaces are served with.
///
/// The same table is mounted twice: plain, and under `/v<API_VERSION>`. A real `docker` client versions
/// every path (`/v1.43/containers/json`) — it reads `API-Version` from `/_ping` and uses it — so the
/// version is a **routing** concern, not a middleware one: axum picks the route before any
/// `Router::layer` middleware runs, and a layer can therefore only rewrite a path that has already
/// missed every route. Nesting is what makes the prefixed paths match. A client that forces another
/// version (`DOCKER_API_VERSION`) gets the by-name refusal below rather than a silent success.
pub fn router(admin: Arc<Admin>) -> Router {
    let routes = routes(admin);
    routes.clone().nest(&format!("/v{API_VERSION}"), routes)
}

/// The route table itself, with the state applied.
fn routes(admin: Arc<Admin>) -> Router {
    Router::new()
        .route("/_ping", get(ping))
        .route("/version", get(version))
        // A repository has **slashes** (`ghcr.io/owner/app`), and axum's `{name}` matches one path
        // segment — so the verbs whose *name* is a repository are also reachable through a wildcard whose
        // tail is the verb. Static routes and the single-segment `{name}` are more specific and win, so
        // `alpine:3.20` keeps the routes it has always had.
        // **Every** image route whose *name* is a repository lives behind one wildcard, because a
        // repository has slashes (`ghcr.io/owner/app`) and axum's `{name}` matches a single segment:
        // the tail is the verb and everything before it is the name — Docker's own API says
        // `{name:.*}` for the same reason, and a router cannot hold a parameter and a wildcard at one
        // position. The static routes above (`json`, `create`, `load`, `get`, `search`, `prune`) are
        // more specific and keep winning.
        .route("/images/{*rest}", get(image_route).post(image_route).delete(image_route))
        .route("/info", get(info))
        .route("/events", get(events))
        .route("/volumes", get(volumes))
        .route("/volumes/create", post(create_volume))
        .route("/volumes/{name}", get(inspect_volume).delete(remove_volume))
        .route("/images/json", get(images))
        .route("/images/create", post(pull))
        // `load`, `search` and `prune` are named **routes** rather than left to the fallback, because the
        // `/images/{name}` removal route would otherwise answer them a bare `405` with no body: the CLI
        // then prints its own *"request returned 405 Method Not Allowed … check if the server supports
        // the requested API version"* instead of our sentence (measured), which is exactly the silent
        // failure the API's contract rules out. Each is judged by the policy and then says what it is.
        .route("/images/load", post(load_image))
        .route("/images/search", get(search_images))
        .route("/images/prune", post(prune_images))
        .route("/containers/prune", post(prune_containers))
        .route("/volumes/prune", post(prune_volumes))
        .route("/build/prune", post(prune_builds))
        .route("/networks/prune", post(prune_networks))
        .route("/commit", post(commit_container))
        // `docker save` asks for `/images/get?names=…` — one archive for however many images. This is a
        // single-segment `/images/…` path too, so it needs its own route for the same reason `load` does.
        .route("/images/get", get(save_images))
        .route("/build", post(build))
        // The **real BuildKit path** (`specs/buildkit-support.md` §4): a `docker` client that reads
        // `Builder-Version: 2` from `/_ping` derives its BuildKit client from `POST /grpc` (proxied to
        // the workspace's rootless `buildkitd`) and runs its session server on `POST /session` (bridged
        // to that daemon's `Control.Session` stream). Two h2c hijacks, one real BuildKit.
        .route("/grpc", post(buildkit_grpc))
        .route("/session", post(buildkit_session))
        .route("/containers/json", get(containers))
        .route("/containers/create", post(create))
        .route("/containers/{id}/json", get(inspect))
        .route("/containers/{id}/logs", get(logs))
        .route("/containers/{id}/archive", get(archive_get).put(archive_put).head(archive_head))
        .route("/containers/{id}/attach", post(attach))
        .route("/containers/{id}/resize", post(resize))
        .route("/containers/{id}/start", post(start))
        .route("/containers/{id}/stop", post(stop))
        .route("/containers/{id}/kill", post(kill))
        .route("/containers/{id}/restart", post(restart))
        .route("/containers/{id}/wait", post(wait))
        .route("/containers/{id}/exec", post(exec_create))
        // The Docker API's two-step `exec`: create an instance, then start it. `docker exec` needs both,
        // and `-i`/`-it` need the start to **upgrade** the connection (the client then streams bytes both
        // ways); `-t` needs the command to have a pty inside the container.
        .route("/exec/{id}/start", post(exec_start))
        .route("/exec/{id}/json", get(exec_inspect))
        .route("/exec/{id}/resize", post(exec_resize))
        // Docker's own path for `docker diff` is `/changes` — the CLI asks for exactly that — so the
        // handler lives there. It used to be routed at `/diff`, which the real client never asks for
        // (measured: `docker diff` answered *"the harness does not implement GET
        // /containers/<id>/changes"*), so the path, not the implementation, was the bug.
        .route("/containers/{id}/changes", get(changes))
        .route("/containers/{id}/top", get(top))
        .route("/containers/{id}/stats", get(stats))
        .route("/containers/{id}/port", get(port))
        .route("/containers/{id}", delete(remove))
        // Everything else is refused **by name**: a client that asked for an endpoint we do not serve
        // must be told which one, never given a silent success.
        .fallback(fallback)
        .with_state(admin)
}

// ------------------------------------------------------------------ the verbs

async fn ping(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    // A **workspace socket** judges its own ping: a workspace whose `containers` switch is off is refused
    // everything, this included. The operator's port answers the negotiation itself, because **the
    // workspace does not matter for it** — and a refusal here costs the client the version it needs:
    // measured, a `docker` client whose `/_ping` is refused falls back to its own (newer) API version and
    // reports *"the harness does not implement GET /v1.54/containers/json"* instead of the sentence that
    // was actually sent. The port's routes still refuse what they cannot honour, with the reason.
    if !admin.is_admin_surface() {
        let workspace = match admin.workspace_for(&headers) {
            Ok(workspace) => workspace,
            Err(response) => return response,
        };
        if let Err(response) = admin.judge(&workspace, &Action::Ping) {
            return response;
        }
    }
    // The headers are the negotiation: a client that reads `API-Version` here uses it instead of its own
    // (newer) default, so a v29 `docker` CLI asks for the subset we serve rather than 1.54's.
    //
    // **`Builder-Version: 2` when the deployment serves BuildKit** (`--buildkit`, on by default): it is
    // what makes a `docker` client derive its BuildKit client from the daemon's `/grpc` hijack, so a
    // plain `docker build -f …` works with no flags (`specs/buildkit-support.md` §4.4). When BuildKit is
    // off it stays `1`, honestly: the surface does not answer the BuildKit path then, and advertising it
    // would send every build into a refusal.
    let builder_version = if admin.buildkit_enabled() { "2" } else { "1" };
    (
        StatusCode::OK,
        [
            ("content-type", "text/plain; charset=utf-8"),
            ("api-version", API_VERSION),
            ("docker-experimental", "false"),
            ("builder-version", builder_version),
        ],
        "OK",
    )
        .into_response()
}

async fn version(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Version) {
        return response;
    }
    // The API version the client asks with, and the minimum we answer. A client that asks for more than
    // we know is refused client-side, which is why these two numbers decide whether anything else works.
    axum::Json(json!({
        "Version": env!("CARGO_PKG_VERSION"),
        "ApiVersion": API_VERSION,
        "MinAPIVersion": MIN_API_VERSION,
        "GitCommit": "",
        "GoVersion": "",
        "Os": "linux",
        "Arch": "amd64",
        "KernelVersion": "",
        "BuildTime": "",
    }))
    .into_response()
}

async fn fallback(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    let sentence = format!(
        "the harness does not implement {method} {}; the Docker API subset it serves is version, _ping, images \
         (json, create, load, get, tag, rm, prune), build, commit, and containers (create, attach, start, stop, kill, restart, \
         wait, logs, inspect, exec, rm, prune)",
        uri.path()
    );
    not_implemented(&sentence)
}

// --------------------------------------------------- the helpers the tools call in process

/// The allow list a workspace view carries, for a caller that needs it directly (the tools, which call
/// the same policy in process).
pub fn allow_list(view: &WorkspaceView) -> &AllowList {
    &view.allow
}

/// The reference a digest belongs to, for a listing that wants names rather than digests.
pub fn reference_of(store: &harness_docker_images::ImageStore, digest: &Digest) -> Option<String> {
    store.get_image(digest).ok().and_then(|image| image.refs.first().map(ImageRef::to_string))
}

/// The workspace a container belongs to, as a scope check for a caller holding a record.
pub fn scope_of(record: &harness_docker_containers::ContainerRecord) -> &str {
    &record.workspace
}
