//! The crate's own tests: the session/engine behaviour, the HTTP surface and the websocket.
//!
//! Split out of `lib.rs` so the production code is readable on its own; these are **unit** tests of
//! private state, so they stay inside the crate (a child module of the root) rather than moving to
//! `tests/`, which only sees the public surface.
//!
//! The behaviour lives in one child module per reason to change; the fixtures every one of them
//! needs stay here.

use super::*;

use std::collections::HashMap;

use axum::http::Request;

fn temp_db(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("harness-httpd-{tag}-{}", std::process::id()))
}

fn hub_with_db(tag: &str) -> SessionHub {
    // `Database::new` creates the dir; ignore any cleanup race.
    let _ = std::fs::remove_dir_all(temp_db(tag));
    SessionHub::new(Database::new(temp_db(tag)).expect("db"), SessionEngine::default_factory())
}

/// A runtime that never runs anything: the notebook routes are about what the API answers, and a
/// container that "started" is enough to be listed, logged, stopped and removed.
struct NotebookRuntime;

impl harness_docker_containers::Runtime for NotebookRuntime {
    /// The notebook fixture runs nothing for real: an `exec` there is the container crate's own live
    /// business, and here it is refused the way a runtime without the capability refuses it.
    fn exec(
        &self,
        _spec: &harness_docker_containers::ContainerSpec,
        _pid: u32,
        _command: &[String],
        _env: &[String],
    ) -> Result<harness_docker_containers::ExecOutput, String> {
        Err("no command runs in this fixture".to_string())
    }

    fn exec_stream(
        &self,
        _spec: &harness_docker_containers::ContainerSpec,
        _pid: u32,
        _command: &[String],
        _tty: bool,
        _env: &[String],
    ) -> Result<harness_docker_containers::ExecProcess, String> {
        Err("no command runs in this fixture".to_string())
    }

    fn create(&self, _spec: &harness_docker_containers::ContainerSpec) -> Result<(), String> {
        Ok(())
    }
    fn spawn(
        &self,
        _spec: &harness_docker_containers::ContainerSpec,
    ) -> Result<harness_docker_containers::Spawned, String> {
        Ok(harness_docker_containers::Spawned { pid: std::process::id(), init_pid: std::process::id(), tap: None, stdio: None })
    }
    fn signal(&self, _spec: &harness_docker_containers::ContainerSpec, _pid: u32, _signal: i32) -> Result<(), String> {
        Ok(())
    }
    fn wait(
        &self,
        _spec: &harness_docker_containers::ContainerSpec,
        _pid: u32,
        _timeout: Option<std::time::Duration>,
    ) -> Result<Option<harness_docker_containers::Exit>, String> {
        // Never exits, deliberately: a fixture that answers instantly flips the state under the API's
        // own wait task between two requests, which is a race in the fixture rather than the product.
        Ok(None)
    }
    fn destroy(&self, _spec: &harness_docker_containers::ContainerSpec) -> Result<(), String> {
        Ok(())
    }
}

/// A fresh, empty persisted session (no events), for registering one live.
/// Give a session the route these inbox/chat tests post on, and declare the provider it names.
/// They are about scheduling, not about providers: nothing dials the URL.
fn route_session(hub: &SessionHub, id: &str) {
    if hub.provider_pool().provider("test").is_none() {
        hub.upsert_provider(harness_database::Provider {
            id: "test".into(),
            name: "Test".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
        })
        .unwrap();
    }
    let bridge = hub.get_bridge(id).expect("bridge");
    bridge.set_provider(Some("test".into()));
    bridge.set_model(Some("test-model".into()));
}

fn db_session(id: &str, workspace: &str, name: &str) -> harness_database::Session {
    harness_database::Session {
        id: id.to_string(),
        workspace: workspace.to_string(),
        name: name.to_string(),
        model: None,
        provider: None,
        created: harness_database::today(),
        messages: Vec::new(),
        events: Vec::new(),
        visibility: harness_database::VISIBILITY_LISTING.to_string(),
    }
}

fn pending(id: &str, text: &str) -> harness_surface::PendingMessage {
    harness_surface::PendingMessage {
        id: id.into(),
        text: text.into(),
        images: Vec::new(),
        source: harness_surface::PendingSource::User,
    }
}

/// A history of `turns` turns, four rows each: the operator's message, the agent's tool call,
/// the call's result, and the reply.
///
/// Long enough that a snapshot cannot hold it, and shaped so a cut that is *not* a turn start
/// (a page beginning at a tool result) is visible in the assertions.
fn long_history(engine: &mut SessionEngine, turns: usize) {
    use harness_client::api::{FunctionCall, ToolCall};
    for i in 0..turns {
        engine.append_user(format!("question {i}"));
        engine.append_assistant(None, Some(vec![ToolCall {
            id: format!("call-{i}"),
            kind: "function".into(),
            function: FunctionCall { name: "read".into(), arguments: format!("{{\"file_path\":\"f{i}\"}}") },
        }]));
        engine.append_tool_result(format!("call-{i}"), format!("result {i}"));
        engine.append_assistant(Some(format!("answer {i}")), None);
    }
}

use harness_surface::{TodoItem, TodoStatus};

use harness_context::is_baseline_message;

fn goal_test_engine() -> SessionEngine {
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let seed = EngineSeed {
        id: "g".into(),
        workspace: "ws".into(),
        name: "g".into(),
        model: None,
        provider: None,
        created: harness_database::today(),
        workspace_root: None,
    };
    SessionEngine::new(seed, Box::new(engine::StubSummarizer), EngineConfig::default(), String::new(), tx)
}

/// A clock the test advances by hand, so the streaming rate can be measured without
/// sleeping: the engine stamps every streamed delta with it.
#[derive(Clone)]
struct StepClock(std::sync::Arc<std::sync::Mutex<chrono::DateTime<chrono::Utc>>>);

impl StepClock {
    fn new() -> Self {
        use chrono::TimeZone;
        Self(std::sync::Arc::new(std::sync::Mutex::new(chrono::Utc.timestamp_opt(0, 0).single().unwrap())))
    }

    fn advance(&self, millis: i64) {
        let mut now = self.0.lock().expect("clock mutex poisoned");
        *now += chrono::Duration::milliseconds(millis);
    }
}

impl harness_context::Clock for StepClock {
    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        *self.0.lock().expect("clock mutex poisoned")
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

use tower::ServiceExt as _; // `oneshot`: send a request against the router in memory

/// A monotonic counter so each router gets a unique temp DB (tests run in parallel).
static GOAL_ROUTER_CALLS: AtomicU64 = AtomicU64::new(0);

/// Send one request to `app` and return `(status, parsed JSON body)`.
async fn goal_api(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("read body");
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::json!({ "status": "unparsed" }));
    (status, body)
}

/// Build a `POST /api/...` request with a JSON body.
fn goal_post(uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("json body")))
        .unwrap()
}

/// Build a `PATCH /api/...` request with a JSON body.
fn goal_patch(uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("PATCH")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("json body")))
        .unwrap()
}

fn goal_get(uri: &str) -> Request<Body> {
    Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap()
}

/// Build a `DELETE /api/...` request with a JSON body.
fn goal_delete(uri: &str, session_id: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&serde_json::json!({ "session_id": session_id })).unwrap()))
        .unwrap()
}

use harness_client::tools::CallerContext;

/// A live session `s1` on a fresh hub plus a **connected browser** (an event
/// subscriber, so the tool's `NO_PROVIDER` check passes).
fn question_fixture(tag: &str) -> (SessionHub, tokio::sync::broadcast::Receiver<SessionEvent>) {
    let hub = hub_with_db(tag);
    hub.register_live(db_session("s1", "ws", "Questions"));
    let bridge = hub.get_bridge("s1").expect("bridge");
    let rx = bridge.events_rx();
    (hub, rx)
}

fn human(session_id: &str) -> CallerContext {
    CallerContext::human_session(session_id)
}

/// Every event broadcast since the last drain.
fn drain(rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// Reuse the goal REST helpers (same `(status, body)` shape, same router).
async fn question_api(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    goal_api(app, req).await
}

fn question_post(uri: &str, body: serde_json::Value) -> Request<Body> {
    goal_post(uri, body)
}

/// A hub with one routed session whose workspace **has** a desktop.
///
/// A new workspace is created with the desktop disabled, so every test that exercises a screen
/// has to turn it on first — which is the operator's own gesture, and what these tests are about.
fn hub_with_a_session(tag: &str) -> (SessionHub, String) {
    let hub = hub_with_db(tag);
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), ..WorkspaceSettings::default() }).expect("the desktop switch turns on");
    (hub, session.id)
}

/// A machine manager over a stub QEMU and a stub `qemu-img`: the API is exercised end to end
/// without a QEMU installation (this host has none), exactly as the manager's own tests are.
fn stub_qemu_manager(tag: &str) -> Arc<harness_qemu::QemuManager> {
    let root = temp_db(tag);
    let bin = root.join("stub-bin");
    std::fs::create_dir_all(&bin).unwrap();
    // The stub answers `-netdev help` with the conduit's backends (there is no user-mode
    // fallback, so a QEMU that lists neither would refuse to start a machine), `-machine help` with
    // the boards the recipe dialog offers, and then stays alive like a machine does.
    let qemu = bin.join("qemu-system-x86_64");
    std::fs::write(
        &qemu,
        "#!/bin/sh\n\
             if [ \"$1\" = -netdev ] && [ \"$2\" = help ]; then printf '%s\\n' 'Available netdev backend types:' dgram user; exit 0; fi\n\
             if [ \"$1\" = -machine ] && [ \"$2\" = help ]; then printf '%s\\n' 'Supported machines are:' 'microvm              microvm (i386)' 'pc                   Standard PC (i440FX + PIIX, 1996)' 'q35                  Standard PC (Q35 + ICH9, 2009)'; exit 0; fi\n\
             while :; do sleep 1; done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let disk = root.join("stub-qemu-img");
    std::fs::write(
        &disk,
        "#!/bin/sh\nif [ \"$1\" = create ]; then last=; second=; for a in \"$@\"; do second=\"$last\"; last=\"$a\"; done; : > \"$second\"; fi\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut settings = harness_qemu::QemuSettings::new(root.join("db"));
    settings.qemu_dir = Some(bin);
    // Hermetic: this host may have its own QEMU in PATH, and the test asserts on the stub's.
    settings.path_lookup = false;
    settings.disk_tool = disk;
    settings.launch = harness_qemu::LaunchMode::Direct;
    settings.start_timeout = std::time::Duration::from_millis(300);
    settings.stop_timeout = std::time::Duration::from_millis(500);
    Arc::new(harness_qemu::QemuManager::with_settings(settings))
}

/// The same stub manager, with a `qemu-img` that **takes its time**: what creating a machine from
/// a real, multi-gigabyte base image costs (`§1.2`), for the test that the server keeps answering
/// while it runs.
fn slow_stub_qemu_manager(tag: &str, sleep_secs: u64) -> Arc<harness_qemu::QemuManager> {
    let manager = stub_qemu_manager(tag);
    let disk = temp_db(tag).join("stub-qemu-img");
    std::fs::write(
        &disk,
        format!(
            "#!/bin/sh\nif [ \"$1\" = create ]; then sleep {sleep_secs}; last=; second=; for a in \"$@\"; do second=\"$last\"; last=\"$a\"; done; : > \"$second\"; fi\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    manager
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_slow_machine_creation_does_not_stop_the_server_answering() {
    // The operator's report — *"the interface freezes and the connection is lost"* while a machine
    // was created from a base image. The manager's work is blocking: `qemu-img`, and hashing a
    // multi-gigabyte image. On a runtime worker it owns that worker for the whole operation, which
    // is exactly a server that answers nobody. This test's runtime has **one worker on purpose**:
    // if the creation owned it, nothing else could be served until it finished — which is what the
    // assertion measures, and why the fix puts the work on the blocking pool (`vm.rs::offloaded`).
    let hub = hub_with_db("vm-slow-create");
    let workspace_path = temp_db("vm-slow-create-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let ws_id = ws.id.clone();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    let hub = hub.with_qemu(slow_stub_qemu_manager("vm-slow-create-manager", 3));
    let app = router(hub.clone());
    question_api(&app, goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true }))).await;

    let creating = {
        let app = app.clone();
        let session = session.clone();
        tokio::spawn(async move {
            question_api(
                &app,
                goal_post(
                    "/api/vms",
                    serde_json::json!({ "session_id": session, "name": "slow", "arch": "x86_64", "disk_gb": 1 }),
                ),
            )
            .await
        })
    };
    // Let the creation reach its blocking work (the `qemu-img` that takes three seconds here, and a
    // real image's read in production). **With a one-worker runtime this sleep cannot even fire
    // while that work holds the worker** — which is the bug: the server serves nobody until it ends.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // The **ordering** is the measurement: the small request must be answered while the creation is
    // still running, which is the difference between "a machine is being made" and "the server has
    // stopped answering".
    let asked_at = std::sync::Arc::new(std::sync::Mutex::new(None));
    let asking = {
        let app = app.clone();
        let session = session.clone();
        let asked_at = asked_at.clone();
        async move {
            let answer = question_api(&app, goal_get(&format!("/api/vms?session_id={session}"))).await;
            *asked_at.lock().expect("the clock") = Some(std::time::Instant::now());
            answer
        }
    };
    let _started = std::time::Instant::now();
    let (created, (status, body)) = tokio::join!(creating, asking);
    let create_finished = std::time::Instant::now();

    assert_eq!(status, StatusCode::OK, "{body}");
    let answered = asked_at.lock().expect("the clock").expect("an answer");

    assert!(
        create_finished.duration_since(answered) > std::time::Duration::from_millis(500),
        "the status was answered only once the creation was over ({:?} after it started)",
        create_finished.duration_since(answered),
    );

    let (status, body) = created.expect("the create task");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["name"], "slow", "{body}");
}

/// A provider record for the tests: no key, a URL nothing dials unless the test means it to.
fn provider(id: &str) -> harness_database::Provider {
    harness_database::Provider {
        id: id.into(),
        name: id.into(),
        base_url: format!("http://127.0.0.1:9/{id}"),
        api_key: None,
    }
}

fn test_png(width: u32, height: u32) -> Vec<u8> {
    let buffer = image::RgbImage::from_fn(width, height, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(buffer)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode the test png");
    out
}

/// POST an `application/json` body to `router`, returning the response.
async fn post_json(hub: &SessionHub, uri: &str, body: serde_json::Value) -> Response<Body> {
    use tower::ServiceExt;
    router(hub.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// GET `uri` through `router`.
/// One JSON request with an explicit method (for the inbox `PATCH`/`DELETE` endpoints).
async fn send_json(hub: &SessionHub, method: axum::http::Method, uri: &str, body: serde_json::Value) -> Response<Body> {
    use tower::ServiceExt;
    router(hub.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get_uri(hub: &SessionHub, uri: &str) -> Response<Body> {
    use tower::ServiceExt;
    router(hub.clone())
        .oneshot(axum::http::Request::builder().method(axum::http::Method::GET).uri(uri).body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap()
}

/// The turn receiver for one session out of the hub's notifications.
fn session_turns(notifications: &mut tokio::sync::mpsc::UnboundedReceiver<SessionTurns>, id: &str) -> tokio::sync::mpsc::UnboundedReceiver<TurnRequest> {
    while let Ok(turns) = notifications.try_recv() {
        if turns.id == id {
            return turns.rx;
        }
    }
    panic!("no turn receiver for session {id}");
}

/// A summarizer that returns a fixed, non-empty checkpoint (the stub's empty
/// summary is rejected with [`CompactionError::Empty`], so a summary is needed).
struct ShrinkingSummarizer(String);

impl harness_compaction::Summarizer for ShrinkingSummarizer {
    fn summarize(&self, _messages: Vec<harness_client::api::Message>, _max_tokens: u64) -> Result<harness_compaction::Summarization, String> {
        Ok(harness_compaction::Summarization {
            text: self.0.clone(),
            provider: "test".into(),
            model: "test".into(),
            max_tokens: 0,
            usage: None,
        })
    }
}

async fn body_string(response: Response<Body>) -> String {
    use axum::body::to_bytes;
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

mod chat;
mod compaction;
mod desktop;
mod goals;
mod inbox;
mod instructions;
mod jobs;
mod machines;
mod questions;
mod session_engine;
mod sessions;
mod settings;
mod transcriber;
mod todos;
mod workspaces;
mod buildkit;
