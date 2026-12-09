//! Virtual machines: console, recipes, installation media and the library.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// Build a `DELETE` for the VM API: its scope travels in the query string, like every other VM
/// route's (`?session_id=…`), so the test uses the shape the front end uses.
fn vm_delete(uri: &str) -> Request<Body> {
    Request::builder().method("DELETE").uri(uri).body(Body::empty()).unwrap()
}

/// A toy tty on a machine's console socket, for the console API and the pane's relay: it runs a
/// line submitted with CR (`ran: <line>`) and ignores a bare LF.
#[cfg(unix)]
fn console_toy(listener: std::os::unix::net::UnixListener) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        let (mut stream, _) = listener.accept().expect("the harness connects");
        stream.set_read_timeout(Some(std::time::Duration::from_millis(400))).unwrap();
        let _ = stream.write_all(b"first boot\r\nlogin: ");
        let mut pending = String::new();
        let mut buffer = [0u8; 512];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if std::time::Instant::now() >= deadline {
                break;
            }
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                Ok(read) => {
                    for byte in &buffer[..read] {
                        match byte {
                            b'\r' => {
                                let line = std::mem::take(&mut pending);
                                let _ = stream.write_all(format!("\r\nran: {line}\r\n").as_bytes());
                            }
                            b'\n' => {}
                            other => pending.push(*other as char),
                        }
                    }
                }
                Err(_) => break,
            }
        }
    })
}

/// Stand in for QEMU's **events** monitor: greet, take the handshake, then say `events`.
#[cfg(unix)]
fn console_events(listener: std::os::unix::net::UnixListener, events: Vec<&'static str>) {
    std::thread::spawn(move || {
        use std::io::{BufRead as _, Write as _};
        let (stream, _) = listener.accept().expect("the watcher connects");
        let mut writer = stream.try_clone().expect("a writer");
        let mut reader = std::io::BufReader::new(stream);
        writer.write_all(b"{\"QMP\": {\"version\": {}}}\n").unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).expect("the handshake");
        writer.write_all(b"{\"return\": {}}\n").unwrap();
        for event in events {
            writer.write_all(format!("{{\"event\": \"{event}\", \"data\": {{}}}}\n").as_bytes()).unwrap();
        }
        writer.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
    });
}

#[tokio::test]
async fn a_machine_can_be_renamed_while_stopped_and_not_while_running() {
    // `specs/qemu-vms-specs.md` §3.3: the **name** is the operator's label — and the name the
    // workspace's network publishes (`vm-<name>`, §4.4) — while the **id** is what every disk, console
    // socket and lease is keyed by, so a rename must move one and never the other. A running machine
    // is refused: peers that already resolved the old name would keep it until the next start.
    let hub = hub_with_db("vm-rename");
    let workspace_path = temp_db("vm-rename-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    let ws_id = ws.id.clone();
    let hub = hub.with_qemu(stub_qemu_manager("vm-rename-manager"));
    let app = router(hub.clone());
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let base = workspace_path.join("fixture-base.qcow2");
    std::fs::write(&base, b"fixture base bytes").unwrap();
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({ "session_id": session, "kind": "base", "name": "Fixture", "path": base.to_string_lossy(), "arch": "x86_64" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = question_api(
        &app,
        goal_post("/api/vms", serde_json::json!({ "session_id": session, "name": "before", "image_id": "fixture" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let vm = body["vm"]["id"].as_str().unwrap().to_string();

    // The rename: trimmed, stored, and carried in the answer the dialog refreshes from.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "name": "  after  " })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["name"], "after", "the stored name is trimmed: {body}");
    let stored = hub.qemu().store(&ws_id).get(&vm).expect("the definition");
    assert_eq!(stored.name, "after", "and it is the stored definition, not just the answer");
    assert_eq!(stored.id, vm, "the id never moves: every path, socket and lease hangs off it");

    // A blank name is refused by name rather than quietly ignored.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "name": "   " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("needs a name"),
        "the refusal says what is wrong: {body}",
    );
    assert_eq!(hub.qemu().store(&ws_id).get(&vm).expect("the definition").name, "after");

    // While it runs the rename waits: the workspace's other elements know the machine by its name.
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{vm}/start"), serde_json::json!({ "session_id": session, "wait_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "name": "never" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("stop it before changing its name"),
        "the refusal names the reason: {body}",
    );
    assert_eq!(
        hub.qemu().store(&ws_id).get(&vm).expect("the definition").name,
        "after",
        "and the running machine's name is untouched",
    );
}

#[tokio::test]
async fn the_console_api_answers_a_tail_and_the_pane_is_cleared_for_a_new_session() {
    // specs/vm-console-specs.md §6.1 on the API and §5.4 in the pane: the modes and the wait, and
    // the operator's requirement — a viewer left open across a new session is **cleared and told**
    // rather than shown two boots in a row.
    let hub = hub_with_db("vm-console");
    let workspace_path = temp_db("vm-console-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    let ws_id = ws.id.clone();
    let workspace_path = workspace_path.to_string_lossy().into_owned();
    let hub = hub.with_qemu(stub_qemu_manager("vm-console-manager"));
    let app = router(hub.clone());
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let base = std::path::Path::new(&workspace_path).join("fixture-base.qcow2");
    std::fs::write(&base, b"fixture base bytes").unwrap();
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({ "session_id": session, "kind": "base", "name": "Fixture", "path": base.to_string_lossy(), "arch": "x86_64" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": "console", "image_id": "fixture", "display": "serial" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let vm = body["vm"]["id"].as_str().unwrap().to_string();
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{vm}/start"), serde_json::json!({ "session_id": session, "wait_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The guest, on the machine's real console socket.
    let socket = hub.qemu().qmp_socket(&vm).with_file_name("console.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a console socket");
    let guest = console_toy(listener);
    let mut booted = None;
    for _ in 0..50 {
        let (status, body) = question_api(
            &app,
            goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0&mode=history&lines=5")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["data"].as_str().unwrap_or_default().contains("first boot") {
            booted = Some(body);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let booted = booted.expect("the guest's first boot comes back");
    assert_eq!(booted["mode"], "history", "the tail was asked for: {booted}");
    // With **no** `mode`, the route is what it always was: the pane's polling fallback asks that
    // way, and it needs the guest's own bytes and the stream's cursor, not a rendering.
    let (status, plain) = question_api(
        &app,
        goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    assert_eq!(plain["mode"], "raw", "the API's default is the stream: {plain}");
    assert_eq!(plain["data"], "first boot\r\nlogin: ", "byte-for-byte, what the pane parses: {plain}");
    assert_eq!(booted["lines"], 2, "two rendered lines: {booted}");
    assert_eq!(booted["rows"], 24);
    assert_eq!(booted["cols"], 80);
    assert_eq!(booted["generation"].as_u64().unwrap() >= 1, true, "{booted}");
    assert_eq!(booted["reset"], false, "a position the caller named is not a reset: {booted}");

    // The window, the wait, and the pattern: all of them on the same route.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0&mode=screen")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "screen", "{body}");
    assert_eq!(body["alternate"], false, "{body}");
    assert!(body["data"].as_str().unwrap().contains("first boot"), "{body}");
    let (status, body) = question_api(
        &app,
        goal_get(&format!(
            "/api/vms/{vm}/console?session_id={session}&cursor=0&mode=history&until=login%3A&wait_ms=2000"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["matched"], true, "the pattern was already there: {body}");
    assert_eq!(body["timed_out"], false, "{body}");

    // A write with `enter: cr` is what a shell submits on (`§6.3`).
    let (status, body) = question_api(
        &app,
        goal_post(
            &format!("/api/vms/{vm}/console"),
            serde_json::json!({ "session_id": session, "text": "whoami", "enter": "cr" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enter"], "cr", "{body}");
    let mut ran = None;
    for _ in 0..50 {
        let (_, body) = question_api(
            &app,
            goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0&mode=history&lines=5")),
        )
        .await;
        if body["data"].as_str().unwrap_or_default().contains("ran: whoami") {
            ran = Some(body);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ran.is_some(), "the guest ran the line: the CR reached it");

    // The pane, live: the boot arrives, and then the machine starts a **new session** — a guest
    // `reboot` is a QMP `RESET` on the machine's events monitor, which the harness watches.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let addr = listener.local_addr().expect("an address");
    let served = hub.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(served)).await;
    });
    use futures::StreamExt as _;
    let (mut pane, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws/vm?session_id={session}&vm={vm}"
    ))
    .await
    .expect("the console socket opens");
    let mut booted_the_pane = false;
    for _ in 0..50 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), pane.next()).await {
            Ok(Some(Ok(frame))) => {
                if frame.to_text().unwrap_or_default().contains("first boot") {
                    booted_the_pane = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(booted_the_pane, "the pane is shown the retained boot");

    let events = std::os::unix::net::UnixListener::bind(hub.qemu().qmp_socket(&vm).with_file_name("qmp-events.sock"))
        .expect("an events socket");
    console_events(events, vec!["RESET"]);
    let mut cleared = false;
    for _ in 0..60 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), pane.next()).await {
            Ok(Some(Ok(frame))) => {
                let text = frame.to_text().unwrap_or_default().to_string();
                if text.starts_with("\u{1b}c[console cleared:") {
                    cleared = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(cleared, "the pane is cleared and told when the console session changes");
    // The API agrees: the session is a new one, and the old bytes are not in it.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0&mode=history")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["generation"].as_u64().unwrap() > booted["generation"].as_u64().unwrap(), "{body}");
    assert_eq!(body["data"], "", "the previous session's bytes are gone: {body}");

    let _ = pane.close(None).await;
    guest.join().expect("the guest finishes");
    let _ = std::fs::remove_dir_all(temp_db("vm-console"));
    let _ = std::fs::remove_dir_all(temp_db("vm-console-workspace"));
}

#[tokio::test]
async fn a_graphical_machines_screen_is_served_and_only_driven_when_asked() {
    // specs/qemu-vms-specs.md §6.2: the screenshot route, the live RFB relay, and the view-only
    // gate — all against a scripted VNC server on the machine's real socket path, with no QEMU.
    let hub = hub_with_db("vm-screen");
    let workspace_path = temp_db("vm-screen-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    let ws_id = ws.id.clone();
    let workspace_path = workspace_path.to_string_lossy().into_owned();
    let hub = hub.with_qemu(stub_qemu_manager("vm-screen-manager"));
    let app = router(hub.clone());
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A base image and two machines: one headless, one graphical.
    let base = std::path::Path::new(&workspace_path).join("fixture-base.qcow2");
    std::fs::write(&base, b"fixture base bytes").unwrap();
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({ "session_id": session, "kind": "base", "name": "Fixture", "path": base.to_string_lossy(), "arch": "x86_64" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let create = |name: &str, display: &str| {
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": name, "image_id": "fixture", "display": display }),
        )
    };
    let (status, body) = question_api(&app, create("headless", "serial")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let headless = body["vm"]["id"].as_str().unwrap().to_string();
    let (status, body) = question_api(&app, create("graphical", "vnc")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let graphical = body["vm"]["id"].as_str().unwrap().to_string();

    // The scripted screen: a known pattern, served on the path the manager handed the machine.
    let socket = hub.qemu().vnc_socket(&graphical);
    let pattern = harness_vm_display::testing::pattern(8, 4);
    let frame = harness_vm_display::Frame::from_rgb(8, 4, pattern.clone()).expect("a frame");
    let mut fake = harness_vm_display::testing::fake_vnc(&socket, frame).await.expect("the fake screen");
    // The machine's control socket, beside the screen's: where a viewer's keystrokes are injected.
    let qmp = fake_qmp(&socket.parent().expect("a parent").join("qmp.sock")).await;

    // Every machine has a screen now, so the question a capture answers is whether the *guest* is
    // using it: a machine that is not running says that, and one that is running with nothing drawn
    // on its display says that instead (§6.2).
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{headless}/screen?session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], false, "{body}");
    assert!(body["reason"].as_str().unwrap_or_default().contains("not running"), "{body}");
    // The same answer carries the serial line's half: the Console pane is offered on whether the
    // guest has written to `ttyS0` at all (§3.6), and this machine has written nothing.
    assert_eq!(body["console"]["available"], false, "{body}");
    assert!(
        body["console"]["reason"].as_str().unwrap_or_default().contains("not writing"),
        "{body}"
    );
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{headless}/screenshot?session_id={session}")),
    )
    .await;
    assert!(status.is_client_error(), "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("not running"), "{body}");

    // The screenshot is a PNG of the whole screen, and a region clips it.
    let resp = app
        .clone()
        .oneshot(goal_get(&format!("/api/vms/{graphical}/screenshot?session_id={session}")))
        .await
        .expect("the router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("the PNG");
    let captured = harness_vm_display::Frame::from_png(&bytes).expect("a PNG decodes");
    assert_eq!((captured.width, captured.height), (8, 4));
    assert_eq!(captured.rgb, pattern, "the whole screen, pixel for pixel");

    let resp = app
        .clone()
        .oneshot(goal_get(&format!(
            "/api/vms/{graphical}/screenshot?session_id={session}&region=0,0,2,1&scale=1"
        )))
        .await
        .expect("the router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("the PNG");
    let clipped = harness_vm_display::Frame::from_png(&bytes).expect("a PNG decodes");
    assert_eq!((clipped.width, clipped.height), (2, 1), "the region is what comes back");
    assert_eq!(clipped.rgb, pattern[..6].to_vec());

    // The graphical machine's answer, with its screen drawn on: the two halves disagree, which is
    // the whole point of asking for both — a guest that boots to its display has no console tab to
    // offer, and one that boots to `ttyS0` has no screen tab.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{graphical}/screen?session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], true, "the pattern on its display is in use: {body}");
    assert_eq!(body["console"]["available"], false, "{body}");

    // A machine with no screen cannot open a viewer either.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let addr = listener.local_addr().expect("an address");
    let served = hub.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(served)).await;
    });
    use futures::{SinkExt as _, StreamExt as _};
    // Every machine has a screen now, so the socket *opens* even for this one — and closes again
    // with the sentence that says why there is nothing to watch: the relay cannot reach a QEMU that
    // is not running (`§6.2`).
    let ws = format!("ws://{addr}/ws/vm-vnc?session_id={session}&vm={headless}");
    let (mut idle, _) = tokio_tungstenite::connect_async(&ws).await.expect("the socket opens");
    let first = idle.next().await.expect("a message").expect("a frame");
    assert!(
        first.to_text().unwrap_or_default().contains("screen is not running"),
        "the viewer is told why there is nothing to watch"
    );

    // The graphical one: the viewer sees RFB, and **nothing it sends as input reaches the guest**
    // until it asks for control — which is the relay's gate, not the client's promise.
    let (mut client, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws/vm-vnc?session_id={session}&vm={graphical}"
    ))
    .await
    .expect("upgrade");
    let banner = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(banner.into_data().as_ref(), b"RFB 003.008\n", "the bytes are QEMU's own RFB");
    // The RFB handshake, as a viewer does it.
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(b"RFB 003.008\n".to_vec().into()))
        .await
        .expect("the version");
    let security = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(security.into_data().as_ref(), &[1, 1], "one security type: None");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(vec![1].into()))
        .await
        .expect("choose None");
    let result = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(result.into_data().as_ref(), &[0u8, 0, 0, 0], "SecurityResult");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(vec![1].into()))
        .await
        .expect("ClientInit");
    let init = client.next().await.expect("a frame").expect("a frame");
    let init = init.into_data();
    assert_eq!(u16::from_be_bytes([init[0], init[1]]), 8, "the machine's screen is 8 wide");

    // A keystroke while view-only: dropped by the relay, so the guest never sees it. The screen's
    // other client (the screenshot the route took above) may still be recording its own
    // handshake, so this looks for **input** messages rather than for silence.
    let key = vec![4u8, 1, 0, 0, 0x00, 0x00, 0x00, 0x41];
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(key.clone().into()))
        .await
        .expect("a keystroke");
    let window = std::time::Duration::from_millis(400);
    let deadline = tokio::time::Instant::now() + window;
    let mut leaked = Vec::new();
    while let Some(message) = fake.next_message(deadline.saturating_duration_since(tokio::time::Instant::now())).await {
        if matches!(message.first(), Some(4 | 5 | 6)) {
            leaked.push(message);
        }
    }
    assert!(leaked.is_empty(), "a view-only viewer's input does not reach the guest: {leaked:?}");

    // The operator asks for control over the same socket, and the same keystroke arrives.
    client
        .send(tokio_tungstenite::tungstenite::Message::Text("{\"control\":true}".into()))
        .await
        .expect("the control request");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(key.clone().into()))
        .await
        .expect("the same keystroke again");
    // **The keystroke does not reach QEMU's VNC stream any more**: it is taken off RFB and injected
    // over QMP, so nothing in the relay can lose it (`§3.8`).
    let mut stray = None;
    for _ in 0..8 {
        match fake.next_message(std::time::Duration::from_millis(300)).await {
            Some(message) if message.first() == Some(&4) => {
                stray = Some(message);
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(stray.is_none(), "the key is not forwarded over RFB: {stray:?}");

    // And it did arrive — on the machine's own control channel, as QEMU's `input-send-event` with the
    // qcode a guest (or a bootloader) reads.
    let sent = next_injection(&qmp, 0).await;
    let events = sent["arguments"]["events"].as_array().cloned().unwrap_or_default();
    assert!(!events.is_empty(), "{sent}");
    assert_eq!(events[0]["data"]["key"]["type"], "qcode", "{sent}");

    // **A dead key** — `~`, `^` and `´` on an ABNT2 keyboard — arrives as QEMU's extended key event
    // with keysym `0` and the physical key beside it, because a browser has no keysym for one:
    // noVNC's `rfb.sendKey` sends `keysym = keysym || 0` with the scancode from its own table
    // (`Quote` → `0x28`). The position is the whole of such a keystroke, and it is injected as it
    // stands — the **guest's** layout is what knows that key is a dead tilde.
    let dead = vec![255u8, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0x28];
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(dead.into()))
        .await
        .expect("a dead key");
    let injected = next_injection(&qmp, 1).await;
    let events = injected["arguments"]["events"].as_array().cloned().unwrap_or_default();
    assert_eq!(events[0]["data"]["key"]["data"], "apostrophe", "{injected}");

    // **AltGr** is the same kind of message from the other end: the keysym a browser sends for the
    // key (`ISO_Level3_Shift`) becomes QEMU's right-alt, which is what the guest's X reads as the
    // level-3 shift a keymap's `altgr` rows are written against.
    let altgr = vec![4u8, 1, 0, 0, 0x00, 0x00, 0xfe, 0x03];
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(altgr.into()))
        .await
        .expect("AltGr");
    let injected = next_injection(&qmp, 2).await;
    let events = injected["arguments"]["events"].as_array().cloned().unwrap_or_default();
    assert_eq!(events[0]["data"]["key"]["data"], "alt_r", "{injected}");

    // **A fast burst of arrows and specials**, sent the way noVNC sends them when the viewer's own
    // NumLock is on: the arrow cluster arrives as the keypad's physical codes (`XK_Up` with scancode
    // `0x48`), which must stay `up` — the reported "arrow keys type digits" bug. And the burst has to
    // be **few connections, not one per stroke**: an injector that opens a QMP connection per
    // keystroke falls behind a fast typist and then catches up, which is the keyboard that "sticks".
    let extended = |keysym: u32, scancode: u32| {
        let mut bytes = vec![255u8, 0, 0, 1];
        bytes.extend_from_slice(&keysym.to_be_bytes());
        bytes.extend_from_slice(&scancode.to_be_bytes());
        bytes
    };
    let burst: Vec<Vec<u8>> = vec![
        extended(0xff52, 0x48), // Up (keypad code), down
        extended(0xff52, 0x48), // …up
        extended(0xff51, 0x4b), // Left
        extended(0xff51, 0x4b),
        extended(0xff53, 0x4d), // Right
        extended(0xff53, 0x4d),
        extended(0xff54, 0x50), // Down
        extended(0xff54, 0x50),
        vec![4, 1, 0, 0, 0x00, 0x00, 0xff, 0x0d], // Return (XK_Return), RFB's own KeyEvent
        vec![4, 0, 0, 0, 0x00, 0x00, 0xff, 0x0d],
    ];
    let already = qmp.lock().expect("the sink").len();
    for bytes in &burst {
        client
            .send(tokio_tungstenite::tungstenite::Message::Binary(bytes.clone().into()))
            .await
            .expect("a key of the burst");
    }
    // Read what the control socket was handed until every stroke of the burst is there.
    let mut seen: Vec<String> = Vec::new();
    let mut commands = 0usize;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while seen.len() < burst.len() && std::time::Instant::now() < deadline {
        let injected = qmp.lock().expect("the sink").clone();
        if injected.len() > already + commands {
            commands = injected.len() - already;
            seen = injected[already..]
                .iter()
                .flat_map(|command| {
                    command["arguments"]["events"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|event| event["data"]["key"]["data"].as_str().unwrap_or("").to_string())
                        .collect::<Vec<String>>()
                })
                .collect();
            continue;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        seen,
        vec!["up", "up", "left", "left", "right", "right", "down", "down", "ret", "ret"],
        "every stroke of the burst, in order, with the arrows keeping their meaning"
    );
    assert!(
        commands <= 3,
        "a burst of {} strokes is a few QMP connections, not one per stroke: {commands}",
        burst.len()
    );
    let _ = std::fs::remove_dir_all(&workspace_path);
}

/// Wait for the scripted control socket to have been handed **one more** command than `after`, and
/// return it: the machine's `input-send-event` for the keystroke just sent (`§3.8`).
async fn next_injection(
    qmp: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    after: usize,
) -> serde_json::Value {
    for _ in 0..40 {
        let injected = qmp.lock().expect("the sink").clone();
        if injected.len() > after {
            return injected.last().expect("a command").clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("no keystroke was injected through QMP");
}

/// A stand-in QEMU **control** socket: it greets, answers the capabilities handshake, and records
/// every `input-send-event` it is handed — the channel a viewer's keystrokes take now (`§3.8`).
async fn fake_qmp(socket: &std::path::Path) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
    let _ = std::fs::create_dir_all(socket.parent().expect("a parent"));
    let listener = tokio::net::UnixListener::bind(socket).expect("a control socket");
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = received.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let sink = sink.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                let _ = write.write_all(b"{\"QMP\":{\"version\":{}}}\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let value: serde_json::Value =
                        serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
                    if value["execute"] == "input-send-event" {
                        sink.lock().expect("the sink").push(value);
                    }
                    let _ = write.write_all(b"{\"return\":{}}\n").await;
                }
            });
        }
    });
    received
}

#[tokio::test]
async fn the_api_takes_an_installation_image_from_the_machines_workspace() {
    // §1.4, as the operator asked for it: a recipe names the medium, and the caller may name a file
    // **inside the machine's workspace** instead — the autoinstall ISO an agent generated, or one it
    // downloaded from a source no recipe knows. Create, edit and start all take it, an empty value
    // clears it (falling back on the recipe's medium), and a running machine refuses it by name.
    let hub = hub_with_db("vm-installer-path");
    let workspace_path = temp_db("vm-installer-path-workspace");
    std::fs::create_dir_all(workspace_path.join("isos")).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    let ws_id = ws.id.clone();
    let hub = hub.with_qemu(stub_qemu_manager("vm-installer-path-manager"));
    let app = router(hub.clone());
    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true, "desktop": true })),
    )
    .await;

    // A path that is not a path inside the workspace is refused when it is **set**, by name.
    for (path, fragment) in [
        ("/etc/passwd.iso", "absolute path"),
        ("../elsewhere.iso", "climbs out"),
        ("isos/notes.txt", "not installation media"),
    ] {
        let (status, body) = question_api(
            &app,
            goal_post(
                "/api/vms",
                serde_json::json!({
                    "session_id": session, "name": "bad", "arch": "x86_64", "disk_gb": 1,
                    "installer_path": path,
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert!(body["error"].as_str().unwrap_or_default().contains(fragment), "{path}: {body}");
    }

    // **Defining the machine before the image is fetched is the order an agent takes** — the path is
    // recorded, and it is the *start* that refuses a medium that is not there.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({
                "session_id": session, "name": "custom", "arch": "x86_64", "disk_gb": 1,
                "installer_path": "isos/autoinstall.iso",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["installer_path"], "isos/autoinstall.iso", "{body}");
    assert_eq!(body["vm"]["installer"], serde_json::Value::Null, "no library item was named: {body}");
    let custom = body["vm"]["id"].as_str().unwrap().to_string();
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{custom}/start"), serde_json::json!({ "session_id": session, "wait_ms": 200 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("isos/autoinstall.iso"), "{body}");

    // With the file there it starts — and a **running** machine refuses a new one, because the
    // medium is attached when QEMU is launched.
    std::fs::write(workspace_path.join("isos/autoinstall.iso"), b"fixture autoinstall").unwrap();
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{custom}/start"), serde_json::json!({ "session_id": session, "wait_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["state"], "running", "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{custom}"), serde_json::json!({ "session_id": session, "installer_path": "isos/other.iso" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("installation image"),
        "the sentence names what cannot change: {body}"
    );

    // Stopped: **an empty value clears it**, which is how the machine goes back to the medium its
    // recipe names, and a path named at **start** is written before the machine starts.
    let (status, _) = question_api(
        &app,
        goal_post(&format!("/api/vms/{custom}/stop"), serde_json::json!({ "session_id": session, "timeout_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{custom}"), serde_json::json!({ "session_id": session, "installer_path": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["installer_path"], serde_json::Value::Null, "cleared: {body}");
    let (status, body) = question_api(
        &app,
        goal_post(
            &format!("/api/vms/{custom}/start"),
            serde_json::json!({ "session_id": session, "installer_path": "isos/autoinstall.iso", "wait_ms": 400 }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["installer_path"], "isos/autoinstall.iso", "named at start: {body}");
    assert_eq!(body["vm"]["state"], "running", "{body}");
    let _ = std::fs::remove_dir_all(&workspace_path);
}

#[tokio::test]
async fn the_api_takes_port_mappings_in_both_spellings_and_only_while_stopped() {
    // §4.3: a mapping is the *harness's* listener, bound when the machine starts — not QEMU's
    // `hostfwd`. The operator writes the list; the status answers in the object form.
    let hub = hub_with_db("vm-ports");
    let workspace_path = temp_db("vm-ports-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    let ws_id = ws.id.clone();
    let hub = hub.with_qemu(stub_qemu_manager("vm-ports-manager"));
    let app = router(hub.clone());
    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true, "desktop": true })),
    )
    .await;

    // **The list spelling the API's own error message promised and never accepted.** A bare port is
    // loopback, an address is kept, `/udp` is the transport, and the status says where each one
    // stands before the machine has ever run.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({
                "session_id": session, "name": "web", "arch": "x86_64", "disk_gb": 1,
                "ports": ["2222:22", "0.0.0.0:8080:80", "5353:53/udp"],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["vm"]["ports"].clone();
    assert_eq!(listed[0]["host"], "127.0.0.1:2222", "a bare port is loopback: {body}");
    assert_eq!(listed[0]["to"], 22);
    assert_eq!(listed[0]["proto"], "tcp");
    assert_eq!(listed[0]["state"], "pending", "nothing is bound before the machine runs: {body}");
    assert_eq!(listed[1]["host"], "0.0.0.0:8080", "an address with a port of its own: {body}");
    assert_eq!(listed[2]["host"], "127.0.0.1:5353");
    assert_eq!(listed[2]["proto"], "udp");
    assert_eq!(listed.as_array().unwrap().len(), 3, "{body}");

    // A list that cannot serve anything is a sentence about the list, not a machine that starts and
    // then reports a row: `["2222"]` has no guest port, and the transport is checked with it.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": "bad", "arch": "x86_64", "disk_gb": 1, "ports": ["2222"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("has no guest port"), "{body}");

    // A mapping on `127.0.0.1:0` is free by definition, so the running half of this test cannot
    // collide with whatever else this host is listening on: the status saying `mapped` is the proof
    // that the listener was really bound.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({
                "session_id": session, "name": "bound", "arch": "x86_64", "disk_gb": 1,
                "ports": ["127.0.0.1:0:22"],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bound = body["vm"]["id"].as_str().unwrap().to_string();
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{bound}/start"), serde_json::json!({ "session_id": session, "wait_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["state"], "running", "{body}");
    assert_eq!(body["vm"]["ports"][0]["state"], "mapped", "the listener is ours and it is up: {body}");

    // **A running machine's mappings are its own**, like its memory: the listener is bound at start
    // and nothing rebinds one, so a change would be stored and never served.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{bound}"), serde_json::json!({ "session_id": session, "ports": ["2222:22"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("port mappings"),
        "the sentence names what cannot change: {body}"
    );

    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{bound}/stop"), serde_json::json!({ "session_id": session, "timeout_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Stopped, the list is replaced whole (not merged): two mappings become one, and an empty list
    // is how the dialog's Ports field clears them.
    let (status, body) = question_api(
        &app,
        goal_patch(
            &format!("/api/vms/{bound}"),
            serde_json::json!({ "session_id": session, "ports": [{"host": "127.0.0.1:18080", "to": 8080}] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["ports"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["vm"]["ports"][0]["host"], "127.0.0.1:18080", "{body}");
    assert_eq!(body["vm"]["ports"][0]["state"], "pending", "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{bound}"), serde_json::json!({ "session_id": session, "ports": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["ports"].as_array().unwrap().len(), 0, "an empty list clears them: {body}");
}

#[tokio::test]
async fn the_vm_api_is_gated_by_the_switch_and_drives_a_machine() {
    // The whole operator-and-agent surface over HTTP: the gate, the library, the three doors into
    // creating a machine, the console, the boot order, and the removal that names what uses an
    // item (specs/qemu-vms-specs.md §2.2, §6).
    // A workspace that really exists on disk (the machines' disks are created inside it), with
    // its desktop on so `hub_with_a_session`'s session has a screen to route.
    let hub = hub_with_db("vm-api");
    let workspace_path = temp_db("vm-api-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), ..WorkspaceSettings::default() }).expect("the desktop switch turns on");
    let ws_id = ws.id.clone();
    let workspace_path = workspace_path.to_string_lossy().into_owned();
    let hub = hub.with_qemu(stub_qemu_manager("vm-api-manager"));
    let app = router(hub.clone());

    // The gate: every VM route refuses while the workspace's switch is off, with one sentence.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vms?session_id={session}"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("switched off"),
        "{body}",
    );
    let (status, _) = question_api(
        &app,
        goal_post("/api/vm-images", serde_json::json!({ "session_id": session, "kind": "base", "name": "x", "path": "/nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the library is gated too");

    // Turn it on, and the same route answers the availability question.
    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true })),
    )
    .await;
    let (status, body) = question_api(&app, goal_get(&format!("/api/vms?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], true);
    assert_eq!(body["available"], true, "the stub QEMU is what this host has: {body}");
    // The accelerator is a *host* fact — `/dev/kvm` openable or not — so the report is asserted
    // against the same question the manager asks, not against one container's answer.
    assert_eq!(body["kvm"], harness_qemu::kvm_available(), "the report matches this host: {body}");
    assert_eq!(body["vms"].as_array().unwrap().len(), 0);

    // The library: a base image adopted from a path on the host, an installer uploaded.
    let base = std::path::Path::new(&workspace_path).join("fixture-base.qcow2");
    std::fs::write(&base, b"fixture base bytes").unwrap();
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({
                "session_id": session,
                "kind": "base",
                "name": "Fixture base",
                "path": base.to_string_lossy(),
                "arch": "amd64",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["image"]["id"], "fixture-base");
    assert_eq!(body["image"]["arch"], "x86_64", "the alias is normalized: {body}");
    assert_eq!(body["image"]["sha256"].as_str().unwrap().len(), 64);
    // The machine type the image *wants* is part of the spec (`§1.1`): it is the default for every
    // machine created from the image, and the only way a Raspberry Pi image can say it is one.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({
                "session_id": session,
                "kind": "base",
                "name": "raspios",
                "path": base.to_string_lossy(),
                "arch": "aarch64",
                "machine": "raspi3b",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["image"]["machine"], "raspi3b", "{body}");
    // …and it can be corrected afterwards, like the other specs (never the kind).
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-images/raspios",
            serde_json::json!({ "session_id": session, "machine": "raspi4b" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["image"]["machine"], "raspi4b", "{body}");

    // The upload route takes raw bytes: the file's body, no multipart.
    let upload = Request::builder()
        .method("POST")
        .uri(format!("/api/vm-images/upload?session_id={session}&kind=installer&name=Debian%20netinst&arch=x86_64"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(b"fixture iso bytes".to_vec()))
        .unwrap();
    let (status, body) = question_api(&app, upload).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["image"]["id"], "debian-netinst");
    assert_eq!(body["image"]["kind"], "installer");
    assert_eq!(body["bytes"], 17);
    assert_eq!(body["image"]["in_use_by"].as_array().unwrap().len(), 0);

    // The library lists both, filtered by kind.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-images?session_id={session}&kind=installer"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["images"].as_array().unwrap().len(), 1);
    assert_eq!(body["images"][0]["id"], "debian-netinst");

    // A machine from the base image, then the same shape from an installation image (§1.4).
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": "debian", "image_id": "fixture-base", "disk_gb": 4 }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let vm = body["vm"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["vm"]["state"], "stopped");
    assert_eq!(body["vm"]["install"], serde_json::Value::Null, "a ready image is not an install");
    assert_eq!(body["vm"]["display"], "vnc", "every machine has a screen now: {body}");

    // The **kind** is correctable (`PATCH`), because an upload can get it wrong: a raw `.img` is
    // valid media as a base disk *and* as an installer, so the library takes the wrong answer
    // quietly and the machine made from it cannot boot. The machine just created names this item as
    // its own disk, so the correction is refused by naming that machine — `force` is the escape,
    // and the kind is put back so the machines below keep the base image they name.
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-images/fixture-base",
            serde_json::json!({ "session_id": session, "kind": "installer" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("debian"),
        "the refusal names the machine that uses it: {body}"
    );
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-images/fixture-base",
            serde_json::json!({ "session_id": session, "kind": "installer", "force": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "forced, the correction goes through: {body}");
    assert_eq!(body["image"]["kind"], "installer", "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-images/fixture-base",
            serde_json::json!({ "session_id": session, "kind": "base", "force": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["image"]["kind"], "base", "{body}");
    // …and a kind that does not exist is a sentence.
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-images/fixture-base",
            serde_json::json!({ "session_id": session, "kind": "floppy" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("floppy"), "{body}");

    // There is no choice to make (§6.2): `serial` and `vnc` both mean the screen a machine always
    // has, and a value that is not a display mode at all is still refused by name.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "display": "vnc" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["display"], "vnc", "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "display": "spice" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("serial, vnc"), "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "display": "serial" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["display"], "vnc", "an old word for it is accepted and means the screen");

    // A TPM is the same kind of fact (§3.7): the status carries the field, and this host — which
    // has no `swtpm` in the environment the tests run in — refuses one with the sentence that says
    // what to install, both when a machine is created and when a stopped one is edited.
    assert_eq!(body["vm"]["tpm"], false, "a machine has no TPM unless it asks: {body}");
    assert_eq!(body["tpm"], false, "the capability says so too: {body}");
    assert!(
        body["tpm_reason"].as_str().unwrap_or_default().contains("swtpm"),
        "and why: {body}"
    );
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": "sealed", "image_id": "fixture-base", "tpm": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("swtpm"), "{body}");
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "tpm": true })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("swtpm"), "{body}");
    // Taking one away is always allowed, whatever the host has.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/vms/{vm}"), serde_json::json!({ "session_id": session, "tpm": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["tpm"], false, "{body}");

    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vms",
            serde_json::json!({ "session_id": session, "name": "netinst", "installer_id": "debian-netinst", "disk_gb": 6 }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let installing = body["vm"]["id"].as_str().unwrap().to_string();
    // A machine from an installation image carries **no install phase**: the boot order decides what
    // runs, every start, from what is on the disk (`§1.4`).
    assert!(body["vm"].get("install").is_none(), "there is no phase to report: {body}");
    assert_eq!(body["vm"]["installer"], "debian-netinst", "the medium it can fall back to: {body}");

    // Start, read the console (the stub has no serial line: empty, not an error), stop.
    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{vm}/start"), serde_json::json!({ "session_id": session, "wait_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["state"], "running");
    assert_eq!(
        body["vm"]["accel"],
        if harness_qemu::kvm_available() { "kvm" } else { "tcg" },
        "the accelerator is this host's: {body}",
    );
    assert_eq!(body["vm"]["network"], "socket", "the harness's conduit: {body}");
    assert!(
        body["vm"]["ip"].as_str().unwrap_or_default().starts_with("10.177."),
        "and the machine was leased an address in the internal subnet: {body}",
    );
    assert!(
        body["vm"]["ip6"].as_str().unwrap_or_default().starts_with("fe80:"),
        "and it has its own link-local over IPv6 until DHCPv6 leases it a ULA: {body}",
    );
    assert_eq!(
        body["vm"]["network_detail"]["mode"], "socket",
        "the network's own detail travels with the status: {body}",
    );

    let (status, body) = question_api(&app, goal_get(&format!("/api/vms/{vm}/console?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"], "");
    assert_eq!(body["attached"], false, "the stub never created a console socket");

    // The operator's terminal names its own position (§5): its first read asks from `0`, which is
    // what replays the retained scrollback when the dialog is opened again, and the answer carries
    // the cursor to ask from next. The stub's guest writes nothing, so the honest answer is empty —
    // but the position is honoured, and a position past the end is not an error either.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=0")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cursor"], 0, "a viewer that read nothing is still at the start: {body}");
    assert_eq!(body["truncated"], false, "and it was not told it missed anything: {body}");
    let (status, _) = question_api(
        &app,
        goal_get(&format!("/api/vms/{vm}/console?session_id={session}&cursor=999999")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a cursor past the end of the stream is clamped, not refused");

    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/vms/{vm}/stop"), serde_json::json!({ "session_id": session, "timeout_ms": 400 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["state"], "stopped");

    // There is no install phase to correct any more: the route is gone (the app's own fallback
    // answers an unknown path), and nothing anywhere records a phase.
    let _ = question_api(
        &app,
        goal_post(
            &format!("/api/vms/{installing}/install"),
            serde_json::json!({ "session_id": session, "phase": "done" }),
        ),
    )
    .await;
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vms/{installing}?session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["vm"].get("install").is_none(), "the phase is not state any more: {body}");

    // The disk: recreated from the base image at a new size.
    let (status, body) = question_api(
        &app,
        goal_post(
            &format!("/api/vms/{vm}/disks"),
            serde_json::json!({ "session_id": session, "size_gb": 9, "base_image_id": "fixture-base" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"]["disk_gb"], 9);

    // Removing an item a machine names is refused, and the refusal names the machine.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vm-images?session_id={session}&kind=base")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["images"][0]["in_use_by"].as_array().unwrap().len(), 1, "{body}");
    let (status, body) = question_api(
        &app,
        vm_delete(&format!("/api/vm-images/fixture-base?session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("debian"), "{body}");
    let (status, body) = question_api(
        &app,
        vm_delete(&format!("/api/vm-images/fixture-base?force=true&session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The recipes, and one whole recipe.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-recipes?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let recipes = body["recipes"].as_array().cloned().unwrap_or_default();
    assert!(!recipes.is_empty(), "{body}");
    let id = recipes[0]["id"].as_str().unwrap().to_string();
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-recipes/{id}?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recipe"]["id"], serde_json::json!(id));

    // Deleting a machine takes its definition away (and, on request, its disk).
    let (status, body) = question_api(
        &app,
        vm_delete(&format!("/api/vms/{vm}?delete_disk=true&session_id={session}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = question_api(&app, goal_get(&format!("/api/vms/{vm}?session_id={session}"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(temp_db("vm-api"));
    let _ = std::fs::remove_dir_all(temp_db("vm-api-workspace"));
    let _ = std::fs::remove_dir_all(temp_db("vm-api-manager"));
}

/// A **one-request HTTP origin**: it answers with `status` and `body`, then closes.
///
/// The download door is the server's own fetch, so a test for it needs a real socket: a stubbed
/// client would prove the wiring and nothing about the bytes. `with_length` off leaves
/// `Content-Length` out, which is the origin that makes the progress bar indeterminate. The URL's
/// file name is the test's, because the address's own extension decides what the item's file is
/// called inside the library.
async fn serve_once(status: &'static str, body: Vec<u8>, with_length: bool, file_name: &str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let addr = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let mut buffer = [0u8; 4096];
        let _ = socket.read(&mut buffer).await;
        let head = if with_length {
            format!(
                "{status}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                body.len()
            )
        } else {
            format!("{status}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n")
        };
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&body).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{addr}/{file_name}")
}

/// The lines of an NDJSON answer, in order.
async fn ndjson(app: &Router, req: Request<Body>) -> (StatusCode, Vec<serde_json::Value>) {
    let response = app.clone().oneshot(req).await.expect("router responds");
    let status = response.status();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(60), axum::body::to_bytes(response.into_body(), usize::MAX))
        .await
        .expect("the stream ends instead of hanging")
        .expect("read body");
    let text = String::from_utf8(bytes.to_vec()).expect("utf-8");
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|err| panic!("'{line}' is not JSON: {err}")))
        .collect();
    (status, lines)
}

/// The scaffold the two download tests share: a workspace with the `vm` switch on, a session, and
/// the router over a stub QEMU. Returns `(hub, app, session, workspace_path)`.
fn download_fixture(tag: &str) -> (SessionHub, Router, String, String) {
    let hub = hub_with_db(tag);
    let workspace_path = temp_db(&format!("{tag}-workspace"));
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), vm: Some(true), ..WorkspaceSettings::default() }).expect("the switches turn on");
    let hub = hub.with_qemu(stub_qemu_manager(&format!("{tag}-manager")));
    let app = router(hub.clone());
    (hub, app, session, workspace_path.to_string_lossy().into_owned())
}

#[tokio::test]
async fn the_library_downloads_an_image_from_a_url_and_reports_progress() {
    // `specs/qemu-vms-specs.md` §1.5 / §2.4: the **download** door. The server fetches the bytes
    // and the operator watches a bar, so the answer is a stream of progress lines — and the test
    // reads it end to end against a real origin, then checks the library holds *those* bytes.
    let (hub, app, session, _workspace) = download_fixture("vm-download");
    // More than one progress step (1 MiB), so the stream carries several lines and not just two.
    let body: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|index| (index % 251) as u8).collect();
    let expected = harness_qemu::images::sha256_bytes(&body);
    let url = serve_once("HTTP/1.1 200 OK", body.clone(), true, "noble-server-cloudimg-amd64.img").await;

    let (status, lines) = ndjson(
        &app,
        goal_post(
            "/api/vm-images/download",
            serde_json::json!({ "session_id": session, "kind": "base", "name": "Noble cloud", "url": url, "arch": "x86_64" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lines:?}");
    assert!(lines.len() >= 3, "progress is more than the first and last line: {lines:?}");
    // The first line carries the origin's own length, so the bar is determinate from the start.
    assert_eq!(lines[0]["state"], "downloading");
    assert_eq!(lines[0]["received"], 0);
    assert_eq!(lines[0]["total"], serde_json::json!(body.len()));
    // …and the middle ones only move forward.
    let mut seen = 0u64;
    for line in &lines[1..lines.len() - 1] {
        assert_eq!(line["state"], "downloading");
        let received = line["received"].as_u64().expect("a count");
        assert!(received > seen, "progress moves forward: {lines:?}");
        seen = received;
    }
    // The verdict is the last line, in the same `status: ok` shape every other route answers with.
    let last = lines.last().expect("a verdict");
    assert_eq!(last["state"], "done");
    assert_eq!(last["status"], "ok", "{last}");
    assert_eq!(last["image"]["id"], "noble-cloud", "the id comes from the name");
    assert_eq!(last["image"]["kind"], "base");
    assert_eq!(last["image"]["size"], serde_json::json!(body.len()));
    assert_eq!(last["image"]["sha256"], serde_json::json!(expected), "the library holds the fetched bytes");
    assert_eq!(last["image"]["format"], "raw", "the format is detected from the bytes, not the URL");
    // The address's own extension names the file **inside** the item (`.img`), while the format is
    // what the bytes say (`raw`): the two facts are separate on purpose, and the operator finds the
    // file again under the name the address had.
    let item_dir = hub.qemu().library().root().join("noble-cloud");
    let stored: Vec<String> = std::fs::read_dir(&item_dir)
        .expect("the item's directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(stored.contains(&"media.img".to_string()), "the address's extension names the file: {stored:?}");
    assert!(stored.contains(&"image.yml".to_string()), "{stored:?}");

    // The library lists it, and the incoming directory kept nothing: the download is one file that
    // became one item, not a copy plus a leftover.
    let (status, listed) = question_api(&app, goal_get(&format!("/api/vm-images?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["images"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["images"][0]["id"], "noble-cloud");
    let leftovers: Vec<String> = std::fs::read_dir(hub.qemu().library().incoming_dir())
        .map(|entries| entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "the incoming directory is empty: {leftovers:?}");

    // An origin that sends no `Content-Length` leaves `total` null: the bar is indeterminate, and
    // the fetch still ends at end-of-body rather than waiting for a length that never comes.
    let url = serve_once("HTTP/1.1 200 OK", b"tiny fixture".to_vec(), false, "tiny.iso").await;
    let (status, lines) = ndjson(
        &app,
        goal_post(
            "/api/vm-images/download",
            serde_json::json!({ "session_id": session, "kind": "installer", "name": "No length", "url": url, "arch": "x86_64", "format": "iso" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lines:?}");
    assert_eq!(lines[0]["total"], serde_json::Value::Null, "an origin that sent no length: {lines:?}");
    assert_eq!(lines.last().unwrap()["state"], "done", "{lines:?}");

    let _ = std::fs::remove_dir_all(temp_db("vm-download"));
    let _ = std::fs::remove_dir_all(temp_db("vm-download-workspace"));
    let _ = std::fs::remove_dir_all(temp_db("vm-download-manager"));
}

#[tokio::test]
async fn a_download_that_cannot_start_is_refused_before_the_stream() {
    // The refusals a caller can fix are ordinary `400`s with a sentence — nothing is streamed, so
    // the dialog shows an error the way it shows every other bad request. A failure only the
    // network can produce has no status left to change, so it arrives as the stream's last line.
    let (hub, app, session, _workspace) = download_fixture("vm-download-refused");
    // Seed one item, so a duplicate id is a real collision.
    let fixture = temp_db("vm-download-refused-workspace").join("seed.qcow2");
    std::fs::write(&fixture, b"seed").unwrap();
    question_api(
        &app,
        goal_post(
            "/api/vm-images",
            serde_json::json!({ "session_id": session, "kind": "base", "name": "Alpine virt", "path": fixture.to_string_lossy(), "arch": "x86_64" }),
        ),
    )
    .await;

    // No url at all.
    let (status, body) = question_api(
        &app,
        goal_post("/api/vm-images/download", serde_json::json!({ "session_id": session, "kind": "installer", "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("url is required"), "{body}");

    // A scheme that is not http(s): `file://` would read the harness's own disk, which is not a door.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images/download",
            serde_json::json!({ "session_id": session, "kind": "installer", "name": "x", "url": "file:///etc/passwd" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("http"), "{body}");

    // A name whose id the library already holds: refused *before* a multi-gigabyte fetch. The URL
    // is deliberately one nothing is listening on, so a fetch that started would be the failure.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-images/download",
            serde_json::json!({
                "session_id": session,
                "kind": "base",
                "name": "Alpine virt",
                "url": "http://127.0.0.1:9/never.qcow2",
                "arch": "x86_64",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("already in the library"), "{body}");

    // An origin that answers 404: the bytes are already owed, so this is the stream's last line.
    let url = serve_once("HTTP/1.1 404 Not Found", b"no such image".to_vec(), true, "missing.iso").await;
    let (status, lines) = ndjson(
        &app,
        goal_post(
            "/api/vm-images/download",
            serde_json::json!({ "session_id": session, "kind": "installer", "name": "Missing", "url": url, "arch": "x86_64" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the status was sent before the fetch failed");
    assert_eq!(lines.last().unwrap()["state"], "error", "{lines:?}");
    assert_eq!(lines.last().unwrap()["status"], "error");
    assert!(
        lines.last().unwrap()["error"].as_str().unwrap_or_default().contains("404"),
        "the origin's own answer is in the sentence: {lines:?}"
    );
    // Nothing half-made was left behind: not in the library, and not in the incoming directory.
    let (_, listed) = question_api(&app, goal_get(&format!("/api/vm-images?session_id={session}"))).await;
    assert_eq!(listed["images"].as_array().unwrap().len(), 1, "only the seeded item: {listed}");
    let leftovers: Vec<String> = std::fs::read_dir(hub.qemu().library().incoming_dir())
        .map(|entries| entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "the failed download removed its partial file: {leftovers:?}");

    let _ = std::fs::remove_dir_all(temp_db("vm-download-refused"));
    let _ = std::fs::remove_dir_all(temp_db("vm-download-refused-workspace"));
    let _ = std::fs::remove_dir_all(temp_db("vm-download-refused-manager"));
}

#[tokio::test]
async fn the_recipe_api_is_the_operators_own_recipe_book() {
    // §7.1 with the operator in charge: the architectures a recipe may name come from the host's
    // own QEMU, and a recipe can be written, listed, edited and removed — all of it behind the
    // same workspace switch as the machines themselves.
    let hub = hub_with_db("recipe-api");
    let workspace_path = temp_db("recipe-api-workspace");
    std::fs::create_dir_all(&workspace_path).unwrap();
    let ws = hub.create_workspace("proj", &workspace_path.to_string_lossy()).unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap().id;
    route_session(&hub, &session);
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), ..WorkspaceSettings::default() }).expect("the desktop switch turns on");
    let hub = hub.with_qemu(stub_qemu_manager("recipe-api-manager"));
    let app = router(hub.clone());

    // The gate: the recipe book is as switched-off as the machines are.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-recipes?session_id={session}"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = question_api(&app, goal_get(&format!("/api/vm-architectures?session_id={session}"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "the picker is gated too");

    question_api(&app, goal_patch(&format!("/api/workspaces/{}", ws.id), serde_json::json!({ "vm": true }))).await;

    // The architectures: this stub host has `qemu-system-x86_64` and nothing else, so the picker
    // offers x86_64 and *names* what the others would need.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-architectures?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let architectures = body["architectures"].as_array().unwrap();
    let x86 = architectures.iter().find(|row| row["arch"] == "x86_64").expect("x86_64");
    assert_eq!(x86["present"], true, "{body}");
    assert_eq!(x86["machine"], "q35");
    assert_eq!(x86["binary"], "qemu-system-x86_64");
    let arm = architectures.iter().find(|row| row["arch"] == "aarch64").expect("aarch64");
    assert_eq!(arm["present"], false, "the stub host cannot run it: {body}");
    assert_eq!(arm["binary"], "qemu-system-aarch64", "and the row says what it would need");

    // The **machine types** one architecture offers (`-machine help`), which the recipe dialog's
    // picker reads: the stub's own list, sorted, with the header dropped.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vm-machine-types?session_id={session}&arch=amd64")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["arch"], "x86_64", "the alias is normalized: {body}");
    assert_eq!(
        body["machines"],
        serde_json::json!(["microvm", "pc", "q35"]),
        "{body}"
    );
    assert_eq!(body["error"], serde_json::Value::Null, "{body}");
    // An architecture this host has no binary for is not an error: the picker keeps its free input,
    // and the sentence says why the list is empty.
    let (status, body) = question_api(
        &app,
        goal_get(&format!("/api/vm-machine-types?session_id={session}&arch=aarch64")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["machines"], serde_json::json!([]), "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("aarch64"),
        "the sentence names the missing binary: {body}"
    );

    // The shipped book is there, with the fields a create form prefills from.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vm-recipes?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shipped = body["recipes"].as_array().unwrap();
    let bare = shipped.iter().find(|row| row["id"] == "bare-metal-bios").expect("the shipped set");
    assert_eq!(bare["memory_mb"], 1024);
    assert_eq!(bare["disk_gb"], 8);

    // Write one: no id, so it is derived from the name; the alias is normalized; the installer it
    // names is not in the library yet, which the listing *says* rather than refusing.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-recipes",
            serde_json::json!({
                "session_id": session,
                "recipe": {
                    "name": "My Alpine",
                    "arch": "amd64",
                    "machine": "q35",
                    "media": { "installer": "alpine-virt" },
                    "memory_mb": 1024,
                    "cpus": 2,
                    "disk_gb": 6,
                    "display": "vnc",
                    "summary": "mine"
                }
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recipe"]["id"], "my-alpine");
    assert_eq!(body["recipe"]["arch"], "x86_64");
    assert_eq!(body["recipe"]["display"], "vnc");
    assert_eq!(body["recipe"]["missing_media"], serde_json::json!(["alpine-virt"]));

    // The whole recipe through its own route, and the media note with it.
    let (status, body) =
        question_api(&app, goal_get(&format!("/api/vm-recipes/my-alpine?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recipe"]["media"]["installer"], "alpine-virt");
    assert_eq!(body["recipe"]["cpus"], 2);
    assert_eq!(body["missing_media"], serde_json::json!(["alpine-virt"]));

    // A name that is taken is refused (editing is what replaces one), and so is an architecture
    // this harness does not know.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-recipes",
            serde_json::json!({ "session_id": session, "recipe": { "name": "My Alpine", "arch": "x86_64" } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("already here"), "{body}");
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/vm-recipes",
            serde_json::json!({ "session_id": session, "recipe": { "name": "Sparc", "arch": "sparc64" } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("sparc64"), "{body}");

    // Edit: the id from the path wins, and the resources are what the operator set.
    let (status, body) = question_api(
        &app,
        goal_patch(
            "/api/vm-recipes/my-alpine",
            serde_json::json!({
                "session_id": session,
                "recipe": { "name": "My Alpine, bigger", "arch": "x86_64", "memory_mb": 2048, "disk_gb": 12 }
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recipe"]["id"], "my-alpine", "the file's name does not change");
    assert_eq!(body["recipe"]["name"], "My Alpine, bigger");
    assert_eq!(body["recipe"]["memory_mb"], 2048);
    let (_, body) = question_api(&app, goal_get(&format!("/api/vm-recipes/my-alpine?session_id={session}"))).await;
    assert_eq!(body["recipe"]["disk_gb"], 12);

    // Remove it; a second removal is a 404 rather than a shrug.
    let (status, body) = question_api(&app, goal_delete(&format!("/api/vm-recipes/my-alpine?session_id={session}"), &session)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recipe"], "my-alpine");
    let (status, _) = question_api(&app, goal_get(&format!("/api/vm-recipes/my-alpine?session_id={session}"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = question_api(&app, goal_delete(&format!("/api/vm-recipes/my-alpine?session_id={session}"), &session)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(temp_db("recipe-api"));
    let _ = std::fs::remove_dir_all(temp_db("recipe-api-workspace"));
    let _ = std::fs::remove_dir_all(temp_db("recipe-api-manager"));
}
