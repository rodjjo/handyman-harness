//! End-to-end tests for the `harness-sandbox-exec` wrapper.
//!
//! These run the real binary (Cargo provides its path via
//! `CARGO_BIN_EXE_harness-sandbox-exec`) so they exercise the actual Landlock syscalls
//! in a real child process. They skip cleanly when the kernel does not support Landlock.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use harness_sandbox::PathPolicy;

const WRAPPER: &str = env!("CARGO_BIN_EXE_harness-sandbox-exec");

/// A scratch dir under the project-local `temp/` (AGENTS.md rules 1–2). The counter
/// keeps concurrent tests (same process id) from sharing a directory.
fn scratch(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let unique = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/sandbox-exec-test")
        .join(format!("{name}-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Run the wrapper with the roots a `policy` grants and a bash script. `listing` adds the
/// `--list` tier (see `PathPolicy::effective_list_roots`). The argv mirrors
/// `harness_sandbox::exec::wrap_command_at`, write roots included: the wrapper only applies
/// what the parent computed, so a test that left `--write` out would not be testing the
/// harness's own sandbox.
fn run_inner(workspace: &Path, policy: &PathPolicy, script: &str, listing: bool) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    if listing {
        for root in policy.effective_list_roots() {
            args.push("--list".into());
            args.push(root.to_string_lossy().into_owned());
        }
    }
    for root in policy.effective_write_roots() {
        args.push("--write".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER).args(&args).current_dir(workspace).output().expect("spawn the wrapper")
}

/// Run the wrapper the way the harness does it: both grant tiers.
fn run(workspace: &Path, policy: &PathPolicy, script: &str) -> Output {
    run_inner(workspace, policy, script, true)
}

/// Run the wrapper with the read tier only — the shape Landlock alone would give, used to
/// show what the listing tier buys.
fn run_without_listing(workspace: &Path, policy: &PathPolicy, script: &str) -> Output {
    run_inner(workspace, policy, script, false)
}

fn supported() -> bool {
    // Exit 125 is the fail-closed "no sandbox" code.
    let dir = scratch("probe");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let status = run(&dir, &policy, "true").status.code();
    let _ = std::fs::remove_dir_all(&dir);
    status != Some(125)
}

#[test]
fn the_runtime_state_is_the_sandboxs_own_and_no_service_socket_is_reachable() {
    // The bug this pins, measured from inside the sandbox on this host: with the host's `/run` shared,
    // a command could `connect()` to `/run/dbus/system_bus_socket` (mode 0666 — the system bus, which
    // is the whole system) **and** to `/run/docker.sock` (the `docker` group is root by another name).
    // Landlock does not mediate `connect(2)`, so no rule could have stopped it: the wrapper now mounts
    // its **own** `/run` and binds in nothing but the name-resolution sockets.
    let ws = scratch("private-run");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };

    // 1. The host's service sockets are not there at all — `ENOENT`, not "permission denied": a path
    //    that does not exist cannot be raced, guessed or reached by another route.
    for socket in ["/run/dbus/system_bus_socket", "/run/docker.sock", "/run/systemd/private"] {
        if !std::path::Path::new(socket).exists() {
            continue; // a host without that service has nothing to hide
        }
        let out = run_isolated(&ws, &policy, &format!("test -e {socket} && echo REACHABLE || echo absent"), None, None);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("absent"),
            "{socket} must not exist inside the sandbox: {out:?}"
        );
    }

    // 2. What `/run` does hold is the resolver's own socket, when this host has one: name resolution
    //    is the one thing the runtime state was ever needed for.
    for socket in ["/run/systemd/resolve/io.systemd.Resolve", "/run/nscd/socket", "/run/avahi-daemon/socket"] {
        if !std::path::Path::new(socket).exists() {
            continue;
        }
        let out = run_isolated(&ws, &policy, &format!("test -e {socket} && echo bound || echo missing"), None, None);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("bound"),
            "the resolver socket {socket} is bound into the sandbox: {out:?}"
        );
    }

    // 3. …and resolution still works, which is the whole point of keeping it. `/etc/resolv.conf` is a
    //    **symlink into `/run`** on a systemd-resolved host: binding the socket and not the file left it
    //    dangling and every lookup answered `Temporary failure in name resolution`, so the target is
    //    bound in too and its readability is the assertion that catches exactly that.
    let resolv = std::fs::canonicalize("/etc/resolv.conf").unwrap_or_default();
    if resolv.to_string_lossy().starts_with("/run/") {
        let out = run_isolated(&ws, &policy, "test -r /etc/resolv.conf && echo readable || echo dangling", None, None);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("readable"),
            "the resolver's configuration is readable inside the sandbox: {out:?}"
        );
    }
    let out = run_isolated(&ws, &policy, "getent hosts localhost >/dev/null && echo resolved || echo failed", None, None);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("resolved"),
        "a command resolves names: {out:?}"
    );
    // A name that needs the network resolver, when this host has one to ask.
    if std::net::TcpStream::connect_timeout(&"1.1.1.1:53".parse().expect("an address"), std::time::Duration::from_secs(3)).is_ok()
        || std::net::UdpSocket::bind("0.0.0.0:0").and_then(|socket| {
            socket.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
            socket.connect("1.1.1.1:53")?;
            socket.send(&[0u8; 1])?;
            let mut buf = [0u8; 1];
            socket.recv(&mut buf).map(|_| ())
        }).is_ok()
    {
        let out = run_isolated(&ws, &policy, "getent hosts example.com >/dev/null && echo internet-names || echo no", None, None);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("internet-names"),
            "a public name resolves from inside the sandbox (the resolv.conf target is bound in): {out:?}"
        );
    }

    // 3b. **The limit of this**, stated where it can be read: hiding the runtime state is the mount
    //     namespace's doing, so a run without `--isolate` (the profile's own escape, which no
    //     deployment asks for and which a command's network overrides anyway) still shows the host's
    //     `/run`, and no policy can close that — Landlock does not mediate `connect(2)`, and a socket
    //     is reachable by path whatever its read rules say. Writes are denied there too; the
    //     reachability is not.
    for socket in ["/run/dbus/system_bus_socket", "/run/docker.sock"] {
        if !std::path::Path::new(socket).exists() {
            continue;
        }
        let out = run(&ws, &policy, &format!("test -e {socket} && echo visible || echo absent"));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("visible"),
            "without the namespaces the runtime state is visible (the reason `--isolate` is the default): {out:?}"
        );
        let out = run(&ws, &policy, &format!("echo x > {socket} 2>/dev/null && echo wrote || echo refused"));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("refused"),
            "and still not writable: {out:?}"
        );
    }

    // 4. The sandbox's `/run` is its own and dies with it: a command may still keep a lock or a pid
    //    file there (it is the command's own tmpfs, granted write beside the mount), and nothing it
    //    writes is the host's.
    let out = run_isolated(&ws, &policy, "echo x > /run/probe 2>/dev/null && echo wrote || echo refused", None, None);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("wrote"),
        "the sandbox's own runtime state is writable: {out:?}"
    );
    assert!(!std::path::Path::new("/run/probe").exists(), "and the host's /run is untouched");
}

#[test]
fn the_wrapper_blocks_writes_outside_the_workspace_but_allows_them_inside() {
    if !supported() {
        eprintln!("skipping: Landlock is not available on this kernel");
        return;
    }
    let root = scratch("write-confine");
    let ws = root.join("ws");
    let outside = root.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() }; // read everywhere, write only the workspace

    // Inside the workspace: writes succeed.
    let inside = run(&ws, &policy, "echo ok > inside.txt && cat inside.txt");
    assert!(inside.status.success(), "inside write works: {}", String::from_utf8_lossy(&inside.stderr));
    assert!(ws.join("inside.txt").exists());

    // Outside the workspace: the write is denied by the kernel.
    let escaped = run(&ws, &policy, &format!("echo nope > {}/escaped.txt", outside.display()));
    assert!(!escaped.status.success(), "outside write must fail: {:?}", String::from_utf8_lossy(&escaped.stderr));
    assert!(!outside.join("escaped.txt").exists(), "the outside file must not exist");

    // Outside reads stay allowed (the default policy reads everywhere).
    std::fs::write(outside.join("present.txt"), "hello").unwrap();
    let read = run(&ws, &policy, &format!("cat {}/present.txt", outside.display()));
    assert!(read.status.success(), "an outside read is allowed: {}", String::from_utf8_lossy(&read.stderr));
    assert_eq!(String::from_utf8_lossy(&read.stdout), "hello");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn blocking_the_root_falls_back_to_the_allow_list() {
    if !supported() {
        eprintln!("skipping: Landlock is not available on this kernel");
        return;
    }
    let root = scratch("read-allow-list");
    let ws = root.join("ws");
    let data = root.join("data");
    let other = root.join("other");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(data.join("public.txt"), "public").unwrap();
    std::fs::write(other.join("secret.txt"), "secret").unwrap();

    // "block /, allow <data>": blocking the root leaves nothing to enumerate, so this is the
    // allow-list shape — the general read is gone, the allow list keeps `data`, the system base
    // keeps bash running.
    let policy = PathPolicy { blocked: vec![PathBuf::from("/")], allow_read: vec![data.clone()], allow_list_only: false, private_homes: false };
    assert!(policy.validate().is_ok());

    let allowed = run(&ws, &policy, &format!("cat {}/public.txt", data.display()));
    assert!(allowed.status.success(), "the allowed path is readable: {}", String::from_utf8_lossy(&allowed.stderr));
    assert_eq!(String::from_utf8_lossy(&allowed.stdout), "public");

    // A path under neither the allow list nor the system base is unreadable.
    let denied = run(&ws, &policy, &format!("cat {}/secret.txt", other.display()));
    assert!(!denied.status.success(), "an ungranted outside read is denied");

    // The system base still works, or bash could not have started at all.
    let system = run(&ws, &policy, "command -v bash >/dev/null && /bin/true");
    assert!(system.status.success(), "the system base stays readable/executable: {}", String::from_utf8_lossy(&system.stderr));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_block_denies_only_the_blocked_subtree() {
    // The rule is "read everywhere that is not blocked": a block **subtracts**. It used to
    // switch the whole policy to allow-list mode, so blocking one directory made every other
    // outside path unreadable — which is what an operator experiences as "the sandbox blocks
    // everything". The workspace is never denied, and writes stay the workspace's business.
    if !supported() {
        eprintln!("skipping: Landlock is not available on this kernel");
        return;
    }
    let root = scratch("deny-list");
    let ws = root.join("ws");
    let data = root.join("data");
    let other = root.join("other");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(data.join("secret")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(data.join("public.txt"), "public").unwrap();
    std::fs::write(data.join("secret/hidden.txt"), "hidden").unwrap();
    std::fs::write(other.join("notes.txt"), "notes").unwrap();

    let policy = PathPolicy { blocked: vec![data.join("secret")], allow_read: vec![], allow_list_only: false, private_homes: false };
    assert!(policy.validate().is_ok());

    // The blocked subtree is denied…
    let blocked = run(&ws, &policy, &format!("cat {}/secret/hidden.txt", data.display()));
    assert!(!blocked.status.success(), "the blocked subtree is unreadable");
    // …while its siblings — including one under the *same* parent — stay readable.
    let sibling = run(&ws, &policy, &format!("cat {}/public.txt", data.display()));
    assert_eq!(String::from_utf8_lossy(&sibling.stdout), "public", "{}", String::from_utf8_lossy(&sibling.stderr));
    let elsewhere = run(&ws, &policy, &format!("cat {}/notes.txt", other.display()));
    assert_eq!(String::from_utf8_lossy(&elsewhere.stdout), "notes", "{}", String::from_utf8_lossy(&elsewhere.stderr));
    // The workspace is never denied — here it even sits inside the scratch root.
    let inside = run(&ws, &policy, "echo mine > inside.txt && cat inside.txt");
    assert_eq!(String::from_utf8_lossy(&inside.stdout).trim(), "mine");
    // Writes outside the workspace are still refused.
    let write_outside = run(&ws, &policy, &format!("echo x > {}/notes.txt", other.display()));
    assert!(!write_outside.status.success(), "an outside write is denied");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_directory_that_merely_contains_a_block_stays_listable() {
    // The two-tier grant, end to end. A block removes a subtree's *contents* — no file under
    // it opens — but Landlock's listing rights inherit downwards, so hiding the blocked entry
    // would also make its parent unlistable: `ls` of a directory nobody blocked, and of `/`
    // itself, answered `Permission denied` (the "I blocked one directory and now `ls` fails
    // above it" symptom). The listing tier keeps every directory navigable. The bound of what
    // a block can enforce is asserted here too, so it cannot drift silently: the blocked
    // entry's *name* stays visible.
    if !supported() {
        eprintln!("skipping: Landlock is not available on this kernel");
        return;
    }
    let root = scratch("listing-tier");
    let ws = root.join("ws");
    let data = root.join("data");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(data.join("secret")).unwrap();
    std::fs::write(data.join("public.txt"), "public").unwrap();
    std::fs::write(data.join("secret/hidden.txt"), "hidden").unwrap();

    let policy = PathPolicy { blocked: vec![data.join("secret")], allow_read: vec![], allow_list_only: false, private_homes: false };
    assert!(policy.validate().is_ok());

    // The directory that holds the block lists, and so does `/`.
    let listed = run(&ws, &policy, &format!("ls {}", data.display()));
    assert!(listed.status.success(), "a containing directory stays listable: {}", String::from_utf8_lossy(&listed.stderr));
    let names = String::from_utf8_lossy(&listed.stdout);
    assert!(names.contains("public.txt"), "{names}");
    assert!(names.contains("secret"), "the blocked entry's name stays visible — Landlock cannot hide it: {names}");
    let root_list = run(&ws, &policy, "ls / >/dev/null && echo listed");
    assert_eq!(String::from_utf8_lossy(&root_list.stdout).trim(), "listed", "{}", String::from_utf8_lossy(&root_list.stderr));

    // But no file under the block can be opened, and the tier grants no write anywhere new.
    let inside = run(&ws, &policy, &format!("cat {}/secret/hidden.txt", data.display()));
    assert!(!inside.status.success(), "no file under a blocked path may be opened");
    assert!(String::from_utf8_lossy(&inside.stderr).contains("Permission denied"), "{}", String::from_utf8_lossy(&inside.stderr));
    let write = run(&ws, &policy, &format!("echo x > {}/secret/created.txt", data.display()));
    assert!(!write.status.success(), "and nothing may be created under it");
    // Listing the blocked directory itself works too (names only) — the same bound, one level in.
    let blocked_names = run(&ws, &policy, &format!("ls {}/secret", data.display()));
    assert!(blocked_names.status.success(), "listing inherits downwards: {}", String::from_utf8_lossy(&blocked_names.stderr));
    assert!(String::from_utf8_lossy(&blocked_names.stdout).contains("hidden.txt"));

    // Without the tier, the very same listing is refused — this is what it exists to remove.
    let without = run_without_listing(&ws, &policy, &format!("ls {}", data.display()));
    assert!(!without.status.success(), "the read tier alone cannot list a directory that contains a block");
    assert!(String::from_utf8_lossy(&without.stderr).contains("Permission denied"), "{}", String::from_utf8_lossy(&without.stderr));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_block_keeps_name_resolution_working() {
    // Landlock restricts *filesystem* access only: the network (sockets, `connect()`) is not
    // something it can touch. But name resolution reads files — `/etc/resolv.conf` is a symlink
    // into `/run` on a systemd-resolved host, and glibc's resolver modules live under `/usr`
    // and talk to sockets in `/run` — so a read base without `/run` produced a sandbox that
    // looked like "no internet": `getent hosts` empty, `curl https://…` unresolvable, while a
    // `curl` to a raw IP worked. This is the guard: the resolver keeps working under the
    // strictest read policy, and the write restriction stays in force in the same run.
    if !supported() {
        eprintln!("skipping: Landlock is not available on this kernel");
        return;
    }
    let root = scratch("resolver");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // "block /": the system base and the workspace, nothing else.
    let policy = PathPolicy { blocked: vec![PathBuf::from("/")], allow_read: vec![], allow_list_only: false, private_homes: false };
    assert!(policy.validate().is_ok(), "blocking / with an empty allow list is a valid policy");

    let resolv = run(&ws, &policy, "cat /etc/resolv.conf >/dev/null && echo readable");
    assert!(
        resolv.status.success(),
        "the resolver's configuration stays readable: {}",
        String::from_utf8_lossy(&resolv.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&resolv.stdout).trim(), "readable");

    // The runtime state a resolver may use as well (systemd-resolved, nscd, avahi/mDNS).
    for directory in ["/run", "/run/systemd/resolve", "/run/nscd", "/run/avahi-daemon"] {
        if Path::new(directory).is_dir() {
            let probe = run(&ws, &policy, &format!("ls {directory} >/dev/null && echo listed"));
            assert!(
                probe.status.success(),
                "{directory} stays readable, or name resolution can fail: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
        }
    }

    // …and the write restriction is unchanged by any of this.
    let outside = root.join("outside.txt");
    let denied = run(&ws, &policy, &format!("touch {}", outside.display()));
    assert!(!denied.status.success(), "writes outside the workspace stay denied");
    assert!(!outside.exists(), "the denied write created nothing");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fail_closed_when_the_workspace_does_not_exist() {
    // A missing workspace must never run the command: exit 125, nothing executed.
    let root = scratch("missing-ws");
    let missing = root.join("does-not-exist");
    let marker = root.join("marker.txt");
    let status = Command::new(WRAPPER)
        .args(["--workspace", missing.to_str().unwrap(), "--", "bash", "-c", &format!("touch {}", marker.display())])
        .status()
        .expect("spawn wrapper");
    assert_eq!(status.code(), Some(125), "the wrapper refuses without a sandbox");
    assert!(!marker.exists(), "the command never ran");
    let _ = std::fs::remove_dir_all(&root);
}

// --- `--isolate`: the process-side boundary (namespaces, /dev, /proc) --------
//
// These exercise the reference-parity profile the bash tools now run under: user, mount and
// PID namespaces, a fresh `/dev`, a fresh `/proc`, and the session's own `/tmp` and
// `/dev/shm` when the session's desktop runtime exists
// (`specs/new-feature-fs-redirection.md`). Every one of them was verified by hand against
// `unshare --user --map-root-user --mount --pid --fork` before being written down.

/// Run the wrapper with `--isolate` (+ optional session directories) and a bash script.
fn run_isolated(workspace: &Path, policy: &PathPolicy, script: &str, tmp: Option<&Path>, shm: Option<&Path>) -> Output {
    run_isolated_env(workspace, policy, script, tmp, shm, &[])
}

/// [`run_isolated`] with extra environment (what the harness sets for a session's commands:
/// `DISPLAY` and `XAUTHORITY`).
fn run_isolated_env(
    workspace: &Path,
    policy: &PathPolicy,
    script: &str,
    tmp: Option<&Path>,
    shm: Option<&Path>,
    envs: &[(&str, &str)],
) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    if let Some(tmp) = tmp {
        args.push("--tmp".into());
        args.push(tmp.to_string_lossy().into_owned());
    }
    if let Some(shm) = shm {
        args.push("--shm".into());
        args.push(shm.to_string_lossy().into_owned());
    }
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER)
        .args(&args)
        .envs(envs.iter().copied())
        .current_dir(workspace)
        .output()
        .expect("spawn the wrapper")
}

/// A command may build its **own** nested user namespace, and "root" inside it is the operator
/// outside it.
///
/// Reported as a failure first: *"permission denied to set /proc/self/uid_map"* — the sandbox's
/// Landlock ruleset grants only read on `/proc`, so the write never reached the kernel's mapping rules
/// (even `/proc/self/comm`, which needs no capability, was refused). The three files are granted now,
/// and this test pins both halves of the bargain: the nested namespace maps, **and** what it creates
/// belongs to the operator on this side. The second half is the one that matters, and it holds by the
/// kernel's own rule — an unprivileged process may write exactly one line mapping its own uid, so the
/// nested `0` is this uid under another name.
#[test]
fn a_nested_user_namespace_is_mapped_and_creates_the_operators_own_files() {
    if !isolation_supported() {
        return;
    }
    let dir = scratch("nested-userns");
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(
        &dir,
        &policy,
        "unshare -Ur sh -c 'id -u; touch made-by-root.txt; chown 0:0 made-by-root.txt; ls -ln'          && echo NESTED-OK || echo NESTED-FAILED",
        None,
        None,
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stdout.contains("NESTED-OK"), "a nested user namespace could not be mapped: {stdout}{stderr}");
    assert_eq!(stdout.lines().next(), Some("0"), "inside the nested namespace the command is root: {stdout}");
    assert!(stdout.contains(" 0 0 "), "and the file it made looks root-owned in there: {stdout}");

    // …and out here it is the operator's, because the kernel stores the id of the namespace that owns
    // the real file, not the name the nested namespace gave it.
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(dir.join("made-by-root.txt")).expect("the file the nested root created");
    // SAFETY: `getuid` reads this process's own uid and cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_eq!(meta.uid(), uid, "the host owner is unchanged: nested `root` is this uid's other name");
    assert_ne!(meta.uid(), 0, "a nested namespace never creates a host-root file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The startup gate: a deployment whose host can make a command's namespaces passes it, and the
/// gate runs the **real** wrapper with the flags a network join uses, so a wrong flag or a missing
/// device is caught at boot rather than by every command.
#[test]
fn the_startup_probe_accepts_a_host_that_can_join_the_workspace_network() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    if !harness_bash_tools::vmnet::tap_available() {
        eprintln!("skipping: {} cannot be opened", harness_bash_tools::vmnet::TAP_DEVICE);
        return;
    }
    harness_bash_tools::vmnet::check_workspace_network()
        .expect("this host can give a command the workspace network");
}

/// A command may write its **own thread name**, because drivers do.
///
/// Reported from a GPU-enabled workspace as `cuInit() → 304 (CUDA_ERROR_OPERATING_SYSTEM)`: the device
/// nodes were bound and `nvidia-smi` worked, but NVIDIA's `libcuda` names its threads before it will
/// initialise — `open("/proc/self/task/<tid>/comm", O_WRONLY|O_CREAT|O_TRUNC)` — and the sandbox's
/// Landlock grant for its own `/proc` was `WriteFile`-only. Landlock checks what an `open` *asks for*
/// before the filesystem sees it, so the `O_CREAT`/`O_TRUNC` were refused and the driver gave up.
/// `sh`'s `>` redirection opens with exactly those flags, which is why this pins the whole class.
#[test]
fn a_command_can_write_its_own_thread_name() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let dir = scratch("proc-comm");
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(
        &dir,
        &policy,
        "echo sandboxed > /proc/self/task/$$/comm && echo COMM-OK || echo COMM-FAILED",
        None,
        None,
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stdout.contains("COMM-OK"),
        "a command must be able to name its own thread (a driver does, before it will initialise): {stdout}{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// CUDA initialises inside a GPU workspace: the end-to-end check the operator asked for.
///
/// The two tests above prove the nodes are bound and the thread name is writable; this one runs a real
/// `cuInit` in the sandbox, which is only true when everything the driver needs is in place. It
/// compiles a 12-line probe with the host's CUDA headers and skips where there is no GPU, no compiler
/// or no headers — the case the harness has to survive is a GPU-less host, not a GPU-less test.
#[test]
fn cuda_initialises_inside_a_gpu_workspace() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    if !Path::new("/dev/nvidiactl").exists() {
        eprintln!("skipping: no NVIDIA device nodes on this host");
        return;
    }
    let Some(cuda_include) = ["/usr/local/cuda/include", "/usr/include"].iter().map(PathBuf::from).find(|dir| dir.join("cuda.h").is_file()) else {
        eprintln!("skipping: no cuda.h on this host");
        return;
    };
    // The linker's own paths first (a distribution's `libcuda.so` dev symlink lives in
    // `/usr/lib/x86_64-linux-gnu`), then a CUDA toolkit layout.
    let lib_dirs: Vec<Option<PathBuf>> = vec![
        None,
        Some(PathBuf::from("/usr/local/cuda/lib64")),
        Some(PathBuf::from("/usr/lib/x86_64-linux-gnu")),
    ];
    let root = scratch("cuda-init");
    let source = root.join("cutest.c");
    let binary = root.join("cutest");
    std::fs::write(
        &source,
        "#include <cuda.h>\n#include <stdio.h>\nint main(void){CUresult r=cuInit(0);printf(\"cuInit -> %d\\n\",(int)r);if(r==0){int n=0;if(cuDeviceGetCount(&n)==0&&n>0){CUdevice d;char name[128]={0};cuDeviceGet(&d,0);cuDeviceGetName(name,sizeof(name),d);printf(\"device 0 -> %s\\n\",name);}else printf(\"no devices\\n\");}return r==0?0:1;}\n",
    )
    .expect("the probe source");
    let mut built_ok = false;
    let mut failure = String::new();
    for lib_dir in lib_dirs.iter() {
        let mut build = Command::new("cc");
        build.arg("-o").arg(&binary).arg(&source).arg(format!("-I{}", cuda_include.display()));
        if let Some(dir) = lib_dir {
            build.arg("-L").arg(dir);
        }
        match build.arg("-lcuda").output() {
            Ok(out) if out.status.success() => {
                built_ok = true;
                break;
            }
            Ok(out) => failure = String::from_utf8_lossy(&out.stderr).into_owned(),
            Err(err) => {
                eprintln!("skipping: no compiler for the CUDA probe: {err}");
                return;
            }
        }
    }
    if !built_ok {
        eprintln!("skipping: the CUDA probe did not link: {failure}");
        return;
    }
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_with_gpu(&root, &policy, Path::new("/dev"), "render,nvidia", "./cutest");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stdout.contains("cuInit -> 0"),
        "CUDA must initialise in a workspace that was granted the GPU: {stdout}{stderr}"
    );
    assert!(stdout.contains("device 0 -> NVIDIA"), "and name the card: {stdout}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Whether `--isolate` can run here (Ubuntu 24.04 refuses user namespaces to unconfined
/// programs unless the wrapper has an AppArmor profile, and some containers forbid them).
fn isolation_supported() -> bool {
    let root = scratch("isolate-probe");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(&root, &policy, "true", None, None);
    let _ = std::fs::remove_dir_all(&root);
    out.status.code() != Some(125)
}

#[test]
fn killing_the_wrapper_takes_the_isolated_command_with_it() {
    // What the machine manager does when a machine is stopped: it kills the wrapper it spawned. The
    // wrapper forks a PID-namespace init and *that* forks the command (QEMU), so killing the wrapper
    // alone used to orphan the init and the machine — which kept the target disk locked
    // (`Failed to get "write" lock` on the next start, found live). `PR_SET_PDEATHSIG` in the init is
    // what closes it: SIGKILL cannot be caught, so no handler could.
    //
    // The command beats like a heart into a file of its own; the heartbeat has to stop.
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("die-with-supervisor");
    let beat = root.join("heartbeat.txt");
    // The argv a real launch uses: the workspace, the policy's read roots, `--isolate`, then bash.
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let mut args: Vec<String> = vec!["--workspace".into(), root.to_string_lossy().into_owned()];
    for read in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(read.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    args.push("--".into());
    args.extend([
        "bash".into(),
        "-c".into(),
        format!("while :; do echo tick >> {}; sleep 0.2; done", beat.to_string_lossy()),
    ]);
    let mut wrapper = Command::new(WRAPPER)
        .args(&args)
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the wrapper");

    // It is alive: the heartbeat grows.
    let first = wait_for_heartbeat(&beat, 0, std::time::Duration::from_secs(10));
    let growing = wait_for_heartbeat(&beat, first, std::time::Duration::from_secs(5));
    assert!(growing > first, "the command should be running ({first} -> {growing})");

    // Kill the wrapper the way `stop` does — SIGKILL, no signal it can relay.
    unsafe { libc::kill(wrapper.id() as libc::pid_t, libc::SIGKILL) };
    let _ = wrapper.wait();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let after = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let later = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
    assert_eq!(
        after, later,
        "the command outlived the wrapper that was killed: the namespace init must die with it",
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Wait until `beat` is bigger than `at_least`, and answer its size (0 when it never is).
fn wait_for_heartbeat(beat: &Path, at_least: u64, timeout: std::time::Duration) -> u64 {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let size = std::fs::metadata(beat).map(|meta| meta.len()).unwrap_or(0);
        if size > at_least || std::time::Instant::now() >= deadline {
            return size;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn isolation_gives_the_command_its_own_pid_namespace_and_proc() {
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    let root = scratch("isolate-pidns");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    // The command is not init (PID 1), so its default-action signals still work; init is
    // the wrapper's first child and reaps on its behalf.
    let out = run_isolated(&root, &policy, "echo pid=$$; ls /proc | grep -c '^[0-9]'", None, None);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("pid=2"), "the command is PID 2, not init: {text}");
    let pids: u32 = text.lines().last().unwrap_or("0").trim().parse().unwrap_or(0);
    assert!(pids < 12, "a fresh /proc shows only this namespace's processes, saw {pids}");

    // A host process is unreachable: PID 1 of the host namespace cannot be named through
    // /proc, which is what closes the `/proc/<pid>/root` route around the mounts.
    let host_pid = std::process::id();
    let probe = run_isolated(&root, &policy, &format!("ls /proc/{host_pid}"), None, None);
    assert!(!probe.status.success(), "the host's own pid must not be visible in the sandbox");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn isolation_creates_a_minimal_dev_and_a_private_shm() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-dev");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(
        &root,
        &policy,
        "ls /dev | tr '\\n' ' '; echo; stat -c %a /dev/shm; cat /dev/urandom | head -c 4 | wc -c",
        None,
        None,
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("null") && text.contains("urandom"), "the nodes a shell needs are there: {text}");
    assert!(!text.contains("nvidia"), "no host device tree: {text}");
    assert!(text.contains("\n1777\n") || text.contains("1777"), "a fresh /dev/shm is world-writable: {text}");
    assert!(text.lines().any(|line| line.trim() == "4"), "randomness reads: {text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_command_can_open_dev_tty_only_through_a_terminal_it_owns_itself() {
    // The bug this pins: OpenSSH's `read_passphrase` — which is how `sshpass` feeds a password —
    // opens `/dev/tty` to read it, so a fresh `/dev` that dropped the node made every `ssh`
    // password prompt fail with "No such device or address" no matter what was typed into it. The
    // wrapper now binds the node even when it has no controlling terminal to stat it through, and
    // this test holds both halves of that fix at once:
    //
    //   1. the node is present, and
    //   2. it opens for a command that brought a terminal of its own (the position `sshpass` puts
    //      `ssh` in), while a command with no terminal of its own still gets `ENXIO` — the sandbox
    //      must never hand the operator's terminal to a command. That is why the wrapper `setsid`s
    //      before `exec`: with a ctty inherited, `/dev/tty` would be the operator's own terminal and
    //      no filesystem rule could close that route back out of the sandbox.
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-tty");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };

    // No controlling terminal: the node is there but cannot be opened.
    let plain = run_isolated(
        &root,
        &policy,
        "test -c /dev/tty || { echo missing-node; exit 9; }; : < /dev/tty 2>/dev/null; echo rc=$?",
        None,
        None,
    );
    let plain_text = String::from_utf8_lossy(&plain.stdout).into_owned();
    assert!(!plain_text.contains("missing-node"), "the wrapper binds /dev/tty with no ctty: {plain_text}");
    assert!(plain_text.contains("rc=1"), "a command with no ctty must not open /dev/tty: {plain_text}");

    // `script` allocates a pty, makes it the child's controlling terminal and runs the child on it.
    if !run_isolated(&root, &policy, "command -v script >/dev/null", None, None).status.success() {
        eprintln!("skipping the ownership half: this host has no `script` to build a pty with");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let owns = run_isolated(
        &root,
        &policy,
        "script -qec ': < /dev/tty && echo tty-owned' /dev/null",
        None,
        None,
    );
    let owns_text = String::from_utf8_lossy(&owns.stdout).into_owned();
    assert!(
        owns_text.contains("tty-owned"),
        "a command that owns a pty can open /dev/tty: {owns_text}{}",
        String::from_utf8_lossy(&owns.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A fixture device tree: regular files standing in for device nodes (the wrapper binds by path and
/// never opens the driver, so a fixture exercises exactly the code that matters).
fn device_fixture(root: &Path, files: &[&str]) -> PathBuf {
    let dev = root.join("dev");
    for file in files {
        let path = dev.join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("fixture dir");
        // A **character device**, like the real `/dev` (mapped to `/dev/null`'s numbers, so opening
        // it read-write is meaningful). A regular file is the fallback where `mknod` is not
        // permitted — and it is what every fixture here used to be, which is how the enumeration came
        // to filter real device nodes out with `is_file()` while these tests stayed green.
        let made = unsafe {
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("a path");
            libc::mknod(name.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(1, 3)) == 0
        };
        if !made {
            std::fs::write(&path, b"").expect("fixture node");
        }
    }
    dev
}

/// Run the wrapper with `--gpu-classes` and a fixture device root.
fn run_with_gpu(workspace: &Path, policy: &PathPolicy, dev_root: &Path, classes: &str, script: &str) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    args.push("--gpu-classes".into());
    args.push(classes.into());
    args.push("--dev-root".into());
    args.push(dev_root.to_string_lossy().into_owned());
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER).args(&args).current_dir(workspace).output().expect("spawn the wrapper")
}

#[test]
fn a_gpu_workspace_sees_the_device_and_a_plain_one_does_not() {
    // The whole feature in one test, and the negative half is the important one: a command's private
    // `/dev` has no GPU node unless its workspace's switch asked for one. `--dev-root` points the
    // enumeration at a fixture because this host has no `/dev/dri` — which is also the case the
    // switch has to survive (a GPU workspace on a GPU-less host binds what exists: nothing).
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("gpu-devices");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let dev = device_fixture(&root, &["dri/renderD128", "dri/renderD129", "dri/card0", "nvidiactl", "kfd"]);

    // With the render class: the render nodes are there, the card node is not, and the command can
    // open its device read-write (the grant Landlock carries for exactly this).
    let out = run_with_gpu(
        &root,
        &policy,
        &dev,
        "render",
        "echo \"listing: $(ls /dev/dri | tr '\\n' ' ')\"; for n in /dev/dri/renderD128 /dev/dri/card0; do if : > \"$n\" 2>/dev/null; then echo \"$n writable\"; else echo \"$n unwritable\"; fi; done",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The *listing* is what says which nodes were bound: the assertion is about those names, not
    // about the word appearing anywhere in the output.
    let listing = text.lines().find(|line| line.starts_with("listing: ")).unwrap_or_default();
    assert!(listing.contains("renderD128") && listing.contains("renderD129"), "{text}");
    assert!(!listing.contains("card"), "a card node must never be bound: {listing}");
    assert!(text.contains("/dev/dri/renderD128 writable"), "and it is usable: {text}");
    assert!(text.contains("/dev/dri/card0 unwritable"), "the card node is not even there: {text}");

    // With the NVIDIA class on a host whose only nodes are render/kfd: nothing is bound, because the
    // classes name what may be bound and a host that has none of it gives none.
    let out = run_with_gpu(&root, &policy, &dev, "nvidia", "ls /dev/dri 2>&1 | head -1; ls /dev/nvidiactl 2>&1 | head -1");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("No such file"), "an empty class binds nothing: {text}");

    // And no flag at all — every workspace that has not switched GPU access on.
    let out = run_isolated(&root, &policy, "ls /dev/dri 2>&1 | head -1; ls /dev/nvidiactl 2>&1 | head -1", None, None);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        text.matches("No such file").count() == 2,
        "without the switch there is no GPU node at all: {text}",
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The **real** device tree, on a host that has one: a workspace granted a GPU class must see the
/// host's own nodes, and a real tool must be able to use them.
///
/// The test above proves the rule against a fixture. This one proves the harness on a machine with a
/// GPU — the operator's case, where a workspace with `gpu: true` ran a command that saw no
/// `/dev/nvidia*` at all and `nvidia-smi` could not reach the driver. It skips where the host has no
/// GPU to bind.
#[test]
fn a_gpu_workspace_sees_the_hosts_own_gpu_devices() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let node_names = |dir: &str| -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    let render: Vec<String> = node_names("/dev/dri").into_iter().filter(|name| name.starts_with("renderD")).collect();
    let nvidia: Vec<String> = node_names("/dev")
        .into_iter()
        .filter(|name| name == "nvidiactl" || name == "nvidia-uvm" || name == "nvidia-uvm-tools"
            || (name.starts_with("nvidia") && name[6..].chars().all(|c| c.is_ascii_digit()) && name.len() > 6))
        .collect();
    if render.is_empty() && nvidia.is_empty() {
        eprintln!("skipping: this host has no GPU device nodes to grant");
        return;
    }
    let root = scratch("gpu-host-devices");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this suite
    // is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_with_gpu(
        &root,
        &policy,
        Path::new("/dev"),
        "render,nvidia",
        "ls /dev; echo '--dri--'; ls /dev/dri; echo '--smi--'; nvidia-smi -L 2>&1 | head -1",
    );
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("GPU grant on this host:\n{text}");
    for name in render.iter().chain(nvidia.iter()) {
        assert!(text.contains(name.as_str()), "the host's {name} is bound into the sandbox: {text}");
    }
    assert!(
        !text.contains("card0") && !text.contains("card1"),
        "a card node (DRM master, modeset) must never be granted: {text}"
    );
    if Path::new("/usr/bin/nvidia-smi").exists() || Path::new("/bin/nvidia-smi").exists() {
        assert!(
            text.contains("GPU 0:"),
            "the CUDA driver is reachable from inside the sandbox (nvidia-smi lists the GPU): {text}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Run the wrapper with `--device`/`--device-readonly` grants and a fixture device root.
fn run_with_devices(
    workspace: &Path,
    policy: &PathPolicy,
    dev_root: &Path,
    devices: &[(PathBuf, bool)],
    isolate: bool,
    script: &str,
) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    if isolate {
        args.push("--isolate".into());
    }
    for (path, writable) in devices {
        args.push(if *writable { "--device".into() } else { "--device-readonly".into() });
        args.push(path.to_string_lossy().into_owned());
    }
    args.push("--dev-root".into());
    args.push(dev_root.to_string_lossy().into_owned());
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER).args(&args).current_dir(workspace).output().expect("spawn the wrapper")
}

#[test]
fn a_named_device_grant_is_bound_with_the_access_it_was_given() {
    // The VM feature's one device: QEMU opens `/dev/kvm` read-write, and a sandboxed process sees no
    // device node unless it was granted one by name (`specs/qemu-vms-specs.md` §3.4, §8). The fixture
    // stands in for the node because a regular file exercises exactly the same bind + Landlock path.
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("named-device");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let dev = device_fixture(&root, &["kvm", "net/tun"]);
    let kvm = dev.join("kvm");

    // Granted read-write: the node is there and the program can write it (which is what `KVM_*`
    // ioctls need).
    let out = run_with_devices(
        &root,
        &policy,
        &dev,
        &[(kvm.clone(), true)],
        true,
        "if : > /dev/kvm 2>/dev/null; then echo 'kvm writable'; else echo 'kvm unwritable'; fi; ls /dev/net 2>&1 | head -1",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("kvm writable"), "{text}");
    assert!(text.contains("No such file"), "a device nobody granted is not there: {text}");

    // Granted read-only: bound, readable, not writable.
    let out = run_with_devices(
        &root,
        &policy,
        &dev,
        &[(kvm.clone(), false)],
        true,
        "cat /dev/kvm >/dev/null 2>&1 && echo 'kvm readable'; if : > /dev/kvm 2>/dev/null; then echo 'kvm writable'; else echo 'kvm unwritable'; fi",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("kvm readable"), "{text}");
    assert!(text.contains("kvm unwritable"), "a read-only grant is not a write grant: {text}");

    // A grant implies the namespaces: a fresh `/dev` is the only reason the node is at that path at
    // all, so a caller that forgets `--isolate` still gets one rather than the host's whole `/dev`.
    let out = run_with_devices(
        &root,
        &policy,
        &dev,
        &[(kvm.clone(), true)],
        false,
        "if : > /dev/kvm 2>/dev/null; then echo 'kvm writable'; else echo 'kvm unwritable'; fi",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("kvm writable"), "a device grant brings the private /dev with it: {text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_real_device_node_is_granted_not_just_a_regular_file() {
    // The fixture above is made of **regular files**, and that hid a regression for as long as it
    // existed: the writable tier was filtered with `is_dir() || is_file()`, so the wrapper bound the
    // device node into the sandbox's private `/dev` and then Landlock refused to let anything open it
    // (`a character device is neither`). QEMU got `/dev/kvm` at the right path and `Permission
    // denied` on `KVM_*`; a GPU render node would have done the same. This test uses the *host's* real
    // node, and skips on a host that has none.
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let real = Path::new("/dev/kvm");
    if !real.exists() {
        eprintln!("note: no /dev/kvm on this host; the unit test covers the node-kind filter");
        return;
    }
    let root = scratch("real-device");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };

    // Read-write: the node is bound and openable, which is what `-accel kvm` needs.
    if !read_write_ok(real) {
        eprintln!("note: /dev/kvm is not openable read-write for this user; the grant cannot be observed here");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let out = run_with_devices(
        &root,
        &policy,
        Path::new("/dev"),
        &[(real.to_path_buf(), true)],
        true,
        "if exec 9<>/dev/kvm 2>/dev/null; then echo 'kvm openable'; else echo 'kvm denied'; fi",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("kvm openable"), "a granted device node must be openable after the bind: {text}");

    // Read-only: readable, not openable read-write (`--device-readonly` is `O_RDONLY`).
    let out = run_with_devices(
        &root,
        &policy,
        Path::new("/dev"),
        &[(real.to_path_buf(), false)],
        true,
        "if exec 9</dev/kvm 2>/dev/null; then echo 'kvm readable'; else echo 'kvm unreadable'; fi; \
         if exec 9<>/dev/kvm 2>/dev/null; then echo 'kvm writable'; else echo 'kvm unwritable'; fi",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("kvm readable"), "{text}");
    assert!(text.contains("kvm unwritable"), "a read-only grant is not a write grant: {text}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Whether this process can open a path read-write at all (the host's own answer, before the sandbox).
fn read_write_ok(path: &Path) -> bool {
    std::fs::OpenOptions::new().read(true).write(true).open(path).is_ok()
}

#[test]
fn a_named_device_outside_the_device_root_is_refused() {
    // The bind target is inside the sandbox's own `/dev` tree, so a grant that names a path outside
    // the device root is a usage error rather than a mount somewhere unexpected.
    let root = scratch("named-device-outside");
    let outside = root.join("not-a-device");
    std::fs::write(&outside, b"").expect("a fixture file");
    let dev = device_fixture(&root, &["kvm"]);
    let out = Command::new(WRAPPER)
        .args(["--workspace", root.to_string_lossy().as_ref(), "--isolate", "--device"])
        .arg(&outside)
        .args(["--dev-root"])
        .arg(&dev)
        .args(["--", "true"])
        .output()
        .expect("spawn the wrapper");
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "a usage error: {text}");
    assert!(text.contains("outside the device root"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unknown_gpu_class_is_refused_rather_than_ignored() {
    // A typo in the ceiling must not silently disable the feature (or silently enable a class).
    let root = scratch("gpu-typo");
    let dev = device_fixture(&root, &["dri/renderD128"]);
    let out = Command::new(WRAPPER)
        .args(["--workspace", root.to_string_lossy().as_ref(), "--isolate", "--gpu-classes", "cuda", "--dev-root"])
        .arg(&dev)
        .args(["--", "true"])
        .output()
        .expect("spawn the wrapper");
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "a usage error: {text}");
    assert!(text.contains("not a GPU class"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_session_tmp_is_private_empty_and_bounded_to_its_directory() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-session-tmp");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let session_tmp = root.join("rt/tmp");
    let session_shm = root.join("rt/shm");
    std::fs::create_dir_all(&session_tmp).unwrap();
    std::fs::create_dir_all(&session_shm).unwrap();

    // A marker in the host's /tmp must not be reachable from a session that has its own.
    let host_marker = Path::new("/tmp").join(format!("harness-sandbox-test-{}", std::process::id()));
    std::fs::write(&host_marker, "host").unwrap();

    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(
        &ws,
        &policy,
        "echo inside > /tmp/session-file; touch /dev/shm/segment; cat /tmp/* 2>/dev/null | tr -d '\\n'",
        Some(&session_tmp),
        Some(&session_shm),
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The write landed in the session's directory, not in the host's /tmp…
    assert_eq!(std::fs::read_to_string(session_tmp.join("session-file")).unwrap(), "inside\n");
    assert!(session_shm.join("segment").exists(), "the session's /dev/shm is the sandbox's /dev/shm");
    let host_after: Vec<String> = std::fs::read_dir("/tmp").unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(!host_after.iter().any(|name| name == "session-file"), "nothing leaked into the host /tmp");
    // …and the host's /tmp is not visible inside it.
    let listing = run_isolated(&ws, &policy, "ls -A /tmp", Some(&session_tmp), Some(&session_shm));
    let names = String::from_utf8_lossy(&listing.stdout);
    assert!(!names.contains("harness-sandbox-test-"), "the host's /tmp is hidden: {names}");
    std::fs::remove_file(&host_marker).ok();

    // The workspace is still the other writable place, and nothing else is.
    let outside = root.join("outside.txt");
    let denied = run_isolated(&ws, &policy, &format!("touch {}", outside.display()), Some(&session_tmp), Some(&session_shm));
    assert!(!denied.status.success(), "writes outside the workspace and the session dirs stay denied");
    assert!(!outside.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_session_directory_that_does_not_exist_refuses_the_command() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-missing-tmp");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let marker = root.join("marker.txt");
    let out = run_isolated(
        &root,
        &policy,
        &format!("touch {}", marker.display()),
        Some(&root.join("no-such-session-dir")),
        None,
    );
    assert_eq!(out.status.code(), Some(125), "a missing session dir is fail-closed");
    assert!(!marker.exists(), "the command never ran");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_isolated_command_keeps_the_operators_uid_and_pw_dir() {
    // The operator's rule: *"the sandbox user id is supposed to be the same as the normal user to avoid
    // creating files our user has no access"*. It is also what makes `git clone git@github.com:…` work
    // at all: `ssh` and `git` expand `~` through `getpwuid(getuid())->pw_dir`, and while the namespace
    // mapped the operator to **root** an isolated command looked for `/root/.ssh/known_hosts` — a path
    // the sandbox grants nothing — so the clone died with *Host key verification failed* while the
    // operator's own readable `~/.ssh` (key, `known_hosts`, `config`) sat there unused. Measured here:
    // the uid inside is the uid outside, and the passwd database names the operator's home.
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-uid");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    // SAFETY: `getuid` takes no arguments and cannot fail.
    let outside = unsafe { libc::getuid() };
    let home = std::env::var("HOME").expect("the operator has a home");
    let out = run_isolated(
        &root,
        &policy,
        &format!("id -u; getent passwd $(id -u) | cut -d: -f6; printf '%s' \"$HOME\""),
        None,
        None,
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    assert_eq!(lines.first().copied(), Some(outside.to_string().as_str()), "the uid inside is the uid outside: {text:?}");
    assert_eq!(lines.get(1).copied(), Some(home.as_str()), "and the passwd database names the operator's home: {text:?}");
    assert_eq!(lines.get(2).copied(), Some(home.as_str()), "$HOME is still the operator's: {text:?}");

    // …which is what a file the command creates is: the operator's own, wherever the sandbox let it
    // write, so nothing it leaves behind needs a `sudo` to clean up.
    let inside = root.join("created-inside");
    run_isolated(&root, &policy, &format!("touch {}", inside.display()), None, None);
    let created = std::fs::metadata(&inside).expect("the command created the file");
    use std::os::unix::fs::MetadataExt as _;
    assert_eq!(created.uid(), outside, "a file the command creates belongs to the operator");
    assert!(std::fs::OpenOptions::new().append(true).open(&inside).is_ok(), "and the operator can write it");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn isolation_preserves_the_exit_status_and_the_session_is_not_needed() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("isolate-status");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    assert_eq!(run_isolated(&root, &policy, "exit 42", None, None).status.code(), Some(42));
    assert_eq!(run_isolated(&root, &policy, "kill -9 $$", None, None).status.code(), Some(137));
    let _ = std::fs::remove_dir_all(&root);
}

// --- the session's own X server, from inside the sandbox ------------------------
//
// The screen is main-application state (spec §7.7): the harness creates it once, and a command's
// sandbox mounts the session's runtime directory as `/tmp`, where the server's socket and the
// cookie that admits a client live. These tests run the real wrapper, so they exercise the whole
// path a graphical command takes: `DISPLAY=:0` → `/tmp/.X11-unix/X0` → our own server.

/// Whether the X clients these tests drive are installed.
fn x_clients_available() -> bool {
    let has = |name: &str| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|dir| dir.join(name).is_file())
    };
    has("xsetroot") && has("xdpyinfo")
}

/// Run the wrapper with the display guard, the way a command runs.
fn run_guarded(workspace: &Path, policy: &PathPolicy, script: &str) -> Output {
    run_guarded_env(workspace, policy, script, None, None, &[])
}

/// [`run_guarded`] with the session's directories and extra environment.
fn run_guarded_env(
    workspace: &Path,
    policy: &PathPolicy,
    script: &str,
    tmp: Option<&Path>,
    shm: Option<&Path>,
    envs: &[(&str, &str)],
) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned(), "--isolate".into(), "--guard-display".into()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    if let Some(tmp) = tmp {
        args.push("--tmp".into());
        args.push(tmp.to_string_lossy().into_owned());
    }
    if let Some(shm) = shm {
        args.push("--shm".into());
        args.push(shm.to_string_lossy().into_owned());
    }
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER)
        .args(&args)
        .envs(envs.iter().copied())
        .current_dir(workspace)
        .output()
        .expect("spawn the wrapper")
}

/// Run the wrapper with `--isolate --unshare-net`, optionally with extra environment.
fn run_private_network(workspace: &Path, policy: &PathPolicy, script: &str, envs: &[(&str, &str)]) -> Output {
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned(), "--isolate".into(), "--unshare-net".into()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    Command::new(WRAPPER)
        .args(&args)
        .envs(envs.iter().copied())
        .current_dir(workspace)
        .output()
        .expect("spawn the wrapper")
}

/// A fake "host" X server listening on the **abstract** name for one display number.
///
/// This is the socket an X server also creates, the one no mount can hide and Landlock cannot deny,
/// and the reason the display guard exists. `xdpyinfo` tries it before the pathname socket, so a
/// connection here is proof a command reached a display that is not the session's.
struct AbstractX11 {
    accepted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    fd: libc::c_int,
}

impl AbstractX11 {
    fn bind(display: u32) -> AbstractX11 {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let accepted = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "a unix socket");
        let name = format!("/tmp/.X11-unix/X{display}");
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (index, byte) in name.bytes().enumerate() {
            address.sun_path[index + 1] = byte as libc::c_char;
        }
        let length = (std::mem::size_of::<libc::sa_family_t>() + 1 + name.len()) as libc::socklen_t;
        let bound = unsafe { libc::bind(fd, std::ptr::addr_of!(address).cast(), length) };
        assert_eq!(bound, 0, "bind the abstract name {}: {}", name, std::io::Error::last_os_error());
        assert_eq!(unsafe { libc::listen(fd, 4) }, 0);
        let thread = {
            let (accepted, stop) = (Arc::clone(&accepted), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut poll_fd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    if unsafe { libc::poll(&mut poll_fd, 1, 100) } > 0 {
                        let connection = unsafe { libc::accept(fd, std::ptr::null_mut(), std::ptr::null_mut()) };
                        if connection >= 0 {
                            accepted.store(true, Ordering::Relaxed);
                            unsafe { libc::close(connection) };
                        }
                    }
                }
            })
        };
        AbstractX11 { accepted, stop, thread: Some(thread), fd }
    }

    /// Wait up to `timeout` for a connection, then stop accepting.
    fn accepted(&mut self, timeout: std::time::Duration) -> bool {
        use std::sync::atomic::Ordering;
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.accepted.load(Ordering::Relaxed) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.accepted.load(Ordering::Relaxed)
    }
}

impl Drop for AbstractX11 {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe { libc::close(self.fd) };
    }
}

#[test]
fn the_display_guard_still_reaches_the_session_screen() {
    // The other half of the guard: an application must still draw. The abstract socket a client
    // tries first is rewritten to the pathname one — inside the sandbox that is the session's own
    // `/tmp/.X11-unix/X<n>` — so the guard sends applications to the session's screen rather than
    // breaking them.
    if !isolation_supported() || !x_clients_available() {
        eprintln!("skipping: no user namespaces, or xdpyinfo is not installed");
        return;
    }
    let root = scratch("display-guard-session");
    let runtime = root.join("runtime");
    let (tmp, shm) = (runtime.join("tmp"), runtime.join("shm"));
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&shm).unwrap();
    let xauthority = tmp.join(".Xauthority");
    let cookie = harness_display::xserver::Cookie::from_bytes([0x7c; 16]);
    harness_display::xserver::write_xauthority_for_every_display(&xauthority, &cookie).expect("the cookie");
    let mut server = harness_display::xserver::XServer::start_authenticated(&runtime, 0, 320, 200, &xauthority)
        .expect("our X server starts");

    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let envs = [("XAUTHORITY", "/tmp/.Xauthority")];
    // `:0` and a number the session only serves through its socket links: both land on our server,
    // and both start with the abstract address the guard rewrites.
    for display in [":0", ":7"] {
        let out = run_guarded_env(
            &root,
            &policy,
            &format!("xdpyinfo -display {display} | grep -E \'name of display|dimensions\'"),
            Some(&tmp),
            Some(&shm),
            &envs,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(&format!("name of display:    {display}")),
            "a guarded command reaches the session's screen at {display}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("320x200"), "and it is the session's screen: {stdout}");
    }
    server.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_display_guard_keeps_a_command_off_a_host_x_socket() {
    // The abstract socket is the one route a mount cannot close, and the host's display accepts it
    // without credentials when the server grants its local user (the default on many desktops). The
    // guard rewrites every X `connect()` to the session's own pathname socket, so a display number
    // the session does not serve simply does not exist — and the network namespace stays shared, so
    // DNS and git keep working.
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    if !x_clients_available() {
        eprintln!("skipping: xdpyinfo is not installed");
        return;
    }
    let root = scratch("display-guard");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };

    // Without the guard the command reaches the abstract socket: that is the leak, reproduced.
    // 41/42: numbers no other test drives. A fake listener on a number another test uses would be
    // the *host* server that test is trying to prove it does not reach.
    let mut unguarded = AbstractX11::bind(41);
    let out = run_isolated(&ws, &policy, "timeout 5 xdpyinfo -display :41 >/dev/null 2>&1; true", None, None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(unguarded.accepted(std::time::Duration::from_secs(5)), "a command without the guard reaches the host's socket");

    // With the guard, the same command cannot: the address becomes the pathname socket, which this
    // sandbox does not have (a session with no screen has an empty /tmp), so the display does not
    // exist instead of resolving to the operator's.
    let mut guarded = AbstractX11::bind(42);
    let out = run_guarded(&ws, &policy, "timeout 5 xdpyinfo -display :42 >/dev/null 2>&1; true");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        !guarded.accepted(std::time::Duration::from_secs(2)),
        "the guard must keep the command off the host's display socket"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_private_network_namespace_is_loopback_only() {
    // A **bare** network namespace (`--unshare-net`, no tap) makes the host's graphical session
    // unreachable **by construction**: an X server's *abstract* socket lives in the network namespace,
    // so no mount and no path policy can hide it, and a permissive server needs no credentials either
    // (measured: a real deployment's `DISPLAY=:1` accepted a client with no cookie at all). A command's
    // namespace is not bare — it carries its workspace's tap — but the property this pins is the same
    // one the session's own X server relies on: loopback and nothing else.
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    let root = scratch("private-net");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // A listener the command must *not* be able to reach, on the host's loopback.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = listener.local_addr().expect("addr").port();

    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let script = format!(
        "echo interfaces: $(ls /proc/net/dev | tr '\n' ' ');          cat /proc/net/dev | tail -n +3 | awk '{{print $1}}' | tr '\n' ' '; echo;          (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo reachable || echo unreachable"
    );
    let out = run_private_network(&ws, &policy, &script, &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("lo"), "loopback is there: {stdout}");
    assert!(!stdout.contains("eth0") && !stdout.contains("docker"), "and nothing else: {stdout}");
    assert!(stdout.contains("unreachable"), "the host's listener is not reachable: {stdout}");

    // Loopback itself works (the wrapper brings it up), and it is what a local server needs.
    let up = run_private_network(&ws, &policy, "cat /sys/class/net/lo/operstate", &[]);
    assert_eq!(String::from_utf8_lossy(&up.stdout).trim(), "unknown", "lo is up (no carrier state)");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_operators_wayland_socket_is_taken_away() {
    // libwayland connects to `$XDG_RUNTIME_DIR/wayland-0` **by default**, even with `WAYLAND_DISPLAY`
    // unset — which is how a "sandboxed" GTK application opened a window on the operator's real
    // desktop. The socket is a pathname socket, so the wrapper can replace it with `/dev/null`: a
    // connect() then fails with ENOTSOCK, and the rest of the runtime directory still works.
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    // Short, because a unix socket path must fit in `sockaddr_un`, and this is also the session's
    // `/tmp` the command gets bound at `/tmp`: the fake compositor then appears at `/tmp/wayland-0`,
    // and `XDG_RUNTIME_DIR=/tmp` is what the wrapper scans inside the sandbox.
    let session_tmp = std::env::temp_dir().join(format!("hw-void-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&session_tmp);
    std::fs::create_dir_all(&session_tmp).unwrap();
    let workspace = scratch("wayland-void-ws");
    let compositor = session_tmp.join("wayland-0");
    let listener = std::os::unix::net::UnixListener::bind(&compositor).expect("a fake compositor socket");

    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated_env(
        &workspace,
        &policy,
        "if [ -S /tmp/wayland-0 ]; then echo still-a-socket; elif [ -c /tmp/wayland-0 ]; then echo voided; else echo missing; fi",
        Some(&session_tmp),
        None,
        &[("XDG_RUNTIME_DIR", "/tmp")],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "voided",
        "the compositor socket is not a socket inside the sandbox"
    );
    // Outside the sandbox it is untouched: this is a mount in the command's namespace, not a change
    // to the operator's session.
    {
        use std::os::unix::fs::FileTypeExt as _;
        assert!(
            std::fs::symlink_metadata(&compositor).expect("still there").file_type().is_socket(),
            "the operator's socket is untouched"
        );
    }
    drop(listener);
    let _ = std::fs::remove_dir_all(&session_tmp);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn without_a_session_runtime_the_command_gets_a_private_tmp() {
    // A session with no screen used to keep the **host's** `/tmp`: every other program's temporary
    // files were visible, and so were the operator's X sockets (`/tmp/.X11-unix/X1` — the path a
    // command could simply name to reach the real desktop). It gets a fresh, empty tmpfs instead.
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    let root = scratch("private-tmp");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let marker = format!("harness-host-tmp-marker-{}", std::process::id());
    std::fs::write(Path::new("/tmp").join(&marker), "the host's").expect("the marker");

    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let out = run_isolated(&ws, &policy, "ls -A /tmp; echo written > /tmp/mine; echo done", None, None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(!listing.contains(&marker), "the host's /tmp is not visible: {listing}");
    assert!(listing.contains("done"));
    // …and the write stayed inside the command's own /tmp.
    assert!(!Path::new("/tmp").join("mine").exists(), "nothing was written to the host's /tmp");
    let _ = std::fs::remove_file(Path::new("/tmp").join(&marker));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_sandboxed_command_draws_on_the_session_screen_and_the_next_one_still_sees_it() {
    if !isolation_supported() {
        eprintln!("skipping: this kernel/AppArmor refuses unprivileged user namespaces");
        return;
    }
    if !x_clients_available() {
        eprintln!("skipping: xsetroot/xdpyinfo are not installed");
        return;
    }
    let root = scratch("x-display");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let runtime = root.join("runtime");
    let (tmp, shm) = (runtime.join("tmp"), runtime.join("shm"));
    std::fs::create_dir_all(&tmp).expect("tmp");
    std::fs::create_dir_all(&shm).expect("shm");

    // The authority file the harness writes (no `xauth` binary involved) and the server itself.
    let xauthority = tmp.join(".Xauthority");
    let cookie = harness_display::xserver::Cookie::from_bytes([0x5a; 16]);
    // Every display number, since the test drives `DISPLAY=:7` as well as `:0` below.
    harness_display::xserver::write_xauthority_for_every_display(&xauthority, &cookie).expect("write the cookie");
    let socket = tmp.join(".X11-unix").join("X0");
    let mut server = harness_display::xserver::XServer::start_authenticated(&runtime, 0, 320, 200, &xauthority)
        .expect("our X server starts on the session's runtime directory");

    let envs = [("DISPLAY", ":0"), ("XAUTHORITY", "/tmp/.Xauthority")];

    // First command: a sandbox with its own pid namespace draws on the screen and exits.
    let first = run_isolated_env(&root, &policy, "xsetroot -solid '#3366cc' && echo drew", Some(&tmp), Some(&shm), &envs);
    assert!(first.status.success(), "xsetroot in the sandbox: {}", String::from_utf8_lossy(&first.stderr));
    assert!(String::from_utf8_lossy(&first.stdout).contains("drew"));

    // The drawing is in the screen the harness owns, *after* the command's namespace is gone.
    let expected = 0x0033_66cc;
    let mut pixel = 0;
    for _ in 0..100 {
        pixel = server.pixel(5, 5);
        if pixel == expected {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(pixel, expected, "the screen outlives the command that drew on it");

    // A second, independent command reaches the same server: a fresh namespace, the same `:0`.
    let second = run_isolated_env(&root, &policy, "xdpyinfo | head -1", Some(&tmp), Some(&shm), &envs);
    assert!(
        second.status.success() && String::from_utf8_lossy(&second.stdout).contains("name of display:    :0"),
        "a later command still sees the session's screen: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // **Every display number is this screen.** A `DISPLAY=:7` — in a script, or in an argument a
    // model copied out of an environment — must not find whatever the host happens to serve at `:7`.
    // The wrapper re-links the session's socket under the other numbers inside the session's own
    // /tmp, so the path route always lands here.
    let elsewhere = run_isolated_env(
        &root,
        &policy,
        "readlink /tmp/.X11-unix/X7; xdpyinfo -display :7 | head -2",
        Some(&tmp),
        Some(&shm),
        &[("XAUTHORITY", "/tmp/.Xauthority")],
    );
    assert!(
        elsewhere.status.success() && String::from_utf8_lossy(&elsewhere.stdout).contains("name of display:    :7"),
        "a command that names another display number still reaches this session's screen: {}{}",
        String::from_utf8_lossy(&elsewhere.stdout),
        String::from_utf8_lossy(&elsewhere.stderr)
    );

    // Without the session's cookie the same command is refused: the socket is a host path, so the
    // cookie — not the namespace — is what keeps other processes off this screen.
    let refused = run_isolated_env(&root, &policy, "xdpyinfo", Some(&tmp), Some(&shm), &[("DISPLAY", ":0"), ("XAUTHORITY", "/dev/null")]);
    assert!(!refused.status.success(), "no cookie, no screen");

    server.stop();
    assert!(!socket.exists(), "stopping the server removes its socket");
    let _ = std::fs::remove_dir_all(&root);
}

/// The environment a session's commands are spawned with, observed from **inside** a real sandboxed
/// command: the editor's credential plumbing must not survive the trip.
///
/// Reported live, after the `/dev/tty` fix above: `sshpass -p … git clone https://…` inside the
/// sandbox never reached a prompt. Git had handed the credential request to **VS Code's** askpass —
/// `GIT_ASKPASS` and the `VSCODE_GIT_*` trio, inherited from the environment the harness itself was
/// started in — and that helper is a Node program that connects to `$VSCODE_GIT_IPC_HANDLE`, a socket
/// under `/run/user/<uid>` that the sandbox's fresh `/run` holds nothing of. It died with
/// `Error: connect ENOENT /run/user/1000/vscode-git-….sock`, git reported "Missing or invalid
/// credentials", nothing was ever asked, and `sshpass` — which exists to answer a prompt on the
/// terminal — had nothing to answer. `build_shell_env` now drops that plumbing, so git and ssh ask on
/// the terminal the command owns instead.
#[test]
fn the_editors_credential_helper_never_reaches_a_sandboxed_command() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("askpass-env");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let ambient: Vec<(String, String)> = vec![
        ("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())),
        ("HOME".to_string(), std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())),
        ("GIT_ASKPASS".to_string(), "/usr/share/code/resources/app/extensions/git/dist/askpass.sh".to_string()),
        ("VSCODE_GIT_IPC_HANDLE".to_string(), "/run/user/1000/vscode-git-5d91c122f8.sock".to_string()),
        ("VSCODE_GIT_ASKPASS_NODE".to_string(), "/usr/share/code/code".to_string()),
        ("SSH_ASKPASS".to_string(), "/usr/lib/ssh/x11-ssh-askpass".to_string()),
        ("GIT_PAGER".to_string(), "less".to_string()),
    ];
    let built = harness_bash_tools::build_shell_env_from(ambient, "sess-askpass", root.to_str().expect("utf-8"), None, &[]);
    let pairs: Vec<(&str, &str)> = built.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();

    let script = "for name in GIT_ASKPASS VSCODE_GIT_IPC_HANDLE VSCODE_GIT_ASKPASS_NODE SSH_ASKPASS; do \
                    printf '%s=[%s]\\n' \"$name\" \"$(printenv \"$name\")\"; \
                  done; \
                  printf 'GIT_PAGER=[%s]\\n' \"$(printenv GIT_PAGER)\"; \
                  printf 'PATH=[%s]\\n' \"$(printenv PATH)\"";
    let mut args: Vec<String> = vec!["--workspace".into(), root.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    // `env_clear`: the test process's own environment has the editor's plumbing in it (that is *how*
    // this was reported), and inheriting it would prove nothing. The command gets exactly what
    // `build_shell_env` built — the same environment the harness spawns a command with.
    let out = Command::new(WRAPPER)
        .args(&args)
        .env_clear()
        .envs(pairs)
        .current_dir(&root)
        .output()
        .expect("spawn the wrapper");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    for name in ["GIT_ASKPASS", "VSCODE_GIT_IPC_HANDLE", "VSCODE_GIT_ASKPASS_NODE", "SSH_ASKPASS"] {
        assert!(text.contains(&format!("{name}=[]")), "{name} reached a sandboxed command: {text}");
    }
    assert!(text.contains("GIT_PAGER=[less]"), "a command's own variables still pass through: {text}");
    // The command still has a PATH — what an operator's PATH happens to be is this host's business,
    // but an *empty* one would mean the filter threw away more than the plumbing.
    let path_line = text.lines().find(|line| line.starts_with("PATH=[")).unwrap_or_default();
    assert!(path_line.len() > "PATH=[]".len(), "the command still has its PATH: {text}");
    let _ = std::fs::remove_dir_all(&root);
}

/// `sshpass` — the tool an operator or an agent uses to answer a password prompt that has nowhere else
/// to come from — creates a pty of its own and hands it to the child as its **controlling terminal**,
/// which is where OpenSSH and git read the answer from (`/dev/tty`, never stdin).
///
/// This is the whole of "validate sshpass in our sandbox": a fake `ssh` that asks on `/dev/tty`, run
/// under `sshpass` inside the real wrapper, must receive the exact password it was given. It also pins
/// what an *empty* answer would mean — the pty was made but nothing crossed it — which is what a
/// missing `/dev/ptmx`, an unmapped devpts or a `/dev` with no controlling terminal all look like from
/// the outside.
#[test]
fn sshpass_answers_a_password_prompt_on_dev_tty_inside_the_sandbox() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("sshpass");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    if !run_isolated(&root, &policy, "command -v sshpass >/dev/null", None, None).status.success() {
        eprintln!("skipping: this host has no sshpass");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    // A faithful stand-in for the prompt OpenSSH (and git over HTTPS) presents: on `/dev/tty`, with
    // the terminal's **echo off before the prompt is printed** — that is what `readpassphrase` does,
    // and it matters here because `sshpass` matches the prompt by substring ("password"): a fixture
    // that left echo on got its own password echoed back, read the echo as a second prompt, and
    // exited 5 without printing anything. (Which is a property of the tool, not of the sandbox: the
    // same fixture behaves the same way on the host.)
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("fixture bin");
    let ssh = bin.join("ssh");
    std::fs::write(
        &ssh,
        "#!/bin/sh\nstty -echo < /dev/tty\nprintf '%s' \"nobody@github.com's password: \" > /dev/tty\nread -r password < /dev/tty\nstty echo < /dev/tty\nprintf '\\n' > /dev/tty\necho \"GOT=[$password]\"\n",
    )
    .expect("fixture ssh");
    let mut permissions = std::fs::metadata(&ssh).expect("fixture metadata").permissions();
    use std::os::unix::fs::PermissionsExt as _;
    permissions.set_mode(0o755);
    std::fs::set_permissions(&ssh, permissions).expect("fixture mode");

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()));
    let right = run_isolated_env(&root, &policy, "sshpass -p the-secret ssh whatever", None, None, &[("PATH", &path)]);
    let right_text = String::from_utf8_lossy(&right.stdout).into_owned();
    assert!(
        right_text.contains("GOT=[the-secret]"),
        "sshpass drives a prompt on /dev/tty inside the sandbox: {right_text}{}",
        String::from_utf8_lossy(&right.stderr)
    );

    // A wrong password is answered with the wrong password — the bytes cross the pty unchanged, and an
    // empty answer (which is what a broken tty produces) is not what this is.
    let wrong = run_isolated_env(&root, &policy, "sshpass -p not-the-password ssh whatever", None, None, &[("PATH", &path)]);
    let wrong_text = String::from_utf8_lossy(&wrong.stdout).into_owned();
    assert!(
        wrong_text.contains("GOT=[not-the-password]"),
        "the password crosses the pty verbatim: {wrong_text}{}",
        String::from_utf8_lossy(&wrong.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The sandbox hands a command an **empty, read-only home** — every home root, not only its own — while
/// keeping the programs its `PATH` names.
///
/// Hermetic: the test builds its own home (a personal file, an editor's config, and a `bin` with a
/// program in it), points the wrapper at it with `HOME`/`PATH`, and asks the command what it can see.
/// What must hold is the whole point of the feature — the personal file and the config are simply not
/// there, the program is, the tree cannot be written, and the workspace still can.
#[test]
fn the_sandbox_covers_the_home_roots_and_keeps_only_the_programs() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("empty-home");
    // The fixtures of this suite live under the project's `temp/`, which is under a home: this
    // suite is about the sandbox's mechanics, and the home rule has its own tests.
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".ssh")).expect("fixture home");
    std::fs::create_dir_all(home.join(".config/Code")).expect("fixture home");
    std::fs::create_dir_all(home.join("bin")).expect("fixture home");
    std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").expect("fixture key");
    std::fs::write(home.join(".config/Code/tokens.json"), b"an editor's tokens").expect("fixture tokens");
    std::fs::write(home.join(".gitconfig"), b"[user]\n\tname = the operator\n").expect("fixture gitconfig");
    std::fs::write(home.join("bin/tool"), "#!/bin/sh\necho the-tool-runs\n").expect("fixture program");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(home.join("bin/tool"), std::fs::Permissions::from_mode(0o755)).expect("fixture mode");

    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("fixture workspace");
    let path = format!("{}:{}", home.join("bin").display(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()));
    let script = "printf 'home=%s\\n' \"$HOME\"; \
                  for f in .ssh/id_ed25519 .ssh .config .config/Code/tokens.json .gitconfig; do \
                    printf '%s=%s\\n' \"$f\" \"$(test -e \"$HOME/$f\" && echo visible || echo absent)\"; \
                  done; \
                  printf 'program=%s\\n' \"$(tool 2>/dev/null || echo gone)\"; \
                  printf 'home-writable=%s\\n' \"$( (echo x > \"$HOME/scratch\") 2>/dev/null && echo yes || echo no)\"; \
                  printf 'workspace-writable=%s\\n' \"$( (echo x > \"$PWD/probe.txt\") 2>/dev/null && echo yes || echo no)\"; \
                  printf 'home-root-fs=%s\\n' \"$(stat -f -c %T /home 2>/dev/null || echo none)\"";

    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    eprintln!("DEBUG reads={:?}", policy.effective_read_roots());
    for grant in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(grant.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    args.push("--empty-home".into());
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    let out = Command::new(WRAPPER)
        .args(&args)
        .env("HOME", &home)
        .env("PATH", &path)
        .current_dir(&workspace)
        .output()
        .expect("spawn the wrapper");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    for personal in [".ssh/id_ed25519=absent", ".ssh=absent", ".config=absent", ".config/Code/tokens.json=absent", ".gitconfig=absent"] {
        assert!(text.contains(personal), "{personal} — a command must not read it: {text}{stderr}");
    }
    assert!(text.contains("program=the-tool-runs"), "the programs PATH names are kept: {text}{stderr}");
    assert!(text.contains("home-writable=no"), "the home is read-only: {text}{stderr}");
    assert!(text.contains("workspace-writable=yes"), "the workspace is still the place to work: {text}{stderr}");
    // Every home **root** is covered, not only this user's: `/home` is a private tmpfs inside, so no
    // other user's home is reachable either. (A host without `/home` answers `none`, which is not a
    // failure: there is nothing to cover.)
    let root_fs = text.lines().find(|line| line.starts_with("home-root-fs=")).unwrap_or_default();
    assert!(
        root_fs == "home-root-fs=tmpfs" || root_fs == "home-root-fs=none",
        "the home root is covered too: {root_fs:?} {text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// An **allowed path inside a home** is readable, and nothing else in that home is.
///
/// "The home is closed, except `~/projects`" is what an operator needs when their work lives under a
/// home, and it is the one way to read something there without opening the documents and credentials
/// beside it. Two layers have to agree for it: the policy grants the subtree (read-only) and the empty
/// home **keeps** it — a grant the cover hid would be a rule about a path that is not there, which is
/// exactly how an allowed `/home/<user>/projects` did nothing at all.
///
/// Hermetic, like the home test beside it: the fixture home is built here and handed to the wrapper as
/// `HOME`. The control (the same command with the grant removed) runs first, so the test shows the bug
/// it pins, not just the fixed behaviour.
#[test]
fn an_allowed_path_inside_a_home_is_readable_while_the_rest_of_the_home_is_not() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    // Canonicalized: inside a covered home only the paths that were **bound back** exist, and the grant
    // is normalized before it is bound, so a fixture reached through `../../` would name a spelling the
    // empty tree does not have (`keep_from_home` binds the resolved spelling; a `..` spelling needs
    // every component of it to exist inside the tmpfs).
    let root = scratch("allowed-home").canonicalize().expect("a real path");
    let home = root.join("home");
    let shared = home.join("projects/shared");
    std::fs::create_dir_all(&shared).expect("the allowed subtree");
    std::fs::create_dir_all(home.join("projects/other")).expect("an unallowed sibling");
    std::fs::create_dir_all(home.join(".ssh")).expect("a key directory");
    std::fs::create_dir_all(home.join(".config/Code")).expect("an editor's config");
    std::fs::write(shared.join("notes.md"), b"shared notes").expect("a file in the allowed subtree");
    std::fs::write(home.join("projects/other/plan.txt"), b"a sibling plan").expect("a sibling file");
    std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").expect("a key");
    std::fs::write(home.join(".config/Code/tokens.json"), b"an editor's tokens").expect("tokens");
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("fixture workspace");

    // What the command reports: the allowed file's content, and whether each path it must not read is
    // reachable at all (the cover removes it, Landlock would refuse it — either way it is not readable).
    let script = "printf 'allowed=%s\\n' \"$(cat \"$HOME/projects/shared/notes.md\" 2>/dev/null || echo denied)\"; \
                  printf 'allowed-listing=%s\\n' \"$(ls \"$HOME/projects/shared\" >/dev/null 2>&1 && echo yes || echo no)\"; \
                  for f in projects/other/plan.txt .ssh/id_ed25519 .config/Code/tokens.json; do \
                    printf '%s=%s\\n' \"$f\" \"$(cat \"$HOME/$f\" 2>/dev/null || echo denied)\"; \
                  done";
    let run = |allow: bool| -> String {
        let policy = if allow {
            PathPolicy { allow_read: vec![shared.clone()], ..PathPolicy::new() }
        } else {
            PathPolicy::new()
        };
        let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
        for grant in policy.effective_read_roots() {
            args.push("--read".into());
            args.push(grant.to_string_lossy().into_owned());
        }
        args.push("--isolate".into());
        args.push("--empty-home".into());
        args.push("--".into());
        args.extend(["bash".into(), "-c".into(), script.into()]);
        let out = Command::new(WRAPPER)
            .args(&args)
            .env("HOME", &home)
            .current_dir(&workspace)
            .output()
            .expect("spawn the wrapper");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        format!("{stdout}{stderr}")
    };

    // The report: the home is closed and the allowed path does nothing, because nothing kept it.
    let without = run(false);
    assert!(
        without.contains("allowed=denied"),
        "without the grant the subtree is closed (the bug this pins): {without}"
    );
    // With it, the subtree is readable — and only it.
    let with = run(true);
    assert!(with.contains("allowed=shared notes"), "the allowed path is readable: {with}");
    assert!(with.contains("allowed-listing=yes"), "…and it can be listed: {with}");
    for closed in ["projects/other/plan.txt=denied", ".ssh/id_ed25519=denied", ".config/Code/tokens.json=denied"] {
        assert!(with.contains(closed), "{closed} — the rest of the home stays closed: {with}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A socket the harness serves reaches the command inside its own `/run` — and the host's control
/// sockets still do not (`specs/feature-sandboxed-containers.md` §6.1, the container API's door).
///
/// The sandbox's fresh `/run` exists precisely to hide the host's control sockets from a command
/// (`/run/dbus/system_bus_socket`, `/run/docker.sock`), which is why anything a command legitimately
/// needs there has to be handed over explicitly. This is that hand-over, end to end: a socket the
/// *harness* serves, bound in at a path the caller names — what `DOCKER_HOST` will point at — reached
/// with a real client (`curl --unix-socket`), while the host's own sockets stay invisible.
#[test]
fn a_socket_the_harness_serves_is_bound_into_the_commands_own_run() {
    // Canonicalized before anything binds: a unix socket's path is capped at `SUN_LEN` (108 bytes), and
    // the *unresolved* scratch path (with its `../../`) is longer than that before it names a file.
    let dir = scratch("bind-socket").canonicalize().expect("a real path");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("the workspace");
    let host = dir.join("docker.sock");
    let listener = std::os::unix::net::UnixListener::bind(&host).expect("the harness's socket");
    listener.set_nonblocking(true).expect("a non-blocking listener");
    // A thread that answers one request with a fixed HTTP response: the smallest thing that proves a
    // client reached *this* socket. It gives up after a few seconds rather than hanging the test.
    let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = answered.clone();
    let handle = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        for _ in 0..300 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = [0u8; 512];
                    let _ = stream.read(&mut request);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    });

    let policy = PathPolicy::new();
    let script = "[ -S /run/harness-containers.sock ] && echo socket=present || echo socket=missing; \
        [ -e /run/dbus/system_bus_socket ] && echo host-socket=visible || echo host-socket=hidden; \
        echo client=$(curl -s --max-time 5 --unix-socket /run/harness-containers.sock http://localhost/_ping)";
    let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
    for root in policy.effective_read_roots() {
        args.push("--read".into());
        args.push(root.to_string_lossy().into_owned());
    }
    for root in policy.effective_list_roots() {
        args.push("--list".into());
        args.push(root.to_string_lossy().into_owned());
    }
    for root in policy.effective_write_roots() {
        args.push("--write".into());
        args.push(root.to_string_lossy().into_owned());
    }
    args.push("--isolate".into());
    args.push("--bind-socket".into());
    args.push(host.to_string_lossy().into_owned());
    args.push("/run/harness-containers.sock".into());
    args.push("--".into());
    args.extend(["bash".into(), "-c".into(), script.into()]);
    let output = Command::new(WRAPPER).args(&args).current_dir(&workspace).output().expect("spawn the wrapper");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    handle.join().expect("the listener thread");

    assert!(stdout.contains("socket=present"), "the granted socket is there:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains("host-socket=hidden"),
        "and the host's control sockets are still not:\n{stdout}\n{stderr}"
    );
    assert!(stdout.contains("client=OK"), "the command reached the harness's socket:\n{stdout}\n{stderr}");
    assert!(answered.load(std::sync::atomic::Ordering::SeqCst), "the listener answered the client");
    assert_eq!(output.status.code(), Some(0), "{stderr}");

    // A socket the harness is not serving is a note, not a refused command: the container API may not be
    // up yet, and a command that does not use it must still run.
    let missing = dir.join("nothing.sock");
    let position = args.iter().position(|arg| arg == "--bind-socket").expect("the flag");
    let mut args = args.clone();
    args[position + 1] = missing.to_string_lossy().into_owned();
    let output = Command::new(WRAPPER).args(&args).current_dir(&workspace).output().expect("spawn the wrapper");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("is not there to bind"),
        "the missing socket is reported: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An **installed deployment's** programs live in one directory under a home, and the policy closes
/// every home: the QEMU a machine was configured to run was refused with
/// *"cannot exec '…/bin/qemu-system-x86_64': Permission denied"* the first time the release tarball was
/// used (measured — the bundle installed cleanly, created a machine, and then failed its first start).
///
/// The caller **names** the program, so the directory it lives in is granted read + execute; this pins
/// both halves: the block is real without the grant, and the named program runs with it.
#[test]
fn a_machine_binary_under_a_blocked_home_runs_when_the_caller_names_its_directory() {
    if !isolation_supported() {
        eprintln!("skipping: unprivileged user namespaces are unavailable");
        return;
    }
    let root = scratch("named-program");
    let bundle = root.join("handyman/bin");
    std::fs::create_dir_all(&bundle).expect("fixture bundle");
    let program = bundle.join("qemu-system-x86_64");
    std::fs::write(&program, "#!/bin/sh\nprintf 'the-machine-binary-runs\\n'\n").expect("fixture program");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("fixture mode");
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("fixture workspace");

    // The shape an installed deployment has: the programs are under a home, and the home is blocked.
    let policy = PathPolicy { blocked: vec![root.join("handyman")], ..PathPolicy::new() };

    let run = |grant_the_bundle: bool| {
        let mut args: Vec<String> = vec!["--workspace".into(), workspace.to_string_lossy().into_owned()];
        for grant in policy.effective_read_roots() {
            args.push("--read".into());
            args.push(grant.to_string_lossy().into_owned());
        }
        for grant in policy.effective_list_roots() {
            args.push("--list".into());
            args.push(grant.to_string_lossy().into_owned());
        }
        args.push("--isolate".into());
        if grant_the_bundle {
            args.push("--read".into());
            args.push(bundle.to_string_lossy().into_owned());
        }
        args.push("--".into());
        args.push(program.to_string_lossy().into_owned());
        Command::new(WRAPPER).args(&args).current_dir(&workspace).output().expect("spawn the wrapper")
    };

    // Without the grant — what the harness did before this was fixed — the binary is there and cannot run.
    let without = run(false);
    let refused = String::from_utf8_lossy(&without.stderr).into_owned();
    assert!(
        refused.contains("cannot exec") && refused.contains("Permission denied"),
        "the block is in force without the grant: {refused}"
    );

    // With it, the same binary runs: exactly what `wrap_command_at` adds for the program it was given.
    let with = run(true);
    let stdout = String::from_utf8_lossy(&with.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&with.stderr).into_owned();
    assert!(stdout.contains("the-machine-binary-runs"), "the named program runs: {stdout}{stderr}");
    let _ = std::fs::remove_dir_all(&root);
}
