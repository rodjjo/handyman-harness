//! One session's conversation: posting a turn, the pending queue, the snapshot and its pages, occupancy and compaction.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// The body of `POST /api/chat`.
#[derive(Debug, Deserialize)]
pub(crate) struct ChatRequest {
    /// The live session to send the message to (never another session).
    pub session_id: String,
    /// The user's message.
    pub message: String,
    /// The provider to run this message on (a `models-settings.yml` provider id). With `model` it
    /// is the session's **route**; either half may be omitted to keep what the session already has.
    #[serde(default)]
    pub provider: Option<String>,
    /// An optional model override for this session.
    #[serde(default)]
    pub model: Option<String>,
    /// Images the user attached, in order. Each is prepared (bounded to
    /// [`harness_images::DEFAULT_MAX_SIDE`], never enlarged) and stored under the session's
    /// attachment directory before the turn is enqueued.
    #[serde(default)]
    pub images: Vec<UploadedImage>,
    /// How the message should be scheduled: `"queue"` (the default) waits for its own turn,
    /// `"steer"` joins the running turn at its next step boundary. Anything else is rejected, so a
    /// typo cannot silently pick a scheduling mode.
    #[serde(default)]
    pub mode: Option<String>,
}
/// The body of `POST /api/stop`.
#[derive(Debug, Deserialize)]
pub(crate) struct StopRequest {
    /// The live session whose in-flight turn should stop.
    pub session_id: String,
}

/// `POST /api/chat` — enqueue a user message on one session and return at once.
pub(crate) async fn api_chat(State(hub): State<SessionHub>, Json(req): Json<ChatRequest>) -> Json<serde_json::Value> {
    if req.images.len() > MAX_IMAGES_PER_MESSAGE {
        return Json(serde_json::json!({
            "status": "error",
            "error": format!("at most {MAX_IMAGES_PER_MESSAGE} images per message ({} were attached)", req.images.len()),
        }));
    }
    // Decoding and resizing are CPU work (up to the byte ceiling), so they run on the blocking
    // pool: the harness stays responsive while a large photograph is bounded, and the handler does
    // not care which flavor of runtime it was called on.
    let session_id = req.session_id.clone();
    let uploads = req.images;
    let preparing = hub.clone();
    let prepared = match tokio::task::spawn_blocking(move || prepare_uploads(&preparing, &session_id, &uploads)).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(err)) => {
            harness_log::warn("harness-httpd", format!("rejected an image upload: {err}"));
            return Json(serde_json::json!({ "status": "error", "error": err }));
        }
        Err(err) => {
            harness_log::error("harness-httpd", format!("image preparation task failed: {err}"));
            return Json(serde_json::json!({ "status": "error", "error": "the image could not be prepared" }));
        }
    };
    let target = match req.mode.as_deref() {
        None | Some("queue") => harness_surface::InboxTarget::NextTurn,
        Some("steer") => harness_surface::InboxTarget::NextStep,
        Some(other) => {
            return Json(serde_json::json!({
                "status": "error",
                "error": format!("unknown message mode '{other}' (expected \"queue\" or \"steer\")"),
            }));
        }
    };
    // The session's **route** — the provider and the model a turn runs on. What this message
    // carries wins over what the session already had. Both halves must resolve, because the harness
    // keeps **no default model**: a turn with no route is refused here rather than sent somewhere
    // arbitrary, and the browser disables send for the same reason.
    let Some((current_provider, current_model)) = hub.session_route(&req.session_id) else {
        return Json(serde_json::json!({
            "status": "error",
            "error": format!("unknown session '{}'", req.session_id),
        }));
    };
    let blank = |value: Option<String>| value.map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    let provider = blank(req.provider.clone()).or(current_provider);
    let model = blank(req.model.clone()).or(current_model);
    let (Some(provider), Some(model)) = (provider, model) else {
        return Json(serde_json::json!({
            "status": "error",
            "error": "pick a provider and a model before sending: the harness has no default model",
        }));
    };
    if hub.provider_pool().provider(&provider).is_none() {
        return Json(serde_json::json!({
            "status": "error",
            "error": format!("provider '{provider}' is not declared"),
        }));
    }
    match hub.enqueue_message(
        &req.session_id,
        req.message.clone(),
        prepared,
        target,
        Some(provider),
        Some(model),
    ) {
        Ok(item_id) => {
            harness_log::debug(
                "harness-httpd",
                format!("enqueued {target:?} message {item_id} on {}", req.session_id),
            );
            Json(serde_json::json!({ "status": "accepted", "session_id": req.session_id, "item_id": item_id }))
        }
        Err(err) => {
            harness_log::error("harness-httpd", format!("failed to enqueue message: {err}"));
            Json(serde_json::json!({ "status": "error", "error": err }))
        }
    }
}

/// The body of `PATCH /api/sessions/{id}/inbox/{item}` — an edit of a pending message.
#[derive(Debug, Deserialize)]
pub(crate) struct EditPendingRequest {
    /// The replacement text. Text only: an attachment change re-uploads bytes.
    pub text: String,
}

/// `POST /api/sessions/{id}/inbox/{item}/steer` — admit a queued message at the running turn's
/// next step boundary instead of waiting for its own turn.
pub(crate) async fn api_steer_inbox_item(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String, String)>,
) -> Json<serde_json::Value> {
    let (id, item) = params.0;
    match hub.steer_message(&id, &item) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "item_id": item })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `PATCH /api/sessions/{id}/inbox/{item}` — rewrite one pending message's text.
pub(crate) async fn api_edit_inbox_item(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String, String)>,
    Json(req): Json<EditPendingRequest>,
) -> Json<serde_json::Value> {
    let (id, item) = params.0;
    if req.text.trim().is_empty() {
        return Json(serde_json::json!({ "status": "error", "error": "a message cannot be empty" }));
    }
    match hub.edit_message(&id, &item, req.text) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "item_id": item })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// `DELETE /api/sessions/{id}/inbox/{item}` — drop one pending message.
pub(crate) async fn api_remove_inbox_item(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String, String)>,
) -> Json<serde_json::Value> {
    let (id, item) = params.0;
    match hub.remove_message(&id, &item) {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "item_id": item })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err })),
    }
}

/// Decode, bound and store the images uploaded with one message, returning the references the
/// transcript carries.
///
/// Pure-ish and synchronous by design: the handler runs it with `block_in_place`, and every step
/// that can fail reports *why* (which is what the composer needs to tell the user — "not a
/// supported image" is actionable, "400" is not).
pub(crate) fn prepare_uploads(
    hub: &SessionHub,
    session_id: &str,
    uploads: &[UploadedImage],
) -> Result<Vec<ImageAttachment>, String> {
    let mut prepared = Vec::with_capacity(uploads.len());
    for upload in uploads {
        let bytes = decode_upload(&upload.data)?;
        let image = harness_images::prepare_default(&bytes).map_err(|err| err.to_string())?;
        let stored = hub
            .store_attachment(session_id, &image.bytes, image.extension())
            .map_err(|err| format!("could not store the attachment: {err}"))?;
        prepared.push(ImageAttachment::new(
            stored.to_string_lossy(),
            image.media_type(),
            image.width,
            image.height,
            image.bytes.len() as u64,
        ));
    }
    Ok(prepared)
}

/// The bytes behind an upload payload: base64, optionally wrapped in a `data:` URL.
pub(crate) fn decode_upload(data: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let payload = match data.split_once("base64,") {
        Some((prefix, rest)) if prefix.starts_with("data:") => rest,
        _ => data,
    };
    let payload: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(payload.as_bytes())
        .map_err(|err| format!("the image payload is not valid base64: {err}"))
}

/// `POST /api/stop` — ask the orchestrator to stop this session's in-flight turn.
pub(crate) async fn api_stop(State(hub): State<SessionHub>, Json(req): Json<StopRequest>) -> Json<serde_json::Value> {
    harness_log::debug("harness-httpd", format!("stop requested for {}", req.session_id));
    hub.stop(&req.session_id);
    Json(serde_json::json!({ "status": "stopping", "session_id": req.session_id }))
}

/// `GET /api/session?session_id=…` — the full conversation so the browser can
/// re-render.
pub(crate) async fn api_session(State(hub): State<SessionHub>, uri: Uri) -> Json<Session> {
    let id = query_param(&uri, "session_id").unwrap_or_default();
    match hub.snapshot(&id) {
        Some(session) => Json(session),
        None => Json(Session::new(&id, "", "")),
    }
}

/// `GET /api/session/page?session_id=…&before_seq=…&max_rows=…` — one older page of a session's
/// conversation: the rows (and the transcript slice) of the log just before `before_seq`, ending at
/// the start of a turn. 404 for an unknown session, and an empty page when the log holds nothing
/// older.
pub(crate) async fn api_session_page(State(hub): State<SessionHub>, uri: Uri) -> Json<serde_json::Value> {
    let id = query_param(&uri, "session_id").unwrap_or_default();
    let before_seq: SeqNo = query_param(&uri, "before_seq").and_then(|value| value.parse().ok()).unwrap_or(0);
    let max_rows = query_param(&uri, "max_rows")
        .and_then(|value| value.parse().ok())
        .filter(|rows| *rows > 0)
        .unwrap_or(engine::PAGE_ROWS);
    if hub.get_bridge(&id).is_none() {
        return Json(serde_json::json!({ "status": "error", "error": format!("unknown session '{id}'") }));
    }
    match hub.page_before(&id, before_seq, max_rows) {
        Some(page) => Json(serde_json::json!({
            "status": "ok",
            "rows": page.rows,
            "messages": page.messages,
            "base_seq": page.base_seq,
            "has_more": page.has_more,
            "message_count": page.message_count,
        })),
        None => Json(serde_json::json!({ "status": "ok", "rows": [], "messages": [], "has_more": false })),
    }
}

/// `GET /api/session/occupancy?session_id=…` — the current context occupancy
/// (window, pressure, projected free space, and the prompt/tool/conversation
/// breakdown). 404 for an unknown session.
pub(crate) async fn api_session_occupancy(
    State(hub): State<SessionHub>,
    uri: Uri,
) -> Result<Json<Occupancy>, (StatusCode, Json<serde_json::Value>)> {
    let id = query_param(&uri, "session_id").unwrap_or_default();
    match hub.get_bridge(&id) {
        Some(bridge) => Ok(Json(bridge.occupancy())),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "status": "error", "error": format!("unknown session '{id}'") })),
        )),
    }
}

/// The body of `POST /api/session/compaction`.
#[derive(Debug, Deserialize)]
pub(crate) struct CompactionRequest {
    /// The live session to compact.
    pub session_id: String,
}

/// `POST /api/session/compaction` — the sidebar's **Compress context**: one manual compaction pass
/// on a live session, at any context pressure.
///
/// The pass is queued to the session's own drive task (where the automatic one runs), so the
/// summarizer's model call happens with the engine unlocked and the live compaction view reaches the
/// browser as usual. It is refused — `404` for an unknown session, `409` with a sentence otherwise —
/// when the session **is working** (the pass would race the turn writing the context) or has **no
/// conversation yet** (nothing to summarize). After the pass the session is idle: the request asked
/// for a compaction, not for work.
pub(crate) async fn api_session_compaction(
    State(hub): State<SessionHub>,
    Json(req): Json<CompactionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if hub.get_bridge(&req.session_id).is_none() {
        return Err(not_found_body(&format!("session '{}'", req.session_id)));
    }
    match hub.compact_session(&req.session_id) {
        Ok(()) => Ok(Json(serde_json::json!({ "status": "ok", "session_id": req.session_id }))),
        Err(err) => Err((StatusCode::CONFLICT, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}
