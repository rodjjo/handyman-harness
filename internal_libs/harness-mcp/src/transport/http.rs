//! The `streamable-http` transport (spec §2.2): JSON-RPC over HTTP POST.
//!
//! The MCP "Streamable HTTP" transport sends one JSON-RPC message per POST and answers with
//! either a single JSON object or an SSE stream carrying the messages for that request. Both
//! are handled here: a JSON body is routed straight through, an `text/event-stream` body is
//! split into its `data:` payloads and every one is routed (the response to us is the one
//! whose id matches, and anything else — a notification, a server request — is handled by the
//! connection the same way it would be over stdio).
//!
//! One deliberate limitation: the spec's server→client GET stream is not opened, so an HTTP
//! server's `notifications/tools/list_changed` is observed when it rides a response to one of
//! our requests (or on the operator's **Refresh**, which re-lists the tools). The stdio
//! transport sees the notification directly. This is documented in `docs/running.md`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::ServerSpec;
use crate::error::McpError;
use crate::transport::{Connection, Outbound};

/// A live HTTP conversation.
pub struct HttpTransport {
    /// The JSON-RPC conversation.
    pub connection: Arc<Connection>,
    /// Frames on their way out (shared with the pump's per-request tasks).
    closed: Arc<AtomicBool>,
    pump: JoinHandle<()>,
}

impl HttpTransport {
    /// Dial `spec` and start the pump.
    pub fn spawn(spec: &ServerSpec, client: reqwest::Client) -> Result<HttpTransport, McpError> {
        let url = spec.url.clone().ok_or_else(|| McpError::Transport {
            server: spec.server_name.clone(),
            reason: "no url is configured".to_string(),
        })?;
        let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
        let connection = Connection::new(spec.server_name.clone(), outgoing_tx);
        let closed = Arc::new(AtomicBool::new(false));
        let pump = spawn_pump(
            Arc::clone(&connection),
            client,
            url,
            spec.headers.clone(),
            outgoing_rx,
            Arc::clone(&closed),
        );
        Ok(HttpTransport { connection, closed, pump })
    }

    /// Stop the transport: in-flight requests are failed, and nothing new is sent.
    pub async fn shutdown(&self, reason: McpError) {
        self.closed.store(true, Ordering::SeqCst);
        self.connection.close(reason);
        self.pump.abort();
    }

    /// Wait for the pump to finish (used on teardown).
    pub async fn join(self) {
        let _ = self.pump.await;
    }
}

/// How long one HTTP round trip may take when the caller did not name a deadline.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(60);

fn spawn_pump(
    connection: Arc<Connection>,
    client: reqwest::Client,
    url: String,
    headers: std::collections::BTreeMap<String, String>,
    mut outgoing: mpsc::UnboundedReceiver<Outbound>,
    closed: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // The host environment, for `${VAR}` expansion in the configured headers.
        let host: std::collections::BTreeMap<String, String> = std::env::vars_os()
            .map(|(key, value)| (key.to_string_lossy().to_string(), value.to_string_lossy().to_string()))
            .collect();
        // The session id the server handed us on the first response, echoed afterwards.
        let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mut tasks: Vec<JoinHandle<()>> = Vec::new();
        while let Some(frame) = outgoing.recv().await {
            if closed.load(Ordering::SeqCst) {
                break;
            }
            tasks.retain(|task| !task.is_finished());
            let connection = Arc::clone(&connection);
            let client = client.clone();
            let url = url.clone();
            let headers = headers.clone();
            let host = host.clone();
            let session = Arc::clone(&session);
            tasks.push(tokio::spawn(async move {
                let outcome = post_frame(&client, &url, &headers, &host, &session, &frame.body).await;
                match outcome {
                    Ok(body) => route_body(&connection, &body),
                    Err(reason) => {
                        // Resolve this request (and only this one) so a single failed round trip
                        // does not look like a hang.
                        connection.fail_request(frame.id, McpError::Transport {
                            server: connection.server().to_string(),
                            reason,
                        });
                    }
                }
            }));
        }
    })
}

/// POST one frame and return the response body.
async fn post_frame(
    client: &reqwest::Client,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    host: &std::collections::BTreeMap<String, String>,
    session: &Arc<Mutex<Option<String>>>,
    body: &str,
) -> Result<String, String> {
    let mut request = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .timeout(DEFAULT_HTTP_TIMEOUT)
        .body(body.to_string());
    for (key, value) in headers {
        request = request.header(key.as_str(), crate::transport::stdio::expand_env(value, host));
    }
    if let Some(id) = session.lock().expect("mcp session lock poisoned").clone() {
        request = request.header("mcp-session-id", id);
    }
    let response = request.send().await.map_err(|err| err.to_string())?;
    if let Some(id) = response.headers().get("mcp-session-id").and_then(|value| value.to_str().ok()) {
        *session.lock().expect("mcp session lock poisoned") = Some(id.to_string());
    }
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let text = response.text().await.map_err(|err| err.to_string())?;
    if !status.is_success() {
        let snippet: String = text.chars().take(200).collect();
        return Err(format!("HTTP {status}: {snippet}"));
    }
    // A few servers answer an SSE stream with a generic content type; a body whose first
    // meaningful line is an `event:`/`data:` field is stream-shaped whatever the header says.
    let looks_like_sse = text.trim_start().starts_with("event:") || text.trim_start().starts_with("data:");
    if content_type.contains("text/event-stream") || looks_like_sse {
        // Re-emit the SSE payloads as newline-delimited frames the connection understands.
        let frames = sse_frames(&text);
        if !frames.is_empty() {
            return Ok(frames.join("\n"));
        }
    }
    Ok(text)
}

/// Route a response body: one JSON-RPC frame, or several newline-delimited ones (the SSE
/// payloads were folded into that shape by [`post_frame`]).
fn route_body(connection: &Arc<Connection>, body: &str) {
    for line in body.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            connection.handle_frame(trimmed);
        }
    }
}

/// The `data:` payloads of an SSE body, in order.
pub fn sse_frames(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|payload| !payload.is_empty() && *payload != "[DONE]")
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_payloads_are_extracted_in_order() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\ndata: [DONE]\n";
        let frames = sse_frames(body);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].contains("\"id\":1"));
        assert!(frames[1].contains("list_changed"));
    }

    #[test]
    fn a_plain_json_body_is_one_frame() {
        assert!(sse_frames("{\"jsonrpc\":\"2.0\"}").is_empty(), "only `data:` lines are SSE");
    }
}
