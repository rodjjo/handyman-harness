//! The session's screen: its status, the GPU answer, starting it and the VNC websocket.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// `GET /api/desktop?session_id=…` — one session's screen: whether it is available at all
/// (the workspace's switch), whether it is up, and at what size — plus where its socket, its
/// runtime directory and its X authority file live. The front end enables its button from
/// `available` and explains `reason` when it cannot.
///
/// The screen is **per session** (each in its own namespaces, always `:0`), so the session is
/// not optional: a status without one would describe nothing.
pub(crate) async fn api_desktop(State(hub): State<SessionHub>, uri: Uri) -> Result<Json<DesktopStatus>, (StatusCode, Json<serde_json::Value>)> {
    let session_id = query_param(&uri, "session_id").filter(|id| !id.trim().is_empty()).ok_or_else(|| {
        api_error(StatusCode::BAD_REQUEST, "session_id is required: every session has its own screen".to_string())
    })?;
    if hub.get_bridge(&session_id).is_none() {
        return Err(not_found_body(&format!("session '{session_id}'")));
    }
    Ok(Json(hub.desktop_status(&session_id)))
}

/// `GET /api/gpu?session_id=…` — what a session's commands may reach of the host's GPU.
///
/// The switch is a workspace attribute, but whether it *buys* anything is a property of the host and
/// of the deployment: this answers all three at once, so an operator (and the settings dialog) can see
/// which case they are in instead of guessing from a checkbox.
pub(crate) async fn api_gpu(State(hub): State<SessionHub>, uri: Uri) -> Json<serde_json::Value> {
    let Some(session_id) = query_param(&uri, "session_id").filter(|id| !id.trim().is_empty()) else {
        return Json(serde_json::json!({
            "status": "error",
            "error": "session_id is required: the GPU switch belongs to the session's workspace",
        }));
    };
    if hub.get_bridge(&session_id).is_none() {
        return Json(serde_json::json!({ "status": "error", "error": format!("unknown session '{session_id}'") }));
    }
    let full_access = hub.workspace_full_access(&session_id);
    let workspace = hub.workspace_gpu(&session_id);
    let name = hub.workspace_for_session(&session_id).map(|workspace| workspace.name).unwrap_or_default();
    // A full-access workspace is not **given** classes at all: it is on the host, so what its commands
    // can use is whatever `/dev` holds, and the deployment's ceiling — a property of the wrapper that
    // binds the nodes — does not apply to it (`specs/full-access-specs.md` §2.5). So the ceiling this
    // answer reports is the host's own classes, and the devices are the ones that can actually be
    // opened.
    let ceiling = if full_access {
        harness_sandbox::gpu::GpuClass::ALL.to_vec()
    } else {
        hub.gpu_classes().to_vec()
    };
    let dev_root = std::path::Path::new(harness_sandbox::gpu::DEV_ROOT);
    // Only a workspace with the switch on reaches the ceiling; a deployment started with
    // `--gpu-classes none` has nothing to reach. With the switch off the list is empty *by
    // construction*, which is exactly what a command would see.
    let effective: Vec<harness_sandbox::gpu::GpuClass> =
        if workspace || full_access { ceiling.clone() } else { Vec::new() };
    let devices = harness_sandbox::gpu::openable_devices(dev_root, &effective);
    Json(serde_json::json!({
        "status": "ok",
        "session_id": session_id,
        "workspace": workspace,
        // Full access is a **bigger** answer than any class list: the host's `/dev` is simply there
        // (`specs/full-access-specs.md` §2.5`). Reported rather than inferred from `workspace: false`,
        // because the two mean different things to the dialog — and `available` is the honest
        // question ("is there a device this workspace can open"), which the mode does not change.
        "full_access": full_access,
        "classes": harness_sandbox::gpu::classes_to_flag(&ceiling),
        "devices": devices.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "available": !devices.is_empty(),
        "reason": if full_access && !devices.is_empty() {
            // There is no class to bind: the nodes are already the command's.
            Some(format!(
                "'{name}' has full access: the host's /dev is simply there, so no GPU class has to be bound"
            ))
        } else {
            // Judged as if the switch were on, because the mode grants **more** than the switch does —
            // and with no device on this host, the mode changes nothing about that either.
            harness_sandbox::gpu::unavailable_reason(dev_root, &ceiling, workspace || full_access)
        },
    }))
}

/// `POST /api/desktop` — start one session's screen (`{ "session_id": "…" }`).
///
/// Idempotent, and the reply is the same status `GET` serves, so the caller always learns what
/// happened (including the reason when this deployment cannot offer the feature). Starting it is
/// what creates the session's private `/tmp` and `/dev/shm`.
pub(crate) async fn api_start_desktop(
    State(hub): State<SessionHub>,
    Json(req): Json<DesktopStartRequest>,
) -> Result<Json<DesktopStatus>, (StatusCode, Json<serde_json::Value>)> {
    if req.session_id.trim().is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "session_id is required: every session has its own screen".to_string()));
    }
    if hub.get_bridge(&req.session_id).is_none() {
        return Err(not_found_body(&format!("session '{}'", req.session_id)));
    }
    // Starting a screen is a task and a framebuffer in this process: no external program to spawn,
    // so it runs here and now.
    let started = hub.start_desktop(&req.session_id);
    let status = hub.desktop_status(&req.session_id);
    match started {
        Ok(()) => Ok(Json(status)),
        // The status carries the reason; a refusal is a 503 because the request was understood
        // and this deployment (or this host) cannot satisfy it right now.
        Err(_) => Err((StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({ "status": "error", "error": status.reason })))),
    }
}

/// The body of `POST /api/desktop`.
#[derive(serde::Deserialize)]
pub(crate) struct DesktopStartRequest {
    session_id: String,
}

/// `GET /ws/vnc` — serve one session's screen to a browser WebSocket.
///
/// The screen is our own RFB server, so there is nothing to bridge: the WebSocket is pumped straight
/// onto it. `503` when the screen is not running, so the client can say so.
pub(crate) async fn ws_vnc(ws: WebSocketUpgrade, State(hub): State<SessionHub>, uri: Uri) -> Response<Body> {
    use axum::response::IntoResponse as _;
    let Some(session_id) = query_param(&uri, "session_id").filter(|id| !id.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "error": "session_id is required: every session has its own screen",
            })),
        )
            .into_response();
    };
    let Some(source) = hub.displays().source(&session_id) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "error",
                "error": "this session's screen is not running",
            })),
        )
            .into_response();
    };
    let name = format!("handyman-harness {}", &session_id[..session_id.len().min(8)]);
    // The viewer drives the same screen it is watching: its pointer and keyboard are pushed into the
    // session's core (the RFB side drops them when the viewer is view-only).
    let input = hub.displays().input(&session_id);
    ws.on_upgrade(move |client| serve_rfb(client, source, input, name))
}

/// Serve one browser WebSocket as an RFB connection: no socket, no bridge, no external program.
///
/// The RFB server speaks a byte stream, while a WebSocket is a message stream, so the two halves
/// are pumped explicitly: inbound binary frames feed the server, and the server's writes come out
/// as binary frames. Control frames are answered here (`Pong`), which is why one task owns the
/// sink and the other owns the stream.
pub(crate) async fn serve_rfb(
    client: WebSocket,
    source: harness_display::Source,
    input: Option<harness_display::InputHandle>,
    name: String,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (mut sink, mut stream) = client.split();
    let (rfb_side, ws_side) = tokio::io::duplex(4 * 1024 * 1024);
    let (mut from_rfb, mut to_rfb) = tokio::io::split(ws_side);
    let (control_tx, mut control_rx) = mpsc::channel::<WsMessage>(8);

    // Server writes -> WebSocket binary frames, plus whatever control frames the pump hands over.
    let outbound = tokio::spawn(async move {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                read = from_rfb.read(&mut buffer) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if sink.send(WsMessage::Binary(buffer[..count].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                },
                control = control_rx.recv() => match control {
                    Some(message) => {
                        if sink.send(message).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    });

    // Browser frames -> the server's byte stream.
    let pump = async {
        while let Some(message) = stream.next().await {
            match message {
                Ok(WsMessage::Binary(data)) => {
                    if to_rfb.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Ok(WsMessage::Ping(payload)) => {
                    let _ = control_tx.send(WsMessage::Pong(payload)).await;
                }
                Ok(WsMessage::Close(_)) | Err(_) => break,
                // Text frames are not part of RFB over WebSocket; ignore them.
                Ok(_) => {}
            }
        }
    };

    // Viewer input travels on its own channel: the RFB reader task decodes it (it is the side that
    // knows the wire format) and this task hands it to the session's core.
    let (input_tx, mut input_rx) = mpsc::channel::<harness_display::InputEvent>(64);
    let forwarding = input.map(|handle| {
        tokio::spawn(async move {
            while let Some(event) = input_rx.recv().await {
                harness_log::debug(
                    "harness-httpd",
                    format!("display: viewer input {event:?}"),
                );
                handle.send_event(&event);
            }
        })
    });

    let options = harness_display::RfbOptions::new(name);
    let served = harness_display::serve(rfb_side, source, Some(input_tx), options);
    tokio::select! {
        _ = pump => {}
        result = served => {
            if let Err(err) = result {
                harness_log::debug("harness-httpd", format!("display: viewer connection ended: {err}"));
            }
        }
    }
    outbound.abort();
    if let Some(forwarding) = forwarding {
        forwarding.abort();
    }
}
