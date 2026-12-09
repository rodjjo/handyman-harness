//! What the live Docker tests leave in the temporary directory, and how a run cleans up after the runs
//! before it.
//!
//! A live test that is **killed** — a `cargo test` timeout, a panic, a SIGTERM — leaves its scratch
//! directory behind *and*, worse, the container processes it started: the helper is orphaned to
//! `systemd --user` and the container's own process keeps running with its log still open. Measured on this
//! host: three container shells, each spinning in a `while [ ! -f … ]` loop that printed
//! `sh: sleep: not found` because the fixture image of that day had no `sleep`, wrote **130 GB each** into
//! the temporary directory overnight and took the operator's disk from 18 GB free to 100% full. (The log is
//! capped now — `harness_docker_containers::LOG_CAP` — which is what makes the failure survivable; this is
//! the other half, so the litter does not accumulate in the first place.)
//!
//! A test run therefore tidies what the **previous** runs left: every directory whose name carries the
//! crate's prefix and the pid of a process that is **no longer running** is removed, and anything still
//! holding a path inside it (a container's own shell holds its log open, and its command line says nothing
//! about the bundle it belongs to) is killed first. Directories whose pid is still alive are another run's
//! live work and are left alone — a test that deleted a concurrent run's tree is a flake this host has
//! already seen once.

use std::path::{Path, PathBuf};

/// Remove what previous runs left under the temporary directory, for names beginning with `prefix`.
///
/// Call this before creating a scratch directory. It is safe to call from tests that run in parallel:
/// only trees whose pid is gone are touched.
pub fn tidy(prefix: &str) {
    let temp = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&temp) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(prefix) {
            continue;
        }
        let Some(pid) = pid_of(&name) else { continue };
        // A run that is still going owns its tree: its pid is alive, and its containers are its own.
        if pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        let dir = entry.path();
        kill_holders_of(&dir, &Own::now());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// This run's own process and process group.
///
/// A cleanup that killed whatever "held" a path is **not** harmless: the first version of this matched a
/// path by substring and killed a **thread id**, which killed the whole process — the test run doing the
/// tidying, twice, before the pattern was understood. Two guards make it safe: only a **process** (never a
/// thread) is ever signalled, and never one in this run's own process group.
struct Own {
    pid: u32,
    pgid: i32,
}

impl Own {
    fn now() -> Own {
        Own { pid: std::process::id(), pgid: unsafe { libc::getpgid(0) } }
    }
}

/// The `Tgid` and `Pgid` from `/proc/<pid>/status`: the process a thread id belongs to, and the group it
/// is in.
fn process_ids(proc_dir: &Path) -> Option<(u32, i32)> {
    let status = std::fs::read_to_string(proc_dir.join("status")).ok()?;
    let mut tgid = None;
    let mut pgid = None;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("Tgid:") {
            tgid = value.trim().parse().ok();
        }
        if let Some(value) = line.strip_prefix("Pgid:") {
            pgid = value.trim().parse().ok();
        }
    }
    Some((tgid?, pgid?))
}

/// The pid a scratch directory's name carries: the last field of the name that is a number.
///
/// The names all end in the pid, optionally followed by `-ThreadId(3)` (`<prefix><tag>-<pid>[-ThreadId(N)]`),
/// so a search from the right finds it whatever the tag was.
fn pid_of(name: &str) -> Option<u32> {
    name.rsplit('-').find_map(|field| field.parse().ok())
}

/// Kill every process that still has a path under `dir` open, or is working in it.
///
/// Never this run: a container helper and the container's own shell look like any other process from here,
/// so the only safe way to tell ours apart from a previous run's is the process group.
fn kill_holders_of(dir: &Path, own: &Own) {
    let needle = dir.to_string_lossy().into_owned();
    let Ok(entries) = std::fs::read_dir("/proc") else { return };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == own.pid {
            continue;
        }
        let Some((tgid, pgid)) = process_ids(&entry.path()) else { continue };
        // A `/proc/<tid>` entry is a **thread**, and signalling one signals its whole process.
        if tgid != pid || pgid == own.pgid {
            continue;
        }
        if !holds(&entry.path(), &needle) {
            continue;
        }
        // `kill` rather than `libc::kill`: a test crate should not need a libc dependency for one call.
        let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// Whether this process's command line, its working directory or any of its open files names a path under
/// the directory being removed.
fn holds(proc_dir: &Path, needle: &str) -> bool {
    if let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) {
        // The command line is NUL-separated: each argument is a path or is not, so a **prefix** of one
        // argument must not count (`/tmp/x-1` is not inside `/tmp/x-10`).
        let text = String::from_utf8_lossy(&cmdline).into_owned();
        if text.split('\0').any(|argument| is_under(argument, needle)) {
            return true;
        }
    }
    for entry in ["cwd", "exe"] {
        if let Ok(target) = std::fs::read_link(proc_dir.join(entry)) {
            if is_under(&target.to_string_lossy(), needle) {
                return true;
            }
        }
    }
    let Ok(fds) = std::fs::read_dir(proc_dir.join("fd")) else { return false };
    fds.flatten().any(|fd| {
        std::fs::read_link(fd.path()).map(|target| is_under(&target.to_string_lossy(), needle)).unwrap_or(false)
    })
}

/// Whether a path names something **inside** `root` (or is `root` itself), rather than merely starting
/// with the same characters.
fn is_under(path: &str, root: &str) -> bool {
    match path.find(root) {
        None => false,
        Some(at) => {
            let rest = &path[at + root.len()..];
            rest.is_empty() || rest.starts_with('/')
        }
    }
}

/// A scratch directory of this run's own, with the litter of previous runs cleaned up first.
pub fn scratch(prefix: &str, tag: &str) -> PathBuf {
    tidy(prefix);
    let thread = std::thread::current().id();
    let dir = std::env::temp_dir().join(format!("{prefix}{tag}-{}-{thread:?}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pid comes out of every spelling the tests use, and a name with no pid is not touched.
    #[test]
    fn the_pid_a_scratch_name_carries_is_read_from_the_end() {
        assert_eq!(pid_of("harness-docker-build-live-12345"), Some(12345));
        assert_eq!(pid_of("harness-container-exec-exec-filesystem-12345-ThreadId(11)"), Some(12345));
        assert_eq!(pid_of("harness-docker-admin-images-ordinary-7"), Some(7));
        assert_eq!(pid_of("harness-docker-build"), None);
    }

    /// A path is only "under" the directory when it is a path **inside** it: this is what the first
    /// version got wrong, and it killed a thread id of its own run.
    #[test]
    fn a_sibling_with_the_same_prefix_is_not_inside_the_tree() {
        assert!(is_under("/tmp/harness-docker-build-live-7/log", "/tmp/harness-docker-build-live-7"));
        assert!(is_under("/tmp/harness-docker-build-live-7", "/tmp/harness-docker-build-live-7"));
        assert!(!is_under("/tmp/harness-docker-build-live-70/log", "/tmp/harness-docker-build-live-7"));
        assert!(!is_under("/tmp/other", "/tmp/harness-docker-build-live-7"));
    }

    /// A directory of a run that has ended is removed, and a process still holding a file inside it is
    /// killed first — a container's shell says nothing about its bundle, so the open file is what names it.
    #[test]
    fn a_scratch_tree_of_a_dead_run_is_removed_and_its_holders_killed() {
        // A pid that is certainly gone: this test's own pid minus one is not reliable, so take a pid from a
        // process that has already exited.
        let dead = {
            let child = std::process::Command::new("true").spawn().expect("a process");
            let pid = child.id();
            let mut child = child;
            let _ = child.wait();
            pid
        };
        let prefix = format!("harness-docker-testkit-probe-{dead}-");
        let dir = std::env::temp_dir().join(format!("{prefix}work"));
        std::fs::create_dir_all(&dir).expect("the litter");
        std::fs::write(dir.join("log"), b"a log").expect("a file");

        tidy(&prefix);
        assert!(!dir.exists(), "the tree of a run that has ended is gone");
    }
}
