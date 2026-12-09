//! Workspaces: list, create, delete and rename.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

pub(crate) async fn api_list_workspaces(State(hub): State<SessionHub>) -> Json<Vec<harness_database::Workspace>> {
    Json(hub.list_workspaces())
}

/// `POST /api/workspaces` — create a workspace at the picked root path.
pub(crate) async fn api_create_workspace(State(hub): State<SessionHub>, Json(req): Json<WorkspaceRequest>) -> Json<serde_json::Value> {
    match hub.create_workspace_with_root(&req.name, &req.path, req.create) {
        Ok(ws) => Json(serde_json::json!({ "status": "ok", "workspace": ws })),
        Err(err) => {
            harness_log::error("harness-httpd", format!("failed to create workspace: {err}"));
            Json(serde_json::json!({ "status": "error", "error": err }))
        }
    }
}

/// `DELETE /api/workspaces/{id}` — delete a workspace and all its sessions.
pub(crate) async fn api_delete_workspace(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    match hub.delete_workspace(&id) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "workspace_id": id })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `PATCH /api/workspaces/{id}` — rename or re-archive a workspace.
///
/// The answer is `(status, body)` because one refusal has a status of its own: a write that contradicts
/// another setting — turning the desktop, the GPU, the machines or the containers **on** while the
/// workspace has full access — is a **409** (`specs/full-access-specs.md` §1.3). Everything else keeps
/// answering `200` with `status: "error"` in the body, which is what the dialog already reads.
pub(crate) async fn api_rename_workspace(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    Json(req): Json<NameRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let id = params.0.0;
    // The dialog sends the fields it changed; `PATCH` with a name and no `desktop` renames, with a
    // `desktop` and no name flips the switch, with a `geometry` and no name picks a resolution, and
    // any combination does all of them.
    let settings = WorkspaceSettings {
        name: req.name.clone(),
        desktop: req.desktop,
        geometry: req.geometry.clone(),
        gpu: req.gpu,
        vm: req.vm,
        containers: req.containers,
        allowed_images: req.allowed_images.clone(),
        image_admin: req.image_admin,
        env: req.env.clone(),
        full_access: req.full_access.clone(),
    };
    let result = match req.action.as_deref() {
        Some("visibility") => hub
            .set_workspace_visibility(&id, req.name.as_deref().unwrap_or(harness_database::VISIBILITY_LISTING))
            .map_err(|err| (false, err))
            // The reply names the switch either way, so the dialog can trust one shape.
            .and_then(|()| {
                hub.configure_workspace(&id, WorkspaceSettings::default())
                    .map_err(|err| (err.conflict, err.message))
            }),
        // The hub re-validates the geometry, so a resolution that cannot be a screen is refused here
        // with the sentence the dialog shows.
        _ => hub.configure_workspace(&id, settings).map_err(|err| (err.conflict, err.message)),
    };
    match result {
        Ok(workspace) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "ok",
                "workspace_id": id,
                "name": workspace.name,
                "desktop": workspace.desktop,
                // The container switch and its list come back with every workspace write, so the dialog can
                // trust one shape rather than re-reading the record.
                "containers": workspace.containers,
                "allowed_images": workspace.allowed_images,
                "image_admin": workspace.image_admin,
                // `null` when the workspace names none: the operator's "default", not a size we invented.
                "desktop_geometry": workspace.desktop_geometry,
                "gpu": workspace.gpu,
                "vm": workspace.vm,
                // The whole set, as stored: the dialog's table is what the backend holds, not what the
                // dialog sent.
                "env": workspace.env,
                // The stored word, and the **effective** switches beside it: with full access on the
                // dialog renders them disabled and shows what they mean (`§5.1`).
                "full_access": workspace.full_access,
                "desktop_effective": workspace.desktop_enabled(),
                "gpu_effective": workspace.gpu_enabled(),
                "vm_effective": workspace.vm_enabled(),
                "containers_effective": workspace.containers_enabled(),
                "image_admin_effective": workspace.image_admin_enabled(),
            })),
        ),
        Err((conflict, message)) => {
            let status = if conflict { StatusCode::CONFLICT } else { StatusCode::OK };
            (status, Json(serde_json::json!({ "status": "error", "error": message })))
        }
    }
}

/// `GET /api/dirs?path=…` — browse for the workspace picker.
///
/// The path is what the operator is **typing**, not a directory they have opened, so a path that is
/// not a directory yet answers with the siblings that complete it (`/home/me/proj` →
/// `/home/me/project`): the listing carries the directory it read (`path`), the incomplete name it
/// filtered by (`prefix`), whether the typed path is a directory (`is_directory`) or exists at all
/// (`exists`), and the matching subdirectories. The picker needs all four: the first two to label
/// what it is showing, and the last two to decide between "create this directory?" and "that is a
/// file".
pub(crate) async fn api_list_dirs(State(hub): State<SessionHub>, uri: Uri) -> Json<serde_json::Value> {
    let path = query_param(&uri, "path").unwrap_or_default();
    match hub.browse_directory(&path) {
        Ok(browse) => Json(serde_json::json!({
            "status": "ok",
            "path": browse.path,
            "prefix": browse.prefix,
            "is_directory": browse.is_directory,
            "exists": browse.exists,
            "entries": browse.entries,
        })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}
