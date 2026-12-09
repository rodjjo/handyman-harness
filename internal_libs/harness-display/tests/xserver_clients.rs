//! Clients that draw with the core primitives: lines, polygons and arcs.
//!
//! No toolkit and no fonts — `xlogo` fills a polygon and strokes its outline, `xeyes` strokes two
//! thick ellipses and fills their pupils — which makes them the honest test of the rasterizer rather
//! than of anything above it. Before it, these requests were answered and dropped: the window
//! appeared and stayed empty.
//!
//! Both are the classic "is the server drawing?" clients, and both are skipped, not failed, when
//! they are not installed.

use std::process::Command;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{client_available, free_display, socket_for};

/// How much of the screen has to be inked before the test believes the client drew.
const LIT_PERCENT: u64 = 5;

#[test]
fn a_client_that_draws_with_lines_polygons_and_arcs_appears_in_the_frame() {
    for client in ["xlogo", "xeyes"] {
        if !client_available(client) {
            eprintln!("skipping {client}: not installed");
            continue;
        }
        let display = free_display();
        let socket = socket_for(display);
        let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
        // A reader has to be held for the whole wait: the publisher only snapshots while somebody is
        // subscribed.
        let source = server.source();

        let mut child = Command::new(client)
            .arg("-geometry")
            .arg("200x150+10+10")
            .env("DISPLAY", format!(":{display}"))
            .spawn()
            .expect("the client starts");

        let stats = wait_for_drawing(&source);
        let _ = child.kill();
        let _ = child.wait();
        server.stop();

        let (lit, total, colours) = stats;
        assert!(
            lit * 100 / total >= LIT_PERCENT,
            "{client} inked {lit}/{total} pixels of the screen"
        );
        assert!(colours >= 2, "{client} drew in {colours} colours, so it drew something");
    }
}

/// Wait until the frame has ink in it, returning `(lit, total, distinct colours)`.
fn wait_for_drawing(source: &harness_display::Source) -> (u64, u64, usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let frame = source.latest();
        let mut lit = 0u64;
        let mut colours = std::collections::HashSet::new();
        for y in 0..frame.height {
            for x in 0..frame.width {
                let pixel = frame.pixel(x, y);
                if pixel != 0 {
                    lit += 1;
                }
                colours.insert(pixel);
            }
        }
        let stats = (lit, u64::from(frame.width) * u64::from(frame.height), colours.len());
        if lit * 100 / stats.1 >= LIT_PERCENT || Instant::now() > deadline {
            return stats;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
