//! The first S1b milestone: **our own X server answers a real X client**.
//!
//! `xdpyinfo` is the cheapest honest client for this half: it connects, reads the setup, walks the
//! extension list, asks RANDR about the screen and asks for the visuals — and draws nothing, which
//! is exactly the part of the backend that is real today. No `Xvfb`, no `x11vnc`, no external
//! display process: the server runs on a thread of this test process.

use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

mod support;
use support::{client_available, client_path, free_display, socket_for, wait_for};

#[test]
fn xdpyinfo_describes_our_own_x_server() {
    if !client_available("xdpyinfo") {
        eprintln!("skipping: xdpyinfo is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 640, 480).expect("our X server starts");
    assert_eq!(server.size(), (640, 480));

    // A client connecting is the whole point; the handshake can lose a race with the loop's first
    // poll, so give it a moment rather than depending on thread scheduling.
    let deadline = Instant::now() + Duration::from_secs(5);
    let output = loop {
        match Command::new("xdpyinfo").arg("-display").arg(format!(":{display}")).output() {
            Ok(result) if result.status.success() => {
                break String::from_utf8_lossy(&result.stdout).into_owned();
            }
            other => {
                if Instant::now() > deadline {
                    panic!("xdpyinfo could not describe our server: {other:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };

    // The screen is ours: the size we started with, the canonical TrueColor layout (which is what
    // the RFB encoder already speaks), and the RANDR output that names it.
    assert!(output.contains("dimensions:    640x480 pixels"), "screen size missing:\n{output}");
    assert!(output.contains("0xff0000, 0xff00, 0xff"), "canonical TrueColor masks missing:\n{output}");
    assert!(output.contains("depth of root window:    24 planes"), "root depth missing:\n{output}");
    assert!(output.contains("    RANDR\n"), "RANDR is not advertised:\n{output}");

    // `xdpyinfo` lists RANDR but never prints the outputs; `xrandr` is the client that does, so it
    // is the one that proves our synthetic output reaches a real RANDR query.
    if Command::new("xrandr").arg("--version").output().is_ok() {
        let listed = Command::new("xrandr")
            .arg("--display")
            .arg(format!(":{display}"))
            .arg("--query")
            .output()
            .expect("xrandr runs");
        let text = String::from_utf8_lossy(&listed.stdout);
        assert!(text.contains("harness-0"), "our output is missing from xrandr:\n{text}");
        assert!(text.contains("640x480"), "our mode is missing from xrandr:\n{text}");
    }

    server.stop();
    assert!(!socket.exists(), "stopping the server removes its socket");
}

#[test]
fn a_server_that_is_stopped_leaves_no_thread_or_socket_behind() {
    let display = free_display();
    let socket = socket_for(display);
    let mut first = XServer::start_at(&socket, display, 320, 200).expect("start");
    first.stop();
    // Starting again on the same number must work: the socket is gone and the thread is joined.
    let mut second = XServer::start_at(&socket, display, 320, 200).expect("restart on the same display");
    assert_eq!(second.size(), (320, 200));
    second.stop();
    let _: io::Result<()> = Ok(());
}

#[test]
fn a_client_that_lists_fonts_sees_the_catalogue_and_leaves_the_server_alive() {
    // Regression: `ListFonts` used to answer with an empty buffer, and the vendored core indexes
    // the reply without a length check — `xlsfonts` (and `xclock`, and `xterm`) panicked the core
    // loop, taking the whole session's screen with it. The reply is well formed now, and there is a
    // real catalogue behind it: what `xlsfonts` prints must be the names this server can open,
    // because that is the contract libX11's `XCreateFontSet` relies on.
    if !client_available("xlsfonts") || !client_available("xsetroot") {
        eprintln!("skipping: xlsfonts or xsetroot is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 320, 200).expect("our X server starts");

    let listed = Command::new("timeout")
        .arg("10")
        .arg("xlsfonts")
        .arg("-display")
        .arg(format!(":{display}"))
        .output()
        .expect("xlsfonts runs");
    assert!(listed.status.success(), "xlsfonts failed: {listed:?}");
    let names = String::from_utf8_lossy(&listed.stdout);
    // The catalogue is the machine's X font path: XLFDs from several foundries, plus the cursor
    // font, which `fonts.dir` lists under its bare name.
    // The catalogue *is* the machine's X font path, so this is a large list of XLFDs — with a few
    // bare words in it (`cursor`, `decw$cursor`, `micro`) exactly as `fonts.dir` lists them.
    assert!(
        names.lines().all(|line| !line.trim().is_empty() && !line.contains(' ')),
        "one name per line, no whitespace inside a name:\n{names}"
    );
    assert!(names.lines().count() >= 50, "and there are plenty:\n{} lines", names.lines().count());
    assert!(names.contains("-misc-fixed-"), "including the X fixed family:\n{names}");

    // A bare alias is the name clients actually ask for (`xterm -fn fixed`), and it has to resolve
    // even though what comes back is the full XLFD of whichever face fontconfig found.
    let alias = Command::new("timeout")
        .arg("10")
        .arg("xlsfonts")
        .arg("-display")
        .arg(format!(":{display}"))
        .arg("fixed")
        .output()
        .expect("xlsfonts runs");
    let alias_names = String::from_utf8_lossy(&alias.stdout);
    assert_eq!(alias_names.lines().count(), 1, "the `fixed` alias names one font:\n{alias_names}");
    assert!(alias_names.contains("--13-"), "and it is the 13-pixel face:\n{alias_names}");

    // `ListFontsWithInfo` is the other half of the same service (`xlsfonts -l` asks for it): the
    // metrics and properties travel per font, and the stream has to end with its terminator or the
    // client waits forever.
    let info = Command::new("timeout")
        .arg("10")
        .arg("xlsfonts")
        .arg("-l")
        .arg("-display")
        .arg(format!(":{display}"))
        .output()
        .expect("xlsfonts -l runs");
    assert!(info.status.success(), "xlsfonts -l failed: {info:?}");
    let info_text = String::from_utf8_lossy(&info.stdout);
    assert!(info_text.contains("NAME"), "the long listing has its header:\n{info_text}");
    assert!(info_text.contains("-misc-") && info_text.contains("iso10646-1"), "and the names:\n{info_text}");
    assert!(info_text.contains("ASC") && info_text.contains("DESC"), "and the metrics columns:\n{info_text}");

    // The client asked and left: the server is still there, and still draws.
    let status = Command::new("xsetroot")
        .arg("-display")
        .arg(format!(":{display}"))
        .arg("-solid")
        .arg("#00ff00")
        .status()
        .expect("xsetroot runs");
    assert!(status.success(), "xsetroot failed after xlsfonts: {status}");
    let green = 0x0000_ff00;
    let pixel = wait_for("the server to draw after the font request", || {
        let pixel = server.pixel(5, 5);
        (pixel == green).then_some(pixel)
    });
    assert_eq!(pixel, green);

    server.stop();
}

#[test]
fn the_keyboard_is_described_well_enough_for_the_tools_that_need_it() {
    // XKB is what a lot of clients ask for before they will talk to a server at all: without it
    // `xdotool` segfaults while opening the display, and any client reading the keymap gets nothing
    // useful. `xdpyinfo` naming the extension, `xmodmap` printing the map and `setxkbmap` reading
    // the layout are the three cheapest honest checks that it is really there.
    if !client_available("xdpyinfo") || !client_available("xmodmap") {
        eprintln!("skipping: xdpyinfo or xmodmap is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let mut server = XServer::start_at(&socket, display, 320, 200).expect("our X server starts");

    let info = Command::new("xdpyinfo")
        .arg("-display")
        .arg(format!(":{display}"))
        .output()
        .expect("xdpyinfo runs");
    let info_text = String::from_utf8_lossy(&info.stdout);
    assert!(info_text.contains("    XKEYBOARD\n"), "XKEYBOARD is advertised:\n{info_text}");

    let map = Command::new("xmodmap")
        .arg("-display")
        .arg(format!(":{display}"))
        .arg("-pke")
        .output()
        .expect("xmodmap runs");
    assert!(map.status.success(), "xmodmap failed: {map:?}");
    let map_text = String::from_utf8_lossy(&map.stdout);
    assert!(map_text.contains("keycode   9 = Escape"), "the keymap is real:\n{map_text}");
    assert!(map_text.contains("keycode  38 = a A"), "with both levels:\n{map_text}");

    if client_available("setxkbmap") {
        let query = Command::new("setxkbmap")
            .arg("-display")
            .arg(format!(":{display}"))
            .arg("-query")
            .output()
            .expect("setxkbmap runs");
        let query_text = String::from_utf8_lossy(&query.stdout);
        assert!(query.status.success() && query_text.contains("layout:"), "setxkbmap reads it: {query:?}");
    }

    server.stop();
}

#[test]
fn the_session_cookie_is_what_admits_a_client() {
    // The screen's socket is a path on the host, so "nothing but the session's own commands" has to
    // be enforced by the cookie rather than by the namespace (spec §7.2). This is the whole path:
    // we write the file ourselves — no `xauth` binary — and the core's own authorizer reads it.
    if !client_available("xdpyinfo") {
        eprintln!("skipping: xdpyinfo is not installed");
        return;
    }
    let display = free_display();
    let socket = socket_for(display);
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-display-auth")
        .join(format!("boot-{display}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let auth_file = dir.join(".Xauthority");
    let cookie = harness_display::xserver::Cookie::generate().expect("a cookie");
    harness_display::xserver::write_xauthority(&auth_file, display, &cookie).expect("written");

    let mut server = XServer::start_at_with_auth(&socket, display, 320, 200, &auth_file)
        .expect("our X server starts with a cookie");

    // With the cookie: admitted.
    let admitted = Command::new("xdpyinfo")
        .arg("-display")
        .arg(format!(":{display}"))
        .env("XAUTHORITY", &auth_file)
        .output()
        .expect("xdpyinfo runs");
    assert!(
        admitted.status.success(),
        "the session's own cookie must admit it: {admitted:?}"
    );

    // Without it: refused, and told why — the same message X.Org sends.
    let refused = Command::new("xdpyinfo")
        .arg("-display")
        .arg(format!(":{display}"))
        .env("XAUTHORITY", "/dev/null")
        .output()
        .expect("xdpyinfo runs");
    assert!(!refused.status.success(), "a client with no cookie must be refused");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Authorization required") || stderr.contains("Invalid MIT-MAGIC-COOKIE-1"),
        "the refusal says what went wrong: {stderr}"
    );

    // …and the refused client did not take the server with it.
    let again = Command::new("xdpyinfo")
        .arg("-display")
        .arg(format!(":{display}"))
        .env("XAUTHORITY", &auth_file)
        .output()
        .expect("xdpyinfo runs");
    assert!(again.status.success(), "the server survives a refused client: {again:?}");

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_screen_with_no_external_display_dependency_serves_a_client() {
    // S6's claim, in the smallest form that is still true: a session's screen is this process's own
    // server, so it needs **no `Xvfb`, no `x11vnc` and no `xauth`** — and, more strictly, no
    // environment at all. The client is started with `env_clear()`, so it inherits no `PATH` (there
    // is nothing to find, which is what "not installed" means for a spawn), no `HOME` and no
    // `XAUTHORITY`; it is given its absolute path and a `DISPLAY` and nothing else.
    if !client_available("xdpyinfo") {
        eprintln!("skipping: xdpyinfo is not installed");
        return;
    }
    let Some(client) = client_path("xdpyinfo") else {
        eprintln!("skipping: xdpyinfo has no absolute path");
        return;
    };
    let display = free_display();
    let socket = socket_for(display);
    // `start_at` (no cookie) is the same server the session runs; the cookie half has its own test.
    let mut server = XServer::start_at(&socket, display, 800, 600).expect("our X server starts");

    // A client with *nothing* in its environment: no shell, no helper binary, no display tool but
    // the one being run.
    let output = Command::new(&client)
        .arg("-display")
        .arg(format!(":{display}"))
        .env_clear()
        .output()
        .expect("the env-cleared client runs");
    assert!(output.status.success(), "an env-cleared client must still be served: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("dimensions:    800x600 pixels"), "and see the screen:\n{text}");
    assert!(text.contains("    XKEYBOARD\n"), "with the extensions a toolkit needs:\n{text}");

    server.stop();
}
