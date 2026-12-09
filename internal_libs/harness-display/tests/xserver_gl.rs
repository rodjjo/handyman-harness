//! Software GL: a GLX and an EGL/GLES2 client render and **present into the frame we own**.
//!
//! This is the S4/S5 bar in miniature, and it turns out to need less than the plan assumed: Mesa's
//! software rasterizer (llvmpipe) draws for real, and the *presentation* of a `drisw` context is a
//! core-protocol `PutImage` of the client's buffer into its window — which our backend already
//! implements. No DRI3, no `Present`, no `/dev/dri`, no GPU.
//!
//! The clients are C programs (`tests/gl/*.c`) because that is how the real GL libraries are reached:
//! `glXCreateContext`/`eglCreateContext` are the entry points a toolkit uses. The test compiles them
//! with the system `cc` (skipping when the toolchain or the GL headers are absent) and then checks the
//! *pixels*: the exact colour the client cleared to, in the window's rectangle.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{free_display, init_log, socket_for};

/// What both probes clear to: `glClearColor(0.13, 0.53, 1.0, 1.0)`.
const CLEAR_COLOUR: u32 = 0x0021_87ff;
/// The window every probe creates, at the same place (root coordinates).
const WINDOW_X: u16 = 10;
const WINDOW_Y: u16 = 10;
const WINDOW_WIDTH: u16 = 200;
const WINDOW_HEIGHT: u16 = 150;

#[test]
fn a_software_glx_client_presents_into_our_frame() {
    run_gl_probe("glx_client", &["-lGL"]);
}

#[test]
fn a_software_egl_gles_client_presents_into_our_frame() {
    run_gl_probe("egl_client", &["-lEGL", "-lGLESv2"]);
}

/// Compile `tests/gl/<name>.c`, run it against a fresh server, and check the pixels it presented.
fn run_gl_probe(name: &str, libraries: &[&str]) {
    if !command_exists("cc") {
        eprintln!("skipping {name}: no C compiler");
        return;
    }
    let Some(program) = compile_probe(name, libraries) else { return };
    init_log();

    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
    let source = server.source();

    let client = Command::new(&program)
        .arg(WINDOW_WIDTH.to_string())
        .arg(WINDOW_HEIGHT.to_string())
        // Hold the window long enough for the frame to be published and read.
        .arg("8000")
        .env("DISPLAY", format!(":{display}"))
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn();

    let Ok(mut client) = client else {
        eprintln!("skipping {name}: the compiled probe would not start");
        server.stop();
        return;
    };

    // The swap is asynchronous from here: wait for the colour to arrive in a published frame.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut presented = false;
    while Instant::now() < deadline {
        if source.latest().pixel(WINDOW_X + 100, WINDOW_Y + 80) == CLEAR_COLOUR {
            presented = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if !presented {
        eprintln!(
            "{name}: live screen at the window centre = {:#08x}, published seq = {}",
            server.with_screen(|screen| screen.pixel(WINDOW_X + 100, WINDOW_Y + 80)),
            source.latest().seq
        );
    }
    let frame = source.latest();
    let _ = client.kill();
    let _ = child_wait(&mut client);
    server.stop();

    assert!(
        presented,
        "{name} never presented its clear colour ({CLEAR_COLOUR:#08x}) into the frame"
    );
    // The window's whole rectangle is the cleared colour, and nothing outside it is.
    assert_eq!(frame.pixel(WINDOW_X + 199, WINDOW_Y + 149), CLEAR_COLOUR, "the far corner");
    assert_ne!(frame.pixel(WINDOW_X - 1, WINDOW_Y + 80), CLEAR_COLOUR, "and only the window");
    // And the ink is exactly the window: proof the swap landed at the right place and size.
    let mut lit = 0u64;
    let mut bbox: Option<(u16, u16, u16, u16)> = None;
    for y in 0..frame.height {
        for x in 0..frame.width {
            if frame.pixel(x, y) == CLEAR_COLOUR {
                lit += 1;
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
    }
    assert_eq!(lit, u64::from(WINDOW_WIDTH) * u64::from(WINDOW_HEIGHT), "the window, pixel for pixel");
    assert_eq!(bbox, Some((WINDOW_X, WINDOW_Y, WINDOW_X + WINDOW_WIDTH - 1, WINDOW_Y + WINDOW_HEIGHT - 1)));
}

/// Compile one probe into the scratch directory, or explain why it was skipped.
fn compile_probe(name: &str, libraries: &[&str]) -> Option<PathBuf> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gl").join(format!("{name}.c"));
    let output = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-display-gl")
        .join(name);
    if let Some(dir) = output.parent() {
        std::fs::create_dir_all(dir).expect("the scratch directory is writable");
    }
    let compiled = Command::new("cc")
        .arg("-O1")
        .arg("-o")
        .arg(&output)
        .arg(&source)
        .args(libraries)
        .arg("-lX11")
        .output()
        .expect("cc runs");
    if !compiled.status.success() {
        // No GL development headers on this machine: not a failure of the server.
        eprintln!(
            "skipping {name}: it would not compile: {}",
            String::from_utf8_lossy(&compiled.stderr).lines().next().unwrap_or("")
        );
        return None;
    }
    Some(output)
}

fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Reap the client (it is killed first, so this is just a wait).
fn child_wait(child: &mut Child) -> std::io::Result<()> {
    child.wait().map(|_| ())
}
