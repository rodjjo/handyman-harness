//! The session's screen: the in-process `harness-display` registry and its status.
//!
//! There is exactly **one** way a session gets a screen: `harness-display` itself — our own X server
//! on a framebuffer we own, served to the browser by our own RFB server on the WebSocket. No external
//! process, no VNC socket, no `xauth`, no `Xvfb`: the cookie is written by
//! [`harness_display::xserver::write_xauthority`]. The `Xvfb` + `x11vnc` pair that shipped first is
//! **gone** (it was a fallback while the in-process server grew up): a screen that cannot start now
//! fails with the reason instead of handing the job to another program.
//!
//! The registry is what §7.7 asks for: **one screen per session, created when the session's screen
//! starts and dropped when it stops** — never per command, per viewer or per request. The screen
//! itself (the pixel buffer and the core's thread) lives in `harness-display`; this module owns only
//! its lifetime, its size and the session's runtime directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_display::xserver::{Cookie, XServer, DISPLAY_NUMBER};
use harness_display::Source;

/// The X display every session's screen is, inside the session (`:0` — each session has its own
/// server, so the number never has to differ).
pub const DISPLAY: &str = ":0";
/// The X authority file's path *inside* the session (the screen's runtime `tmp` is the session's
/// `/tmp`, so this is what a sandboxed command reads).
pub const XAUTHORITY_IN_SANDBOX: &str = "/tmp/.Xauthority";

/// The default size of a session's screen, and the size of a workspace that names none.
pub const DISPLAY_WIDTH: u16 = 1280;
pub const DISPLAY_HEIGHT: u16 = 800;
/// The `WxH` spelling of the default, for the API, the UI and the status.
pub const DEFAULT_GEOMETRY: &str = "1280x800";
/// The sizes the workspace settings dialog offers. A workspace may be set to any `WxH` the parser
/// accepts (see [`normalize_geometry`]); these are the two we put in front of an operator.
pub const GEOMETRY_OPTIONS: [&str; 2] = ["1280x800", "1920x1080"];

/// The size of a session's screen **when its workspace names none**.
///
/// `HARNESS_DESKTOP_GEOMETRY` (`WxH[xD]`) is the deployment's default; a workspace's own
/// `desktop_geometry` overrides it for that workspace's sessions (see
/// [`SessionHub::screen_size`](crate::SessionHub::screen_size)). The depth is not taken: the
/// framebuffer is 24-bit TrueColor, always, because that is what the RFB encoder and the tools speak.
pub fn screen_size() -> (u16, u16) {
    match std::env::var("HARNESS_DESKTOP_GEOMETRY") {
        Ok(raw) => parse_geometry(&raw).unwrap_or((DISPLAY_WIDTH, DISPLAY_HEIGHT)),
        Err(_) => (DISPLAY_WIDTH, DISPLAY_HEIGHT),
    }
}

/// The smallest and largest screen a workspace may ask for.
const MIN_SIDE: u16 = 320;
const MAX_SIDE: u16 = 7680;

/// `1280x800`, `1280x800x24` (the depth is ignored) → `(1280, 800)`; anything else is `None`.
fn parse_geometry(raw: &str) -> Option<(u16, u16)> {
    let mut parts = raw.trim().split(['x', 'X']);
    let width: u16 = parts.next()?.trim().parse().ok()?;
    let height: u16 = parts.next()?.trim().parse().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// The `(width, height)` a stored `WxH` names, or the default when it cannot be read.
///
/// A stored value only ever comes from [`normalize_geometry`], but a hand-edited workspace file is a
/// real thing, and a screen that cannot start because of one is worse than a screen at the default.
pub fn size_of(geometry: &str) -> (u16, u16) {
    parse_geometry(geometry).unwrap_or((DISPLAY_WIDTH, DISPLAY_HEIGHT))
}

/// A workspace's requested screen size as the canonical `WxH` to store — or the sentence an operator
/// needs when the value cannot be a screen.
///
/// Validation lives here (not in the database) because this module is where a screen's rules already
/// live, and it is the API that has to answer `PATCH /api/workspaces/{id}` with a reason. The bounds
/// are generous but real: below them a screen has no room for a window, above them the framebuffer is
/// a lie about the memory this process is willing to hold.
pub fn normalize_geometry(raw: &str) -> Result<String, String> {
    let (width, height) = parse_geometry(raw).ok_or_else(|| {
        format!("{raw:?} is not a screen size: write it as WxH, e.g. {DEFAULT_GEOMETRY}")
    })?;
    if width < MIN_SIDE || height < MIN_SIDE {
        return Err(format!(
            "{width}x{height} is too small for a screen: the smallest side is {MIN_SIDE}"
        ));
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!(
            "{width}x{height} is too large for a screen: the largest side is {MAX_SIDE}"
        ));
    }
    Ok(format!("{width}x{height}"))
}

/// What one session's screen is, as the API and the browser read it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DesktopStatus {
    /// Whether this deployment can produce a screen at all (the in-process server always can).
    pub available: bool,
    /// Whether this session's screen is up right now.
    pub running: bool,
    /// The X display name inside the session (always `:0`).
    pub display: String,
    /// The X socket's path on the host, inside the session's runtime directory.
    pub socket: String,
    /// The size of the screen **that is up**, or of the one this session would start (`WxH`).
    pub geometry: String,
    /// Why there is no screen, when there is none.
    pub reason: Option<String>,
    /// Whether the screen runs in the session's namespaces (always true for the in-process server).
    pub isolated: bool,
    /// The session's runtime directory (its private `/tmp`), on the host.
    pub runtime_dir: String,
    /// Where the X authority file lives *inside* the session.
    pub xauthority: String,
}

/// Where a session's runtime directory is (the same resolver the bash tools and the sandbox use).
pub type RuntimeDirResolver = Arc<dyn Fn(&str) -> PathBuf + Send + Sync>;

/// One live screen: our own X server, on one thread, on the session's runtime directory.
struct Screen {
    server: XServer,
}

/// Every session's in-process screen, for the lifetime of its screen.
pub struct HarnessDisplays {
    runtime_of: RuntimeDirResolver,
    screens: Mutex<HashMap<String, Screen>>,
}

impl HarnessDisplays {
    pub fn new(runtime_of: RuntimeDirResolver) -> Arc<HarnessDisplays> {
        Arc::new(HarnessDisplays { runtime_of, screens: Mutex::new(HashMap::new()) })
    }

    /// The session's runtime directory, as the host sees it (the sandbox's `/tmp`).
    pub fn runtime_dir(&self, session_id: &str) -> PathBuf {
        (self.runtime_of)(session_id)
    }

    /// The session's X authority file, as the host sees it — and, because the runtime directory is
    /// what the sandbox mounts as `/tmp`, at `/tmp/.Xauthority` inside it.
    pub fn xauthority_path(&self, session_id: &str) -> PathBuf {
        self.runtime_dir(session_id).join("tmp").join(".Xauthority")
    }

    /// The session's X socket, as the host sees it (`<runtime>/tmp/.X11-unix/X0`).
    pub fn x_socket_path(&self, session_id: &str) -> PathBuf {
        self.runtime_dir(session_id)
            .join("tmp")
            .join(".X11-unix")
            .join(format!("X{DISPLAY_NUMBER}"))
    }

    /// Start the session's screen if it is not up, and return a reader for it.
    ///
    /// A failure is a `String` reason for the API/UI: it says why no screen could be produced.
    pub fn start(&self, session_id: &str, (width, height): (u16, u16)) -> Result<Source, String> {
        let mut screens = self.screens.lock().expect("display registry poisoned");
        if let Some(screen) = screens.get(session_id) {
            return Ok(screen.server.source());
        }

        let runtime = self.runtime_dir(session_id);
        prepare_runtime(&runtime)?;
        // A fresh cookie per screen, generated here and never printed: the only thing that admits a
        // client to this session's `:0` is this file.
        let cookie = Cookie::generate()
            .map_err(|err| format!("cannot read /dev/urandom for the X authority cookie: {err}"))?;
        let xauthority = self.xauthority_path(session_id);
        // One record per display number, because the sandbox answers `DISPLAY=:N` for every N the
        // wrapper links to this socket, and libX11 selects a record by the number it was asked for.
        harness_display::xserver::write_xauthority_for_every_display(&xauthority, &cookie)
            .map_err(|err| format!("cannot write {}: {err}", xauthority.display()))?;

        // Who owns this directory, for the start-up sweep: a directory whose owner is still alive
        // belongs to another harness sharing this database and must not be pulled out from under it.
        let _ = std::fs::write(runtime.join(OWNER_FILE), format!("{}\n", std::process::id()));
        // The size is the caller's: a workspace names its own resolution, and the deployment's
        // default is only what a workspace without one gets.
        let server = XServer::start_authenticated(
            &runtime,
            DISPLAY_NUMBER,
            width,
            height,
            &xauthority,
        )
        .map_err(|err| format!("our X server did not start on {}: {err}", self.x_socket_path(session_id).display()))?;
        let source = server.source();
        let (width, height) = server.size();
        harness_log::info(
            "harness-httpd",
            format!(
                "display: session {session_id}: our X server is on :{DISPLAY_NUMBER} \
                 ({width}x{height}) at {}",
                self.x_socket_path(session_id).display()
            ),
        );
        screens.insert(session_id.to_string(), Screen { server });
        Ok(source)
    }

    /// The size of a screen that is already up.
    pub fn size(&self, session_id: &str) -> Option<(u16, u16)> {
        self.screens
            .lock()
            .expect("display registry poisoned")
            .get(session_id)
            .map(|screen| screen.server.size())
    }

    /// A picture of a screen that is already up, straight from the session's pixels.
    pub fn capture(&self, session_id: &str) -> Option<harness_display::Frame> {
        self.screens
            .lock()
            .expect("display registry poisoned")
            .get(session_id)
            .map(|screen| screen.server.capture())
    }

    /// A producer for a screen that is already up: what a viewer's pointer and keyboard become.
    pub fn input(&self, session_id: &str) -> Option<harness_display::InputHandle> {
        self.screens
            .lock()
            .expect("display registry poisoned")
            .get(session_id)
            .map(|screen| screen.server.input())
    }

    /// A reader for a screen that is already up.
    pub fn source(&self, session_id: &str) -> Option<Source> {
        self.screens
            .lock()
            .expect("display registry poisoned")
            .get(session_id)
            .map(|screen| screen.server.source())
    }

    /// Whether the session's screen is up.
    pub fn running(&self, session_id: &str) -> bool {
        self.screens.lock().expect("display registry poisoned").contains_key(session_id)
    }

    /// Stop one session's screen: the core's thread, the framebuffer, the socket and the session's
    /// runtime directory all go with it.
    pub fn stop(&self, session_id: &str) {
        let screen = self.screens.lock().expect("display registry poisoned").remove(session_id);
        if let Some(mut screen) = screen {
            // `XServer::drop` would do this too; stopping explicitly keeps the log honest about
            // *when* the thread ended (and it is idempotent).
            screen.server.stop();
            // The directories exist exactly while the screen does (`specs/new-feature-fs-redirection`
            // §6). Without this, one directory per session that ever opened a screen stays behind —
            // with a dead socket and a stale private `/tmp` in it. Found by an operator asking why the
            // tree keeps growing.
            remove_runtime_dir(&self.runtime_dir(session_id));
            harness_log::info("harness-httpd", format!("display: session {session_id}: screen stopped"));
        }
    }

    /// Stop every screen (server shutdown, Ctrl-C).
    pub fn stop_all(&self) {
        let screens: Vec<Screen> = {
            let mut screens = self.screens.lock().expect("display registry poisoned");
            screens.drain().map(|(_, screen)| screen).collect()
        };
        for mut screen in screens {
            screen.server.stop();
        }
    }
}

/// Create the session's runtime layout the way the sandbox expects to find it.
///
/// `tmp` is the sandbox's `/tmp` (where the X socket and the authority file live) and `shm` is its
/// `/dev/shm`; both exist only while the screen does, which is what ties the redirection to the
/// screen (spec §7.6/§7.7).
fn prepare_runtime(runtime: &Path) -> Result<(), String> {
    for dir in [runtime.to_path_buf(), runtime.join("tmp"), runtime.join("shm")] {
        std::fs::create_dir_all(&dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        set_owner_only_dir(&dir)?;
    }
    Ok(())
}

/// The file that names the process a session's runtime directory belongs to.
const OWNER_FILE: &str = "owner";

/// Remove every session runtime directory that no live process owns.
///
/// Called once, at start-up: nothing in a fresh harness owns anything under the runtime root, so what
/// is there is left over from a previous run — a crash, a `SIGKILL`, a screen that outlived its
/// session. Those directories hold a dead socket and a stale private `/tmp`, and one accumulates per
/// session that ever opened a screen, so they are cleared rather than kept.
///
/// A directory whose `owner` names a **live** process is left alone: two harnesses can share a
/// database directory in principle, and the sweep must not take a screen away from either of them.
pub fn sweep_runtime_dirs(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Any live owner keeps its directory — another harness sharing this database, or this
        // process's own screen (a hub rebuilt in the same process must not take a running screen's
        // `/tmp` away from it).
        if read_owner(&path).is_some_and(process_is_alive) {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        harness_log::info(
            "harness-httpd",
            format!("display: cleared {removed} stale session runtime director{} from a previous run", if removed == 1 { "y" } else { "ies" }),
        );
    }
    removed
}

/// The pid recorded in `dir`'s owner file, when it has one.
fn read_owner(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(dir.join(OWNER_FILE)).ok()?.trim().parse().ok()
}

/// Whether a process with this pid exists (a signal-0 probe, which only needs permission to signal).
fn process_is_alive(pid: u32) -> bool {
    // A pid that cannot be a positive `pid_t` is not a process: casting it would make it negative,
    // and `kill(-1, 0)` asks about *every* process there is.
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Remove one session's runtime directory, ignoring "it was not there".
fn remove_runtime_dir(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => harness_log::warn(
            "harness-httpd",
            format!("display: cannot remove the session runtime directory {}: {err}", dir.display()),
        ),
    }
}

/// 0700 on the directory holding the socket and the cookie.
fn set_owner_only_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot restrict {}: {err}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_size_is_validated_and_canonicalised() {
        // The two the dialog offers, and the spellings around them.
        for (raw, canonical) in [
            ("1280x800", "1280x800"),
            ("1920x1080", "1920x1080"),
            (" 1920X1080 ", "1920x1080"),
            // The depth is accepted and dropped, as `HARNESS_DESKTOP_GEOMETRY` does.
            ("1920x1080x24", "1920x1080"),
            // A size nobody offered is still a size: the dialog shows it as the current value.
            ("1024x768", "1024x768"),
        ] {
            assert_eq!(normalize_geometry(raw).as_deref(), Ok(canonical), "{raw}");
        }
        // …and what cannot be a screen is refused with a sentence an operator can act on.
        for raw in ["", "1280", "wide x tall", "0x800", "1280x0"] {
            let error = normalize_geometry(raw).expect_err(raw);
            assert!(error.contains("WxH"), "{raw}: {error}");
        }
        for raw in ["100x100", "99999x99999"] {
            let error = normalize_geometry(raw).expect_err(raw);
            assert!(error.contains("screen"), "{raw}: {error}");
        }
        // The two options the dialog offers are exactly the ones that validate.
        assert_eq!(GEOMETRY_OPTIONS, ["1280x800", "1920x1080"]);
        assert_eq!(normalize_geometry(DEFAULT_GEOMETRY).as_deref(), Ok(DEFAULT_GEOMETRY));
    }

    #[test]
    fn the_screen_geometry_knob_is_the_one_the_fallback_uses() {
        // Same syntax as `HARNESS_DESKTOP_GEOMETRY` for the pair: `WxH`, with the depth allowed and
        // ignored. A malformed value keeps the default rather than starting a zero-sized screen.
        assert_eq!(parse_geometry("1280x800"), Some((1280, 800)));
        assert_eq!(parse_geometry("1280x800x24"), Some((1280, 800)));
        assert_eq!(parse_geometry(" 640X480 "), Some((640, 480)));
        assert_eq!(parse_geometry("1920x1080x24"), Some((1920, 1080)));
        assert_eq!(parse_geometry(""), None);
        assert_eq!(parse_geometry("1280"), None);
        assert_eq!(parse_geometry("0x800"), None);
        assert_eq!(parse_geometry("wide x tall"), None);
    }
}
