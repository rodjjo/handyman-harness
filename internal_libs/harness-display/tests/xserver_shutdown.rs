//! Stopping the server disconnects its clients.
//!
//! `XServer::stop` is the one path behind every way a screen ends: the operator deleting a session,
//! a workspace turning its desktop off, the harness shutting down, and — since the Stop button stops
//! a session's screen too — the operator stopping a session that has an app on it.
//!
//! It used to stop the core loop and take the runtime directory, but leave every **established**
//! client's socket open: the reader thread that owns a clone of that socket stayed parked in `read()`
//! for the life of the harness process, so the client never saw `EOF` and went on running against a
//! server that no longer existed. Found live: an operator asked a session for `gnome-calculator`
//! (a background job, exactly as a GUI app must be started), stopped the session, and the desktop
//! stopped while the application — and the job that started it — went on, forever.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{client_available, free_display, socket_for};

#[test]
fn stopping_the_server_disconnects_a_connected_client() {
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 320, 240).expect("our X server starts");

    let mut child = Command::new("xev")
        .env("DISPLAY", format!(":{display}"))
        .stdout(Stdio::piped())
        .spawn()
        .expect("xev starts");

    // Wait until it is *connected*: xev prints the windows it created, which it only has after a
    // completed handshake. A connection still in setup is the easy case (the setup registry already
    // covered it); this test is about a client the server has accepted.
    let banner = read_until(&mut child, "Outer window is", Duration::from_secs(10));
    assert!(
        banner.contains("Outer window is"),
        "xev never connected to :{display}: {banner:?}",
    );

    server.stop();

    // The client must see its display go. `xev` exits when its X connection is closed, so a client
    // that is still running after the server stopped is a client the server never let go of.
    let exited = wait_for_exit(&mut child, Duration::from_secs(10));
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the client was still running after its server stopped");
    }
}

/// Read the child's stdout until `needle` appears (or the deadline runs out), returning what was
/// read. One byte at a time: the point is to stop at the first sign of a completed handshake, and
/// the reader has to be the same pipe a blocked client would stop filling.
fn read_until(child: &mut Child, needle: &str, within: Duration) -> String {
    let mut out = child.stdout.take().expect("xev stdout");
    let mut text = String::new();
    let mut byte = [0u8; 1];
    let deadline = Instant::now() + within;
    while Instant::now() < deadline && !text.contains(needle) {
        match out.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => text.push(byte[0] as char),
        }
    }
    text
}

/// Whether the child left within `within`.
fn wait_for_exit(child: &mut Child, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => return true,
            None if Instant::now() >= deadline => return false,
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}
