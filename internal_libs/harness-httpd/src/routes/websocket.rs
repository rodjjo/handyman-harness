//! The chat websocket: the upgrade, the snapshot/resync loop and the envelope it speaks.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// `GET /ws?session_id=…` — upgrade and stream the snapshot then live events for
/// one session.
pub(crate) async fn ws_handler(ws: WebSocketUpgrade, State(hub): State<SessionHub>, uri: Uri) -> Response<Body> {
    let session_id = query_param(&uri, "session_id").unwrap_or_default();
    ws.on_upgrade(move |socket| handle_socket(socket, session_id, hub))
}

pub(crate) async fn handle_socket(socket: WebSocket, session_id: String, hub: SessionHub) {
    let (mut sender, mut receiver) = socket.split();
    let bridge = match hub.get_bridge(&session_id) {
        Some(bridge) => bridge,
        None => {
            harness_log::debug("harness-httpd", format!("ws: unknown session '{session_id}'"));
            return;
        }
    };
    harness_log::info("harness-httpd", format!("websocket client connected: {session_id}"));

    let mut events = bridge.events_rx();
    let snapshot = bridge.snapshot();
    while matches!(events.try_recv(), Ok(_)) {
        // already contained in the snapshot above — discard
    }

    send_json(&mut sender, WsEnvelope::Init { session: snapshot }).await;

    loop {
        tokio::select! {
            received = events.recv() => match received {
                Ok(event) => {
                    if !send_json(&mut sender, WsEnvelope::Event { event }).await {
                        harness_log::debug("harness-httpd", "websocket client disconnected");
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    // The client fell behind the live stream (a tool-heavy turn emits thousands of
                    // deltas). `broadcast` drops the *oldest* events, and a metadata event that
                    // scrolled out of the ring — a `GoalChange`, a `Todos` write, an `Inbox` splice
                    // — is never re-sent: the panel would stay wrong until the operator reloaded the
                    // page, which is exactly what a browser watching a server-created goal saw.
                    // Re-send the whole snapshot in the envelope `init` already uses, so the page
                    // re-syncs itself.
                    harness_log::info(
                        "harness-httpd",
                        format!("websocket client for {session_id} fell behind by {skipped} event(s); re-syncing with a snapshot"),
                    );
                    // Drop the backlog first: it is what the snapshot is about to contain, and
                    // folding it twice would duplicate rows.
                    while events.try_recv().is_ok() {}
                    let snapshot = bridge.snapshot();
                    if !send_json(&mut sender, WsEnvelope::Init { session: snapshot }).await {
                        harness_log::debug("harness-httpd", "websocket client disconnected");
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            // Poll the client half even though it sends no application messages: this is
            // what lets the WebSocket layer answer protocol-level pings and observe a
            // close. Without it, pinging clients (e.g. Python `websockets`) time out and
            // drop the connection mid-turn.
            incoming = receiver.next() => match incoming {
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => break,
            },
        }
    }
    let _ = sender.close().await;
}

/// An envelope around what the websocket sends.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WsEnvelope {
    Init { session: Session },
    Event { event: SessionEvent },
}

pub(crate) async fn send_json<S>(sender: &mut S, value: impl Serialize) -> bool
where
    S: futures::Sink<WsMessage> + Unpin,
{
    match serde_json::to_string(&value) {
        Ok(json) => sender.send(WsMessage::Text(json.into())).await.is_ok(),
        Err(_) => false,
    }
}
