//! The session's own screen: backends, resolution and lifetime.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[tokio::test]
async fn the_desktop_endpoint_reports_one_sessions_screen_and_its_lifetime() {
    // The whole lifetime over the operator's own API: nothing is running, `POST` starts it, `GET`
    // reports the size and the socket the session's commands will use, and the second `POST` is
    // idempotent. 400 without a session id, 404 for a session that does not exist.
    let (hub, session) = hub_with_a_session("desktop-endpoint");
    let app = router(hub.clone());

    let (status, body) = question_api(&app, goal_get(&format!("/api/desktop?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["running"], false, "nothing starts until it is asked for");
    assert_eq!(body["display"], ":0");
    assert_eq!(body["geometry"], "1280x800", "a workspace that names none gets the default");
    assert!(
        body["socket"].as_str().unwrap_or_default().ends_with("tmp/.X11-unix/X0"),
        "the socket is named where the session's commands find it: {body}",
    );
    assert_eq!(body["isolated"], true);

    let (status, body) = question_api(
        &app,
        goal_post("/api/desktop", serde_json::json!({ "session_id": session })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["running"], true, "the screen is up: {body}");
    assert!(hub.displays().running(&session));

    // Idempotent: starting what is already up answers with the same status.
    let (status, body) = question_api(
        &app,
        goal_post("/api/desktop", serde_json::json!({ "session_id": session })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["running"], true);

    let (status, _) = question_api(&app, goal_get("/api/desktop")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "every session has its own screen, so an id is required");
    let (status, _) = question_api(&app, goal_get("/api/desktop?session_id=nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    hub.stop_desktop(&session);
}

#[tokio::test]
async fn deleting_a_session_stops_its_screen_and_takes_its_tmp_with_it() {
    // A deleted session must not leave a screen, a framebuffer or a runtime directory behind: the
    // session is gone, so nothing can ever look at it again.
    let (hub, session) = hub_with_a_session("desktop-delete-stops");
    hub.start_desktop(&session).expect("the screen starts");
    let runtime = hub.displays().runtime_dir(&session);
    assert!(runtime.join("tmp").is_dir(), "the session's /tmp exists while its screen does: {}", runtime.display());

    hub.remove(&session);

    assert!(!hub.displays().running(&session), "the screen stopped with the session");
    assert!(!runtime.exists(), "and the runtime tree went with it: {}", runtime.display());
    let _ = std::fs::remove_dir_all(temp_db("desktop-delete-stops"));
}

#[tokio::test]
async fn a_workspaces_resolution_is_set_from_the_api_and_validated() {
    // The workspace settings dialog's resolution combobox, over the API it posts to. A value that
    // cannot be a screen is refused with a sentence and changes nothing.
    let (hub, session) = hub_with_a_session("desktop-resolution-api");
    let ws_id = hub.snapshot(&session).expect("session").workspace;
    let app = router(hub.clone());

    // A new workspace names none, and the status of its session says what that means.
    let (status, body) = question_api(&app, goal_get(&format!("/api/desktop?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["geometry"], "1280x800");

    // The dialog's own gesture: `PATCH` with the geometry it picked, and the reply carries it.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "geometry": "1920x1080" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop_geometry"], "1920x1080");
    assert_eq!(hub.get_workspace(&ws_id).unwrap().desktop_geometry.as_deref(), Some("1920x1080"));

    // A screen that is not up yet reports the size it *would* start at.
    let (_, body) = question_api(&app, goal_get(&format!("/api/desktop?session_id={session}"))).await;
    assert_eq!(body["geometry"], "1920x1080", "the workspace's resolution, not the deployment default");

    // Nonsense is refused with the operator's sentence, and the stored value is untouched.
    for bad in ["huge", "0x0", "1x1", "99999x99999", ""] {
        let (status, body) = question_api(
            &app,
            goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "geometry": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the error is in-band, as the dialog expects: {body}");
        assert_eq!(body["status"], "error", "{bad}: {body}");
        assert!(
            body["error"].as_str().unwrap_or_default().contains("screen"),
            "{bad} is refused with a reason: {body}",
        );
        assert_eq!(
            hub.get_workspace(&ws_id).unwrap().desktop_geometry.as_deref(),
            Some("1920x1080"),
            "{bad} changed nothing",
        );
    }

    let (_, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "geometry": "1280x800x24" })),
    )
    .await;
    assert_eq!(body["desktop_geometry"], "1280x800", "the depth is accepted and dropped, as the env knob does");
    let _ = std::fs::remove_dir_all(temp_db("desktop-resolution-api"));
}

#[tokio::test]
async fn a_screen_starts_at_its_workspaces_resolution_and_a_change_stops_it() {
    // The size is the workspace's, and it is fixed when the screen is created: a screen's
    // framebuffer is allocated at start, so changing the setting stops the screens that are up
    // (they start again on demand, at the new size) rather than pretending to resize a running
    // one. Both halves of that are asserted here.
    let (hub, session) = hub_with_a_session("desktop-resolution-start");
    let ws_id = hub.snapshot(&session).expect("session").workspace;
    hub.configure_workspace(&ws_id, WorkspaceSettings { geometry: Some("1920x1080".to_string()), ..WorkspaceSettings::default() }).expect("the resolution is set");

    hub.start_desktop(&session).expect("the screen starts");
    assert_eq!(hub.displays().size(&session), Some((1920, 1080)), "the screen is the workspace's size");
    assert_eq!(hub.desktop_status(&session).geometry, "1920x1080");
    let runtime = hub.displays().runtime_dir(&session);

    // Changing it stops what is up…
    hub.configure_workspace(&ws_id, WorkspaceSettings { geometry: Some("1280x800".to_string()), ..WorkspaceSettings::default() }).expect("the resolution changes");
    assert!(!hub.displays().running(&session), "the screen that was up is stopped");
    assert!(!runtime.exists(), "and its runtime tree with it: {}", runtime.display());

    // …and the next start is the new size.
    hub.start_desktop(&session).expect("the screen starts again");
    assert_eq!(hub.displays().size(&session), Some((1280, 800)));
    assert_eq!(hub.desktop_status(&session).geometry, "1280x800");
    hub.stop_desktop(&session);
    let _ = std::fs::remove_dir_all(temp_db("desktop-resolution-start"));
}

/// A workspace whose desktop is on, for a test that builds its session by hand.
fn workspace_with_the_desktop(hub: &SessionHub, name: &str, path: &str) -> harness_database::Workspace {
    let ws = hub.create_workspace(name, path).unwrap();
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), ..WorkspaceSettings::default() }).expect("the desktop switch turns on");
    ws
}

#[tokio::test]
async fn the_in_process_backend_serves_rfb_with_no_socket_and_no_process() {
    // The S0 acceptance test: `/ws/vnc` speaks RFB itself, from a framebuffer this process
    // owns — no unix socket, no external process anywhere in the path. What the
    // browser gets is the same handshake noVNC performs, followed by a real encoded frame.
    let hub = hub_with_db("desktop-in-process");
    let ws = workspace_with_the_desktop(&hub, "proj", "/proj");
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);

    // The status is available, not started, and says which backend answered.
    let status = hub.desktop_status(&session.id);
    assert!(status.available, "the in-process backend is always available");
    assert!(!status.running, "nothing starts until it is asked for");
    assert_eq!(status.geometry, "1280x800", "a workspace that names no resolution gets the default");
    assert!(
        status.socket.ends_with("tmp/.X11-unix/X0"),
        "the X socket is named where the session's commands find it: {}",
        status.socket
    );

    // `POST /api/desktop` starts it (no blocking spawn, no binaries to wait for).
    let app = router(hub.clone());
    let (code, body) = question_api(
        &app,
        goal_post("/api/desktop", serde_json::json!({ "session_id": session.id })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["running"], true, "{body}");
    assert_eq!(body["geometry"], "1280x800", "{body}");
    assert!(hub.displays().running(&session.id), "the screen is up in this process");

    // What came up is a real X server on the session's own runtime directory: its socket, and
    // the cookie file we wrote (no `xauth` binary anywhere in this path).
    let x_socket = hub.displays().x_socket_path(&session.id);
    assert!(x_socket.exists(), "the X socket exists at {}", x_socket.display());
    let xauthority = hub.displays().xauthority_path(&session.id);
    let cookie = std::fs::read(&xauthority).expect("the authority file is readable");
    assert!(!cookie.is_empty());
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&xauthority).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the cookie is owner-only: {mode:o}");
    }
    // Two Xau records (FamilyLocal + FamilyWild), each ~65 bytes: enough to say the file is the
    // real thing. `harness-display`'s own test decodes it with the core's parser.
    assert!(cookie.len() > 64, "the authority file looks like records: {} bytes", cookie.len());

    // A real WebSocket client, handshaking exactly as noVNC does.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let served_hub = hub.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(served_hub)).await;
    });

    use futures::{SinkExt as _, StreamExt as _};
    let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/vnc?session_id={}", session.id))
        .await
        .expect("upgrade");
    let banner = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(banner.into_data().as_ref(), b"RFB 003.008\n", "the server speaks RFB first");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(b"RFB 003.008\n".to_vec().into()))
        .await
        .expect("send the version");
    let security = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(security.into_data().as_ref(), &[1, 1], "one security type: None");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(vec![1].into()))
        .await
        .expect("choose None");
    let result = client.next().await.expect("a frame").expect("a frame");
    assert_eq!(result.into_data().as_ref(), &[0, 0, 0, 0], "SecurityResult");
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(vec![1].into()))
        .await
        .expect("ClientInit");
    let init = client.next().await.expect("a frame").expect("a frame");
    let init = init.into_data();
    assert_eq!(
        u16::from_be_bytes([init[0], init[1]]),
        display_backend::DISPLAY_WIDTH
    );
    assert_eq!(
        u16::from_be_bytes([init[2], init[3]]),
        display_backend::DISPLAY_HEIGHT
    );

    // Ask for one tile's worth of pixels, in noVNC's own format, with ZRLE preferred.
    let mut format = vec![0u8, 0, 0, 0];
    harness_display::PixelFormat {
        bits_per_pixel: 32,
        depth: 24,
        big_endian: false,
        true_colour: true,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 0,
        green_shift: 8,
        blue_shift: 16,
    }
    .write(&mut format);
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(format.into()))
        .await
        .expect("SetPixelFormat");
    let mut encodings = vec![2u8, 0, 0, 2];
    encodings.extend_from_slice(&16i32.to_be_bytes());
    encodings.extend_from_slice(&0i32.to_be_bytes());
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(encodings.into()))
        .await
        .expect("SetEncodings");
    let request = vec![3u8, 0, 0, 0, 0, 0, 0, 64, 0, 64];
    client
        .send(tokio_tungstenite::tungstenite::Message::Binary(request.into()))
        .await
        .expect("FramebufferUpdateRequest");

    // Frames may be split across WebSocket messages, so accumulate until the update parses.
    let mut received = Vec::new();
    let update = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let message = client.next().await.expect("a frame").expect("a frame");
            received.extend_from_slice(&message.into_data());
            if received.len() < 16 {
                continue;
            }
            assert_eq!(received[0], 0, "FramebufferUpdate");
            let rects = u16::from_be_bytes([received[2], received[3]]);
            assert_eq!(rects, 1);
            assert_eq!(&received[4..8], &[0, 0, 0, 0], "x, y");
            assert_eq!(&received[8..12], &[0, 64, 0, 64], "64x64");
            assert_eq!(&received[12..16], &16i32.to_be_bytes(), "ZRLE");
            let length = u32::from_be_bytes([received[16], received[17], received[18], received[19]]) as usize;
            if received.len() >= 20 + length {
                return received.len();
            }
        }
    })
    .await
    .expect("the update arrives");
    assert!(update > 20, "the update carries an encoded frame: {update} bytes");

    // Deleting the session stops its screen: the frame and the publisher go with it (§7.7).
    hub.delete_session(&session.id).expect("delete the session");
    assert!(!hub.displays().running(&session.id), "the screen dies with the session");
    assert!(!x_socket.exists(), "and its socket goes with it: {}", x_socket.display());
}

#[tokio::test]
async fn a_workspace_with_the_desktop_disabled_starts_no_screen() {
    // The switch's whole point: no session of a disabled workspace starts the in-process server,
    // on either backend, and the operator reads one sentence wherever they meet the refusal.
    let hub = hub_with_db("desktop-disabled");
    let ws = hub.create_workspace("plain", "/proj").unwrap(); // off by default
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);

    let status = hub.desktop_status(&session.id);
    assert!(!status.available, "a disabled workspace offers no desktop: {status:?}");
    let reason = status.reason.clone().unwrap_or_default();
    assert!(reason.contains("disabled for workspace 'plain'"), "{reason}");
    assert!(!status.running);

    let err = hub.start_desktop(&session.id).expect_err("no screen for a disabled workspace");
    assert_eq!(err, reason, "the refusal and the status say the same thing");
    assert!(!hub.displays().running(&session.id), "and nothing was started");
    assert!(!hub.displays().x_socket_path(&session.id).exists(), "not even a socket");

    // Turning it on lets the *same* session start one — nothing else about the workspace changed.
    let configured = hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(true), ..WorkspaceSettings::default() }).unwrap();
    assert!(configured.desktop);
    assert!(hub.desktop_status(&session.id).available);
    hub.start_desktop(&session.id).expect("the desktop starts once it is enabled");
    assert!(hub.displays().running(&session.id));

    // …and turning it off again stops what is up, taking the runtime directory with it.
    hub.configure_workspace(&ws.id, WorkspaceSettings { desktop: Some(false), ..WorkspaceSettings::default() }).unwrap();
    assert!(!hub.displays().running(&session.id), "disabling the desktop stops the screen");
    assert!(!hub.displays().runtime_dir(&session.id).exists());
    assert!(hub.start_desktop(&session.id).is_err(), "and it cannot be started again");
    let _ = std::fs::remove_dir_all(temp_db("desktop-disabled"));
}

#[tokio::test]
async fn stopping_a_sessions_screen_takes_its_runtime_directory_with_it() {
    // The session's `/tmp` used to stay behind when its screen stopped, so one directory per
    // session that ever opened a screen stayed — with a dead socket in it. An operator asked why
    // the tree kept growing.
    let hub = hub_with_db("desktop-stop-clears");
    let ws = workspace_with_the_desktop(&hub, "proj", "/proj");
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);

    hub.start_desktop(&session.id).expect("the screen starts");
    let runtime = hub.displays().runtime_dir(&session.id);
    assert!(runtime.join("tmp").is_dir(), "the session's /tmp exists while its screen does: {}", runtime.display());
    assert!(hub.displays().x_socket_path(&session.id).exists(), "and so does the socket");

    hub.stop_desktop(&session.id);
    assert!(!runtime.exists(), "both go with the screen: {}", runtime.display());
    let _ = std::fs::remove_dir_all(temp_db("desktop-stop-clears"));
}

#[tokio::test]
async fn stopping_a_session_stops_its_screen() {
    // The operator's Stop button means the session stops working, and the screen is part of that
    // work: it held an X server, a framebuffer and the session's private `/tmp`, and it lived as
    // long as the *session* did rather than as long as its work did. Found live — a session was
    // asked for `gnome-calculator` (a background job, so it stays up to be watched), the operator
    // stopped the session, and `GET /api/desktop` went on reporting `running: true`, socket and
    // all, while the session sat idle. A second stop must stay harmless (there is no screen).
    let hub = hub_with_db("desktop-stop-on-stop");
    let ws = workspace_with_the_desktop(&hub, "proj", "/proj");
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);
    let app = router(hub.clone());

    hub.start_desktop(&session.id).expect("the screen starts");
    assert!(hub.displays().running(&session.id), "the screen is up before the stop");
    let runtime = hub.displays().runtime_dir(&session.id);
    assert!(hub.displays().x_socket_path(&session.id).exists(), "and its socket is there");

    let (status, body) = goal_api(&app, goal_post("/api/stop", serde_json::json!({ "session_id": session.id }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!hub.displays().running(&session.id), "the screen stops with the session");
    assert!(!runtime.exists(), "and its runtime directory goes with it: {}", runtime.display());

    let (status, _) = goal_api(&app, goal_post("/api/stop", serde_json::json!({ "session_id": session.id }))).await;
    assert_eq!(status, StatusCode::OK, "stopping an idle session with no screen is harmless");
    let _ = std::fs::remove_dir_all(temp_db("desktop-stop-on-stop"));
}

#[test]
fn the_boot_sweep_clears_stale_runtime_directories_and_keeps_a_live_one() {
    // Start-up clears what a previous run left behind — a crash, a `SIGKILL`, a screen that
    // outlived its session — and leaves a directory whose owner is still alive alone, because a
    // second harness can share a database directory in principle.
    let dir = temp_db("runtime-sweep");
    let _ = std::fs::remove_dir_all(&dir);
    let root = dir.join("runtime");
    let ours = std::process::id();
    for (name, owner) in [("stale", None), ("dead", Some(u32::MAX)), ("live", Some(ours))] {
        let session = root.join(name);
        std::fs::create_dir_all(session.join("tmp").join(".X11-unix")).unwrap();
        if let Some(pid) = owner {
            std::fs::write(session.join("owner"), format!("{pid}\n")).unwrap();
        }
    }

    let removed = display_backend::sweep_runtime_dirs(&root);
    assert_eq!(removed, 2, "the unowned and the dead-owned directory are cleared");
    assert!(!root.join("stale").exists());
    assert!(!root.join("dead").exists());
    assert!(root.join("live").exists(), "a live owner keeps its directory");
    assert!(!display_backend::sweep_runtime_dirs(&dir.join("no-such-tree")).to_string().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
