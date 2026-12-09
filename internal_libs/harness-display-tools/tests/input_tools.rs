//! The input tools against a **real** server and **real** clients.
//!
//! The acceptance the spec names for this group is a round trip: `keyboard type "exit\n"` into an
//! `xterm` has to make the process exit — an observable end-to-end proof that the keystrokes reached
//! the client, with no OCR and no screenshot heuristics (§15.7). The other tests cover the safety
//! rule (nothing left held), the pointer's report, and the promise that none of this spawns a
//! process.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;
use harness_display_tools::SessionInput;
use harness_tools::{CallerContext, Tool};

/// A resolver that always answers with this test's server.
fn resolver(server: &XServer) -> harness_display_tools::SessionInputResolver {
    let input = server.input();
    let (width, height) = server.size();
    Arc::new(move |_session: &str| Some(SessionInput { input: input.clone(), width, height }))
}

/// Run one tool call to completion. (`Tool::spawn` needs a reactor, so this is async.)
async fn call(tool: &Tool, arguments: serde_json::Value) -> Result<String, harness_tools::ToolError> {
    tool.spawn(
        "call".to_string(),
        arguments,
        CallerContext::human_session("session-1").with_workspace_root(Some(PathBuf::from("."))),
    )
    .await
}

/// Display numbers are handed out from one counter per test process, so two tests running in
/// parallel can never pick the same one.
fn display() -> Option<u32> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(70);
    loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        if number > 99 {
            return None;
        }
        if !std::path::Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
            return Some(number);
        }
    }
}

fn client_available(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// The child processes of this process (empty when nothing was spawned).
fn children() -> Vec<String> {
    let path = format!("/proc/self/task/{}/children", std::process::id());
    std::fs::read_to_string(path)
        .map(|text| text.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn typing_exit_into_an_xterm_makes_it_exit() {
    if !client_available("xterm") {
        eprintln!("skipping: xterm is not installed");
        return;
    }
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");

    let mut terminal: Child = Command::new("xterm")
        .arg("-geometry")
        .arg("40x10")
        .env("DISPLAY", format!(":{display_number}"))
        .spawn()
        .expect("xterm starts");
    // Let it map and its shell start reading.
    std::thread::sleep(Duration::from_millis(1200));

    let keyboard = harness_display_tools::keyboard_tool(resolver(&server));
    let out = call(&keyboard, serde_json::json!({ "action": "type", "text": "exit\n" })).await.expect("typed");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["sent"], serde_json::json!(5), "exit and Return: {out}");
    assert_eq!(parsed["untypeable"], serde_json::json!([]));

    // The proof: the client exits because it read the keystrokes.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut exited = false;
    while Instant::now() < deadline {
        if terminal.try_wait().expect("waitable").is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = terminal.kill();
    let _ = terminal.wait();
    server.stop();
    assert!(exited, "the terminal should have exited after `exit` was typed into it");
}

#[tokio::test]
async fn a_click_reaches_the_client_and_leaves_nothing_held() {
    if !client_available("xev") {
        eprintln!("skipping: xev is not installed");
        return;
    }
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");
    let log = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-display-tools")
        .join(format!("xev-{display_number}.log"));
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::File::create(&log).expect("the log file");
    let mut client = Command::new("xev")
        .arg("-geometry")
        .arg("200x150+10+10")
        .env("DISPLAY", format!(":{display_number}"))
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("xev starts");
    std::thread::sleep(Duration::from_millis(1200));

    let mouse = harness_display_tools::mouse_tool(resolver(&server));
    let out = call(&mouse, serde_json::json!({ "action": "click", "button": "left", "at": { "x": 100, "y": 80 } })).await.expect("clicked");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["button"], serde_json::json!(1));
    assert_eq!(parsed["count"], serde_json::json!(1));
    assert_eq!(parsed["at"], serde_json::json!({ "x": 100, "y": 80 }));

    // Nothing held afterwards, and the pointer is where the click said.
    let state = server.pointer_state();
    assert_eq!(state.buttons, 0, "no button stays down after a click");
    assert_eq!((state.x, state.y), (100, 80));

    // The client prints asynchronously: wait for its own report rather than reading once.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = String::new();
    while Instant::now() < deadline {
        events = std::fs::read_to_string(&log).unwrap_or_default();
        if events.contains("ButtonRelease") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = client.kill();
    let _ = client.wait();
    server.stop();
    assert!(events.contains("ButtonPress"), "the client saw the press:\n{events}");
    assert!(events.contains("ButtonRelease"), "and the release:\n{events}");
}

#[tokio::test]
async fn a_held_button_is_released_when_a_call_fails() {
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");
    let mouse = harness_display_tools::mouse_tool(resolver(&server));

    // Holding is a request: `down` leaves the button down.
    call(&mouse, serde_json::json!({ "action": "down", "button": "left" })).await.expect("down");
    assert_eq!(server.pointer_state().buttons, 0x0100, "button 1 is held");

    // A bad argument is still a *call*: the safety rule releases what it held.
    let refused = call(&mouse, serde_json::json!({ "action": "sideways" })).await.expect_err("bad action");
    assert!(refused.as_content().contains("unknown action"), "{}", refused.as_content());
    assert_eq!(server.pointer_state().buttons, 0, "and nothing is left held");
    server.stop();
}

#[tokio::test]
async fn the_pointer_reports_where_it_is_and_clamps_the_edges() {
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");
    let pointer = harness_display_tools::pointer_tool(resolver(&server));

    let out = call(&pointer, serde_json::json!({ "action": "move", "x": 120, "y": 90 })).await.expect("moved");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["x"], serde_json::json!(120));
    assert_eq!(parsed["y"], serde_json::json!(90));

    let out = call(&pointer, serde_json::json!({ "action": "get" })).await.expect("got");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["x"], serde_json::json!(120));
    assert_eq!(parsed["screen"]["width"], serde_json::json!(400));
    assert_eq!(parsed["buttons"], serde_json::json!([]));

    // The edge is not a suggestion: the pointer stays on the screen.
    let out = call(&pointer, serde_json::json!({ "action": "move", "x": 5000, "y": -20 })).await.expect("moved");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["x"], serde_json::json!(399));
    assert_eq!(parsed["y"], serde_json::json!(0));
    server.stop();
}

#[tokio::test]
async fn text_outside_the_keymap_is_reported_rather_than_dropped_silently() {
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");
    let keyboard = harness_display_tools::keyboard_tool(resolver(&server));
    let out = call(&keyboard, serde_json::json!({ "action": "type", "text": "ok→" })).await.expect("typed");
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["sent"], serde_json::json!(2), "two characters were typeable: {out}");
    assert_eq!(parsed["untypeable"], serde_json::json!(["→"]));
    assert_eq!(parsed["method_used"], serde_json::json!("keysym"));
    server.stop();
}

#[tokio::test]
async fn no_tool_spawns_a_process() {
    let Some(display_number) = display() else { return };
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
    let mut server = XServer::start_at(&socket, display_number, 400, 300).expect("our X server starts");
    let before = children();
    assert!(before.is_empty(), "the test itself spawns nothing: {before:?}");

    let pointer = harness_display_tools::pointer_tool(resolver(&server));
    let mouse = harness_display_tools::mouse_tool(resolver(&server));
    let keyboard = harness_display_tools::keyboard_tool(resolver(&server));
    call(&pointer, serde_json::json!({ "action": "move", "x": 10, "y": 10 })).await.expect("move");
    call(&mouse, serde_json::json!({ "action": "click" })).await.expect("click");
    call(&mouse, serde_json::json!({ "action": "scroll", "direction": "down", "amount": 2 })).await.expect("scroll");
    call(&keyboard, serde_json::json!({ "action": "key", "keys": "ctrl+shift+t" })).await.expect("key");
    call(&keyboard, serde_json::json!({ "action": "type", "text": "hello" })).await.expect("type");

    let after = children();
    server.stop();
    assert!(after.is_empty(), "no tool call may spawn a process: {after:?}");
}
