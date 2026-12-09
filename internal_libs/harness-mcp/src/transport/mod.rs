//! The transport seam: one JSON-RPC conversation, whichever way the bytes travel.
//!
//! A [`Connection`] is the whole of the protocol's state machine — correlation ids, pending
//! requests, notifications, and the "it is gone" edge — and it does not care whether the
//! frames arrive over a child process's pipes ([`stdio`]) or over HTTP ([`http`]). The
//! transports own only the mechanics: how to write a frame, how to read one, and how to tear
//! the thing down.
//!
//! This split is what makes the bridge testable without a real server: a test can drive a
//! `Connection` with frames it writes itself (see `transport::tests`), and the end-to-end
//! tests only have to exercise the mechanics.

pub mod http;
pub mod stdio;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};

use crate::error::McpError;
use crate::protocol::{Incoming, RpcRequest};

/// One serialized frame on its way out, with the id it correlates to (HTTP resolves a failed
/// request by id; stdio does not need it).
#[derive(Debug, Clone)]
pub struct Outbound {
    /// The JSON-RPC id.
    pub id: u64,
    /// The serialized frame.
    pub body: String,
}

/// The state of the connection, guarded because the reader task and the callers race.
enum State {
    /// Frames can still travel.
    Open,
    /// The connection is gone, with the reason to report.
    Closed(McpError),
}

/// One live JSON-RPC conversation.
pub struct Connection {
    /// The server namespace, for error messages.
    server: String,
    /// Frames to write, handled by whichever transport owns the other end.
    outgoing: mpsc::UnboundedSender<Outbound>,
    /// Requests awaiting a response, keyed by id.
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>,
    /// The next correlation id.
    next_id: AtomicU64,
    /// The state, plus a `Notify` so a caller can await the close.
    state: Mutex<State>,
    closed: Notify,
    /// Fired when the server says its tool list changed.
    tools_changed: Notify,
}

impl Connection {
    /// A connection over `outgoing`.
    pub fn new(server: impl Into<String>, outgoing: mpsc::UnboundedSender<Outbound>) -> Arc<Connection> {
        Arc::new(Connection {
            server: server.into(),
            outgoing,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            state: Mutex::new(State::Open),
            closed: Notify::new(),
            tools_changed: Notify::new(),
        })
    }

    /// The server namespace.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// Send one request and await its result, giving up after `timeout`.
    pub async fn request(&self, method: &str, params: Option<Value>, timeout: Duration) -> Result<Value, McpError> {
        if let Some(err) = self.closed_reason() {
            return Err(err);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("mcp pending lock poisoned").insert(id, tx);
        let frame = serde_json::to_string(&RpcRequest::new(id, method, params)).map_err(|err| McpError::Protocol {
            server: self.server.clone(),
            reason: format!("could not serialize '{method}': {err}"),
        })?;
        if self.outgoing.send(Outbound { id, body: frame }).is_err() {
            self.pending.lock().expect("mcp pending lock poisoned").remove(&id);
            return Err(self
                .closed_reason()
                .unwrap_or_else(|| McpError::Closed { server: self.server.clone(), reason: "the transport is gone".to_string() }));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(err))) => Err(err),
            // The sender was dropped: the connection closed while we waited.
            Ok(Err(_)) => Err(self
                .closed_reason()
                .unwrap_or_else(|| McpError::Closed { server: self.server.clone(), reason: "the connection closed".to_string() })),
            Err(_) => {
                self.pending.lock().expect("mcp pending lock poisoned").remove(&id);
                Err(McpError::Timeout { server: self.server.clone(), method: method.to_string(), after: timeout })
            }
        }
    }

    /// Route one frame read off the transport.
    ///
    /// A malformed frame is logged, not fatal: a server that writes one bad line should not
    /// take down a conversation that is otherwise healthy (spec §8's resilience rule).
    pub fn handle_frame(&self, text: &str) {
        let incoming: Incoming = match serde_json::from_str(text) {
            Ok(incoming) => incoming,
            Err(err) => {
                harness_log::warn(
                    "harness-mcp",
                    format!("MCP server \"{}\" sent a frame that is not JSON-RPC ({err})", self.server),
                );
                return;
            }
        };
        if incoming.is_response() {
            let Some(id) = incoming.id.as_ref().and_then(Value::as_u64) else {
                harness_log::warn(
                    "harness-mcp",
                    format!("MCP server \"{}\" answered with a non-numeric id", self.server),
                );
                return;
            };
            let waiter = self.pending.lock().expect("mcp pending lock poisoned").remove(&id);
            if let Some(waiter) = waiter {
                let outcome = match (incoming.result, incoming.error) {
                    (_, Some(error)) => Err(McpError::Rpc { server: self.server.clone(), error }),
                    (Some(result), None) => Ok(result),
                    (None, None) => Err(McpError::Protocol {
                        server: self.server.clone(),
                        reason: format!("response {id} carried neither a result nor an error"),
                    }),
                };
                let _ = waiter.send(outcome);
            }
            return;
        }
        if incoming.is_notification() {
            let method = incoming.method.as_deref().unwrap_or_default();
            if method == "notifications/tools/list_changed" {
                // `notify_one` stores a permit, so a notification that arrives between two of
                // the supervisor's awaits is still acted on.
                self.tools_changed.notify_one();
            }
            // Every other notification (logging, progress, …) is out of scope: the bridge
            // speaks Tools only, and a notification is informational by definition.
            return;
        }
        if incoming.is_request() {
            let method = incoming.method.clone().unwrap_or_default();
            harness_log::debug(
                "harness-mcp",
                format!("MCP server \"{}\" asked for '{method}'; refusing (tools-only client)", self.server),
            );
            let id = incoming.id.clone().unwrap_or(Value::Null);
            let body = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": crate::protocol::unsupported_server_request_message(&method) },
            })
            .to_string();
            let _ = self.outgoing.send(Outbound { id: 0, body });
        }
    }

    /// Send a JSON-RPC notification (no id, no answer).
    pub fn notify(&self, method: &str, params: Option<Value>) {
        let body = match serde_json::to_string(&crate::protocol::RpcNotification::new(method, params)) {
            Ok(body) => body,
            Err(err) => {
                harness_log::warn("harness-mcp", format!("could not serialize notification '{method}': {err}"));
                return;
            }
        };
        let _ = self.outgoing.send(Outbound { id: 0, body });
    }

    /// Fail one in-flight request: a transport-level failure on a single round trip (an HTTP
    /// error status, a refused socket) resolves *that* call, and leaves the connection itself
    /// to the transport that owns it.
    pub fn fail_request(&self, id: u64, err: McpError) {
        let waiter = self.pending.lock().expect("mcp pending lock poisoned").remove(&id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(Err(err));
        }
    }

    /// Whether the server announced a new tool list, waiting up to `timeout`.
    ///
    /// A `Notify` has no history, so the caller re-lists after this returns — re-listing twice
    /// is harmless, missing an update is not.
    pub async fn tools_changed(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.tools_changed.notified()).await.is_ok()
    }

    /// Mark the connection closed and fail everything still in flight.
    pub fn close(&self, reason: McpError) {
        {
            let mut state = self.state.lock().expect("mcp state lock poisoned");
            if let State::Closed(existing) = &*state {
                let _ = existing;
                return;
            }
            *state = State::Closed(reason.clone());
        }
        let pending: Vec<_> = self.pending.lock().expect("mcp pending lock poisoned").drain().collect();
        for (_id, waiter) in pending {
            let _ = waiter.send(Err(reason.clone()));
        }
        self.closed.notify_waiters();
    }

    /// Why the connection is closed, if it is.
    pub fn closed_reason(&self) -> Option<McpError> {
        match &*self.state.lock().expect("mcp state lock poisoned") {
            State::Open => None,
            State::Closed(err) => Some(err.clone()),
        }
    }

    /// Wait until the connection closes, and report why.
    pub async fn wait_closed(&self) -> McpError {
        loop {
            if let Some(err) = self.closed_reason() {
                return err;
            }
            self.closed.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> (Arc<Connection>, mpsc::UnboundedReceiver<Outbound>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Connection::new("demo", tx), rx)
    }

    #[tokio::test]
    async fn a_request_is_correlated_with_its_response() {
        let (connection, mut outgoing) = connection();
        let call = {
            let connection = Arc::clone(&connection);
            tokio::spawn(async move { connection.request("tools/list", None, Duration::from_secs(5)).await })
        };
        let frame = outgoing.recv().await.expect("a frame");
        let parsed: Value = serde_json::from_str(&frame.body).unwrap();
        assert_eq!(parsed["method"], "tools/list");
        assert_eq!(parsed["id"], 1);
        connection.handle_frame(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": [] } }).to_string());
        assert_eq!(call.await.unwrap().unwrap(), json!({ "tools": [] }));
    }

    #[tokio::test]
    async fn a_json_rpc_error_comes_back_as_an_error() {
        let (connection, mut outgoing) = connection();
        let call = {
            let connection = Arc::clone(&connection);
            tokio::spawn(async move { connection.request("tools/call", None, Duration::from_secs(5)).await })
        };
        let _frame = outgoing.recv().await.expect("a frame");
        connection.handle_frame(
            &json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": "bad arguments" } }).to_string(),
        );
        let err = call.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), "MCP_RPC");
        assert!(err.to_string().contains("bad arguments"), "{err}");
    }

    #[tokio::test]
    async fn a_timeout_does_not_leave_a_pending_waiter_behind() {
        let (connection, _outgoing) = connection();
        let err = connection.request("tools/list", None, Duration::from_millis(20)).await.unwrap_err();
        assert_eq!(err.kind(), "MCP_TIMEOUT");
        assert!(connection.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn closing_fails_everything_in_flight() {
        let (connection, _outgoing) = connection();
        let call = {
            let connection = Arc::clone(&connection);
            tokio::spawn(async move { connection.request("tools/list", None, Duration::from_secs(30)).await })
        };
        tokio::task::yield_now().await;
        connection.close(McpError::Terminated { server: "demo".into() });
        let err = call.await.unwrap().unwrap_err();
        assert_eq!(err.to_string(), "MCP server \"demo\" process terminated unexpectedly");
        assert!(connection.closed_reason().is_some());
    }

    #[tokio::test]
    async fn a_server_request_is_answered_with_a_refusal() {
        let (connection, mut outgoing) = connection();
        connection.handle_frame(&json!({ "jsonrpc": "2.0", "id": 9, "method": "roots/list" }).to_string());
        let reply = outgoing.recv().await.expect("a reply frame");
        let parsed: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(parsed["id"], 9);
        assert_eq!(parsed["error"]["code"], -32601);
        assert!(parsed["error"]["message"].as_str().unwrap().contains("tools-only"));
    }

    #[tokio::test]
    async fn a_broken_frame_is_survivable_and_a_notification_is_seen() {
        let (connection, _outgoing) = connection();
        connection.handle_frame("not json at all");
        connection.handle_frame(&json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }).to_string());
        assert!(connection.tools_changed(Duration::from_millis(10)).await, "the notification fires the waiters");
        assert!(connection.closed_reason().is_none(), "the connection is still healthy");
    }
}
