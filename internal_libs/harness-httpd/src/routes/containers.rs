//! The workspace container surface: the notebook, image pulls, registry settings and the admin/socket answers.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// `GET /api/container-images` — the harness's image catalogue, newest first.
///
/// What an operator needs to decide which images a workspace may run: the digest (immutable, and what a
/// rule is written against), its tags, its size, its platform and the name it declares. A catalogue that
/// cannot be read is an empty list rather than an error: a harness with no store has no images, which is
/// exactly what the dialog should show.
pub(crate) async fn api_list_container_images(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    let store = hub.container_images();
    let images: Vec<serde_json::Value> = store
        .list_images()
        .unwrap_or_else(|err| {
            harness_log::warn("harness-httpd", format!("cannot read the image catalogue: {err}"));
            Vec::new()
        })
        .into_iter()
        .map(|image| {
            serde_json::json!({
                "id": image.id.to_string(),
                "tags": image.refs.iter().map(|reference| reference.to_string()).collect::<Vec<_>>(),
                "name": image.display_name(),
                "size": image.size,
                "platform": image.platform.key(),
                "pulled_at": image.pulled_at,
                "source": image.source_registry,
            })
        })
        .collect();
    Json(serde_json::json!({ "images": images }))
}

/// `GET /api/container-admin` — how to connect a `docker` client to this deployment
/// (`specs/feature-sandboxed-containers.md` §6.1).
///
/// `enabled: false` when the deployment serves no admin port (`--docker-port` unset): the front end
/// says the admin surface is off, rather than showing a context line that could not connect. The
/// paths and the port are the deployment's own, minted and known at start-up, so nothing here is
/// guessed from the request.
pub(crate) async fn api_container_admin(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    match hub.container_admin() {
        Some(endpoint) => Json(serde_json::json!({
            "enabled": true,
            "port": endpoint.port,
            "host": endpoint.host,
            "ca": endpoint.ca,
            "cert": endpoint.cert,
            "key": endpoint.key,
            "context_command": endpoint.context_command,
        })),
        None => Json(serde_json::json!({ "enabled": false })),
    }
}

/// `GET /api/workspaces/{id}/container-socket` — where a workspace's Docker socket is, and what a
/// command inside its sandbox reaches it by (`specs/feature-sandboxed-containers.md` §6.1).
///
/// A workspace with the switch off has no socket, and this says so (`enabled: false`) rather than
/// naming a path that was never bound: the file's absence is the truth the `docker` client would hit.
pub(crate) async fn api_workspace_container_socket(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    let Some(workspace) = hub
        .list_workspaces()
        .into_iter()
        .find(|workspace| workspace.id == id || workspace.name == id)
    else {
        return Json(serde_json::json!({
            "status": "error",
            "error": format!("no workspace '{id}' is configured"),
        }));
    };
    if workspace.full_access_enabled() {
        return Json(serde_json::json!({
            "status": "ok",
            "enabled": false,
            "workspace": workspace.id,
            "reason": harness_database::full_access_refusal(&workspace.name),
        }));
    }
    if !workspace.containers_enabled() {
        return Json(serde_json::json!({
            "status": "ok",
            "enabled": false,
            "workspace": workspace.id,
            "reason": "this workspace's containers switch is off, so it has no Docker socket",
        }));
    }
    let (socket, inside) = container_socket_paths(hub.database().root(), &workspace.id);
    let served = hub.container_socket_served(&workspace.id);
    Json(serde_json::json!({
        "status": "ok",
        "enabled": true,
        "workspace": workspace.id,
        "socket": socket.to_string_lossy(),
        "socket_inside": inside,
        "docker_host": format!("unix://{inside}"),
        "served": served,
    }))
}

/// Resolve one workspace's BuildKit daemon: check that the deployment serves BuildKit at all, that the
/// workspace exists, that its policy allows a **build**, and then start (or reuse) its daemon with the
/// store bridge (`specs/buildkit-support.md` §5.5). One function, so the endpoint and the cache prune
/// judge and start identically.
fn ensure_workspace_buildkit(
    hub: &SessionHub,
    id: &str,
) -> Result<(harness_database::Workspace, harness_docker_build::buildkit::BuildKitEndpoint), String> {
    if !hub.buildkit_enabled() {
        return Err(
            "BuildKit is turned off for this deployment (`--no-buildkit`, RDH_BUILDKIT=false, or \
             `buildkit: false`), so `/_ping` answers `Builder-Version: 1` and a plain `docker build` \
             falls back to a buildx builder container this harness never runs. Turn BuildKit back on — \
             it is the default (`--buildkit`, RDH_BUILDKIT=true, `buildkit: true`) — and this \
             workspace's own rootless `buildkitd` serves `docker build` with no flags"
                .to_string(),
        );
    }
    let workspace = hub
        .list_workspaces()
        .into_iter()
        .find(|workspace| workspace.id == id || workspace.name == id)
        .ok_or_else(|| format!("no workspace '{id}' is configured"))?;
    if workspace.full_access_enabled() {
        return Err(harness_database::full_access_refusal(&workspace.name));
    }
    let Some(manager) = hub.container_manager() else {
        return Err("this deployment was built without the container manager".to_string());
    };
    let view = container_workspace_view(&workspace);
    let resolution = view
        .allow
        .resolve(manager.store())
        .map_err(|err| err.to_string())?;
    if let harness_docker_admin::policy::Decision::Refused(sentence) =
        harness_docker_admin::policy::decide(
            harness_docker_admin::policy::Surface::Workspace,
            Some(&view),
            &resolution,
            &harness_docker_admin::policy::Action::Build,
        )
    {
        return Err(sentence);
    }
    // The store bridge (`specs/buildkit-support.md` §5.5): the workspace's own allowed images are
    // served to its daemon by a read-only registry, and the upstream registries are blocked, so a
    // `FROM` is either in the harness's store or a failure that says to pull it.
    let bridge = harness_docker_build::buildkit::BuildKitBridge {
        pull_through: hub.buildkit_pull_through(),
        store: hub.container_images().clone(),
        allow: view.allow.clone(),
    };
    let endpoint = hub
        .buildkit_supervisor()
        .start_workspace(std::path::Path::new(&workspace.path), Some(&bridge))?;
    Ok((workspace, endpoint))
}

/// `POST /api/workspaces/{id}/buildkit` — start (or reuse) that workspace's rootless BuildKit daemon.
///
/// The BuildKit control API is powerful, so the endpoint is returned only to a workspace that has both
/// the container and image-administrator switches. It is a local Unix socket rather than a TCP port:
/// this is a single-operator service, not a remote BuildKit cluster.
pub(crate) async fn api_workspace_buildkit(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    match ensure_workspace_buildkit(&hub, &id) {
        Ok((workspace, endpoint)) => Json(serde_json::json!({
            "status": "ok",
            "enabled": true,
            "workspace": workspace.id,
            "endpoint": endpoint.endpoint,
            "socket": endpoint.socket_path.to_string_lossy(),
            "buildx_create_command": endpoint.buildx_create_command,
            // The command the operator types. With BuildKit on this deployment's `/_ping` answers
            // `Builder-Version: 2`, so a plain `docker build` is the Docker API's own BuildKit path and
            // needs no builder at all. The `buildx_create_command` beside it is the explicit route for
            // a client that wants it (and the only one when `--no-buildkit` is set).
            "docker_build_command": "docker build -f <Dockerfile> <context>",
            "buildctl_command": format!("buildctl --addr '{}' debug workers", endpoint.endpoint),
            "state_dir": endpoint.state_dir.to_string_lossy(),
            "log": endpoint.log_path.to_string_lossy(),
            "network": "private slirp4netns (outbound Internet; not the workspace tap)",
            "store_bridge": endpoint.store_bridge,
        })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `?keep_storage=<bytes>` for the cache prune: the amount of cache to keep, in bytes.
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct BuildKitPruneQuery {
    #[serde(default)]
    keep_storage: Option<u64>,
}

/// `POST /api/workspaces/{id}/buildkit/prune` — the BuildKit counterpart of `build prune`
/// (`specs/buildkit-support.md` §5.6): run `buildctl prune` inside the workspace's daemon.
///
/// It is a **store** act like a build, so it needs the same image-administrator switch, and the daemon
/// is started (or reused) exactly as the endpoint action starts it. `keep_storage` keeps that many
/// bytes of cache; without it, everything nothing references goes.
pub(crate) async fn api_prune_workspace_buildkit(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    axum::extract::Query(query): axum::extract::Query<BuildKitPruneQuery>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    match ensure_workspace_buildkit(&hub, &id) {
        Ok((workspace, endpoint)) => {
            match hub
                .buildkit_supervisor()
                .prune_workspace(std::path::Path::new(&workspace.path), query.keep_storage)
            {
                Ok(output) => Json(serde_json::json!({
                    "status": "ok",
                    "workspace": workspace.id,
                    "endpoint": endpoint.endpoint,
                    "keep_storage": query.keep_storage,
                    "output": output,
                })),
                Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
            }
        }
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `DELETE /api/workspaces/{id}/buildkit` — stop its daemon but preserve its cache.
pub(crate) async fn api_stop_workspace_buildkit(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    let Some(workspace) = hub
        .list_workspaces()
        .into_iter()
        .find(|workspace| workspace.id == id || workspace.name == id)
    else {
        return Json(serde_json::json!({
            "status": "error",
            "error": format!("no workspace '{id}' is configured"),
        }));
    };
    match hub
        .buildkit_supervisor()
        .stop_workspace(std::path::Path::new(&workspace.path))
    {
        Ok(stopped) => Json(serde_json::json!({ "status": "ok", "stopped": stopped, "workspace": workspace.id })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// The workspace policy view a session's container routes are judged with, or the sentence that says
/// why the session's workspace cannot be read.
///
/// The **workspace** surface, deliberately: the Containers tab is about one workspace's containers, so
/// it is held to exactly what that workspace may do — the same `decide` the unix socket and the agent's
/// tools call. The deployment-wide door, with no switch in front of it, is the admin port (§6.1).
pub(crate) fn container_session_workspace(
    hub: &SessionHub,
    session_id: &str,
) -> Result<harness_docker_admin::policy::WorkspaceView, String> {
    let workspace = hub
        .workspace_for_session(session_id)
        .ok_or_else(|| format!("unknown session '{session_id}'"))?;
    Ok(container_workspace_view(&workspace))
}

/// Judge one action for a session's workspace, answering the policy's own sentence when it refuses.
pub(crate) fn container_session_judge(
    hub: &SessionHub,
    session_id: &str,
    action: &harness_docker_admin::policy::Action,
) -> Result<harness_docker_admin::policy::WorkspaceView, String> {
    // A full-access workspace has no container surface at all: the socket is not served, the tools are
    // filtered out and the tab is not drawn. A caller that reaches the route anyway — a stale page, a
    // `docker` client with the socket still open — is refused with the sentence that names the cause
    // rather than the one that tells them to switch on a feature full access supersedes (`§1.3`).
    if let Some(workspace) = hub.workspace_for_session(session_id) {
        if workspace.full_access_enabled() {
            return Err(harness_database::full_access_refusal(&workspace.name));
        }
    }
    let manager = hub
        .container_manager()
        .ok_or_else(|| "this deployment was built without the container manager".to_string())?;
    let view = container_session_workspace(hub, session_id)?;
    let resolution = view
        .allow
        .resolve(manager.store())
        .map_err(|err| format!("cannot resolve the workspace's allowed images: {err}"))?;
    match harness_docker_admin::policy::decide(
        harness_docker_admin::policy::Surface::Workspace,
        Some(&view),
        &resolution,
        action,
    ) {
        harness_docker_admin::policy::Decision::Allowed => Ok(view),
        harness_docker_admin::policy::Decision::Refused(sentence) => Err(sentence),
    }
}

/// One container as the notebook tab reads it: everything the row shows, and the address only while it
/// holds one.
pub(crate) fn container_row(record: &harness_docker_containers::ContainerRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "name": record.name,
        "image": record.image,
        "state": record.status.as_docker_status(),
        "status": record.status_line(),
        "command": record.command,
        "session": record.session,
        "created": record.created,
        "started_at": record.started_at,
        "finished_at": record.finished_at,
        "exit": record.exit.as_ref().map(|exit| exit.code),
        "volumes": record.volumes,
        "address": record.network.as_ref().map(|network| network.cidr.clone()),
    })
}

/// The query the container routes read: whose containers, how many log lines, and whether the
/// removal takes the volumes. Read with the house `query_param` rather than a derive, because every
/// other route in this file does.
pub(crate) struct ContainerQuery {
    session_id: Option<String>,
    tail: Option<usize>,
    volumes: bool,
}

impl ContainerQuery {
    fn from_uri(uri: &Uri) -> ContainerQuery {
        ContainerQuery {
            session_id: query_param(uri, "session_id").filter(|value| !value.trim().is_empty()),
            tail: query_param(uri, "tail").and_then(|value| value.parse().ok()),
            volumes: matches!(query_param(uri, "volumes").as_deref(), Some("1") | Some("true")),
        }
    }
}

/// `GET /api/containers?session_id=` — the workspace's containers, live.
pub(crate) async fn api_containers(State(hub): State<SessionHub>, uri: Uri) -> Json<serde_json::Value> {
    let query = ContainerQuery::from_uri(&uri);
    let Some(session_id) = query.session_id.clone() else {
        return Json(serde_json::json!({ "status": "error", "error": "the containers route needs a session_id" }));
    };
    let view = match container_session_judge(&hub, &session_id, &harness_docker_admin::policy::Action::ListContainers) {
        Ok(view) => view,
        Err(sentence) => return Json(serde_json::json!({ "status": "error", "error": sentence, "containers": [] })),
    };
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager", "containers": [] }));
    };
    // The workspace's **own** answers, so the tab can offer exactly what this workspace may do: whether
    // the feature is on, whether it is an image administrator (the store's verbs), and the digests it is
    // allowed to run (which is what marks an image in the store as one it cannot use).
    let allowed: Vec<String> = match view.allow.resolve(manager.store()) {
        Ok(resolution) => resolution.allowed.iter().map(|digest| digest.to_string()).collect(),
        Err(err) => {
            harness_log::warn("harness-httpd", format!("cannot resolve the workspace's allowed images: {err}"));
            Vec::new()
        }
    };
    match manager.list(&view.reference) {
        Ok(records) => Json(serde_json::json!({
            "status": "ok",
            "workspace": view.reference.id,
            "enabled": view.enabled,
            "image_admin": view.image_admin,
            "allowed_images": allowed,
            "containers": records.iter().map(container_row).collect::<Vec<_>>(),
        })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err, "containers": [] })),
    }
}

/// `POST /api/containers/{id}/stop` and `/kill` — the two ways to end a container, one answer.
pub(crate) async fn api_container_signal(hub: &SessionHub, query: &ContainerQuery, id: &str, force: bool) -> Json<serde_json::Value> {
    let Some(session_id) = query.session_id.as_deref() else {
        return Json(serde_json::json!({ "status": "error", "error": "the containers route needs a session_id" }));
    };
    let view = match container_session_judge(hub, session_id, &harness_docker_admin::policy::Action::Stop { id: id.to_string() })
    {
        Ok(view) => view,
        Err(sentence) => return Json(serde_json::json!({ "status": "error", "error": sentence })),
    };
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager" }));
    };
    let grace = if force { std::time::Duration::from_secs(0) } else { harness_docker_containers::DEFAULT_GRACE };
    match manager.stop(&view.reference, id, grace) {
        Ok(record) => Json(serde_json::json!({ "status": "ok", "container": container_row(&record) })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

pub(crate) async fn api_container_stop(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    uri: Uri,
) -> Json<serde_json::Value> {
    api_container_signal(&hub, &ContainerQuery::from_uri(&uri), &params.0.0, false).await
}

pub(crate) async fn api_container_kill(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    uri: Uri,
) -> Json<serde_json::Value> {
    api_container_signal(&hub, &ContainerQuery::from_uri(&uri), &params.0.0, true).await
}

/// `DELETE /api/containers/{id}?session_id=&volumes=` — remove it, and its volumes only when asked.
pub(crate) async fn api_container_remove(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    uri: Uri,
) -> Json<serde_json::Value> {
    let query = ContainerQuery::from_uri(&uri);
    let id = params.0.0;
    let Some(session_id) = query.session_id.as_deref() else {
        return Json(serde_json::json!({ "status": "error", "error": "the containers route needs a session_id" }));
    };
    let view = match container_session_judge(&hub, session_id, &harness_docker_admin::policy::Action::Remove { id: id.clone() }) {
        Ok(view) => view,
        Err(sentence) => return Json(serde_json::json!({ "status": "error", "error": sentence })),
    };
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager" }));
    };
    match manager.remove(&view.reference, &id, query.volumes) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "removed": id })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `GET /api/containers/{id}/logs?session_id=&tail=` — what the container wrote.
pub(crate) async fn api_container_logs(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    uri: Uri,
) -> Json<serde_json::Value> {
    let query = ContainerQuery::from_uri(&uri);
    let id = params.0.0;
    let Some(session_id) = query.session_id.as_deref() else {
        return Json(serde_json::json!({ "status": "error", "error": "the containers route needs a session_id" }));
    };
    let view = match container_session_judge(&hub, session_id, &harness_docker_admin::policy::Action::Logs { id: id.clone() }) {
        Ok(view) => view,
        Err(sentence) => return Json(serde_json::json!({ "status": "error", "error": sentence })),
    };
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager" }));
    };
    match manager.logs(&view.reference, &id, query.tail) {
        Ok(text) => Json(serde_json::json!({ "status": "ok", "logs": text })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ImagePullRequest {
    session_id: String,
    image: String,
}

/// `POST /api/container-images/pull` — the operator's own front end pulling, in process.
///
/// Judged as the **workspace** surface: only an image administrator may pull (§7.4), which is the
/// switch the operator ticks for exactly this. The registry client runs in this request, so the answer
/// carries what it did — and the pull's own note that a pulled image is not runnable until a workspace
/// is allowed it.
pub(crate) async fn api_container_image_pull(State(hub): State<SessionHub>, Json(req): Json<ImagePullRequest>) -> Json<serde_json::Value> {
    if let Err(sentence) = container_session_judge(
        &hub,
        &req.session_id,
        &harness_docker_admin::policy::Action::Pull { reference: req.image.clone() },
    ) {
        return Json(serde_json::json!({ "status": "error", "error": sentence }));
    }
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager" }));
    };
    let Ok(reference) = harness_docker_images::ImageRef::parse(&req.image) else {
        return Json(serde_json::json!({ "status": "error", "error": format!("'{}' is not an image reference", req.image) }));
    };
    let client = match harness_docker_images::RegistryClient::new() {
        Ok(client) => client,
        Err(err) => return Json(serde_json::json!({ "status": "error", "error": err })),
    };
    let credentials = manager.store().credentials_for(&reference);
    match client
        .pull(manager.store(), &reference, &harness_docker_images::Platform::host(), credentials.as_ref())
        .await
    {
        Ok(report) => Json(serde_json::json!({
            "status": "ok",
            "image": report.document.id.to_string(),
            "reference": report.reference.to_string(),
            "stored_blobs": report.stored_blobs,
            "reused_blobs": report.reused_blobs,
            "note": "a pulled image is not runnable until a workspace is allowed it (the Images tab)",
        })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `DELETE /api/container-images/{digest}?session_id=` — remove an image from the store.
pub(crate) async fn api_container_image_remove(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    uri: Uri,
) -> Json<serde_json::Value> {
    let name = params.0.0;
    let Some(session_id) = ContainerQuery::from_uri(&uri).session_id else {
        return Json(serde_json::json!({ "status": "error", "error": "removing an image needs a session_id" }));
    };
    let Some(manager) = hub.container_manager() else {
        return Json(serde_json::json!({ "status": "error", "error": "no container manager" }));
    };
    let digest = match manager.store().resolve_selector(&name) {
        Ok(Some(digest)) => digest,
        Ok(None) => return Json(serde_json::json!({ "status": "error", "error": format!("no image '{name}' is in the store") })),
        Err(err) => return Json(serde_json::json!({ "status": "error", "error": err })),
    };
    match container_session_judge(
        &hub,
        &session_id,
        &harness_docker_admin::policy::Action::RemoveImage { reference: name.clone() },
    ) {
        Ok(_) => {}
        Err(sentence) => return Json(serde_json::json!({ "status": "error", "error": sentence })),
    }
    match manager.store().remove_image(&digest) {
        Ok(true) => {
            let collected = manager.store().garbage_collect().unwrap_or_default();
            Json(serde_json::json!({ "status": "ok", "removed": digest.to_string(), "blobs_reclaimed": collected.len() }))
        }
        Ok(false) => Json(serde_json::json!({ "status": "error", "error": format!("no image '{name}' is in the store") })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `GET /api/registries` — the registries this deployment declared.
///
/// The credentials come back as they were **written** (`${GHCR_TOKEN}`), never expanded: the value
/// lives in the harness's environment and has no business travelling to a browser. `password_set` says
/// whether one is configured at all, which is what the modal needs to show.
pub(crate) async fn api_list_registries(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    let list = match hub.container_images().registries() {
        Ok(list) => list,
        Err(err) => return Json(serde_json::json!({ "status": "error", "error": err, "registries": [] })),
    };
    let registries: Vec<serde_json::Value> = list
        .registries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "url": entry.url,
                "username": entry.username,
                "password": entry.password,
                "password_set": entry.password.is_some(),
                "host": entry.host(),
            })
        })
        .collect();
    Json(serde_json::json!({ "status": "ok", "registries": registries }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct RegistryRequest {
    name: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// `POST /api/registries` — add or replace one, by name.
pub(crate) async fn api_save_registry(State(hub): State<SessionHub>, Json(req): Json<RegistryRequest>) -> Json<serde_json::Value> {
    let path = hub.container_images().root().join("registries.yml");
    let mut list = match harness_docker_images::RegistryList::load(&path) {
        Ok(list) => list,
        Err(err) => return Json(serde_json::json!({ "status": "error", "error": err })),
    };
    let blank = |value: Option<String>| value.map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    let entry = harness_docker_images::Registry {
        name: req.name.trim().to_string(),
        url: blank(req.url),
        username: blank(req.username),
        password: blank(req.password),
    };
    if let Err(err) = list.upsert(entry.clone()) {
        return Json(serde_json::json!({ "status": "error", "error": err }));
    }
    match list.save(&path) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "registry": { "name": entry.name, "url": entry.url, "username": entry.username, "password_set": entry.password.is_some() } })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `DELETE /api/registries/{name}` — forget one.
pub(crate) async fn api_delete_registry(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let name = params.0.0;
    let path = hub.container_images().root().join("registries.yml");
    let mut list = match harness_docker_images::RegistryList::load(&path) {
        Ok(list) => list,
        Err(err) => return Json(serde_json::json!({ "status": "error", "error": err })),
    };
    if !list.remove(&name) {
        return Json(serde_json::json!({ "status": "error", "error": format!("no registry '{name}' is configured") }));
    }
    match list.save(&path) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "removed": name })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}
