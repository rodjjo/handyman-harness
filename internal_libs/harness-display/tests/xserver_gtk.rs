//! The S2 acceptance bar at the pixel level: **a GTK application draws its interface into the frame
//! we own**.
//!
//! `gnome-calculator` is the application the project's live acceptance test uses, and it is a hard
//! one on purpose: GTK3 draws through cairo, and cairo's X11 backend does not draw a widget directly
//! onto the window — it renders into a **pixmap**, `PutImage`s it, and `CopyArea`s the result onto
//! the window. A server with no pixmaps answers every request and leaves the screen black, which is
//! exactly what happened before the drawable work: 611 `PutImage` and 115 `CopyArea` calls and
//! **zero** lit pixels. This test fails if that comes back.
//!
//! It skips (rather than fails) where the calculator or its toolkit is not installed, so a bare
//! machine still runs the workspace suite.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{client_available, free_display, socket_for};

/// The screen the test drives: big enough for the calculator's default window.
const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

#[test]
fn a_gtk_application_draws_into_our_frame() {
    if !client_available("gnome-calculator") {
        eprintln!("skipping: gnome-calculator is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, WIDTH, HEIGHT).expect("our X server starts");

    // The calculator is a long-lived client; the frame is read while it runs.
    let mut child = Command::new("gnome-calculator")
        .env("DISPLAY", format!(":{display}"))
        // Nothing here needs a session bus, and a missing one only produces noise.
        .env("GSETTINGS_BACKEND", "memory")
        .env("DCONF_PROFILE", "/dev/null")
        .spawn()
        .expect("gnome-calculator starts");

    // A reader has to be held for the whole wait: the publisher only snapshots while somebody is
    // subscribed, so a reader created per poll would see the blank starting frame forever.
    let source = server.source();
    let (lit, total, distinct, bbox) = wait_for_interface(&source);
    let _ = child.kill();
    let _ = child.wait();
    server.stop();

    // A calculator is a few hundred thousand lit pixels of *content*: several flat surfaces, text
    // in two font sizes, and the coloured keys. Anything close to "black" means nothing was drawn.
    assert!(
        lit * 100 / total >= 5,
        "a GTK interface covers a real part of the screen: {lit}/{total} lit pixels"
    );
    assert!(distinct > 16, "an interface is more than a flat fill: {distinct} distinct colours");
    let (x0, y0, x1, y1) = bbox.expect("something was drawn");
    assert!(x1 - x0 > 100 && y1 - y0 > 100, "the drawn area is a window, not a line: {x0},{y0}..{x1},{y1}");

    // The exact pixels, for a person to look at (AGENTS.md: the artifact is the evidence).
    let frame = source.latest();
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../temp/harness-display-gtk/calculator.ppm");
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    write_ppm(&out, &frame);
    eprintln!("wrote {} ({lit} lit pixels, {distinct} colours)", out.display());
}

/// Wait until the frame looks like an interface, returning its statistics.
///
/// GTK needs a moment: the connection, the settings, the first paint. The wait is generous because a
/// cold calculator on a busy machine is slow, and a *failure* here is meant to mean "the server
/// cannot draw", not "the machine was busy".
fn wait_for_interface(source: &harness_display::Source) -> (u64, u64, usize, Option<(u16, u16, u16, u16)>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let frame = source.latest();
        let mut lit = 0u64;
        let mut counts = std::collections::HashSet::new();
        let mut bbox: Option<(u16, u16, u16, u16)> = None;
        for y in 0..frame.height {
            for x in 0..frame.width {
                let pixel = frame.pixel(x, y);
                if pixel != 0 {
                    lit += 1;
                    bbox = Some(match bbox {
                        None => (x, y, x, y),
                        Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    });
                }
                counts.insert(pixel);
            }
        }
        let stats = (lit, u64::from(frame.width) * u64::from(frame.height), counts.len(), bbox);
        // Enough evidence for the assertions that follow; stop waiting as soon as we have it.
        if lit * 100 / stats.1 >= 5 && counts.len() > 16 {
            return stats;
        }
        if Instant::now() > deadline {
            return stats;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The frame as a binary PPM (P6) — what `import`/ImageMagick read for a look.
fn write_ppm(path: &std::path::Path, frame: &harness_display::Frame) {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path).expect("the artifact is writable");
    write!(file, "P6\n{} {}\n255\n", frame.width, frame.height).expect("header");
    let mut rgb = Vec::with_capacity(usize::from(frame.width) * usize::from(frame.height) * 3);
    for y in 0..frame.height {
        for x in 0..frame.width {
            let pixel = frame.pixel(x, y);
            rgb.push((pixel >> 16) as u8);
            rgb.push((pixel >> 8) as u8);
            rgb.push(pixel as u8);
        }
    }
    file.write_all(&rgb).expect("pixels");
}
