//! The session's X server: our own, in this process, on the session's runtime directory.
//!
//! This is `nested.rs`'s launcher (from the vendored core) with our backend and our socket — the
//! 30-line sequence `specs/harness-display.md` §4.7 records:
//!
//! ```text
//! bind <runtime>/tmp/.X11-unix/X0 → build FramebufferBackend → ping → BackendTopology
//!   → ServerState → install_backend_root_bindings → run_core(listener, allocator, auth, no reset)
//! ```
//!
//! It runs on **one thread per session** (the core is single-threaded by design) inside the harness
//! process, and `stop` sends the core's own `Message::Shutdown`, so the thread ends the way the core
//! expects rather than being killed. The framebuffer and the server are therefore main-application
//! state that lives exactly as long as the session's screen does — never per command, never per
//! viewer (spec §7.7).

pub mod auth;
pub mod backend;
pub mod canvas;
pub mod draw;
pub mod fonts;
pub mod frame;
pub mod input;
pub mod xkb;

use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use crate::frame::Source;
use frame::{Publisher, SharedScreen};
use yserver_core::backend::{install_backend_root_bindings, Backend, BackendTopology};
use yserver_core::core_loop::auth::AuthState;
use yserver_core::core_loop::message::Message;
use yserver_core::core_loop::poll_tokens::ClientIdAllocator;
use yserver_core::core_loop::run::run_core;
use yserver_core::core_loop::sender::{channel, CoreSender};
use yserver_core::core_loop::ResetPolicy;
use yserver_core::transport::Listener;

pub use auth::{write_xauthority, write_xauthority_for_every_display, Cookie, MAX_DISPLAY_NUMBER};
pub use backend::FramebufferBackend;
pub use input::InputHandle;

/// The display number every session uses: each session's server is the only one in its own mount
/// namespace, so `:0` is the session's screen and nothing else's (spec §7.3). Our server never binds
/// an abstract socket, which is what makes that true without per-session network namespaces.
pub const DISPLAY_NUMBER: u32 = 0;

/// A running X server for one session.
pub struct XServer {
    display: u32,
    /// Where the socket file really is: the session's `/tmp/.X11-unix/X<n>`.
    socket: PathBuf,
    /// The same file reached through a short symlink when the real path is too long for `bind`
    /// (see [`bindable`]) — the path a client **outside** the session's namespaces can connect to.
    /// It cannot be used as `DISPLAY`: libX11 only ever looks in `/tmp/.X11-unix`, which is the
    /// session's own `:0` only *inside* the session.
    client_socket: PathBuf,
    /// The symlink directory this server created, removed when it stops.
    link_dir: Option<PathBuf>,
    width: u16,
    height: u16,
    /// The screen the backend draws into and the publisher snapshots (spec §7.7: the framebuffer is
    /// main-application state, owned by the session's screen).
    screen: SharedScreen,
    /// The session's pointer and keyboard state, shared by every producer: the operator's viewer and
    /// the agent's tools move the same pointer, and a button one holds is one the other can see.
    input_state: std::sync::Arc<std::sync::Mutex<input::InputState>>,
    publisher: Publisher,
    /// Sending `Shutdown` is how the core loop is asked to end.
    stopper: Option<CoreSender>,
    thread: Option<JoinHandle<()>>,
}

impl XServer {
    /// Start the session's server on `<runtime_dir>/tmp/.X11-unix/X<display>`.
    ///
    /// The listener is bound here (so the caller can wait for the socket), and the core loop runs on
    /// a dedicated thread, as the single-threaded design wants.
    pub fn start(runtime_dir: &Path, display: u32, width: u16, height: u16) -> io::Result<XServer> {
        XServer::launch(runtime_dir, display, width, height, None)
    }

    /// [`XServer::start`], refusing clients that do not present the cookie in `auth_file`.
    ///
    /// This is the shape a session uses: the file is written by [`auth::write_xauthority`] into the
    /// session's runtime directory (which the sandbox mounts as `/tmp`), so a command in the session
    /// finds it at `$XAUTHORITY` while a client on the host does not.
    pub fn start_authenticated(
        runtime_dir: &Path,
        display: u32,
        width: u16,
        height: u16,
        auth_file: &Path,
    ) -> io::Result<XServer> {
        XServer::launch(runtime_dir, display, width, height, Some(auth_file.to_path_buf()))
    }

    fn launch(
        runtime_dir: &Path,
        display: u32,
        width: u16,
        height: u16,
        auth_file: Option<PathBuf>,
    ) -> io::Result<XServer> {
        let socket = runtime_dir.join("tmp").join(".X11-unix").join(format!("X{display}"));
        XServer::launch_at(&socket, display, width, height, auth_file)
    }

    /// [`XServer::start`] on an explicit socket path.
    ///
    /// The transport is the session's own `/tmp` in production; a test uses a path it can name. (An
    /// X client finds a display by number, so a *custom* directory is only reachable by a client
    /// that is told the path — which is why the boot test binds under `/tmp/.X11-unix`.)
    pub fn start_at(socket: &Path, display: u32, width: u16, height: u16) -> io::Result<XServer> {
        XServer::launch_at(socket, display, width, height, None)
    }

    /// [`XServer::start_at`] with an authority file (tests that want the real auth path).
    pub fn start_at_with_auth(
        socket: &Path,
        display: u32,
        width: u16,
        height: u16,
        auth_file: &Path,
    ) -> io::Result<XServer> {
        XServer::launch_at(socket, display, width, height, Some(auth_file.to_path_buf()))
    }

    fn launch_at(
        socket: &Path,
        display: u32,
        width: u16,
        height: u16,
        auth_file: Option<PathBuf>,
    ) -> io::Result<XServer> {
        if let Some(dir) = socket.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let socket = socket.to_path_buf();
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let bound = bindable(&socket)?;
        let listener = UnixListener::bind(&bound.path)?;

        // The framebuffer exists before the core does: it is the screen the backend draws into and
        // one publisher serves every viewer of it (RFB today, the screen tools' source too).
        let screen: SharedScreen = std::sync::Arc::new(std::sync::Mutex::new(frame::Screen::new(
            width, height,
        )));
        let publisher = Publisher::spawn(std::sync::Arc::clone(&screen), width, height);
        let input_state = InputHandle::state();

        // The channel is created here so the caller keeps a sender: it is both the way to stop the
        // loop and (later) the way input and screen tools reach the core.
        let (poll, sender, receiver) = channel()?;
        let stopper = sender.clone_handle();
        let backend_screen = std::sync::Arc::clone(&screen);
        let thread = std::thread::Builder::new()
            .name(format!("xserver-{display}"))
            .spawn(move || {
                // A panic inside the core (a backend contract violation, a malformed request) must
                // stop *this session's screen* and nothing else: the harness keeps running, the
                // session's next screen starts clean, and the reason is logged (spec §13.3).
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut backend = FramebufferBackend::new(width, height, backend_screen);
                    let _ = Backend::ping(&mut backend, None);
                    let topology = BackendTopology::from_backend(&mut backend);
                    let mut state = topology.into_server_state();
                    install_backend_root_bindings(&mut state, &backend);
                    let allocator = ClientIdAllocator::new();
                    run_core(
                        poll,
                        receiver,
                        sender,
                        &mut state,
                        &mut backend,
                        vec![Listener::Unix(listener)],
                        &allocator,
                        AuthState::new(auth_file),
                        ResetPolicy::NoReset,
                        None,
                    )
                }));
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => harness_log::warn(
                        "harness-display",
                        format!("x server on :{display} ended: {err}"),
                    ),
                    Err(_) => harness_log::warn(
                        "harness-display",
                        format!("x server on :{display} panicked; the session's screen is gone"),
                    ),
                }
            })?;

        harness_log::info(
            "harness-display",
            format!("x server ready on :{display} ({width}x{height}) at {}", socket.display()),
        );
        Ok(XServer {
            display,
            socket,
            client_socket: bound.client,
            link_dir: bound.link_dir,
            width,
            height,
            screen,
            input_state,
            publisher,
            stopper: Some(stopper),
            thread: Some(thread),
        })
    }

    /// The pathname socket clients connect through (`<runtime>/tmp/.X11-unix/X<n>`).
    ///
    /// This is the file, as a process inside the session's namespaces sees it: the session's runtime
    /// directory is that process's `/tmp`, so its clients ask for `:0` and land here.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The path a host-side socket client (a probe, a test, an operator's diagnostic) connects to.
    /// Usually the same as [`XServer::socket`].
    pub fn client_socket(&self) -> &Path {
        &self.client_socket
    }

    /// The display number (always [`DISPLAY_NUMBER`] for a session).
    pub fn display(&self) -> u32 {
        self.display
    }

    /// The screen size this server was started with.
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// A reader for the session's screen: what the RFB server hands to noVNC and what the screen
    /// tools read. Subscribing counts as a reader, which is what makes the publisher run.
    pub fn source(&self) -> Source {
        self.publisher.source()
    }

    /// A producer for this session's input: what a viewer's pointer and keyboard become.
    ///
    /// It pushes into the same core the screen runs on, which is the core's own design for input
    /// (`Message::HostInput`, the shape a real device producer uses).
    pub fn input(&self) -> InputHandle {
        InputHandle::new(
            self.stopper.as_ref().expect("a running server has its sender").clone(),
            std::sync::Arc::clone(&self.input_state),
        )
    }

    /// What the session's pointer and keyboard are doing (what `pointer get` answers).
    pub fn pointer_state(&self) -> input::PointerState {
        let state = self.input_state.lock().expect("input state poisoned");
        input::PointerState { x: state.x, y: state.y, buttons: state.buttons, modifiers: state.modifiers }
    }

    /// The session's screen as it is right now: what `screen_capture` returns.
    pub fn capture(&self) -> crate::Frame {
        self.with_screen(|screen| screen.capture())
    }

    /// Run `f` over the live screen — the pixels every client of this session draws into.
    pub fn with_screen<T>(&self, f: impl FnOnce(&mut frame::Screen) -> T) -> T {
        let mut screen = self.screen.lock().expect("screen mutex poisoned");
        f(&mut screen)
    }

    /// One pixel of the current screen, as `0x00RRGGBB`.
    pub fn pixel(&self, x: u16, y: u16) -> u32 {
        self.with_screen(|screen| screen.pixel(x, y))
    }

    /// Ask the core to end and wait for its thread. Idempotent.
    pub fn stop(&mut self) {
        if let Some(stopper) = self.stopper.take() {
            let _ = stopper.send(Message::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
        if let Some(dir) = self.link_dir.take() {
            let _ = std::fs::remove_file(dir.join(socket_name(&self.socket)));
            let _ = std::fs::remove_dir(dir);
        }
    }
}

impl Drop for XServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The name of a socket file (`X0`), for the cleanup path.
fn socket_name(socket: &Path) -> std::ffi::OsString {
    socket.file_name().map(|name| name.to_os_string()).unwrap_or_default()
}

/// Where a long session path can actually be bound, and how a host-side client reaches it.
#[derive(Debug)]
struct Bound {
    /// The string handed to `bind`. It resolves to the same file as [`Bound::client`].
    path: PathBuf,
    /// The path a client outside the session uses.
    client: PathBuf,
    /// The short directory created for this server, if one was needed.
    link_dir: Option<PathBuf>,
}

/// `bind(2)` takes the socket path in a fixed `sockaddr_un` (108 bytes, so at most 107 characters),
/// and the kernel does **not** resolve the path before measuring it.
///
/// A session's socket lives at `<runtime>/tmp/.X11-unix/X0`, and `<runtime>` is the *host* path of
/// the sandbox's `/tmp` — deep enough, in a checkout under a home directory, to be over the limit
/// (`/home/<user>/…/temp/harness-db/runtime/<uuid>/tmp/.X11-unix/X0` is ~114). The socket file has
/// to stay exactly there: that is where a sandboxed client looks for `:0`. So the bind goes through
/// a short symlink to the real directory — the kernel resolves the link afterwards, the socket is
/// created in the real directory, and the address it measured was short.
///
/// The link lives in the system temporary directory **because that is what is short** — the session's
/// own directories are the long ones, and Xorg keeps its socket directory in `/tmp` for the same
/// reason. Two consequences worth being explicit about: the link is scratch (a wiped temporary
/// directory costs the *host-side* path and nothing else — the session's own clients reach `:0`
/// through the real file), and it is created afresh whenever a screen starts.
///
/// It is named after a hash of the real directory, so it can only be about the server that asked for
/// it. An existing entry that is not a symlink to this same directory is an error rather than
/// something to overwrite: the path is short because it is in a shared directory, and a pre-created
/// link to somewhere else is exactly the kind of thing we will not follow.
fn bindable(socket: &Path) -> io::Result<Bound> {
    /// Comfortably inside `sockaddr_un` with room for a caller's own suffix.
    const LIMIT: usize = 100;

    let real = socket.to_path_buf();
    if real.as_os_str().len() <= LIMIT {
        return Ok(Bound { path: real.clone(), client: real, link_dir: None });
    }
    let Some(parent) = socket.parent() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the socket has no parent directory"));
    };
    let dir = std::env::temp_dir().join(format!("harness-x11-{:016x}", hash_path(parent)));
    match std::fs::read_link(&dir) {
        Ok(target) if target == parent => {}
        Ok(target) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is a symlink to {}; it should point at {}", dir.display(), target.display(), parent.display()),
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(parent, &dir)?;
        }
        Err(err) => return Err(err),
    }
    let short = dir.join(socket_name(socket));
    if short.as_os_str().len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is still too long for a unix socket ({LIMIT} characters)", short.display()),
        ));
    }
    Ok(Bound { path: short.clone(), client: short, link_dir: Some(dir) })
}

/// A stable number for a path (no `Hash` trait: the value only has to be unique in practice).
fn hash_path(path: &Path) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64; // FNV-1a
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../temp/harness-display-xserver").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_short_socket_path_is_bound_directly() {
        // The test is about the 107-character limit, so it needs a path that is genuinely short —
        // the scratch directory under the workspace is already deep enough to need the symlink,
        // which is the *other* test's point. The system temporary directory is the one short place
        // there is (and it is scratch: the directory is created and removed inside this test).
        let dir = std::env::temp_dir().join(format!("hd-short-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let socket = dir.join("X0");
        let bound = bindable(&socket).expect("short paths need no help");
        assert_eq!(bound.path, socket);
        assert_eq!(bound.client, socket);
        assert!(bound.link_dir.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_socket_path_goes_through_a_short_symlink_to_the_same_file() {
        let dir = scratch("long").join("x".repeat(80));
        let socket = dir.join("tmp").join(".X11-unix").join("X0");
        assert!(socket.as_os_str().len() > 100, "the test needs a long path: {socket:?}");
        let bound = bindable(&socket).expect("a long path is bound through a link");
        assert!(bound.path.as_os_str().len() <= 100, "{:?}", bound.path);
        assert_eq!(bound.client, bound.path, "the short path is what a host client uses");
        let link_dir = bound.link_dir.clone().expect("a link directory");
        assert_eq!(std::fs::read_link(&link_dir).expect("a symlink"), dir.join("tmp").join(".X11-unix"));

        // A real server on a long path binds, and answers a client pointed at the short path.
        let mut server = XServer::start_at(&socket, 91, 64, 48).expect("start on a long path");
        assert_eq!(server.socket(), socket, "the socket file is where the session expects it");
        assert!(socket.exists(), "the real file exists: {}", socket.display());
        assert_eq!(server.client_socket(), bound.path);
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&link_dir);
    }

    #[test]
    fn a_link_that_points_somewhere_else_is_refused() {
        // The short path is in a shared directory. A pre-created link aimed at another directory
        // must fail loudly instead of putting this session's socket somewhere we did not choose.
        let dir = scratch("hostile");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("dir");
        let parent = dir.join("x".repeat(80)).join("tmp").join(".X11-unix");
        std::fs::create_dir_all(&parent).expect("dir");
        let socket = parent.join("X0");
        let link_dir = std::env::temp_dir().join(format!("harness-x11-{:016x}", hash_path(&parent)));
        let _ = std::fs::remove_file(&link_dir);
        std::os::unix::fs::symlink(&elsewhere, &link_dir).expect("plant the link");
        let refused = bindable(&socket).expect_err("a foreign link is refused");
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert!(refused.to_string().contains("should point at"), "{refused}");
        let _ = std::fs::remove_file(&link_dir);
    }
}
