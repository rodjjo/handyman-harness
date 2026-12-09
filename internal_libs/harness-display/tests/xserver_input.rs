//! Viewer input: what a browser sends reaches the application on the session's screen.
//!
//! The RFB side decodes `Pointer`/`Key` messages, the harness pushes them into the session's core as
//! host input (the same producer shape a real device uses), and the backend fans them out to the
//! clients that selected for them. `xev` is the instrument: it prints every event it receives, so the
//! test can say exactly which events a viewer's click and keystroke turned into.
//!
//! This is the half that makes a screen *usable* rather than a picture. Without it the browser can
//! watch a calculator and not press its buttons — the complaint that started this work.

use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{client_available, free_display, init_log, socket_for};

/// Where the test's X client window sits on the screen (root coordinates).
const WINDOW_X: u16 = 40;
const WINDOW_Y: u16 = 30;
const WINDOW_WIDTH: u16 = 200;
const WINDOW_HEIGHT: u16 = 150;

/// Where the viewer's pointer is moved to: inside the client's window, and outside the little
/// event-box window `xev` creates inside it (that one selects nothing, so a point over it tests the
/// propagation walk rather than plain delivery).
fn inside() -> (u16, u16) {
    (WINDOW_X + 160, WINDOW_Y + 120)
}

#[test]
fn a_viewers_click_reaches_the_application() {
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
    let input = server.input();

    let Some((mut client, mut log)) = spawn_xev(display) else { return };

    // Move the viewer's pointer into the window and click: what noVNC sends when the operator clicks
    // the screen, and what the harness turns into host input.
    let (x, y) = inside();
    let seen = wait_for_events(&mut log, "ButtonPress", |_| {
        input.pointer(x, y, 0);
        input.pointer(x, y, 1);
        input.pointer(x, y, 0);
    });

    let log = read_log(&mut log);
    let _ = client.kill();
    let _ = client.wait();
    server.stop();

    assert!(seen, "the click arrived:\\n{log}");
    assert!(log.contains("ButtonPress"), "a press:\\n{log}");
    assert!(log.contains("ButtonRelease"), "and its release:\\n{log}");
    assert!(
        log.contains("state 0x0") || log.contains("state 0x100"),
        "with a coherent button state:\\n{log}"
    );
}

#[test]
fn a_viewers_keystroke_reaches_the_application() {
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    init_log();
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
    let input = server.input();

    let Some((mut client, mut log)) = spawn_xev(display) else { return };

    // `a` — a keysym noVNC reads from the browser's key event. The pointer has to be over the window
    // first: with no window manager the focus is `PointerRoot`, which is exactly how a bare X server
    // delivers keys.
    let (x, y) = inside();
    let parent_seen = wait_for_events(&mut log, "keysym 0x61", |_| {
        input.pointer(x, y, 0);
        input.key(true, 0x0061);
        input.key(false, 0x0061);
    });

    // The same keystroke, but with the pointer over the child window `xev` creates inside it (that
    // child selects no events). The key has to be propagated up to the ancestor that did select it —
    // the case the vendored core got wrong, and the reason an agent's keystroke reached nothing while
    // a click at the same spot worked. It sends a *different* keysym (`b`), so the assertion below
    // cannot be satisfied by the previous phase's output no matter how the client's stdio buffers.
    let (cx, cy) = (WINDOW_X + 20, WINDOW_Y + 20);
    let child_seen = wait_for_events(&mut log, "keysym 0x62", |_| {
        input.pointer(cx, cy, 0);
        input.key(true, 0x0062);
        input.key(false, 0x0062);
    });

    let log = read_log(&mut log);
    let _ = client.kill();
    let _ = client.wait();
    server.stop();

    assert!(parent_seen, "the keystroke arrived over the window:\n{log}");
    assert!(log.contains("keysym 0x61"), "it is an `a`:\n{log}");
    assert!(
        child_seen,
        "the same key propagated up from a non-selecting child window:\n{log}"
    );
    assert!(log.contains("keysym 0x62"), "and the child's key is a `b`:\n{log}");
}

#[test]
fn an_application_that_has_just_opened_receives_a_keystroke_without_the_pointer_on_it() {
    // A session's screen has **no window manager**, and X's default focus is `PointerRoot`: a key goes
    // to whatever is under the pointer. A screen that has just started has its pointer at (0,0) —
    // the root — so an application that had just been opened received no keystroke at all. Live, a
    // model opened GNOME Calculator, typed `59*120`, pressed Return, and the calculator stayed blank
    // while the keyboard tool reported six keystrokes sent; the operator's own viewer had the same
    // hole. Delivering the key anyway is not enough either: measured, GTK **ignores** keys sent to a
    // window that is not focused. So the server does what a window manager does — a newly-mapped
    // managed top-level is given the input focus (see `third_party/yserver/PATCHES.md`).
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    init_log();
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
    let input = server.input();

    let Some((mut client, mut log)) = spawn_xev(display) else { return };

    // Deliberately **no** `input.pointer(...)`: the pointer is where a screen that just started
    // leaves it, and `xev`'s window is at 40,30 — nowhere near it. The keystroke must still land.
    let seen = wait_for_events(&mut log, "keysym 0x63", |_| {
        input.key(true, 0x0063);
        input.key(false, 0x0063);
    });

    let log = read_log(&mut log);
    let _ = client.kill();
    let _ = client.wait();
    server.stop();

    assert!(seen, "the keystroke reached the window that had just opened:\n{log}");
    assert!(log.contains("keysym 0x63"), "it is a `c`:\n{log}");
    assert!(log.contains("KeyPress") && log.contains("KeyRelease"), "press and release:\n{log}");
}

#[test]
fn clicking_a_window_gives_it_the_keyboard() {
    // Two applications, no window manager. The one opened last has the keyboard (the focus-on-map
    // rule above); clicking the other one gives it back — the way a person says which window they are
    // typing into. Without this half, the window that happened to be mapped first could never be
    // typed into again, which is a worse screen than the `PointerRoot` default it replaced.
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    init_log();
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");
    let input = server.input();

    let (first_x, first_y) = (WINDOW_X, WINDOW_Y);
    let (second_x, second_y) = (WINDOW_X + 260, WINDOW_Y);
    let Some((mut first, mut first_log)) = spawn_xev_at(display, first_x, first_y) else { return };
    std::thread::sleep(Duration::from_millis(800));
    let Some((mut second, mut second_log)) = spawn_xev_at(display, second_x, second_y) else { return };

    // Typing goes to the window that was opened last…
    let second_typed = wait_for_events(&mut second_log, "keysym 0x61", |_| {
        input.key(true, 0x0061);
        input.key(false, 0x0061);
    });

    // …and clicking the *other* window moves the keyboard there.
    let (cx, cy) = (first_x + 160, first_y + 120);
    let first_typed = wait_for_events(&mut first_log, "keysym 0x62", |attempt| {
        if attempt == 0 {
            input.pointer(cx, cy, 0);
            input.pointer(cx, cy, 1);
            input.pointer(cx, cy, 0);
        }
        input.key(true, 0x0062);
        input.key(false, 0x0062);
    });

    let first_seen = read_log(&mut first_log);
    let second_seen = read_log(&mut second_log);
    let _ = first.kill();
    let _ = second.kill();
    let _ = first.wait();
    let _ = second.wait();
    server.stop();

    assert!(second_typed, "the window opened last has the keyboard:\n{second_seen}");
    assert!(first_typed, "the clicked window takes it back:\n{first_seen}");
    assert!(
        !second_seen.contains("keysym 0x62"),
        "and the click really moved the keyboard — the other window never saw `b`:\n{second_seen}"
    );
}

#[test]
fn xtest_input_from_a_command_reaches_the_application() {
    // The agent-facing path: a program inside the session drives the screen with `xdotool`, which
    // goes through XTEST/WarpPointer rather than through our own input handle. This is what makes
    // `xdotool mousemove`/`click`/`type` usable from a sandboxed command (spec §15), and it only
    // works once the server advertises the extensions those tools require — `xdotool` used to
    // segfault the moment it asked for the keyboard map, because there was no XKB.
    if !client_available("xev") || !client_available("xdotool") {
        eprintln!("skipping: xev or xdotool is not installed");
        return;
    }
    init_log();
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 400, 300).expect("our X server starts");

    let Some((mut client, mut log)) = spawn_xev(display) else { return };

    // Where the window is, and where the tool should click: the middle of it.
    let (x, y) = inside();
    let click = format!("xdotool mousemove {x} {y} click 1");
    let seen = wait_for_events(&mut log, "ButtonPress", |attempt| {
        // The window has to exist before the first attempt lands in it; the loop retries.
        let _ = attempt;
        let _ = Command::new("bash")
            .arg("-c")
            .arg(&click)
            .env("DISPLAY", format!(":{display}"))
            .status();
    });

    // …and a fake key that needs a modifier really carries it: `shift+8` is `*` on the US layout,
    // and `xev` prints the keysym the event's state resolves to — an event with no Shift in it comes
    // out as `8`. Live, this is what made `xdotool type '59*120'` type `598120` on a calculator.
    let star_seen = wait_for_events(&mut log, "asterisk", |_| {
        let status = Command::new("xdotool")
            .env("DISPLAY", format!(":{display}"))
            .args(["key", "--clearmodifiers", "shift+8"])
            .status();
        assert!(status.is_ok(), "xdotool runs");
    });

    let log = read_log(&mut log);
    let _ = client.kill();
    let _ = client.wait();
    // The pointer really moved: the tool's own view agrees with the events the client received.
    let position = Command::new("xdotool")
        .arg("getmouselocation")
        .env("DISPLAY", format!(":{display}"))
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    server.stop();

    assert!(seen, "the click arrived:\n{log}");
    assert!(log.contains("ButtonPress") && log.contains("ButtonRelease"), "press and release:\n{log}");
    assert!(star_seen, "a fake Shift reaches the client's key event:\n{log}");
    assert!(log.contains("keysym 0x2a"), "`shift+8` is an asterisk, not an `8`:\n{log}");
    assert!(
        position.contains(&format!("x:{x} y:{y}")),
        "the pointer is where the tool put it: {position:?}"
    );
}

/// Start `xev` on the session's screen with its output captured to a temp file.
///
/// `stdbuf -oL` makes each event visible as it happens: `xev` buffers its output when stdout is a
/// file, so without it a test that polls the file waits for a buffer to fill rather than for the
/// event — and the keystroke test, which runs two phases against one client, could read the first
/// phase's events while looking for the second phase's.
fn spawn_xev(display: u32) -> Option<(std::process::Child, PathBuf)> {
    spawn_xev_at(display, WINDOW_X, WINDOW_Y)
}

/// [`spawn_xev`] at a chosen position, so a test can have two windows side by side.
fn spawn_xev_at(display: u32, x: u16, y: u16) -> Option<(std::process::Child, PathBuf)> {
    let log = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-display-input")
        .join(format!("xev-{display}-{x}x{y}.log"));
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::File::create(&log).ok()?;
    let client = Command::new("stdbuf")
        .arg("-oL")
        .arg("xev")
        .arg("-geometry")
        .arg(format!("{WINDOW_WIDTH}x{WINDOW_HEIGHT}+{x}+{y}"))
        .env("DISPLAY", format!(":{display}"))
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    Some((client, log))
}

/// Inject events until `marker` shows up in the client's log (or the deadline passes).
fn wait_for_events(log: &mut PathBuf, marker: &str, mut inject: impl FnMut(u8)) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut attempt = 0u8;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        inject(attempt);
        attempt = attempt.wrapping_add(1);
        if read_log(log).contains(marker) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
    }
}

/// The client's output so far.
fn read_log(log: &mut PathBuf) -> String {
    let Ok(mut file) = std::fs::File::open(&*log) else { return String::new() };
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    text
}
