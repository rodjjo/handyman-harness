//! Shared helpers for the X server integration tests.
//!
//! Not a test target itself: `tests/support/` is a directory, so cargo compiles it only as a module
//! of the test crates that declare `mod support;`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Display numbers are handed out from one counter per test process, so two tests running in
/// parallel can never pick the same number (they would both see the same "free" socket).
static NEXT_DISPLAY: AtomicU32 = AtomicU32::new(60);

/// A display number whose socket nobody is using.
///
/// X clients find a server by number, so tests must use the canonical directory
/// (`/tmp/.X11-unix`) and a number that is free there as well as in this process.
pub fn free_display() -> u32 {
    loop {
        let number = NEXT_DISPLAY.fetch_add(1, Ordering::Relaxed);
        assert!(number <= 99, "the test display range is exhausted");
        if !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
            return number;
        }
    }
}

/// The canonical socket path for a display number.
pub fn socket_for(display: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X11-unix/X{display}"))
}

/// Whether an X client is installed (the tests skip instead of failing on a bare machine).
pub fn client_available(name: &str) -> bool {
    if Command::new(name).arg("-version").output().is_ok() {
        return true;
    }
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// The absolute path of an installed client, resolved through this process's `PATH`.
///
/// A test that hands the client a cleared environment cannot let `execvp` resolve the name: with no
/// `PATH` in the child there is nothing to search, and the spawn would fail for a reason that has
/// nothing to do with what is being tested.
pub fn client_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
}

/// Turn on the vendored core's own tracing when `RUST_LOG` asks for it.
///
/// The core (`yserver_core`) logs every request it handles and every event it routes; a test that
/// fails on "the client saw nothing" is much easier to read with that on.
pub fn init_log() {
    let _ = env_logger::builder().format_timestamp_secs().try_init();
}

/// Wait for `check` to hold, polling at roughly the publisher's cadence.
pub fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return value;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
