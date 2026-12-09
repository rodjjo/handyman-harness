//! The session list, creation, rename/archive/fork actions and deletion.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// `GET /api/sessions?workspace=…` — list a workspace's sessions.
pub(crate) async fn api_list_sessions(State(hub): State<SessionHub>, uri: Uri) -> Json<Vec<harness_database::Session>> {
    let workspace = query_param(&uri, "workspace").unwrap_or_default();
    Json(hub.list_sessions(&workspace))
}

/// `GET /api/sessions/working` — the ids of the sessions a turn is open in.
///
/// The sidebar lists every session but has a websocket for the selected one only, so this is how it
/// can show which ones are running: one small answer for the whole deployment, asked on a poll while
/// the page is visible (see `SessionsPanel.jsx`).
pub(crate) async fn api_working_sessions(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "sessions": hub.working_sessions() }))
}

/// `POST /api/sessions` — create a session in a workspace.
pub(crate) async fn api_create_session(State(hub): State<SessionHub>, Json(req): Json<WorkspaceRequest>) -> Json<serde_json::Value> {
    // The request carries `{ name, path }` where `path` is the target workspace
    // id. The hub wants `(workspace_id, name)`, so pass `path` first.
    match hub.create_session(&req.path, &req.name) {
        Ok(s) => Json(serde_json::json!({ "status": "ok", "session": s })),
        Err(err) => {
            harness_log::error("harness-httpd", format!("failed to create session: {err}"));
            Json(serde_json::json!({ "status": "error", "error": err }))
        }
    }
}

/// `PATCH /api/sessions/{id}` — rename or archive a session.
pub(crate) async fn api_session_action(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    Json(req): Json<NameRequest>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    let result = match req.action.as_deref() {
        Some("archive") => hub.set_session_visibility(&id, harness_database::VISIBILITY_ARCHIVED),
        _ => hub.rename_session(&id, req.name.as_deref().unwrap_or_default()),
    };
    match result {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "session_id": id })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `DELETE /api/sessions/{id}` — delete a session and everything it stored.
///
/// It is a **delete**, not an archive: the conversation file, the attachments the session uploaded,
/// and its live runtime (its background jobs are stopped, and the drive task sees its queue close)
/// all go. An id that is already gone is an error here — the caller asked to delete something the
/// harness does not have.
pub(crate) async fn api_delete_session(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    match hub.delete_session(&id) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "session_id": id })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `POST /api/sessions/{id}/fork` — copy a session (its messages) into a new one.
/// The `name` is the new session's display name; the fork is brought up live so
/// the front end can chat with it immediately.
pub(crate) async fn api_fork_session(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    Json(req): Json<NameRequest>,
) -> Json<serde_json::Value> {
    let id = params.0.0;
    match hub.fork_session(&id, req.name.as_deref().unwrap_or_default()) {
        Ok(session) => Json(serde_json::json!({ "status": "ok", "session": session })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}
