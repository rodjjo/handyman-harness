//! The process `RootlessBuildKitSupervisor` puts inside a workspace's namespaces: it runs the
//! harness's read-only registry beside `buildkitd`, points the daemon at it, and blocks the upstream
//! registries so a build cannot escape to them.
//!
//! It exists because two things must happen **inside** the rootless namespaces and before the daemon
//! starts:
//!
//! * the registry has to listen on that namespace's `127.0.0.1`, where the daemon's mirror
//!   configuration points (`specs/buildkit-support.md` §5.5), and the port is only known once it is
//!   bound, so the daemon's config file is written here;
//! * the upstream registries have to be made **unreachable**, or a `FROM` the store does not hold
//!   would fall through to the Internet — BuildKit's resolver always tries the original host after a
//!   mirror. This process appends those hostnames to `/etc/hosts` pointing at `127.0.0.1`, so the
//!   fallback fails to connect instead of pulling.
//!
//! **It refuses to run outside RootlessKit.** `/etc/hosts` is rewritten by replacing the entry (which
//! RootlessKit's copy-up makes a symlink to the host's file) rather than writing through it, and that
//! is only safe in the copied-up `/etc`: the guard is `ROOTLESSKIT_STATE_DIR` plus a `/etc` that is a
//! tmpfs, both of which the supervisor's own spawn guarantees.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use harness_docker_build::buildkit::BridgeFile;
use harness_docker_images::{ImageStore, RegistryServer};

/// The running `buildkitd`, so a signal sent to this process reaches the daemon it supervises.
static BUILDKITD: AtomicI32 = AtomicI32::new(0);

fn main() {
    if let Err(error) = run() {
        eprintln!("harness-buildkit-launcher: {error}");
        std::process::exit(125);
    }
}

fn run() -> Result<(), String> {
    let mut bridge_path: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut command: Vec<String> = Vec::new();
    let mut arguments = std::env::args().skip(1);
    let mut after_separator = false;
    while let Some(argument) = arguments.next() {
        if after_separator {
            command.push(argument);
            continue;
        }
        match argument.as_str() {
            "--bridge" => {
                bridge_path = Some(PathBuf::from(arguments.next().ok_or("--bridge needs a path")?));
            }
            "--config" => {
                config_path = Some(PathBuf::from(arguments.next().ok_or("--config needs a path")?));
            }
            "--" => after_separator = true,
            other => return Err(format!("unknown argument '{other}' (see the launcher's documentation)")),
        }
    }
    let bridge_path = bridge_path.ok_or("--bridge is required")?;
    let config_path = config_path.ok_or("--config is required")?;
    if command.is_empty() {
        return Err("no buildkitd command was given after `--`".to_string());
    }

    // The safety guard: without RootlessKit's copied-up `/etc`, rewriting `/etc/hosts` would edit the
    // operator's own file. Two independent conditions, and a sentence rather than a surprise.
    let in_rootlesskit = std::env::var_os("ROOTLESSKIT_STATE_DIR").is_some();
    let etc_is_tmpfs = etc_is_a_tmpfs();
    if !in_rootlesskit || !etc_is_tmpfs {
        return Err(
            "this launcher must run inside RootlessKit's namespaces (it rewrites /etc/hosts and binds the \
             workspace registry on 127.0.0.1); ROOTLESSKIT_STATE_DIR is missing or /etc is not a tmpfs"
                .to_string(),
        );
    }

    let bridge: BridgeFile =
        serde_json::from_slice(&std::fs::read(&bridge_path).map_err(|err| format!("cannot read {}: {err}", bridge_path.display()))?)
            .map_err(|err| format!("{} is not a bridge document: {err}", bridge_path.display()))?;

    // The registry first: its port goes into the daemon's configuration, so nothing can start before
    // it is bound.
    let store = ImageStore::new(&bridge.store_root);
    let server = RegistryServer::new(store, bridge.allow.clone());
    let (listener, port) = RegistryServer::listen(0)?;
    let mirror = format!("127.0.0.1:{port}");
    write_daemon_config(&config_path, &bridge.mirrors, &mirror)?;
    // An empty block list is the operator saying a build **may** fetch a base image the store does not
    // hold: the mirror stays first and the configured registries are the fallback, so `/etc/hosts` is
    // left exactly as RootlessKit copied it up.
    if !bridge.blocked_hosts.is_empty() {
        write_blocked_hosts(&bridge.blocked_hosts)?;
    }
    let served = Arc::new(server);
    std::thread::spawn(move || {
        if let Err(error) = Arc::clone(&served).serve(listener) {
            eprintln!("harness-buildkit-launcher: the workspace registry stopped: {error}");
        }
    });

    // The daemon, supervised rather than exec'd: the registry lives in this process, so this process
    // has to stay for as long as the daemon does.
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .arg("--config")
        .arg(&config_path)
        .spawn()
        .map_err(|err| format!("cannot start '{}': {err}", command[0]))?;
    BUILDKITD.store(child.id() as i32, Ordering::SeqCst);
    forward_signals_to_the_daemon();
    let status = child.wait().map_err(|err| format!("waiting for '{}': {err}", command[0]))?;
    std::process::exit(status.code().unwrap_or(1));
}

/// Ask for the signals a stop sends, and pass them to the daemon (this process is PID 1 in the
/// namespace, where an unhandled signal would be ignored and a stop would wait out its grace period).
fn forward_signals_to_the_daemon() {
    extern "C" fn forward(signal: libc::c_int) {
        let pid = BUILDKITD.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::kill(pid, signal);
            }
        }
    }
    unsafe {
        let handler = forward as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

/// Whether `/etc` is a tmpfs, which is what RootlessKit's `--copy-up=/etc` mounts.
fn etc_is_a_tmpfs() -> bool {
    let Ok(contents) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    contents.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let _id = fields.next();
        let _parent = fields.next();
        let _major_minor = fields.next();
        let _root = fields.next();
        let mount_point = fields.next();
        let options = fields.next();
        mount_point == Some("/etc")
            && options.map(|options| options.split(',').any(|option| option == "rw")).unwrap_or(false)
            && line.contains(" - tmpfs ")
    })
}

/// Write the daemon's configuration: a mirror for every registry the workspace's store can serve,
/// plain HTTP for the mirror itself (it is loopback; TLS would be a certificate to manage for
/// nothing), and the entitlements this deployment grants — `network.host`, which a step asking for
/// "host" networking gets as this daemon's own sandbox namespace
/// ([`harness_docker_build::buildkit::DAEMON_ENTITLEMENTS`]).
fn write_daemon_config(path: &Path, mirrors: &[String], mirror: &str) -> Result<(), String> {
    let mut toml = String::new();
    toml.push_str("# Written by harness-buildkit-launcher: every image comes from the workspace's own\n");
    toml.push_str("# store, and a registry this file does not mirror cannot be reached at all.\n");
    toml.push_str(harness_docker_build::buildkit::DAEMON_ENTITLEMENTS);
    toml.push('\n');
    toml.push_str(&format!("[registry.\"{mirror}\"]\n  http = true\n\n"));
    for host in mirrors {
        toml.push_str(&format!("[registry.\"{host}\"]\n  mirrors = [\"{mirror}\"]\n\n"));
    }
    std::fs::write(path, toml).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Point every upstream registry at `127.0.0.1` in `/etc/hosts`.
///
/// The entry is **replaced**, not written through: RootlessKit's copy-up leaves `/etc/hosts` a symlink
/// to the operator's own file, and writing through it would edit that file. The original lines are
/// carried over, so a command that resolves something else still can.
fn write_blocked_hosts(hosts: &[String]) -> Result<(), String> {
    let path = Path::new("/etc/hosts");
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if path.symlink_metadata().map(|metadata| metadata.file_type().is_symlink()).unwrap_or(false) {
        std::fs::remove_file(path).map_err(|err| format!("cannot replace /etc/hosts: {err}"))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|err| format!("cannot write /etc/hosts: {err}"))?;
    file.write_all(existing.as_bytes()).map_err(|err| format!("cannot write /etc/hosts: {err}"))?;
    file.write_all(b"\n# The workspace's BuildKit: the upstream registries are not reachable; the\n# store is the source of truth (specs/buildkit-support.md \xc2\xa75.5).\n")
        .map_err(|err| format!("cannot write /etc/hosts: {err}"))?;
    for host in hosts {
        file.write_all(format!("127.0.0.1 {host}\n").as_bytes())
            .map_err(|err| format!("cannot write /etc/hosts: {err}"))?;
    }
    file.flush().map_err(|err| format!("cannot write /etc/hosts: {err}"))
}

#[cfg(test)]
mod tests {
    use super::write_daemon_config;

    /// The daemon's own configuration must **grant** `network.host`, or a build that asks for host
    /// networking is refused by the daemon (`granting entitlement network.host is not allowed by build
    /// daemon configuration`). What it grants is this daemon's own namespace — the RootlessKit slirp
    /// sandbox — which is why it is safe to grant here.
    #[test]
    fn the_daemon_config_grants_host_networking_to_the_sandbox() {
        let directory = std::env::temp_dir().join(format!("launcher-config-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join("buildkitd.toml");
        let mirrors = vec!["docker.io".to_string(), "ghcr.io".to_string()];
        write_daemon_config(&path, &mirrors, "127.0.0.1:41234").expect("the config");
        let config = std::fs::read_to_string(&path).expect("the written config");

        assert!(config.contains("insecure-entitlements = [\"network.host\"]"), "{config}");
        assert!(config.contains("[registry.\"127.0.0.1:41234\"]"), "{config}");
        assert!(config.contains("mirrors = [\"127.0.0.1:41234\"]"), "{config}");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
