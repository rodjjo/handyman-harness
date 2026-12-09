//! Volume verbs: list, create, inspect, remove, and the volume JSON shape.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// The query `docker volume ls` and `docker volume rm` send.
#[derive(Debug, Deserialize)]
pub(crate) struct VolumeQuery {
    /// The client's filters (`dangling`, `label`, `driver`): none of them is applied here yet, and a
    /// filter that were ignored would answer a different question than the caller asked.
    #[serde(default)]
    filters: Option<String>,
    #[serde(default)]
    force: Option<String>,
}

/// The body `docker volume create` sends.
#[derive(Debug, Deserialize)]
pub(crate) struct CreateVolume {
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "Driver", default)]
    driver: Option<String>,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

/// `GET /volumes` — `docker volume ls`: the workspace's own named volumes.
pub(crate) async fn volumes(State(admin): State<Arc<Admin>>, headers: HeaderMap, Query(query): Query<VolumeQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Some(filters) = query.filters.filter(|filters| !filters.trim().is_empty() && filters.trim() != "{}") {
        return bad_request(&format!("volume filters ('{filters}') are not implemented yet in this build: the list is the whole workspace"));
    }
    if let Err(response) = admin.judge(&workspace, &Action::Volume) {
        return response;
    }
    match admin.manager.volumes(&workspace.reference) {
        Ok(volumes) => axum::Json(json!({
            "Volumes": volumes.iter().map(volume_json).collect::<Vec<_>>(),
            "Warnings": [],
        }))
        .into_response(),
        Err(err) => internal(&err),
    }
}

/// `POST /volumes/create` — `docker volume create`.
pub(crate) async fn create_volume(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    body: Option<axum::Json<CreateVolume>>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Volume) {
        return response;
    }
    let request = body.map(|axum::Json(request)| request).unwrap_or(CreateVolume { name: None, driver: None, labels: None });
    if let Some(driver) = request.driver.as_deref().filter(|driver| !driver.is_empty() && *driver != "local") {
        return bad_request(&format!(
            "the driver '{driver}' is not implemented yet in this build: a volume is a directory of the workspace,              which is the `local` driver"
        ));
    }
    if request.labels.as_ref().map(|labels| !labels.is_empty()).unwrap_or(false) {
        return bad_request("labels on a volume are not stored yet in this build: a volume is a directory of the workspace");
    }
    // Docker invents a name when the caller gives none, and so does this (32 hex characters, the shape a
    // generated name has).
    let name = request
        .name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    match admin.manager.create_named_volume(&workspace.reference, &name) {
        Ok(volume) => (StatusCode::CREATED, axum::Json(volume_json(&volume))).into_response(),
        Err(err) => bad_request(&err),
    }
}

/// `GET /volumes/{name}` — `docker volume inspect`.
pub(crate) async fn inspect_volume(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Volume) {
        return response;
    }
    match admin.manager.volume(&workspace.reference, &name) {
        Ok(volume) => axum::Json(volume_json(&volume)).into_response(),
        Err(err) => not_found(&err),
    }
}

/// `DELETE /volumes/{name}` — `docker volume rm`; a volume a container still mounts is a 409 with the
/// container's name in the sentence.
pub(crate) async fn remove_volume(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<VolumeQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Volume) {
        return response;
    }
    // `-f`: remove it even while a container mounts it, which is what Docker's `force` means. The
    // container keeps the mount it already has (the kernel does not take it away); what changes is that
    // the next container to ask for this volume gets a new, empty one.
    let force = query.force.as_deref().map(truthy).unwrap_or(false);
    match admin.manager.remove_named_volume(&workspace.reference, &name, force) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) if err.contains("is in use by") => conflict(&err),
        Err(err) => not_found(&err),
    }
}

/// A volume in the shape the Docker client reads.
pub(crate) fn volume_json(volume: &harness_docker_containers::Volume) -> serde_json::Value {
    json!({
        "Name": volume.name,
        "Driver": "local",
        "Mountpoint": volume.mountpoint,
        "Labels": {},
        "Scope": "local",
    })
}
