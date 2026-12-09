//! End-to-end bridge tests: a **real child process** over real pipes, and a **real HTTP
//! endpoint** over a loopback socket.
//!
//! Everything here is the bridge's own behaviour against a server that behaves like a server:
//! the fixture binary (`src/bin/harness-mcp-fixture.rs`) speaks the Tools capability, paginates
//! its listing, publishes a live tool-list change, hands back an `isError` result, asks the
//! client for something, hangs, and dies. The tests assert what the spec promises for each:
//! native registration under `mcp__<server>__<tool>`, schema fidelity, error propagation,
//! cooperative timeouts, live re-sync, and recovery.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_client::tools::{CallerContext, Tool, ToolError};
use harness_database::{Database, McpReconnectConfig, McpServerConfig};
use harness_mcp::server::{McpServer, McpToolSink, ServerState, VisionResolver};
use harness_mcp::{public_tool_name, ServerSpec};
use serde_json::{json, Value};

/// The fixture binary, located by cargo for this integration test.
const FIXTURE: &str = env!("CARGO_BIN_EXE_harness-mcp-fixture");

// --- a tool sink that behaves like the harness registry ----------------------

#[derive(Default)]
struct TestSink {
    tools: Mutex<BTreeMap<String, Arc<Tool>>>,
    changes: tokio::sync::Notify,
}

impl McpToolSink for TestSink {
    fn register(&self, tool: Tool) -> Result<(), String> {
        let name = tool.name().to_string();
        {
            let mut held = self.tools.lock().expect("sink lock");
            if held.contains_key(&name) {
                return Err(format!("a tool named '{name}' is already registered"));
            }
            held.insert(name, Arc::new(tool));
        }
        self.changes.notify_waiters();
        Ok(())
    }

    fn unregister(&self, name: &str) -> bool {
        let removed = self.tools.lock().expect("sink lock").remove(name).is_some();
        if removed {
            self.changes.notify_waiters();
        }
        removed
    }
}

impl TestSink {
    fn names(&self) -> Vec<String> {
        self.tools.lock().expect("sink lock").keys().cloned().collect()
    }

    fn has(&self, name: &str) -> bool {
        self.tools.lock().expect("sink lock").contains_key(name)
    }

    /// Call a registered tool the way the agent loop would.
    async fn call(&self, name: &str, args: Value) -> Result<String, ToolError> {
        let tool = Arc::clone(self.tools.lock().expect("sink lock").get(name).unwrap_or_else(|| panic!("'{name}' is registered")));
        tool.spawn("call-1".to_string(), args, CallerContext::human_session("s1")).await
    }

    /// Spawn a call without awaiting it (so a test can abort it).
    fn spawn(&self, name: &str, args: Value) -> harness_client::tools::ManagedTool {
        let tool = Arc::clone(self.tools.lock().expect("sink lock").get(name).unwrap_or_else(|| panic!("'{name}' is registered")));
        tool.spawn("call-1".to_string(), args, CallerContext::human_session("s1"))
    }

    /// The registered tool's projected schema, for the fidelity assertions.
    fn parameters(&self, name: &str) -> Value {
        self.tools.lock().expect("sink lock").get(name).expect("registered").parameters().clone()
    }

    /// Wait until the sink holds `name`.
    async fn wait_for(&self, name: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.has(name) {
                return true;
            }
            let _ = tokio::time::timeout(Duration::from_millis(25), self.changes.notified()).await;
        }
        self.has(name)
    }

}

// --- helpers -----------------------------------------------------------------

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-mcp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn database(tag: &str) -> Database {
    Database::new(scratch(tag)).expect("db")
}

fn stdio_config(id: &str, server_name: &str, mode: Option<&str>, timeout_ms: u64) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        server_name: server_name.into(),
        enabled: true,
        transport: "stdio".into(),
        command: Some(FIXTURE.into()),
        args: mode.map(|mode| vec![format!("--mode={mode}")]).unwrap_or_default(),
        cwd: None,
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
        tool_call_timeout_ms: timeout_ms,
        fail_on_startup_error: false,
        reconnect: McpReconnectConfig { enabled: true, initial_delay_ms: 50, max_delay_ms: 200, max_attempts: 3 },
    }
}

fn vision(supported: bool) -> VisionResolver {
    Arc::new(move |_session: &str| supported)
}

async fn start(config: &McpServerConfig, db: &Database, sink: &Arc<TestSink>, vision: VisionResolver) -> Arc<McpServer> {
    let spec = ServerSpec::parse(config).expect("a valid declaration");
    McpServer::start(spec, db.clone(), vision, Arc::clone(sink) as Arc<dyn McpToolSink>)
}

/// Wait until a call to `name` succeeds — the honest definition of "the bridge recovered".
async fn call_until_ok(sink: &TestSink, name: &str, args: Value, timeout: Duration) -> Result<String, ToolError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = ToolError { tool: name.to_string(), message: "never attempted".to_string() };
    while tokio::time::Instant::now() < deadline {
        match sink.call(name, args.clone()).await {
            Ok(text) => return Ok(text),
            Err(err) => last = err,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(last)
}

/// Wait for a status that carries an error, and return it.
async fn wait_error(server: &McpServer, timeout: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Some(error) = server.status().error {
            return Some(error);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    None
}

async fn wait_ready(server: &McpServer, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if server.status().state == ServerState::Ready {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

// --- stdio: the happy path ---------------------------------------------------

#[tokio::test]
async fn a_stdio_server_is_bridged_into_namespaced_native_tools() {
    let db = database("stdio-happy");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;

    assert!(wait_ready(&server, Duration::from_secs(10)).await, "status: {:?}", server.status());
    // Both pages of the fixture's listing arrived, under the server's namespace.
    for raw in ["echo", "add", "fail", "image", "mixed", "ask_client", "notify_change", "crash", "hang"] {
        let name = public_tool_name("fixture", raw);
        assert!(sink.wait_for(&name, Duration::from_secs(5)).await, "{name} is missing from {:?}", sink.names());
    }
    // The over-long name is shortened to fit the provider ceiling.
    let long = sink.names().into_iter().find(|name| name.len() <= 64 && name.starts_with("mcp__fixture__a-very-long")).expect("the long tool");
    assert!(long.len() <= 64);

    // Schema fidelity: the remote `inputSchema` is projected as-is (spec: "schema fidelity"),
    // with only the missing-schema default filled in.
    let echo_schema = sink.parameters("mcp__fixture__echo");
    assert_eq!(echo_schema["type"], "object", "{echo_schema}");
    assert_eq!(echo_schema["properties"]["text"]["type"], "string", "{echo_schema}");
    assert_eq!(echo_schema["required"], json!(["text"]), "{echo_schema}");

    let status = server.status();
    assert_eq!(status.state, ServerState::Ready);
    assert_eq!(status.protocol_version.as_deref(), Some("2024-11-05"));
    assert!(status.server_info.as_deref().unwrap_or_default().contains("harness-mcp-fixture"), "{status:?}");

    // The schema is projected faithfully, and the call carries the *raw* name back.
    let echo = sink.call("mcp__fixture__echo", json!({ "text": "hello bridge" })).await.expect("the call");
    assert_eq!(echo, "hello bridge");
    let add = sink.call("mcp__fixture__add", json!({ "a": 20, "b": 22 })).await.expect("the call");
    assert_eq!(add, "42");

    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn content_blocks_are_normalized_for_the_model() {
    let db = database("stdio-blocks");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(true)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    let mixed = sink.call("mcp__fixture__mixed", json!({})).await.expect("the call");
    assert!(mixed.starts_with("before\nand after"), "{mixed}");
    assert!(mixed.contains("[Resource: notes (file:///tmp/notes.md)]"), "{mixed}");
    assert!(mixed.contains("[Unsupported MCP content block: audio]"), "{mixed}");

    // An image becomes the same structured attachment block `read_image` returns, and its
    // bytes land in the database's attachment store.
    let image = sink.call("mcp__fixture__image", json!({})).await.expect("the call");
    let parsed: Value = serde_json::from_str(&image).expect("a structured attachment");
    assert_eq!(parsed["type"], "image");
    assert_eq!(parsed["format"], "png");
    let path = parsed["source"]["file_path"].as_str().expect("a file path");
    assert!(path.contains("mcp-attachments/s1"), "{path}");
    assert!(std::path::Path::new(path).is_file());

    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn an_image_is_refused_with_a_reason_when_the_route_has_no_vision() {
    let db = database("stdio-no-vision");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    let image = sink.call("mcp__fixture__image", json!({})).await.expect("the call");
    assert!(image.contains("does not declare vision input capability"), "{image}");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_server_side_error_is_a_tool_failure_not_a_result() {
    let db = database("stdio-iserror");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    let err = sink.call("mcp__fixture__fail", json!({})).await.unwrap_err();
    assert!(err.to_string().contains("the fixture refused"), "{err}");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn the_client_refuses_a_server_request_it_cannot_serve() {
    let db = database("stdio-client-request");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    // The fixture asks the client for `roots/list` while answering this call; the bridge answers
    // with a JSON-RPC refusal, so the call itself still succeeds (the server is never left
    // waiting).
    let answer = sink.call("mcp__fixture__ask_client", json!({})).await.expect("the call");
    assert_eq!(answer, "asked");
    assert_eq!(server.status().state, ServerState::Ready, "the refusal did not break the connection");
    let _ = std::fs::remove_dir_all(db.root());
}

// --- stdio: lifecycle --------------------------------------------------------

#[tokio::test]
async fn a_tool_list_change_re_registers_the_tools_without_a_restart() {
    let db = database("stdio-list-changed");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);
    assert!(!sink.has("mcp__fixture__late"), "the tool does not exist yet");

    sink.call("mcp__fixture__notify_change", json!({})).await.expect("the call");
    assert!(
        sink.wait_for("mcp__fixture__late", Duration::from_secs(5)).await,
        "the announced tool should be registered: {:?}",
        sink.names()
    );
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_dead_server_fails_the_call_and_recovers() {
    let db = database("stdio-crash");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);
    assert!(sink.wait_for("mcp__fixture__echo", Duration::from_secs(5)).await);

    let err = sink.call("mcp__fixture__crash", json!({})).await.unwrap_err();
    assert!(
        err.to_string().contains("process terminated unexpectedly"),
        "the spec pins this sentence: {err}"
    );

    // The supervisor reconnects (the fixture is relaunched) and re-registers the tools: the
    // proof is that a call works again, not merely that a status flag flipped.
    let echo = call_until_ok(&sink, "mcp__fixture__echo", json!({ "text": "back" }), Duration::from_secs(15))
        .await
        .expect("the call after recovery");
    assert_eq!(echo, "back");
    assert!(sink.has("mcp__fixture__echo"), "the tools are registered again");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn an_unresponsive_call_hits_its_deadline() {
    let db = database("stdio-timeout");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", None, 300);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    let started = std::time::Instant::now();
    let err = sink.call("mcp__fixture__hang", json!({})).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3), "the deadline was enforced");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "the MCP call deadline is what ended it, not something earlier: {:?}",
        started.elapsed()
    );
    // The message has to be the MCP one, which names the server and the method; the framework's
    // generic dispatch timeout ("timed out after 0.3s") is a backstop and must not be able to win
    // the race. That is what the grace beyond the call deadline is for (`TOOL_TIMEOUT_GRACE`):
    // without it this assertion failed on a loaded machine, hiding where the time went.
    assert!(err.to_string().contains("did not answer 'tools/call' within 300ms"), "{err}");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_tool_with_a_broken_schema_is_skipped_and_the_rest_survive() {
    let db = database("stdio-bad-schema");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", Some("bad-schema"), 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;

    assert!(wait_ready(&server, Duration::from_secs(10)).await, "status: {:?}", server.status());
    // The good tool is registered and callable; the one whose schema is not an object is not
    // registered at all (the model is never offered a tool it could not call).
    assert!(sink.wait_for("mcp__fixture__echo", Duration::from_secs(5)).await, "{:?}", sink.names());
    assert!(!sink.has("mcp__fixture__broken"), "a broken schema must not be published: {:?}", sink.names());
    assert_eq!(sink.call("mcp__fixture__echo", json!({ "text": "still here" })).await.expect("the call"), "still here");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_call_is_cancelled_when_the_harness_asks_it_to_stop() {
    let db = database("stdio-cancel");
    let sink = Arc::new(TestSink::default());
    // A long deadline, so only the abort signal can end this call.
    let config = stdio_config("fixture", "fixture", None, 30_000);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await);

    let call = sink.spawn("mcp__fixture__hang", json!({}));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = std::time::Instant::now();
    call.abort();
    let err = call.await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2), "the call observed the abort signal");
    assert!(err.to_string().contains("cancel"), "{err}");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn the_reconnect_budget_runs_out_and_the_server_is_given_up_on() {
    let db = database("stdio-exhausted");
    let sink = Arc::new(TestSink::default());
    // A server that dies immediately: every attempt fails, so the budget is what ends it.
    let mut config = stdio_config("fixture", "fixture", Some("exit"), 5_000);
    config.reconnect = McpReconnectConfig { enabled: true, initial_delay_ms: 20, max_delay_ms: 40, max_attempts: 2 };
    let server = start(&config, &db, &sink, vision(false)).await;

    let mut given_up = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let status = server.status();
        if status.state == ServerState::Failed && status.error.as_deref().unwrap_or_default().contains("gave up") {
            given_up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(given_up, "the server should be given up on: {:?}", server.status());
    assert!(sink.names().is_empty(), "a server that never connected published nothing");
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_duplicate_listing_is_refused_and_nothing_is_registered() {
    let db = database("stdio-duplicate");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", Some("duplicate"), 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;

    // The server can never become ready, and the malformed listing registers nothing.
    let error = wait_error(&server, Duration::from_secs(10)).await.expect("the listing is refused");
    assert!(error.contains("twice"), "{error}");
    assert_eq!(server.status().state, ServerState::Failed);
    assert!(sink.names().is_empty(), "{:?}", sink.names());
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_server_without_the_tools_capability_is_refused() {
    let db = database("stdio-no-tools");
    let sink = Arc::new(TestSink::default());
    let config = stdio_config("fixture", "fixture", Some("no-tools"), 5_000);
    let server = start(&config, &db, &sink, vision(false)).await;

    let error = wait_error(&server, Duration::from_secs(10)).await.expect("the server is refused");
    assert!(error.contains("tools capability"), "{error}");
    assert_eq!(server.status().state, ServerState::Failed);
    assert!(sink.names().is_empty());
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn a_switched_off_server_is_never_launched() {
    let db = database("stdio-disabled");
    let sink = Arc::new(TestSink::default());
    let mut config = stdio_config("fixture", "fixture", None, 5_000);
    config.enabled = false;
    let spec = ServerSpec::parse(&config).expect("valid");
    let server = McpServer::start(spec, db.clone(), vision(false), Arc::clone(&sink) as Arc<dyn McpToolSink>);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(server.status().state, ServerState::Disabled);
    assert!(sink.names().is_empty());
    let _ = std::fs::remove_dir_all(db.root());
}

#[tokio::test]
async fn the_environment_is_scrubbed_and_the_declared_variables_are_merged() {
    // The fixture reports the environment it was given. A declared variable is visible; the
    // five-variable baseline survives; and a variable that is set in *this* process but is not
    // part of the baseline (`CARGO_MANIFEST_DIR`, which cargo sets for every test run) did not
    // leak into the child.
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok(), "the probe variable is set in the parent");
    let db = database("stdio-env");
    let sink = Arc::new(TestSink::default());
    let mut config = stdio_config("fixture", "fixture", None, 5_000);
    config.env = BTreeMap::from([("DECLARED_TOKEN".to_string(), "declared-value".to_string())]);
    let server = start(&config, &db, &sink, vision(false)).await;
    assert!(wait_ready(&server, Duration::from_secs(10)).await, "{:?}", server.status());

    let seen = sink.call("mcp__fixture__env", json!({})).await.expect("the call");
    let parsed: Value = serde_json::from_str(&seen).expect("JSON");
    assert_eq!(parsed["DECLARED_TOKEN"], "declared-value");
    assert!(parsed.get("CARGO_MANIFEST_DIR").is_none(), "an ambient variable leaked: {seen}");
    assert!(parsed.get("PATH").is_some(), "the baseline survives: {seen}");
    let _ = std::fs::remove_dir_all(db.root());
}

// --- streamable HTTP ---------------------------------------------------------

/// The HTTP fixture: an in-process MCP server that checks the configured header, hands out a
/// session id, answers `initialize` over SSE and the rest as plain JSON, and publishes a
/// tool-list change inside a `tools/call` response.
async fn spawn_http_fixture() -> (String, tokio::task::JoinHandle<()>) {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};

    #[derive(Clone)]
    struct Fixture {
        announced: Arc<Mutex<bool>>,
    }

    async fn handle(State(fixture): State<Fixture>, headers: HeaderMap, body: String) -> impl IntoResponse {
        let auth = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default();
        if auth != "Bearer test-token" {
            return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
        }
        let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "initialize" => {
                // Answered as an SSE stream: the transport has to split it to find the result.
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "http-fixture", "version": "1" }
                    }
                });
                let mut response = format!("event: message\ndata: {payload}\n\n").into_response();
                response.headers_mut().insert("mcp-session-id", "session-123".parse().unwrap());
                response
            }
            "tools/list" => {
                // The session id handed out by `initialize` has to come back on every request.
                if headers.get("mcp-session-id").and_then(|value| value.to_str().ok()) != Some("session-123") {
                    return (StatusCode::BAD_REQUEST, "missing session").into_response();
                }
                let mut tools = vec![
                    json!({
                        "name": "greet",
                        "description": "Greet someone.",
                        "inputSchema": { "type": "object", "properties": { "who": { "type": "string" } }, "required": ["who"] }
                    }),
                    json!({
                        "name": "announce",
                        "description": "Publish a tool-list change.",
                        "inputSchema": { "type": "object" }
                    }),
                ];
                if *fixture.announced.lock().expect("fixture lock") {
                    tools.push(json!({ "name": "later", "description": "Appeared later.", "inputSchema": { "type": "object" } }));
                }
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools, "nextCursor": Value::Null } })).into_response()
            }
            "tools/call" => {
                let name = message.get("params").and_then(|params| params.get("name")).and_then(Value::as_str).unwrap_or_default();
                if name == "announce" {
                    *fixture.announced.lock().expect("fixture lock") = true;
                    // The change notification rides the same SSE response as the result.
                    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
                    let result = json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": "announced" }] } });
                    return format!("data: {notification}\n\ndata: {result}\n\n").into_response();
                }
                let who = message
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|args| args.get("who"))
                    .and_then(Value::as_str)
                    .unwrap_or("world");
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": [{ "type": "text", "text": format!("hello {who}") }] }
                }))
                .into_response()
            }
            _ => Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })).into_response(),
        }
    }

    let fixture = Fixture { announced: Arc::new(Mutex::new(false)) };
    let app = Router::new().route("/mcp", post(handle)).with_state(fixture);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), task)
}

fn http_config(url: &str) -> McpServerConfig {
    McpServerConfig {
        id: "remote".into(),
        server_name: "remote".into(),
        enabled: true,
        transport: "streamable-http".into(),
        command: None,
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
        url: Some(url.into()),
        headers: BTreeMap::from([("Authorization".to_string(), "Bearer test-token".to_string())]),
        tool_call_timeout_ms: 5_000,
        fail_on_startup_error: false,
        reconnect: McpReconnectConfig::default(),
    }
}

#[tokio::test]
async fn a_streamable_http_server_is_bridged_over_a_real_socket() {
    let (url, task) = spawn_http_fixture().await;
    let db = database("http-happy");
    let sink = Arc::new(TestSink::default());
    let server = start(&http_config(&url), &db, &sink, vision(false)).await;

    assert!(wait_ready(&server, Duration::from_secs(10)).await, "status: {:?}", server.status());
    assert!(sink.wait_for("mcp__remote__greet", Duration::from_secs(5)).await, "{:?}", sink.names());
    // The declared header reached the server (it would have answered 401 otherwise), and the
    // session id from `initialize` was echoed back on the listing.
    let greeting = sink.call("mcp__remote__greet", json!({ "who": "bridge" })).await.expect("the call");
    assert_eq!(greeting, "hello bridge");

    // A `list_changed` notification riding an HTTP response is acted on.
    sink.call("mcp__remote__announce", json!({})).await.expect("the call");
    assert!(
        sink.wait_for("mcp__remote__later", Duration::from_secs(5)).await,
        "the announced tool should be registered: {:?}",
        sink.names()
    );

    let _ = std::fs::remove_dir_all(db.root());
    task.abort();
}

#[tokio::test]
async fn an_http_server_that_is_not_there_is_reported_not_hung() {
    let db = database("http-refused");
    let sink = Arc::new(TestSink::default());
    // Port 9 (discard) refuses the connection immediately.
    let config = http_config("http://127.0.0.1:9/mcp");
    let server = start(&config, &db, &sink, vision(false)).await;
    let error = wait_error(&server, Duration::from_secs(10)).await.expect("the failure has to be reported");
    assert!(!error.trim().is_empty());
    assert!(sink.names().is_empty());
    let _ = std::fs::remove_dir_all(db.root());
}
