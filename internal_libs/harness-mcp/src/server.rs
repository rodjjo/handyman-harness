//! One MCP server: its connection lifecycle, its bridged tools, and its status.
//!
//! A [`McpServer`] is a supervisor task plus the shared state the tools and the UI read. The
//! task owns the six phases of the spec's lifecycle — connect and `initialize`, discover
//! `tools/list`, register the tools, dispatch calls, re-sync on `list_changed`, and recover
//! from a dropped connection with exponential backoff — while every registered tool handler
//! looks up the *current* connection at call time. That indirection is what makes a reconnect
//! invisible to the tool registry: the schemas stay registered (spec: "existing tool schemas
//! remain visible temporarily while reconnect attempts proceed") and start working again the
//! moment a new connection is up.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use harness_client::tools::{Tool, ToolContext, ToolError, ToolOptions};
use harness_database::Database;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::config::{ServerSpec, Transport};
use crate::error::McpError;
use crate::naming::public_tool_name;
use crate::protocol::{
    initialize_params, normalize_content, CallToolResult, InitializeResult, NormalizeOptions, RemoteTool, ToolsListResult,
};
use crate::transport::http::HttpTransport;
use crate::transport::stdio::StdioTransport;
use crate::transport::Connection;

/// How long the `initialize` handshake may take.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one `tools/list` page may take.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// How many pages of `tools/list` the bridge follows before it decides a server is looping.
pub const MAX_LIST_PAGES: usize = 64;
/// How often a connected supervisor re-checks the tool list even with no notification: a
/// housekeeping tick, since a notification has no history to replay.
const TOOLS_CHANGED_TICK: Duration = Duration::from_secs(3600);

/// How much longer a bridged tool's **dispatch** timeout is than the MCP call deadline it wraps.
///
/// The call itself gives up at `tool_call_timeout_ms` and answers with the error that says which
/// server and which method did not answer; the framework's dispatch timeout is only a backstop. With
/// both set to the same duration the two timers fire together and the race decides what the model
/// sees — under load it reported `timed out after 0.3s` instead of
/// `MCP server "fixture" did not answer 'tools/call' within 300ms`, which hides where the time went
/// (and makes the deadline test flaky). The grace is short enough that a genuinely stuck call still
/// returns promptly.
const TOOL_TIMEOUT_GRACE: Duration = Duration::from_millis(500);

/// Whether a caller's model route accepts images (the same seam `read_image` uses).
pub type VisionResolver = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Where bridged tools are registered. `harness-core` implements this over the agent client's
/// tool registry; a test implements it over a `Vec`.
///
/// Keeping it a trait is what lets this crate own the protocol without knowing how the
/// harness stores its tools — the same seam shape the goal, todo, job and skill families use.
pub trait McpToolSink: Send + Sync {
    /// Register one bridged tool. A name that is already taken is the caller's problem to
    /// resolve (the bridge unregisters before it re-registers).
    fn register(&self, tool: Tool) -> Result<(), String>;
    /// Remove one bridged tool by its public name. Returns whether it was there.
    fn unregister(&self, name: &str) -> bool;
}

/// What a server is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerState {
    /// Declared but switched off.
    Disabled,
    /// Dialling or handshaking.
    Connecting,
    /// Connected, initialized, and its tools are registered.
    Ready,
    /// The connection dropped and the supervisor is backing off before a retry.
    Reconnecting,
    /// Given up (a config error, or the reconnect budget exhausted).
    Failed,
}

impl ServerState {
    /// The wire spelling (the tab renders it directly).
    pub fn as_str(self) -> &'static str {
        match self {
            ServerState::Disabled => "disabled",
            ServerState::Connecting => "connecting",
            ServerState::Ready => "ready",
            ServerState::Reconnecting => "reconnecting",
            ServerState::Failed => "failed",
        }
    }
}

/// One bridged tool, as the UI lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeToolView {
    /// The model-facing name (`mcp__<server>__<tool>`).
    pub name: String,
    /// The name the remote server knows.
    pub raw_name: String,
    /// The description the model reads.
    pub description: String,
}

/// The outcome of a server's **first** connection attempt.
///
/// `failOnStartupError` is about boot, not about every later reconnect: this is what lets the
/// harness decide whether to abort startup without waiting for a server that is merely backing
/// off after a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstOutcome {
    /// It connected, handshook and published its tools.
    Ready,
    /// It could not, with the reason.
    Failed(String),
}

/// The runtime status of one server.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    /// What it is doing.
    pub state: ServerState,
    /// Why it is not ready, when it is not.
    pub error: Option<String>,
    /// The revision the server answered with.
    pub protocol_version: Option<String>,
    /// Who the server says it is.
    pub server_info: Option<String>,
    /// How many consecutive reconnect attempts have failed.
    pub attempts: u32,
}

impl ServerStatus {
    /// A status in `state` with no error.
    pub fn new(state: ServerState) -> Self {
        ServerStatus { state, error: None, protocol_version: None, server_info: None, attempts: 0 }
    }
}

/// One MCP server, declared and (when enabled) connected.
pub struct McpServer {
    /// The validated declaration.
    pub spec: ServerSpec,
    inner: Arc<Inner>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

/// The state shared between a server's supervisor task, its tools and the UI.
struct Inner {
    spec: ServerSpec,
    db: Database,
    vision: VisionResolver,
    sink: Arc<dyn McpToolSink>,
    /// The live connection, when there is one: the tool handlers read it per call.
    connection: RwLock<Option<Arc<Connection>>>,
    /// The live transport, so shutdown can tear it down politely.
    transport: Mutex<Option<TransportHandle>>,
    /// The tools currently registered, in name order.
    tools: RwLock<Vec<BridgeToolView>>,
    /// What the server is doing.
    status: RwLock<ServerStatus>,
    /// The number of consecutive failed attempts (reset on a successful connect).
    attempts: AtomicU32,
    /// The first connect's outcome (recorded exactly once), with a `Notify` for its waiters.
    first_outcome: Mutex<Option<FirstOutcome>>,
    first_outcome_ready: Notify,
    /// Asked to re-list (the operator's Refresh) or to stop.
    wake: Notify,
    /// Set when the supervisor must tear down and stop reconnecting.
    stopping: AtomicBool,
}

/// The live transport, whichever kind it is.
enum TransportHandle {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl TransportHandle {
    /// Stop the transport and wait for its pumps to finish.
    async fn shutdown(self, reason: McpError) {
        match self {
            TransportHandle::Stdio(transport) => {
                transport.shutdown().await;
                transport.join().await;
            }
            TransportHandle::Http(transport) => {
                transport.shutdown(reason).await;
                transport.join().await;
            }
        }
    }
}

impl McpServer {
    /// Build a server (no connection yet) and start its supervisor when possible.
    ///
    /// `db` is where a bridged image block is stored; `vision` answers whether a caller's
    /// model route accepts images; `sink` is the harness's tool registry.
    pub fn start(
        spec: ServerSpec,
        db: Database,
        vision: VisionResolver,
        sink: Arc<dyn McpToolSink>,
    ) -> Arc<McpServer> {
        let inner = Arc::new(Inner {
            spec: spec.clone(),
            db,
            vision,
            sink,
            connection: RwLock::new(None),
            transport: Mutex::new(None),
            tools: RwLock::new(Vec::new()),
            status: RwLock::new(ServerStatus::new(if spec.enabled { ServerState::Connecting } else { ServerState::Disabled })),
            attempts: AtomicU32::new(0),
            first_outcome: Mutex::new(None),
            first_outcome_ready: Notify::new(),
            wake: Notify::new(),
            stopping: AtomicBool::new(false),
        });
        let server = Arc::new(McpServer { spec, inner: Arc::clone(&inner), supervisor: Mutex::new(None) });
        if inner.spec.enabled {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let task = handle.spawn(supervise(Arc::clone(&inner)));
                    *server.supervisor.lock().expect("mcp supervisor lock poisoned") = Some(task);
                }
                Err(_) => harness_log::warn(
                    "harness-mcp",
                    format!("MCP server '{}' was enabled outside a tokio runtime and was not started", inner.spec.id),
                ),
            }
        }
        server
    }

    /// The server's namespace.
    pub fn server_name(&self) -> &str {
        &self.spec.server_name
    }

    /// Its current status.
    pub fn status(&self) -> ServerStatus {
        self.inner.status.read().expect("mcp status lock poisoned").clone()
    }

    /// The tools it currently has registered.
    pub fn tools(&self) -> Vec<BridgeToolView> {
        self.inner.tools.read().expect("mcp tools lock poisoned").clone()
    }

    /// Wait (up to `timeout`) for the first connection attempt's outcome.
    pub async fn wait_first_outcome(&self, timeout: Duration) -> Option<FirstOutcome> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(outcome) = self.inner.first_outcome.lock().expect("mcp outcome lock poisoned").clone() {
                return Some(outcome);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            let _ = tokio::time::timeout(left, self.inner.first_outcome_ready.notified()).await;
        }
    }

    /// Ask the supervisor to re-list the server's tools (the operator's Refresh).
    pub fn request_refresh(&self) {
        self.inner.wake.notify_one();
    }

    /// Stop the server: unregister its tools, tear the transport down, and stop reconnecting.
    pub async fn shutdown(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.wake.notify_one();
        let task = self.supervisor.lock().expect("mcp supervisor lock poisoned").take();
        if let Some(task) = task {
            // The supervisor notices `stopping` at its next select and cleans up after itself.
            let _ = tokio::time::timeout(Duration::from_secs(6), task).await;
        }
        self.inner.unregister_all();
    }
}

impl Inner {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Record the first connect's outcome, once.
    fn record_first_outcome(&self, outcome: FirstOutcome) {
        let mut held = self.first_outcome.lock().expect("mcp outcome lock poisoned");
        if held.is_none() {
            *held = Some(outcome);
            drop(held);
            self.first_outcome_ready.notify_waiters();
        }
    }

    fn set_status(&self, state: ServerState, error: Option<String>) {
        let mut status = self.status.write().expect("mcp status lock poisoned");
        status.state = state;
        status.error = error;
        status.attempts = self.attempts.load(Ordering::SeqCst);
    }

    /// Dial (or launch) the server and complete the handshake and first tool listing.
    async fn connect(inner: &Arc<Inner>) -> Result<Arc<Connection>, McpError> {
        let connection = match inner.spec.transport {
            Transport::Stdio => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                let transport = StdioTransport::spawn(&inner.spec, &cwd)?;
                let connection = Arc::clone(&transport.connection);
                *inner.transport.lock().expect("mcp transport lock poisoned") = Some(TransportHandle::Stdio(transport));
                connection
            }
            Transport::StreamableHttp => {
                let transport = HttpTransport::spawn(&inner.spec, reqwest::Client::new())?;
                let connection = Arc::clone(&transport.connection);
                *inner.transport.lock().expect("mcp transport lock poisoned") = Some(TransportHandle::Http(transport));
                connection
            }
        };

        // Phase 1: the handshake. A server that does not support Tools is refused here rather
        // than being bridged into an empty tool list.
        let raw = connection.request("initialize", Some(initialize_params()), HANDSHAKE_TIMEOUT).await?;
        let initialized: InitializeResult = serde_json::from_value(raw).map_err(|err| McpError::Protocol {
            server: inner.spec.server_name.clone(),
            reason: format!("initialize answered with an unusable result: {err}"),
        })?;
        if !initialized.supports_tools() {
            return Err(McpError::Protocol {
                server: inner.spec.server_name.clone(),
                reason: "the server does not advertise the tools capability".to_string(),
            });
        }
        {
            let mut status = inner.status.write().expect("mcp status lock poisoned");
            status.protocol_version = Some(initialized.protocol_version.clone());
            status.server_info = Some(initialized.server_label());
        }
        connection.notify("notifications/initialized", None);

        // Phases 2 and 3: discover and register.
        *inner.connection.write().expect("mcp connection lock poisoned") = Some(Arc::clone(&connection));
        inner.attempts.store(0, Ordering::SeqCst);
        let discovered = inner.discover(&connection).await?;
        Inner::publish(inner, discovered)?;
        Ok(connection)
    }

    /// Follow `tools/list` to the end of its pagination.
    async fn discover(&self, connection: &Arc<Connection>) -> Result<Vec<RemoteTool>, McpError> {
        let mut tools: Vec<RemoteTool> = Vec::new();
        let mut cursor: Option<String> = None;
        for _page in 0..MAX_LIST_PAGES {
            let params = cursor.clone().map(|cursor| json!({ "cursor": cursor }));
            let raw = connection.request("tools/list", params, LIST_TIMEOUT).await?;
            let page: ToolsListResult = serde_json::from_value(raw).map_err(|err| McpError::Protocol {
                server: self.spec.server_name.clone(),
                reason: format!("tools/list answered with an unusable result: {err}"),
            })?;
            tools.extend(page.tools);
            match page.next_cursor.filter(|cursor| !cursor.is_empty()) {
                Some(next) => cursor = Some(next),
                None => return Ok(tools),
            }
        }
        Err(McpError::Protocol {
            server: self.spec.server_name.clone(),
            reason: format!("tools/list did not finish within {MAX_LIST_PAGES} pages"),
        })
    }

    /// Project the discovered tools onto the harness registry, replacing whatever is there.
    ///
    /// The whole update is validated first (spec §4.3): a duplicate raw name means the server's
    /// listing is malformed, and the previous registrations are left untouched rather than
    /// half-replaced. A single tool with an unusable schema is skipped with a warning instead
    /// (spec §8), so one bad tool cannot hide the rest.
    fn publish(inner: &Arc<Inner>, discovered: Vec<RemoteTool>) -> Result<(), McpError> {
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for tool in &discovered {
            if tool.name.trim().is_empty() {
                return Err(McpError::Protocol {
                    server: inner.spec.server_name.clone(),
                    reason: "tools/list published a tool with no name".to_string(),
                });
            }
            if !seen.insert(tool.name.clone()) {
                return Err(McpError::Protocol {
                    server: inner.spec.server_name.clone(),
                    reason: format!("tools/list published '{}' twice; the listing is malformed", tool.name),
                });
            }
        }
        let mut built: Vec<(BridgeToolView, Tool)> = Vec::new();
        for remote in discovered {
            if remote.input_schema.as_ref().is_some_and(|schema| !schema.is_object()) {
                harness_log::warn(
                    "harness-mcp",
                    format!(
                        "MCP server \"{}\" published '{}' with a schema that is not an object; skipping it",
                        inner.spec.server_name, remote.name
                    ),
                );
                continue;
            }
            let view = BridgeToolView {
                name: public_tool_name(&inner.spec.server_name, &remote.name),
                raw_name: remote.name.clone(),
                description: remote.model_description(),
            };
            let tool = Inner::build_tool(inner, &view, &remote);
            built.push((view, tool));
        }
        inner.replace_registrations(built)
    }

    /// Swap the registry's view of this server for `built`, atomically from the model's side.
    fn replace_registrations(&self, built: Vec<(BridgeToolView, Tool)>) -> Result<(), McpError> {
        let previous: Vec<BridgeToolView> = self.tools.read().expect("mcp tools lock poisoned").clone();
        let next: Vec<BridgeToolView> = built.iter().map(|(view, _)| view.clone()).collect();
        // Remove what is gone or changed, then (re)register everything we have. Re-registering
        // a tool whose name survived is what makes an updated schema reach the model.
        for old in &previous {
            let same = next.iter().find(|view| view.name == old.name) == Some(old);
            if !same {
                self.sink.unregister(&old.name);
            }
        }
        for (view, tool) in built {
            let already = previous.iter().find(|old| old.name == view.name) == Some(&view);
            if !already {
                if let Err(reason) = self.sink.register(tool) {
                    // A collision with a non-MCP tool is a deployment problem, not a protocol
                    // one: report it and keep the server's other tools working.
                    harness_log::warn(
                        "harness-mcp",
                        format!("MCP tool '{}' could not be registered: {reason}", view.name),
                    );
                }
            }
        }
        *self.tools.write().expect("mcp tools lock poisoned") = next;
        Ok(())
    }

    /// Drop every registration this server owns (connection lost for good, or shutdown).
    fn unregister_all(&self) {
        let tools: Vec<BridgeToolView> = self.tools.write().expect("mcp tools lock poisoned").drain(..).collect();
        for tool in tools {
            self.sink.unregister(&tool.name);
        }
    }

    /// Build the native tool for one remote tool.
    fn build_tool(inner: &Arc<Inner>, view: &BridgeToolView, remote: &RemoteTool) -> Tool {
        let inner = Arc::clone(inner);
        let raw_name = remote.name.clone();
        let server_name = inner.spec.server_name.clone();
        let timeout = inner.spec.tool_call_timeout;
        Tool::builder(
            view.name.clone(),
            Some(format!("[MCP: {server_name}] {}", remote.model_description())),
            remote.parameters(),
        )
        .short_system_prompt(format!("reach the '{server_name}' MCP server through this bridged tool."))
        .options(ToolOptions { timeout: Some(timeout.saturating_add(TOOL_TIMEOUT_GRACE)), parallel: true, cancellable: true, ..Default::default() })
        .handler(Arc::new(move |ctx, args| {
            let inner = Arc::clone(&inner);
            let raw_name = raw_name.clone();
            Box::pin(async move { inner.call_tool(&raw_name, args, &ctx).await })
        }))
    }

    /// Dispatch one tool call to the server (spec §6).
    async fn call_tool(&self, raw_name: &str, args: Value, ctx: &ToolContext) -> Result<String, ToolError> {
        let tool_name = public_tool_name(&self.spec.server_name, raw_name);
        let connection = self.connection.read().expect("mcp connection lock poisoned").clone();
        let Some(connection) = connection else {
            return Err(ToolError::new(
                tool_name,
                McpError::Closed { server: self.spec.server_name.clone(), reason: "no connection is open".to_string() }.to_string(),
            ));
        };
        // The raw name travels; the compound public name never does (spec §6.1).
        let params = json!({ "name": raw_name, "arguments": args });
        // The call observes the harness's abort signal: a stop while a server is thinking ends
        // the call here rather than after the deadline (spec: "cooperative timeout and
        // cancellation"). Dropping the request leaves its id unclaimed; the server's eventual
        // answer is discarded when it arrives.
        let raw = tokio::select! {
            outcome = connection.request("tools/call", Some(params), self.spec.tool_call_timeout) => {
                outcome.map_err(|err| ToolError::new(tool_name.clone(), err.to_string()))?
            }
            _ = wait_for_cancel(ctx) => return Err(ToolError::cancelled(&tool_name)),
        };
        let result: CallToolResult = serde_json::from_value(raw).map_err(|err| {
            ToolError::new(
                tool_name.clone(),
                McpError::Protocol {
                    server: self.spec.server_name.clone(),
                    reason: format!("tools/call answered with an unusable result: {err}"),
                }
                .to_string(),
            )
        })?;
        // The caller's session decides whether an inline image can be used at all.
        let session = ctx.caller.session_id.clone().unwrap_or_default();
        let images_supported = (self.vision)(&session);
        let db = self.db.clone();
        let mut save = |bytes: &[u8], format: &str| {
            db.write_mcp_attachment(&session, bytes, format)
                .map(|path| path.display().to_string())
                .map_err(|err| err.to_string())
        };
        let mut options = NormalizeOptions { images_supported, save_image: &mut save };
        let text = normalize_content(&result.content, &mut options);
        if result.is_error {
            // Spec §6.3: a server-side failure is a *failure*, not a successful result whose
            // text happens to be an error message.
            let message = if text.trim().is_empty() { "the server reported an error".to_string() } else { text };
            return Err(ToolError::new(tool_name, message));
        }
        if text.trim().is_empty() {
            return Ok("(the MCP server returned no content)".to_string());
        }
        Ok(text)
    }

    /// Re-list the tools and swap the registrations (a `list_changed`, or the operator's
    /// Refresh). A failure leaves the current registrations alone.
    async fn refresh(inner: &Arc<Inner>) {
        let connection = inner.connection.read().expect("mcp connection lock poisoned").clone();
        let Some(connection) = connection else {
            return;
        };
        match inner.discover(&connection).await {
            Ok(discovered) => {
                if let Err(err) = Inner::publish(inner, discovered) {
                    harness_log::warn("harness-mcp", format!("MCP server '{}' tool re-sync refused: {err}", inner.spec.id));
                }
            }
            Err(err) => harness_log::warn("harness-mcp", format!("MCP server '{}' tool re-sync failed: {err}", inner.spec.id)),
        }
    }

    /// Tear down the live transport (if any) and forget the connection.
    async fn drop_transport(&self) {
        *self.connection.write().expect("mcp connection lock poisoned") = None;
        let handle = self.transport.lock().expect("mcp transport lock poisoned").take();
        if let Some(handle) = handle {
            handle
                .shutdown(McpError::Closed {
                    server: self.spec.server_name.clone(),
                    reason: "the bridge shut the transport down".to_string(),
                })
                .await;
        }
    }
}

/// How often a bridged call checks the harness's abort signal while it waits for a server.
///
/// The flag is a plain `AtomicBool` (the same one every other tool observes), so polling is the
/// contract; ten times a second is far finer than a human stop.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// Resolve when the caller asked this call to stop.
async fn wait_for_cancel(ctx: &ToolContext) {
    while !ctx.is_cancelled() {
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

/// The supervisor: connect, publish, react, recover (spec §5, phases 1–6).
async fn supervise(inner: Arc<Inner>) {
    let mut attempt: u32 = 0;
    let mut last_error: Option<String> = None;
    loop {
        if inner.stopping() {
            break;
        }
        inner.attempts.store(attempt, Ordering::SeqCst);
        inner.set_status(if attempt == 0 { ServerState::Connecting } else { ServerState::Reconnecting }, last_error.clone());
        match Inner::connect(&inner).await {
            Ok(connection) => {
                attempt = 0;
                inner.attempts.store(0, Ordering::SeqCst);
                inner.record_first_outcome(FirstOutcome::Ready);
                inner.set_status(ServerState::Ready, None);
                last_error = None;
                loop {
                    tokio::select! {
                        closed = connection.wait_closed() => {
                            harness_log::warn(
                                "harness-mcp",
                                format!("MCP server \"{}\" disconnected: {closed}", inner.spec.server_name),
                            );
                            break;
                        }
                        _ = connection.tools_changed(TOOLS_CHANGED_TICK) => {
                            if inner.stopping() { break; }
                            Inner::refresh(&inner).await;
                        }
                        _ = inner.wake.notified() => {
                            if inner.stopping() { break; }
                            Inner::refresh(&inner).await;
                        }
                    }
                }
                inner.drop_transport().await;
                if inner.stopping() {
                    break;
                }
            }
            Err(err) => {
                last_error = Some(err.to_string());
                harness_log::warn("harness-mcp", format!("MCP server '{}' failed to start: {err}", inner.spec.id));
                inner.drop_transport().await;
                if inner.stopping() {
                    break;
                }
                inner.set_status(ServerState::Failed, last_error.clone());
                // The *first* failure is the boot outcome, whatever the retry policy decides
                // afterwards: `failOnStartupError` is about boot, and an operator who wants a
                // server to be waited for simply leaves the flag off (the reconnect loop keeps
                // trying either way).
                inner.record_first_outcome(FirstOutcome::Failed(err.to_string()));
                // A protocol or configuration fault is not something a retry can fix.
                if !err.is_recoverable() {
                    break;
                }
            }
        }
        // Phase 6: exponential backoff with a ceiling.
        let policy = inner.spec.reconnect;
        if !policy.enabled {
            inner.set_status(ServerState::Failed, last_error.clone());
            break;
        }
        attempt = attempt.saturating_add(1);
        inner.attempts.store(attempt, Ordering::SeqCst);
        if attempt > policy.max_attempts {
            harness_log::error(
                "harness-mcp",
                format!("MCP server '{}' gave up after {} reconnect attempts", inner.spec.id, policy.max_attempts),
            );
            inner.unregister_all();
            inner.set_status(
                ServerState::Failed,
                Some(format!(
                    "gave up after {} reconnect attempts{}",
                    policy.max_attempts,
                    last_error.as_deref().map(|err| format!(": {err}")).unwrap_or_default()
                )),
            );
            break;
        }
        inner.set_status(ServerState::Reconnecting, last_error.clone());
        let delay = policy.delay_for(attempt);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = inner.wake.notified() => {}
        }
    }
    inner.unregister_all();
}
