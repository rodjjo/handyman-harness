//! The **MCP API**: the Notebook MCP tab's REST surface.
//!
//! The declarations live in the database (`mcp-servers.yml`); the runtime that connects to them
//! is the hub's ([`SessionHub::mcp`]). Every endpoint answers the same body — the whole bridge
//! view — so the tab renders what the backend says is true rather than merging a mutation into
//! its own state:
//!
//! ```json
//! { "status": "ok", "mcp": { "servers": [...], "issues": [...], "enabled": 1, "connected": 1, "tools": 7 } }
//! ```
//!
//! A refusal (an invalid declaration, an unknown id) is a `400` with the sentence the operator
//! has to read, and it changes nothing: neither the file nor a running server.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;

use harness_mcp::McpError;

use crate::SessionHub;

/// `GET /api/mcp` — the declarations, their statuses and their bridged tools.
pub(crate) async fn api_mcp(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    Json(mcp_body(&hub))
}

/// `POST /api/mcp` — insert or replace one declaration.
pub(crate) async fn api_save_mcp_server(
    State(hub): State<SessionHub>,
    Json(config): Json<harness_database::McpServerConfig>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.mcp().upsert(config).map_err(bad_request)?;
    Ok(Json(mcp_body(&hub)))
}

/// `DELETE /api/mcp/{id}` — forget one declaration (and stop its server).
pub(crate) async fn api_delete_mcp_server(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.mcp().remove(&id).map_err(bad_request)?;
    Ok(Json(mcp_body(&hub)))
}

/// `POST /api/mcp/{id}/enabled` — the tab's toggle.
pub(crate) async fn api_set_mcp_enabled(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    Json(req): Json<McpToggleRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.mcp().set_enabled(&id, req.enabled).map_err(bad_request)?;
    Ok(Json(mcp_body(&hub)))
}

/// `POST /api/mcp/{id}/reconnect` — restart one server (the tab's Reconnect).
pub(crate) async fn api_reconnect_mcp_server(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.mcp().reconnect(&id).map_err(bad_request)?;
    Ok(Json(mcp_body(&hub)))
}

/// `POST /api/mcp/{id}/refresh` — re-list one server's tools without restarting it.
pub(crate) async fn api_refresh_mcp_server(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    hub.mcp().refresh(&id).map_err(bad_request)?;
    Ok(Json(mcp_body(&hub)))
}

/// The JSON body every MCP endpoint answers with.
fn mcp_body(hub: &SessionHub) -> serde_json::Value {
    serde_json::json!({ "status": "ok", "mcp": hub.mcp().view() })
}

/// A bridge failure becomes a `400` with the sentence the tab shows.
fn bad_request(err: McpError) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "status": "error", "code": err.kind(), "error": err.to_string() })),
    )
}

/// `POST /api/mcp/{id}/enabled`'s body.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct McpToggleRequest {
    /// On or off.
    #[serde(default)]
    pub enabled: bool,
}
