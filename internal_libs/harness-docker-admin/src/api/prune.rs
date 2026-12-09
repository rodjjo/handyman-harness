//! Every bulk-removal verb (`prune`) and the measurements they answer with.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// `POST /images/prune` — bulk removal is not in this build; removing by name is.
/// What `docker image prune` asked for: `dangling=true` (the default) or `-a` (`dangling=false`).
///
/// Docker sends the filters as a JSON object whose values are one-element objects or arrays; anything this
/// build does not honour (`until`, `label`, `before`) is **refused by name** rather than dropped, because a
/// prune that ignored a filter would delete images the operator meant to keep.
pub(crate) fn prune_dangling(filters: Option<&str>) -> Result<bool, String> {
    let Some(filters) = filters.filter(|filters| !filters.trim().is_empty()) else { return Ok(true) };
    let parsed: serde_json::Value =
        serde_json::from_str(filters).map_err(|err| format!("`filters` is not JSON: {err}"))?;
    let Some(object) = parsed.as_object() else {
        return Err("`filters` must be an object of named filters".to_string());
    };
    let mut dangling = true;
    for (name, value) in object {
        match name.as_str() {
            "dangling" | "all" => {
                // `{"dangling":{"true":true}}`, `{"dangling":["true"]}` and `{"dangling":true}` are all
                // shapes the clients of different vintages send.
                let text = match value {
                    serde_json::Value::Bool(flag) => flag.to_string(),
                    serde_json::Value::Array(values) => values.first().map(|v| v.to_string()).unwrap_or_default(),
                    serde_json::Value::Object(keys) => keys.keys().next().cloned().unwrap_or_default(),
                    other => other.to_string(),
                };
                let text = text.trim_matches('"').to_ascii_lowercase();
                dangling = text != "false";
            }
            other => {
                return Err(format!(
                    "the image prune filter '{other}' is not implemented in this build; only `dangling` (what \
                     `docker image prune` sends) and `-a` are honoured"
                ))
            }
        }
    }
    Ok(dangling)
}

/// `POST /images/prune` — `docker image prune`: every image nothing needs, and the blobs only it named.
///
/// Two things are never pruned, and both are promises rather than space: an image a **container record**
/// references (its rootfs is unpacked, but a restart, a `commit` or a `save` needs the blobs back), and —
/// under `-a` — an image **a workspace's allow list names**, because the store is shared and the operator
/// told that workspace it may run it. `docker rmi <name>` still removes one by name when the operator means
/// it; a bulk verb does not get to break a workspace.
pub(crate) async fn prune_images(State(admin): State<Arc<Admin>>, headers: HeaderMap, Query(query): Query<PruneQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::PruneImages) {
        return response;
    }
    let dangling = match prune_dangling(query.filters.as_deref()) {
        Ok(dangling) => dangling,
        Err(err) => return bad_request(&err),
    };
    let store = admin.manager.store().clone();
    let referenced = match admin.manager.referenced_images() {
        Ok(referenced) => referenced,
        Err(err) => return internal(&err),
    };
    // Every workspace's allow list, resolved: an image one of them names is kept.
    let mut promised: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for view in admin.workspaces.all() {
        match view.allow.resolve(&store) {
            Ok(resolution) => {
                promised.extend(resolution.allowed.iter().map(|digest| digest.to_string()));
            }
            Err(err) => return internal(&format!("cannot resolve a workspace's allowed images: {err}")),
        }
    }

    let before = match blobs_of(&store) {
        Ok(blobs) => blobs,
        Err(err) => return internal(&err),
    };
    let images = match store.list_images() {
        Ok(images) => images,
        Err(err) => return internal(&err),
    };
    let mut deleted = Vec::new();
    for image in images {
        let digest = image.id.to_string();
        if referenced.contains(&digest) {
            continue;
        }
        if dangling && !image.refs.is_empty() {
            continue;
        }
        if !dangling && promised.contains(&digest) {
            continue;
        }
        match store.remove_image(&image.id) {
            Ok(true) => {
                for reference in &image.refs {
                    deleted.push(json!({ "Untagged": reference.to_string() }));
                }
                deleted.push(json!({ "Deleted": digest }));
            }
            Ok(false) => {}
            Err(err) => return internal(&err),
        }
    }
    // The blobs only the removed images named: measured **before** the collection deletes them, so the
    // number reported is the space this prune really gave back rather than the sum of the image sizes.
    let after = match blobs_of(&store) {
        Ok(blobs) => blobs,
        Err(err) => return internal(&err),
    };
    let reclaimed: u64 = before
        .difference(&after)
        .filter_map(|digest| fs::metadata(store.blob_path(digest)).ok())
        .map(|metadata| metadata.len())
        .sum();
    if let Err(err) = store.garbage_collect() {
        return internal(&err);
    }
    axum::Json(json!({ "ImagesDeleted": deleted, "SpaceReclaimed": reclaimed })).into_response()
}

/// `POST /containers/prune` — `docker container prune`: the workspace's containers that have stopped.
///
/// A **running** container is never touched (Docker's rule too), and the scope is the requesting
/// workspace: another workspace's containers are not this caller's to remove (§6.3, requirement 10).
pub(crate) async fn prune_containers(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::PruneContainers) {
        return response;
    }
    let records = match admin.manager.list(&workspace.reference) {
        Ok(records) => records,
        Err(err) => return internal(&err),
    };
    let mut deleted = Vec::new();
    let mut reclaimed = 0u64;
    for record in records {
        if record.status.is_running() {
            continue;
        }
        let size = directory_size(&record.bundle);
        match admin.manager.remove(&workspace.reference, &record.id, false) {
            Ok(()) => {
                reclaimed += size;
                deleted.push(json!(record.id));
            }
            Err(err) => return internal(&err),
        }
    }
    axum::Json(json!({ "ContainersDeleted": deleted, "SpaceReclaimed": reclaimed })).into_response()
}

/// `POST /volumes/prune` — `docker volume prune`: the workspace's volumes no container of it mounts.
///
/// The manager's own removal is what decides "in use" (it refuses while a container still mounts one), so
/// a refusal here is a volume that stays — not an error.
pub(crate) async fn prune_volumes(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Volume) {
        return response;
    }
    let volumes = match admin.manager.volumes(&workspace.reference) {
        Ok(volumes) => volumes,
        Err(err) => return internal(&err),
    };
    let mut deleted = Vec::new();
    let mut reclaimed = 0u64;
    for volume in volumes {
        let size = directory_size(std::path::Path::new(&volume.mountpoint));
        match admin.manager.remove_named_volume(&workspace.reference, &volume.name, false) {
            // In use: it stays, which is what a prune is for.
            Err(_) => continue,
            Ok(()) => {
                reclaimed += size;
                deleted.push(json!(volume.name));
            }
        }
    }
    axum::Json(json!({ "VolumesDeleted": deleted, "SpaceReclaimed": reclaimed })).into_response()
}

/// `POST /build/prune` — nothing to prune, said in the shape the client reads.
///
/// Every build in this deployment is **fresh** (§6.6): there is no cache, so there is no cache to delete.
/// An empty answer is the honest one, and it keeps `docker system prune` from reporting a failure for a
/// deployment that has nothing to clean.
pub(crate) async fn prune_builds(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::PruneBuilds) {
        return response;
    }
    // `docker build prune` deletes the **build cache**. It used to delete nothing and answer the empty
    // shape; now the cache is real (§11.1), so this removes every entry — the step deltas and the stage
    // layers — and then reclaims the blobs no image names any more. A layer an image still points at is
    // kept whatever the cache said: the catalogue is the reference count.
    let store = admin.manager.store().clone();
    let cache = harness_docker_build::cache::BuildCache::new(store.root());
    let deleted = match cache.clear() {
        Ok(entries) => entries,
        Err(err) => return internal(&err),
    };
    let collected = match store.garbage_collect() {
        Ok(collected) => collected,
        Err(err) => return internal(&err),
    };
    axum::Json(json!({
        "CachesDeleted": deleted.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>(),
        "SpaceReclaimed": collected.iter().map(|(_, size)| *size).sum::<u64>(),
    }))
    .into_response()
}

/// `POST /networks/prune` — the networks are the deployment's own (the relay's), so there is nothing of
/// the caller's to prune. Empty, never a 501: `docker system prune` asks every door.
pub(crate) async fn prune_networks(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::PruneNetworks) {
        return response;
    }
    axum::Json(json!({ "NetworksDeleted": [] })).into_response()
}

/// The `filters` a prune may carry, as the client writes it (a JSON string).
#[derive(Debug, Deserialize)]
pub(crate) struct PruneQuery {
    #[serde(default)]
    filters: Option<String>,
}

/// Every blob the catalogue names, for measuring what a prune gave back.
pub(crate) fn blobs_of(store: &harness_docker_images::ImageStore) -> Result<std::collections::BTreeSet<Digest>, String> {
    let mut blobs = std::collections::BTreeSet::new();
    for image in store.list_images()? {
        for blob in image.blobs() {
            blobs.insert(blob.clone());
        }
    }
    Ok(blobs)
}

/// How much a directory holds, for a prune answer's `SpaceReclaimed`.
pub(crate) fn directory_size(path: &std::path::Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else { continue };
        if metadata.is_dir() {
            total += directory_size(&entry.path());
        } else {
            total += metadata.len();
        }
    }
    total
}
