//! The second S1b milestone: **what a client draws is in the frame we own**.
//!
//! `xsetroot -solid` is the smallest real drawing client there is: it changes the root window's
//! background pixel and clears the window, which is exactly `change_subwindow_attributes` +
//! `clear_area`. The test then reads the pixel through two independent paths — the live screen the
//! backend draws into (`XServer::pixel`, no publisher involved) and the published [`Source`] a viewer
//! or a screen tool consumes — so a frame that never reaches a reader fails here even if the pixels
//! are right.
//!
//! No `Xvfb`, no `x11vnc`, no external display process: the server runs on a thread of this test.

use std::process::Command;

use harness_display::xserver::XServer;

mod support;
use support::{client_available, free_display, socket_for, wait_for};

/// The canonical red (`0x00RRGGBB`, R at shift 16) the frame must contain.
const RED: u32 = 0x00ff_0000;

#[test]
fn a_client_solid_fill_lands_in_our_own_frame() {
    if !client_available("xsetroot") {
        eprintln!("skipping: xsetroot is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 320, 200).expect("our X server starts");

    // The screen starts black: nothing has drawn into it yet.
    assert_eq!(server.pixel(10, 10), 0, "a fresh screen is blank");

    // `xsetroot` connects, sets the root background and clears the window.
    let status = Command::new("xsetroot")
        .arg("-display")
        .arg(format!(":{display}"))
        .arg("-solid")
        .arg("#ff0000")
        .status()
        .expect("xsetroot runs");
    assert!(status.success(), "xsetroot failed: {status}");

    // Path one: the live screen the backend draws into.
    let painted = wait_for("the root window to turn red", || {
        let pixel = server.pixel(10, 10);
        (pixel == RED).then_some(pixel)
    });
    assert_eq!(painted, RED);
    // The whole root, not just the pixel we happened to look at.
    assert_eq!(server.pixel(319, 199), RED, "the clear covers the whole root");

    server.stop();
    assert!(!socket.exists(), "stopping the server removes its socket");
}

#[test]
fn a_viewer_sees_the_drawing_through_the_published_source() {
    if !client_available("xsetroot") {
        eprintln!("skipping: xsetroot is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 320, 200).expect("our X server starts");

    // A viewer subscribes before anything is drawn: this is what "someone is watching" means, and
    // the publisher must not need a second poke to notice the damage.
    let source = server.source();
    let before = source.latest();
    assert_eq!(before.pixel(10, 10), 0);
    assert_eq!(before.seq, 0);

    let status = Command::new("xsetroot")
        .arg("-display")
        .arg(format!(":{display}"))
        .arg("-solid")
        .arg("#ff0000")
        .status()
        .expect("xsetroot runs");
    assert!(status.success(), "xsetroot failed: {status}");

    // Path two: the snapshots a viewer or a screen tool reads. The published frame must carry new
    // pixels *and* the damage that says where they are, without the test ever touching the screen.
    let frame = wait_for("a published frame with the new pixels", || {
        let frame = source.latest();
        (frame.seq > before.seq && frame.pixel(10, 10) == RED).then_some(frame)
    });
    assert_eq!(frame.width, 320);
    assert_eq!(frame.height, 200);
    assert_eq!(frame.pixel(319, 199), RED);
    assert!(!frame.damage.is_empty(), "a published change carries its damage");
    assert!(
        frame.damage.iter().any(|rect| rect.width == 320 && rect.height == 200),
        "the clear damaged the whole screen: {:?}",
        frame.damage
    );

    server.stop();
}

#[test]
fn a_host_side_socket_client_reaches_a_deeply_placed_screen() {
    // A session's runtime path is deep (a real one sits under the database directory), and
    // `bind(2)` refuses a path of 108 bytes or more — so the socket is bound through a short
    // symlink while the file stays where a sandboxed client looks for `:0`. This proves the
    // socket answers on both views: the real file the session's `/tmp` maps to, and the short
    // path a host-side socket client (a probe, an operator's diagnostic) can address.
    //
    // libX11 cannot be pointed at an arbitrary socket path (`DISPLAY` only ever names
    // `/tmp/.X11-unix`), so the host-side check speaks the first 12 bytes of the protocol itself.
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-display-socket")
        .join("by-path");
    let _ = std::fs::remove_dir_all(&dir);
    let socket = dir.join("tmp").join(".X11-unix").join("X0");
    let mut server = XServer::start_at(&socket, 0, 160, 120).expect("our X server starts");
    assert!(socket.exists(), "the socket file is where a sandboxed client looks for it");
    assert_ne!(server.client_socket(), socket, "the host-side path is the short one");
    assert!(server.client_socket().as_os_str().len() < 108);

    // The X11 connection setup request: byte order, protocol 11.0, no authorization.
    let setup = [b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let reply = connect_and_ask(server.client_socket(), &setup);
    assert_eq!(reply, 1, "the server answers Success on the short path");

    server.stop();
    assert!(!socket.exists(), "stopping removes the real socket file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Connect to `path` and send `request`, returning the first byte of the reply.
fn connect_and_ask(path: &std::path::Path, request: &[u8]) -> u8 {
    use std::io::{Read as _, Write as _};
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(mut stream) => {
                stream.write_all(request).expect("send the setup request");
                let mut first = [0u8; 1];
                stream.read_exact(&mut first).expect("the reply's first byte");
                return first[0];
            }
            Err(err) if std::time::Instant::now() < deadline => {
                let _ = err;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => panic!("cannot connect to {}: {err}", path.display()),
        }
    }
}
