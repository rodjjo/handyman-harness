//! The command itself: its program, its environment and the `execve` that starts it.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

use super::*;

/// Become the exec'd command: the container's working directory, its identity, its environment, its
/// program — and, with a terminal, the pty as its stdin/stdout/stderr and its controlling terminal.
#[cfg(target_os = "linux")]
pub(crate) fn become_the_command(
    spec: &harness_docker_containers::ContainerSpec,
    command: &[String],
    env: &[String],
    cwd: &str,
    uid: u32,
    gid: u32,
    mut terminal: Option<&mut Terminal>,
    root: &std::fs::File,
) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;
    // **The root, and the reason `setns` alone is not enough.** Joining a mount namespace changes which
    // mounts this process can see, but *not* its own root and working directory: those are `struct path`s
    // that still reference the namespace it came from, so every absolute path would resolve to the
    // **host's** filesystem (measured: `/proc/1` answered `systemd` and `/etc/motd` was the host's) while
    // the container's mounts sat in the namespace just joined. `/proc/<pid>/root`, opened before the
    // joins, is the target's root in the target's namespace — `fchdir` to it and `chroot(".")` makes the
    // container's root this process's root, which is what `nsenter --root` and `runc exec` do.
    if unsafe { libc::fchdir(root.as_raw_fd()) } != 0 {
        return Err(format!(
            "cannot enter the container's root ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::chroot(std::ffi::CString::new(".").expect("a literal").as_ptr()) } != 0 {
        return Err(format!(
            "cannot make the container's root the root ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::chdir(std::ffi::CString::new("/").expect("a literal").as_ptr()) } != 0 {
        return Err(format!(
            "cannot enter '/' inside the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    // A fresh session, so the command cannot inherit a controlling terminal from the harness — the same
    // rule the sandbox's commands live under. With a pty it acquires that one a few lines below.
    unsafe { libc::setsid() };
    if let Some(terminal) = terminal.as_mut() {
        let slave = terminal
            .slave
            .as_ref()
            .ok_or_else(|| "the pty has no slave to give the command".to_string())?;
        let slave_fd = slave.as_raw_fd();
        if unsafe { libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) } != 0 {
            return Err(format!(
                "cannot make the pty the command's terminal ({})",
                std::io::Error::last_os_error()
            ));
        }
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            if unsafe { libc::dup2(slave_fd, fd) } < 0 {
                return Err(format!(
                    "cannot attach the pty to the command ({})",
                    std::io::Error::last_os_error()
                ));
            }
        }
        // The command has the pty as its stdio now; the extra descriptor goes, so only the terminal's own
        // three remain — this process (the child) closes its copy, and the parent's is closed below the fork.
        if let Some(slave) = terminal.slave.take() {
            if slave_fd > libc::STDERR_FILENO {
                drop(slave);
            }
        }
    }
    if unsafe {
        libc::chdir(
            std::ffi::CString::new(cwd)
                .map_err(|_| "the working directory has a NUL".to_string())?
                .as_ptr(),
        )
    } != 0
    {
        return Err(format!(
            "cannot enter the container's working directory '{cwd}' ({})",
            std::io::Error::last_os_error()
        ));
    }
    // The same posture as the container's own process: no new privileges across `execve`.
    unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    // The helper began with the operator's host supplementary groups. In a range namespace they may
    // appear as mapped groups (including host gid 0), which is not the image user's group list; Docker's
    // default is no extra groups unless the request names them. The one-uid mapping has setgroups denied.
    if spec.plan.uid_range > 0 && unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(format!("cannot clear supplementary groups inside the container ({})", std::io::Error::last_os_error()));
    }
    // Inside the container's user namespace this process is the mapped root; an image (or a caller) that
    // named another uid is honoured here, and one this rootless mapping cannot represent was refused when
    // the container was created.
    if gid != 0 && unsafe { libc::setgid(gid) } != 0 {
        return Err(format!(
            "cannot become gid {gid} inside the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    if uid != 0 && unsafe { libc::setuid(uid) } != 0 {
        return Err(format!(
            "cannot become uid {uid} inside the container ({})",
            std::io::Error::last_os_error()
        ));
    }

    let program = resolve_program(&command[0], env);
    let program = std::ffi::CString::new(program.as_str())
        .map_err(|_| "the program has a NUL in it".to_string())?;
    let mut argv: Vec<std::ffi::CString> = Vec::with_capacity(command.len());
    for arg in command {
        argv.push(
            std::ffi::CString::new(arg.as_str())
                .map_err(|_| "an argument has a NUL in it".to_string())?,
        );
    }
    let mut pointers: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    let envp: Vec<std::ffi::CString> = env
        .iter()
        .map(|pair| std::ffi::CString::new(pair.as_str()))
        .collect::<Result<_, _>>()
        .map_err(|_| "an environment value has a NUL in it".to_string())?;
    let mut env_pointers: Vec<*const libc::c_char> =
        envp.iter().map(|pair| pair.as_ptr()).collect();
    env_pointers.push(std::ptr::null());

    let _ = spec;
    unsafe { libc::execve(program.as_ptr(), pointers.as_ptr(), env_pointers.as_ptr()) };
    let err = std::io::Error::last_os_error();
    let code = if err.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    };
    eprintln!("harness-container-exec: cannot run '{}': {err}", command[0]);
    unsafe { libc::_exit(code) };
}

/// The PATH a container gets when its image names none — the POSIX default, which is what every image
/// that cares about `PATH` overrides anyway.
pub(crate) const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The program to `execve`, with the container's own `PATH` searched when the caller named a bare command.
///
/// `execve` does not search `PATH` — that is `execvp`'s job — and Docker's own runtime does the search
/// before it execs, which is why `docker run alpine sleep 300` runs `/bin/sleep` out of the image. Without
/// it the container died with `cannot run 'sleep': No such file or directory` and exit code 127 for a
/// command the image plainly has: found by pointing a real `docker` client at a real harness, which no
/// fixture that names `/bin/sh` would have caught.
///
/// The search happens **after** the pivot, so every candidate is a path inside the container, and the
/// caller's own spelling is kept as `argv[0]` — the name a program reads in `ps`, exactly as a shell
/// would have it.
#[cfg(target_os = "linux")]
pub(crate) fn resolve_program(program: &str, env: &[String]) -> String {
    if program.contains('/') {
        return program.to_string();
    }
    let path = env
        .iter()
        .find_map(|pair| pair.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    for directory in path.split(':').filter(|directory| !directory.is_empty()) {
        let candidate = format!("{}/{}", directory.trim_end_matches('/'), program);
        if is_executable(&candidate) {
            return candidate;
        }
    }
    // Nothing matched: hand the caller's own word to `execve`, so the failure names what they asked for
    // rather than a path they never wrote.
    program.to_string()
}

/// A container's environment with the caller's pairs applied over it: same name ⇒ the caller's value,
/// new names appended, and a pair with no `=` dropped rather than forwarded as a broken one. The same
/// rule the create path's `merge_environment` follows (`spec.rs`), kept here because the helper is a
/// separate binary and a container's environment is small.
#[cfg(target_os = "linux")]
pub(crate) fn merge_environment(base: &[String], overrides: &[String]) -> Vec<String> {
    let name_of = |pair: &String| pair.split_once('=').map(|(name, _)| name.to_string());
    let mut merged: Vec<String> = base.to_vec();
    for pair in overrides {
        let Some((name, _)) = pair.split_once('=') else {
            continue;
        };
        match merged
            .iter()
            .position(|existing| name_of(existing).as_deref() == Some(name))
        {
            Some(index) => merged[index] = pair.clone(),
            None => merged.push(pair.clone()),
        }
    }
    merged
}

/// Whether `path` is a file this container may execute (a symlink is followed, which is how busybox's
/// applets are installed).
#[cfg(target_os = "linux")]
pub(crate) fn is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Put this namespace on the machines' network: create the tap, configure it with the leased address,
/// and hand the descriptor back to the harness (§5).
///
/// Everything here is unprivileged and everything here is *ours*: the network namespace is one this
/// process created a moment ago, `/dev/net/tun` is world-writable on a normal host, and the capabilities
/// that configure an interface are the ones a user namespace grants over the namespace it owns. The
/// descriptor is what makes the container a **peer** rather than a NAT: the harness attaches it to the
/// relay as `Conduit::tap`, and the relay frames to this MAC and routes to this address.
#[cfg(target_os = "linux")]
pub(crate) fn join_the_network(network: &harness_docker_containers::spec::NetworkPlan) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;

    // **Loopback first**, because this namespace is fresh and the kernel only assigns `127.0.0.1/8` to
    // `lo` when the interface is brought up: until then a process here cannot even bind it, so an image
    // whose entrypoint binds loopback (a dev server, a database, gunicorn's default, `nc -l 127.0.0.1`)
    // died with `Cannot assign requested address`. Best effort on purpose — a container that does not
    // use loopback must still start — and the same call the sandbox wrapper makes for a command's own
    // namespace, so the two peer kinds cannot drift apart again.
    // **Loopback first**, because this namespace is fresh and the kernel only assigns `127.0.0.1/8` to
    // `lo` when the interface is brought up: until then a process here cannot even bind it, so an image
    // whose entrypoint binds loopback (a dev server, a database, gunicorn's default, `nc -l 127.0.0.1`)
    // died with `Cannot assign requested address`. Best effort on purpose — a container that does not
    // use loopback must still start — and the same call the sandbox wrapper makes for a command's own
    // namespace, so the two peer kinds cannot drift apart again.
    if let Err(err) = harness_vm_network::tap::bring_up("lo") {
        eprintln!("harness-container-exec: note: {err}; 127.0.0.1 will not be available inside the container");
    }

    let tap = harness_vm_network::tap::create(&network.interface)?;
    harness_vm_network::tap::configure(
        &network.interface,
        &network.cidr,
        &network.gateway,
        &network.mac,
    )?;
    // Unprivileged ICMP, while this process still can: a fresh network namespace starts with
    // `ping_group_range = 65534 65534` (nobody), and the datagram ICMP path the kernel offers an
    // unprivileged group is closed with it. The range is this namespace's **own** gid — the kernel
    // validates both bounds against the gid map of the namespace that owns the file, and this one maps
    // exactly one gid, so a wider range is refused with `EINVAL`. Best effort: a host that refuses the
    // write costs `ping`, not the container.
    let gid = unsafe { libc::getgid() };
    if let Err(err) = std::fs::write(
        "/proc/sys/net/ipv4/ping_group_range",
        format!("{gid} {gid}\n"),
    ) {
        eprintln!(
            "harness-container-exec: note: could not widen ping_group_range ({err}); `ping` may need cap_net_raw"
        );
    }
    // The hand-off, before the container's process exists. The descriptor stays open for the rest of
    // this process's life; the relay holds its own copy, which is what keeps the interface alive once
    // this one goes at exec.
    harness_vm_network::tap::send_fd(network.report_fd, tap.as_raw_fd())?;
    Ok(())
}

/// A path inside the container's root, refusing one that would climb out of it.
#[cfg(target_os = "linux")]
pub(crate) fn inside(root: &std::path::Path, destination: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = destination.trim_start_matches('/');
    if trimmed.split('/').any(|component| component == "..") {
        return Err(format!(
            "the document mounts at '{destination}', which climbs out of the root"
        ));
    }
    Ok(root.join(trimmed))
}
