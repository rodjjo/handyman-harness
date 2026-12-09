//! The session hub and the session-scoped HTTP routes.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[tokio::test]
async fn the_working_sessions_route_marks_the_sessions_with_an_open_turn() {
    // The sidebar's running marks: it lists every session but holds a websocket for the selected
    // one alone — and a session is driven by the harness, so a goal can be running in one no
    // browser has open. The deployment therefore has to answer "what is working?", and one bit
    // per session (the ids with an open turn) is the whole of what it needs.
    let dir = temp_db("working-sessions");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).expect("db"), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let idle = hub.create_session(&ws.id, "idle").unwrap();
    let busy = hub.create_session(&ws.id, "busy").unwrap();

    let listing = get_uri(&hub, "/api/sessions/working").await;
    assert_eq!(listing.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(listing.into_body(), usize::MAX).await.expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["sessions"], serde_json::json!([]), "nothing is running yet");
    assert!(hub.working_sessions().is_empty());

    // A turn opens on one session — the drive loop's own start, which is what `sending` reports.
    let bridge = hub.get_bridge(&busy.id).unwrap();
    bridge.append_turn_start();

    let listing = get_uri(&hub, "/api/sessions/working").await;
    let bytes = axum::body::to_bytes(listing.into_body(), usize::MAX).await.expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        body["sessions"],
        serde_json::json!([busy.id.clone()]),
        "only the session with the open turn is marked"
    );
    assert!(!hub.working_sessions().contains(&idle.id), "an idle session is not marked");

    bridge.append_turn_finished();
    assert!(hub.working_sessions().is_empty(), "a finished turn is not working");
}

/// A websocket client that fell behind must be **re-synced**, not left stale.
///
/// A tool-heavy turn emits thousands of deltas, `broadcast` keeps only the newest 4096, and a
/// metadata event that scrolled out of the ring (a `GoalChange` among them) is never re-sent.
/// The browser used to keep rendering the state it had — a goal the server had created simply
/// did not appear until the page was reloaded.
#[tokio::test]
async fn a_lagging_websocket_client_is_resynced_with_a_snapshot() {
    let hub = hub_with_db("ws-lag");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let bridge = hub.get_bridge(&s.id).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = router(hub);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?session_id={}", s.id)).await.expect("upgrade");
    let first = read_event_json(&mut client).await;
    assert_eq!(first["type"], "init", "the socket opens with a snapshot: {first}");
    assert_eq!(first["session"]["goals"].as_array().map(Vec::len), Some(0));

    // The server creates a goal while the client is not reading…
    bridge.goals_system().create("watch the tide", 3).unwrap();
    bridge.persist_goals();
    // …and then a long turn floods the stream far past the subscriber's ring (4096), which is
    // what a chatty tool call does to a browser that cannot keep up.
    for i in 0..12_000 {
        bridge.emit(SessionEvent::Content { text: format!("chunk {i} ") });
    }

    // Reading again, the client is told what it missed: a fresh snapshot (the same `init`
    // envelope) carrying the goal that was dropped.
    let mut resynced = None;
    for _ in 0..20_000 {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), read_event_json(&mut client)).await;
        let Ok(frame) = frame else { break };
        if frame["type"] == "init" {
            resynced = Some(frame);
            break;
        }
    }
    let resynced = resynced.expect("the lagging client was re-synced with a snapshot");
    let goals = resynced["session"]["goals"].as_array().cloned().unwrap_or_default();
    assert!(
        goals.iter().any(|goal| goal["objective"] == "watch the tide"),
        "the re-sync carries the goal the dropped event announced: {resynced}"
    );
}

/// Read one websocket text frame as JSON (skipping pings).
async fn read_event_json<S>(client: &mut S) -> serde_json::Value
where
    S: futures::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match client.next().await.expect("a frame").expect("a frame") {
            tokio_tungstenite::tungstenite::Message::Text(text) => {
                return serde_json::from_str(&text).expect("json frame");
            }
            _ => continue,
        }
    }
}

#[test]
fn hub_registers_and_enqueues_a_session() {
    let hub = hub_with_db("register");
    let mut started = hub.take_notifications();
    hub.register_live(db_session("s1", "ws1", "Chat"));
    // The notification carries the session's id and turn receiver.
    let mut turns = started.try_recv().unwrap();
    assert_eq!(turns.id, "s1");
    hub.enqueue_turn("s1", "hello".into(), Some("p".into()), Some("m".into())).unwrap();
    // The drive task is woken with a payload-free signal; the message itself is parked in the
    // durable inbox and claimed at the boundary it belongs to.
    assert_eq!(turns.rx.try_recv().unwrap(), TurnRequest::Inbox);
    let inbox = hub.get_bridge("s1").unwrap().inbox();
    assert_eq!(inbox.next_turn.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["hello"]);
    // Enqueuing on an unknown session fails.
    assert!(hub.enqueue_turn("missing", "x".into(), None, None).is_err());
}

#[test]
fn enqueue_turn_ignores_a_blank_model_override() {
    // The composer's "Default" arrives as an empty string. Forwarding that as
    // the model makes strict providers reject the turn (400), so it must mean
    // "no override" rather than "use the empty model name".
    let hub = hub_with_db("blank-model");
    hub.register_live(db_session("s1", "ws1", "Chat"));
    assert_eq!(hub.snapshot("s1").unwrap().model, None);

    hub.enqueue_turn("s1", "hello".into(), Some(String::new()), Some("gpt-x".into())).unwrap();
    assert_eq!(hub.snapshot("s1").unwrap().provider, None, "a blank provider is no provider");
    assert_eq!(hub.snapshot("s1").unwrap().model.as_deref(), Some("gpt-x"));

    hub.enqueue_turn("s1", "again".into(), Some("local".into()), Some("   ".into())).unwrap();
    assert_eq!(hub.snapshot("s1").unwrap().provider.as_deref(), Some("local"));
    assert_eq!(hub.snapshot("s1").unwrap().model.as_deref(), Some("gpt-x"), "whitespace is blank too");

    hub.enqueue_turn("s1", "third".into(), Some("  ".into()), Some("  ".into())).unwrap();
    assert_eq!(hub.snapshot("s1").unwrap().provider.as_deref(), Some("local"), "a blank provider keeps the last");
    assert_eq!(hub.snapshot("s1").unwrap().model.as_deref(), Some("gpt-x"));
}

#[test]
fn hub_snapshot_and_stop_isolated_per_session() {
    let hub = hub_with_db("isolate");
    let mut started = hub.take_notifications();
    hub.register_live(db_session("a", "ws1", "A"));
    hub.register_live(db_session("b", "ws1", "B"));
    let mut a = started.try_recv().unwrap();
    let mut b = started.try_recv().unwrap();
    assert_eq!(hub.snapshot("a").unwrap().name, "A");
    assert_eq!(hub.snapshot("b").unwrap().name, "B");
    assert!(hub.snapshot("missing").is_none());
    // Stopping one session does not touch the other's turn queue.
    hub.stop("a");
    let _ = a.rx.try_recv();
    // b's queue is still usable.
    hub.enqueue_turn("b", "still here".into(), None, None).unwrap();
    assert_eq!(b.rx.try_recv().unwrap(), TurnRequest::Inbox);
    assert_eq!(hub.get_bridge("b").unwrap().inbox().next_turn[0].text, "still here");
}

#[test]
fn hub_create_and_list_sessions_newest_first() {
    let hub = hub_with_db("lifecycle");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s1 = hub.create_session(&ws.id, "one").unwrap();
    // The listing is ordered by **when the file was written**, so the two sessions need distinguishable
    // stamps: without this the assertion is a coin toss between two files written in the same tick (it
    // was measured flaky under the whole suite's load; the ordering itself now has a deterministic
    // tiebreak on the id as well).
    std::thread::sleep(std::time::Duration::from_millis(10));
    let two = hub.create_session(&ws.id, "two").unwrap();
    let listed = hub.list_sessions(&ws.id);
    assert_eq!(listed.len(), 2);
    // Newest write is listed first.
    assert_eq!(listed[0].id, two.id);
    assert_eq!(listed[1].id, s1.id);

    // The session is live and can be snapshotted.
    assert!(hub.snapshot(&s1.id).is_some());
}

#[test]
fn hub_workspace_delete_removes_live_sessions() {
    let hub = hub_with_db("wsdelete");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s1 = hub.create_session(&ws.id, "one").unwrap();
    assert!(hub.live_ids().contains(&s1.id));
    // The machines' store is a directory of its own (`<db>/workspace_<id>/vms.yml`), which
    // `harness-database` does not own: deleting the workspace has to take it too, or every
    // deleted workspace keeps its machines on disk forever.
    let store = hub.qemu().store(&ws.id);
    std::fs::create_dir_all(store.file().parent().unwrap()).unwrap();
    std::fs::write(store.file(), "[]").unwrap();
    hub.delete_workspace(&ws.id).unwrap();
    assert!(!hub.live_ids().contains(&s1.id));
    assert!(hub.list_workspaces().is_empty());
    assert!(!store.file().parent().unwrap().exists(), "the machines went with the workspace");
}

#[test]
fn hub_rename_and_archive_session() {
    let hub = hub_with_db("rename");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "old").unwrap();
    hub.rename_session(&s.id, "new").unwrap();
    assert_eq!(hub.list_sessions(&ws.id)[0].name, "new");
    hub.set_session_visibility(&s.id, harness_database::VISIBILITY_ARCHIVED).unwrap();
    // Archived sessions are hidden from the listing.
    assert!(hub.list_sessions(&ws.id).is_empty());
    hub.set_session_visibility(&s.id, harness_database::VISIBILITY_LISTING).unwrap();
    assert_eq!(hub.list_sessions(&ws.id).len(), 1);
}

/// A rename (and an archive) must reach the **live** session, not only its file.
///
/// A running session's name and visibility live in its own runtime, which is what a snapshot reports
/// and what every later save writes back into the file. Renaming only the file therefore looked
/// right until the session ran another turn — the save put the old name back, and the panel showed
/// it again after the next refresh. Found in a real browser: rename from the sidebar, reload (the new
/// name is there), then one more turn (the old name is back).
#[test]
fn renaming_or_archiving_a_live_session_survives_its_next_save() {
    let dir = temp_db("live-rename");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::new(&dir).expect("db");
    let hub = SessionHub::new(db.clone(), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "old").unwrap();
    // A live session with a conversation: `persist` is what a completed round does.
    let bridge = hub.get_bridge(&s.id).unwrap();
    bridge.append_user("hello".to_string());

    hub.rename_session(&s.id, "new").unwrap();
    assert_eq!(hub.snapshot(&s.id).unwrap().name, "new", "the live snapshot reports the new name");
    hub.persist(&s.id).unwrap();
    assert_eq!(hub.list_sessions(&ws.id)[0].name, "new", "the save did not put the old name back");
    assert_eq!(db.load_session(&s.id).unwrap().unwrap().name, "new");

    // The same failure shape for visibility: archiving a session that then saved un-archived it.
    hub.set_session_visibility(&s.id, harness_database::VISIBILITY_ARCHIVED).unwrap();
    hub.persist(&s.id).unwrap();
    let stored = db.load_session(&s.id).unwrap().unwrap();
    assert_eq!(stored.visibility, harness_database::VISIBILITY_ARCHIVED, "the save did not un-archive it");
    assert!(hub.list_sessions(&ws.id).is_empty(), "an archived session stays hidden");
}

#[test]
fn hub_fork_session_copies_messages() {
    let hub = hub_with_db("fork");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "orig").unwrap();
    let bridge = hub.get_bridge(&s.id).unwrap();
    bridge.append_user("keep me".to_string());
    let fork = hub.fork_session(&s.id, "copy").unwrap();
    assert_ne!(fork.id, s.id);
    assert_eq!(hub.list_sessions(&ws.id).len(), 2);
}

#[tokio::test]
async fn fork_session_endpoint_copies_and_returns_session() {
    use tower::ServiceExt;
    let hub = hub_with_db("fork-http");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "orig").unwrap();
    let bridge = hub.get_bridge(&s.id).unwrap();
    bridge.append_user("keep me".to_string());
    let hub_for_listing = hub.clone();

    // Fork through the HTTP endpoint, requesting a new name for the copy.
    // This also exercises that an API POST reaches its handler rather than
    // the static `.fallback` (which used to be a `/{*rest}` wildcard that
    // shadowed every API POST with `405 Method Not Allowed`).
    let app = router(hub.clone());
    let status = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                // `Request::builder` defaults to GET, so the method MUST be
                // set explicitly — otherwise the POST-only API route 405s.
                .method(axum::http::Method::POST)
                .uri(format!("/api/sessions/{}/fork", s.id))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_string(&serde_json::json!({ "name": "copy" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);
    // The copy is created (distinct id) and brought up live.
    assert_eq!(hub_for_listing.list_sessions(&ws.id).len(), 2);
}

#[tokio::test]
async fn create_session_endpoint_targets_its_workspace() {
    use tower::ServiceExt;
    let hub = hub_with_db("create-session-http");
    let ws = hub.create_workspace("proj", "/proj").unwrap();

    // The client sends `{ name, path: <workspaceId> }`; the endpoint must map
    // `path` -> workspace id and `name` -> session name (they used to be
    // swapped, producing `workspace not found: <session name>`).
    let app = router(hub.clone());
    let status = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/sessions")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_string(&serde_json::json!({ "name": "new session", "path": ws.id })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);

    // The session lives under the workspace we pointed `path` at.
    let listed = hub.list_sessions(&ws.id);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "new session");
    // And it is brought up live so the front end can chat with it.
    assert!(hub.snapshot(&listed[0].id).is_some());
}

#[test]
fn directory_listing_is_exposed_without_files() {
    let base = temp_db("dirs");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("sub")).unwrap();
    std::fs::write(base.join("file.txt"), "x").unwrap();
    // Hidden directories are not offered either: they are never a workspace root someone
    // means to pick, and one click from the picker is one click too many.
    std::fs::create_dir_all(base.join(".git")).unwrap();
    std::fs::create_dir_all(base.join(".cache")).unwrap();
    let hub = SessionHub::throwaway(Database::new(base.clone()).unwrap());
    let entries = hub.list_directory(&base.to_string_lossy()).unwrap();
    assert_eq!(entries.len(), 1, "only the visible subdirectory is listed: {entries:?}");
    assert_eq!(entries[0].name, "sub");
}

#[tokio::test]
async fn the_directory_endpoint_completes_a_typed_prefix() {
    // The picker's field is a path being typed. A half-typed name answers with the siblings
    // that complete it — and with enough for the modal to offer to *create* what is not there,
    // while the endpoint itself never creates anything.
    let base = temp_db("dirs-prefix");
    let _ = std::fs::remove_dir_all(&base);
    for name in ["test1", "test2", "other"] {
        std::fs::create_dir_all(base.join(name)).unwrap();
    }
    std::fs::write(base.join("a-file"), "x").unwrap();
    let hub = SessionHub::throwaway(Database::new(base.clone()).unwrap());
    let app = router(hub);

    // A directory: its contents.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/dirs?path={}", base.to_string_lossy()))).await;
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["is_directory"], true);
    assert_eq!(body["exists"], true);
    assert_eq!(body["entries"].as_array().unwrap().len(), 3, "{body}");

    // An incomplete name: the parent's matches, and the typed path reported as absent.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/dirs?path={}/t", base.to_string_lossy()))).await;
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["path"], base.to_string_lossy().as_ref());
    assert_eq!(body["prefix"], "t");
    assert_eq!(body["is_directory"], false);
    assert_eq!(body["exists"], false, "so the picker knows to offer creating it");
    let names: Vec<&str> = body["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["test1", "test2"], "{body}");

    // An existing *file* is not a directory and must not look creatable.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/dirs?path={}/a-file", base.to_string_lossy()))).await;
    assert_eq!(body["exists"], true);
    assert_eq!(body["is_directory"], false);

    // Browsing is a read: none of that created anything.
    assert!(!base.join("t").exists());
    // The empty path (what the modal opens on) is the filesystem root.
    let (_, body) = goal_api(&app, goal_get("/api/dirs?path=")).await;
    assert_eq!(body["is_directory"], true, "{body}");
    // An unreadable parent is in band.
    let (_, body) = goal_api(&app, goal_get("/api/dirs?path=%2Fdefinitely%2Fnot%2Fhere-xyz%2Ft")).await;
    assert_eq!(body["status"], "error", "{body}");
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn creating_a_workspace_creates_its_root_only_when_asked() {
    // "The directory does not exist" is the operator's decision to make: without `create` the
    // workspace is recorded and nothing is made; with it (the modal's confirmation) the
    // directory — and its parents — appear.
    let dir = temp_db("create-ws-root");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let missing = dir.join("projects").join("brand-new");

    let (status, body) = goal_api(
        &router(hub.clone()),
        goal_post("/api/workspaces", serde_json::json!({ "name": "later", "path": missing.to_string_lossy() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert!(!missing.exists(), "no confirmation, no directory");
    assert_eq!(hub.list_workspaces().len(), 1, "the workspace is still recorded");

    let (status, body) = goal_api(
        &router(hub.clone()),
        goal_post(
            "/api/workspaces",
            serde_json::json!({ "name": "now", "path": missing.to_string_lossy(), "create": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert!(missing.is_dir(), "the confirmed root, and its parents, are created");
    assert_eq!(hub.list_workspaces().len(), 2);

    // A file is never a root.
    let file = dir.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let (_, body) = goal_api(
        &router(hub.clone()),
        goal_post("/api/workspaces", serde_json::json!({ "name": "nope", "path": file.to_string_lossy(), "create": true })),
    )
    .await;
    assert_eq!(body["status"], "error", "{body}");
    assert_eq!(hub.list_workspaces().len(), 2, "and no workspace was recorded");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn directory_listing_endpoint_reports_bad_and_good_paths() {
    // The `GET /api/dirs?path=…` handler answers `{status:"ok"|"error"}` (always
    // HTTP 200) — the browser's workspace picker reads the field, not the status.
    let hub = SessionHub::throwaway(Database::new(temp_db("dirs-handler")).unwrap());
    let app = router(hub);
    // A path that cannot be read is an in-band error (this was only exercised by the
    // retired temp/frontend_sim_test.py).
    let (status, body) = goal_api(&app, goal_get("/api/dirs?path=%2Fdefinitely%2Fnot%2Fhere-xyz")).await;
    assert_eq!(status, StatusCode::OK, "the handler answers 200 with a status field: {body}");
    assert_eq!(body["status"], "error", "{body}");
    // A readable directory lists its children.
    let (status, body) = goal_api(&app, goal_get("/api/dirs?path=.")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok", "{body}");
    assert!(body["entries"].is_array(), "{body}");
}

#[tokio::test]
async fn the_file_endpoint_serves_media_by_type_and_honours_a_range() {
    // A media player asks for pieces of a film (`Range`) and decodes by the content type the
    // server declares, so the endpoint has to do both — and an SVG, which is a *document* that
    // can carry script, comes back as a picture under a sandbox.
    let dir = temp_db("media-api");
    let _ = std::fs::remove_dir_all(&dir);
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    // 1,000 bytes, so a range is a real slice of a known file.
    let film: Vec<u8> = (0..1000u32).map(|n| (n % 251) as u8).collect();
    std::fs::write(ws_dir.join("clip.mp4"), b"\x00\x00\x00\x18ftypisom").unwrap();
    std::fs::write(ws_dir.join("film.webm"), &film).unwrap();
    std::fs::write(ws_dir.join("track.mp3"), b"ID3\x03\x00rest").unwrap();
    std::fs::write(ws_dir.join("logo.svg"), br#"<svg xmlns="http://www.w3.org/2000/svg"><rect/></svg>"#).unwrap();
    std::fs::write(ws_dir.join("notes.txt"), "just words").unwrap();

    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", &ws_dir.to_string_lossy()).unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let app = router(hub.clone());
    let file_uri = |path: &str| format!("/api/sessions/{}/file?path={path}", s.id);

    // A film: the declared type, the length, and range support advertised.
    let response = app.clone().oneshot(goal_get(&file_uri("clip.mp4"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");

    // One range: exactly those bytes, with the `Content-Range` a player seeks by.
    let request = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(file_uri("film.webm"))
        .header(header::RANGE, "bytes=100-199")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "video/webm");
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 100-199/1000");
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "100");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), &film[100..200], "the asked-for slice");

    // A suffix range, and the whole file when no range is given.
    let request = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(file_uri("film.webm"))
        .header(header::RANGE, "bytes=-10")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 990-999/1000");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), &film[990..], "the last ten bytes");
    let body = axum::body::to_bytes(app.clone().oneshot(goal_get(&file_uri("film.webm"))).await.unwrap().into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.len(), 1000, "no range: the whole file, streamed");

    // A range past the end is a 416 that says how long the file is; a malformed one is answered
    // whole (always legal) rather than refused.
    let request = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(file_uri("film.webm"))
        .header(header::RANGE, "bytes=5000-6000")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */1000");
    let request = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(file_uri("film.webm"))
        .header(header::RANGE, "bytes=0-9,20-29")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Sound, and a picture that is really XML: both served with their own type, the SVG under a
    // sandbox because it can carry script.
    let response = app.clone().oneshot(goal_get(&file_uri("track.mp3"))).await.unwrap();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/mpeg");
    let response = app.clone().oneshot(goal_get(&file_uri("logo.svg"))).await.unwrap();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
    assert_eq!(response.headers()[header::CONTENT_SECURITY_POLICY], "sandbox");

    // Text is not media *here* (the Files tab reads it through `/text`), and a file that is not
    // there is a 404, not a 415.
    let response = app.clone().oneshot(goal_get(&file_uri("notes.txt"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let response = app.clone().oneshot(goal_get(&file_uri("gone.mp4"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_project_endpoints_walk_a_session_workspace_and_stay_inside_it() {
    // What the right panel's Files tab reads: one directory at a time, and one file per click —
    // always inside the *session's* workspace, never the host filesystem.
    let dir = temp_db("project-api");
    let _ = std::fs::remove_dir_all(&dir);
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(ws_dir.join("src")).unwrap();
    std::fs::write(ws_dir.join("src").join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(ws_dir.join("README.md"), "# hi\n").unwrap();
    std::fs::write(ws_dir.join("shot.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
    std::fs::write(ws_dir.join("blob.bin"), b"\x00\x01nope").unwrap();
    std::fs::write(ws_dir.join(".hidden"), "x").unwrap();
    let outside = dir.join("outside.txt");
    std::fs::write(&outside, "secret").unwrap();

    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", &ws_dir.to_string_lossy()).unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let app = router(hub.clone());

    // The root: directories first, then files — `.hidden` is a file like any other, listed by
    // its name (a leading dot sorts it first), not filtered out.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/tree", s.id))).await;
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["path"], "");
    let names: Vec<&str> = body["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["src", ".hidden", "README.md", "blob.bin", "shot.png"], "{body}");
    assert_eq!(body["entries"][0]["kind"], "directory");
    assert_eq!(body["entries"][1]["path"], ".hidden");

    // A subdirectory, by its workspace-relative path.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/tree?path=src", s.id))).await;
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["entries"][0]["path"], "src/main.rs");

    // Text, with its size; an image reported as one; a binary as a binary.
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/text?path=src%2Fmain.rs", s.id))).await;
    assert_eq!(body["kind"], "text", "{body}");
    assert_eq!(body["content"], "fn main() {}\n");
    assert_eq!(body["bytes"], 13);
    assert_eq!(body["truncated"], false);
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/text?path=shot.png", s.id))).await;
    assert_eq!(body["kind"], "image", "{body}");
    assert_eq!(body["format"], "png");
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/text?path=blob.bin", s.id))).await;
    assert_eq!(body["kind"], "binary", "{body}");

    // Nothing outside the workspace, whatever the path looks like; and an unknown session is a
    // sentence rather than a directory listing.
    for escape in ["..%2Foutside.txt", "%2Fetc%2Fhosts", "src%2F..%2F..%2Foutside.txt"] {
        let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/text?path={escape}", s.id))).await;
        assert_eq!(body["status"], "error", "{escape}: {body}");
    }
    let (_, body) = goal_api(&app, goal_get(&format!("/api/sessions/{}/tree?path=..", s.id))).await;
    assert_eq!(body["status"], "error", "{body}");
    let (_, body) = goal_api(&app, goal_get("/api/sessions/ghost/tree")).await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("ghost"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deleting_a_session_removes_it_from_the_api_and_from_disk() {
    // The front end's session menu deletes (it no longer archives), and a delete has to be a
    // real one: the session leaves the list, its live runtime goes, and its file is gone.
    let dir = temp_db("delete-session-api");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", &dir.join("ws").to_string_lossy()).unwrap();
    let app = router(hub.clone());

    let created = post_json(&hub, "/api/sessions", serde_json::json!({ "name": "doomed", "path": ws.id })).await;
    let created: serde_json::Value = serde_json::from_str(&body_string(created).await).unwrap();
    let id = created["session"]["id"].as_str().unwrap().to_string();
    // A message, so the session has a transcript worth persisting.
    hub.enqueue_turn(&id, "hello".to_string(), None, None).unwrap();
    hub.persist(&id).unwrap();
    assert!(hub.live_ids().contains(&id), "it is live before the delete");
    let file = dir.join(&ws.id).join(format!("session_{id}.yaml"));
    assert!(file.exists(), "and it is on disk");

    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::DELETE)
                .uri(format!("/api/sessions/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");

    // Gone from the live registry, gone from the list, gone from disk.
    assert!(!hub.live_ids().contains(&id), "the runtime is torn down");
    assert!(hub.snapshot(&id).is_none(), "and it no longer answers as a session");
    assert!(!file.exists(), "the file is deleted");
    let reloaded = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    assert!(reloaded.list_sessions(&ws.id).is_empty(), "a fresh hub over the same database lists nothing");
    assert!(!file.exists(), "and nothing re-created it");

    // Deleting it again is an error the caller can show (it is not there to delete).
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::DELETE)
                .uri(format!("/api/sessions/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("unknown session"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_snapshot_for_an_unknown_id_is_an_empty_session() {
    // `GET /api/session?session_id=…` answers an empty session with HTTP 200 — not a
    // 404 — so a never-created (or deleted) id renders an empty conversation instead
    // of an error page. Mirrors the retired temp/frontend_sim_test.py check.
    let app = router(SessionHub::throwaway(Database::new(temp_db("unknown-session")).unwrap()));
    let (status, body) = goal_api(&app, goal_get("/api/session?session_id=ghost")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "ghost");
    assert!(body["messages"].as_array().unwrap().is_empty());
    assert!(body["rows"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn the_page_endpoint_walks_a_long_session_back_a_turn_at_a_time() {
    // The HTTP half of the window: what a long snapshot leaves behind is fetched here, one
    // turn-aligned page at a time, until the conversation's first row is reached.
    let hub = hub_with_db("page-api");
    hub.register_live(db_session("paged", "ws", "Paged"));
    let bridge = hub.get_bridge("paged").expect("the live session");
    for i in 0..300 {
        bridge.append_user(format!("question {i}"));
        bridge.append_assistant(Some(format!("answer {i}")), None);
    }
    let app = router(hub.clone());

    // The snapshot is a window, and it names its own cursor and the conversation's length.
    let (status, body) = goal_api(&app, goal_get("/api/session?session_id=paged")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["rows"].as_array().unwrap();
    assert!(rows.len() <= 200, "the snapshot ships a window: {}", rows.len());
    assert_eq!(body["rows_has_more"], true);
    assert_eq!(body["message_count"], 600, "the count covers the whole conversation");
    let base = body["rows_base_seq"].as_u64().expect("a cursor");
    assert_eq!(rows[0]["seq"], base, "each row carries the sequence the cursor uses");

    // One page, at the default depth, opening a turn.
    let (status, body) = goal_api(&app, goal_get(&format!("/api/session/page?session_id=paged&before_seq={base}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok");
    let page = body["rows"].as_array().unwrap();
    assert_eq!(page.len(), 100, "a default page is PAGE_ROWS deep");
    assert_eq!(page[0]["type"], "user", "a page opens a turn");
    assert!(page[0]["seq"].as_u64().unwrap() < base, "the page is older than the cursor");
    assert_eq!(body["base_seq"], page[0]["seq"], "the page carries the next cursor");
    assert_eq!(body["has_more"], true, "older rows remain");
    assert_eq!(body["messages"].as_array().unwrap().len(), page.len(), "the transcript slice rides with the page");
    assert_eq!(body["message_count"], 600, "paging does not change the conversation's length");

    // Walk to the beginning: the last page says there is nothing older.
    let mut cursor = body["base_seq"].as_u64().unwrap();
    let mut pages = 1;
    loop {
        let uri = format!("/api/session/page?session_id=paged&before_seq={cursor}");
        let (status, body) = goal_api(&app, goal_get(&uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["rows"][0]["type"], "user", "every page opens a turn");
        cursor = body["base_seq"].as_u64().unwrap();
        pages += 1;
        if body["has_more"].as_bool() == Some(false) {
            break;
        }
        assert!(pages < 20, "the walk terminates");
    }
    assert_eq!(pages, 4, "400 older rows at 100 a page: {pages}");

    // A cursor before the conversation's first row is an empty page, not an error…
    let (status, body) = goal_api(&app, goal_get(&format!("/api/session/page?session_id=paged&before_seq={cursor}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok");
    assert!(body["rows"].as_array().unwrap().is_empty());
    assert_eq!(body["has_more"], false);
    // …and an unknown session is an error the caller can show.
    let (status, body) = goal_api(&app, goal_get("/api/session/page?session_id=ghost&before_seq=5")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error");
    assert!(body["error"].as_str().unwrap().contains("ghost"), "{body}");
}

#[tokio::test]
async fn the_session_file_endpoint_serves_the_image_read_image_looked_at() {
    // The conversation's `read_image` card asks this endpoint for the picture the tool loaded.
    // It resolves the path exactly the tool did — the session's workspace root, through the
    // operator's path policy — and it serves an image or nothing.
    let dir = temp_db("session-file");
    let _ = std::fs::remove_dir_all(&dir);
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("shot.png"), test_png(4, 3)).unwrap();
    std::fs::write(ws_dir.join("notes.txt"), "just words").unwrap();
    let outside = dir.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.png"), test_png(2, 2)).unwrap();

    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let ws = hub.create_workspace("proj", ws_dir.to_str().unwrap()).unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let app = router(hub.clone());

    // A workspace image: the bytes, the detected type, and no sniffing.
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file?path=shot.png", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(response.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes.as_ref(), test_png(4, 3).as_slice(), "the file's own bytes");

    // A subdirectory (the model may name one) resolves the same way.
    std::fs::create_dir_all(ws_dir.join("shots")).unwrap();
    std::fs::write(ws_dir.join("shots/two.png"), test_png(1, 1)).unwrap();
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file?path=shots%2Ftwo.png", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "a nested path resolves against the root");

    // Not an image: refused as a type, not framed as one.
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file?path=notes.txt", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // A missing file, a missing path, and an unknown session are all "nothing here".
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file?path=gone.png", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = app.clone().oneshot(goal_get("/api/sessions/ghost/file?path=shot.png")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Outside the workspace the *policy* decides, exactly as it does for the tools: the default
    // reads everywhere, so the file the agent could read is the file the card can show…
    let outside_uri = format!("/api/sessions/{}/file?path={}", s.id, outside.join("secret.png").display());
    let response = app.clone().oneshot(goal_get(&outside_uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // …and blocking that directory takes it away from both.
    hub.set_path_restrictions(harness_database::PathRestrictions {
        blocked: vec![outside.to_string_lossy().into_owned()],
        allow_read: Vec::new(),
        allow_list_only: false,
    })
    .unwrap();
    let response = app.clone().oneshot(goal_get(&outside_uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "a denied path reads as a missing one");
    // The workspace itself is never denied (it is the agent's own area).
    let response = app.clone().oneshot(goal_get(&format!("/api/sessions/{}/file?path=shot.png", s.id))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn query_param_parses_and_decodes() {
    let uri: Uri = "/api/session?session_id=abc-123".parse().unwrap();
    assert_eq!(query_param(&uri, "session_id"), Some("abc-123".to_string()));
    assert_eq!(query_param(&uri, "missing"), None);
    let uri2: Uri = "/api/dirs?path=%2Fhome%2Fme".parse().unwrap();
    assert_eq!(query_param(&uri2, "path"), Some("/home/me".to_string()));
}
