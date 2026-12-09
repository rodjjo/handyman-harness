//! Starting a container: the namespace set-up and the process that becomes it.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

use super::*;

#[cfg(target_os = "linux")]
pub(crate) fn set_up(
    spec: harness_docker_containers::ContainerSpec,
    archive: Option<&ArchiveOperation>,
    inside_userns: bool,
) -> Result<(), String> {
    let plan = &spec.plan;
    let oci = &spec.oci;

    // The process the document describes, read before anything is created so a document we cannot run
    // is refused without leaving a namespace behind.
    let args: Vec<String> = oci["process"]["args"]
        .as_array()
        .map(|args| {
            args.iter()
                .filter_map(|arg| arg.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if args.is_empty() && archive.is_none() {
        return Err("the OCI document names no process to run".to_string());
    }
    let env: Vec<String> = oci["process"]["env"]
        .as_array()
        .map(|env| {
            env.iter()
                .filter_map(|pair| pair.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let cwd = if archive.is_some() {
        "/".to_string()
    } else {
        oci["process"]["cwd"].as_str().unwrap_or("/").to_string()
    };
    let hostname = oci["hostname"].as_str().unwrap_or(&plan.name).to_string();
    let (uid, gid) = resolve_user_ids(
        &plan.image_tree,
        oci["process"]["user"]["username"].as_str(),
        oci["process"]["user"]["uid"].as_u64().unwrap_or(0) as u32,
        oci["process"]["user"]["gid"].as_u64().unwrap_or(0) as u32,
    )?;
    let mounts: Vec<Mount> = oci["mounts"]
        .as_array()
        .map(|mounts| mounts.iter().filter_map(Mount::from_oci).collect())
        .unwrap_or_default();

    // The container's own `USER`. With the range off (`--container-uid-range 0`) only root is
    // representable — inside-0 is the operator outside, which is what makes this rootless — but with a
    // **uid range** (the default: the operator's whole `/etc/subuid` block) any id inside it is too
    // (uid 1000 inside is a real id outside, from the operator's subuid block), and that is what lets an
    // image whose last line is `USER app` run at all. Anything the mapping cannot represent is refused by
    // name rather than silently run as root.
    if archive.is_none() && (uid != 0 || gid != 0) {
        let range = plan.uid_range;
        let representable = |id: u32| id == 0 || (range > 0 && id <= range);
        if !representable(uid) || !representable(gid) {
            let why = if range == 0 {
                format!(
                    "a rootless container maps one user, and root inside is {} — a container that runs as \
                     another uid needs a **uid range** (`--container-uid-range`, which uses the operator's \
                     /etc/subuid block and `newuidmap`)",
                    whoami()
                )
            } else {
                format!("the container's uid range is 1..={range}, so {uid}:{gid} is outside it")
            };
            return Err(format!(
                "this container asks to run as {uid}:{gid}, and {why}"
            ));
        }
    }

    let log = if archive.is_some() {
        std::fs::File::open("/dev/null").map_err(|err| format!("cannot open /dev/null: {err}"))?
    } else {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&plan.log)
            .map_err(|err| {
                format!(
                    "cannot open the container's log '{}': {err}",
                    plan.log.display()
                )
            })?
    };

    // **Before** the unshare: once the user namespace exists without a mapping, `getuid()` reports the
    // overflow uid (65534), and writing `0 65534 1` is refused — the mapping has to name the uid this
    // process really has in the *parent* namespace.
    let operator_uid = unsafe { libc::getuid() };
    let operator_gid = unsafe { libc::getgid() };
    // The operator's **name**, read here and not later: once the user namespace exists this process's ids
    // are the overflow ones, so `getpwuid(getuid())` answers `nobody` — and a subuid block is keyed by the
    // real name, so the range could never be mapped (measured: `/etc/subuid` holds `operator:…`, and the
    // lookup after the unshare asked for `nobody`, which has none).
    let operator_name = user_name();
    if plan.uid_range > 0 {
        if !inside_userns {
            // **The mapping is written from outside the namespace.** `newuidmap` refuses a process that
            // maps *itself* (measured: *"uid range [0-1) -> [1000-1001) not allowed"*), and that is the
            // right rule: a mapping is a parent's statement about a child. So this invocation — still the
            // operator, still in the host's namespaces — re-executes itself in a child that unshares,
            // writes the child's map, and answers the child's exit status.
            return supervise_the_mapped_child(
                &spec,
                operator_uid,
                operator_gid,
                operator_name.as_deref(),
            );
        }
        // The child of that pairing: its user namespace exists and the parent is writing its map. Nothing
        // that needs an id can be done before that has landed, so this waits for it.
        wait_for_the_map()?;
    } else {
        unshare_user(operator_uid, operator_gid, operator_name.as_deref())?;
    }
    // The PID namespace applies to children, so everything below happens after a fork; the parent stays
    // as the namespace's holder and reports the container's own exit status.
    let flags = libc::CLONE_NEWNS
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWNET;
    if unsafe { libc::unshare(flags) } != 0 {
        return Err(format!(
            "cannot create the container's namespaces ({})",
            std::io::Error::last_os_error()
        ));
    }

    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!(
            "cannot fork the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    if child == 0 {
        // The container itself. Any failure here is reported on the log (which is the container's own
        // output) and exits 125.
        let code = match become_the_container(
            &spec, &args, &env, &cwd, &hostname, &mounts, &log, archive, uid, gid,
        ) {
            Ok(()) if archive.is_some() => 0, // a one-shot archive operation returned normally
            Ok(()) => RUNTIME_FAILURE,        // unreachable: a normal container path execs
            Err(err) => {
                eprintln!("harness-container-exec: {err}");
                RUNTIME_FAILURE
            }
        };
        unsafe { libc::_exit(code) };
    }

    // The parent knows the child's **host-visible** pid from `fork` (inside its namespace the same child
    // is PID 1). The manager signals this child on stop; killing only this helper parent would orphan the
    // container and leave its overlay mounted after the record said it stopped.
    if archive.is_none() {
        std::fs::write(plan.bundle.join("init.pid"), child.to_string())
            .map_err(|err| format!("cannot record the container's init pid: {err}"))?;
    }

    // The parent: PID 1 of the new namespace is a shell-less process, so nothing is left to reap but the
    // container itself — and when it exits, the namespaces go with it.
    let mut status: libc::c_int = 0;
    let waited = unsafe { libc::waitpid(child, &mut status, 0) };
    if waited < 0 {
        return Err(format!(
            "cannot wait for the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    let code = exit_code(status);
    unsafe { libc::_exit(code) };
}

/// The child's work: build the root filesystem, pivot into it, become the container's process.
#[cfg(target_os = "linux")]
pub(crate) fn become_the_container(
    spec: &harness_docker_containers::ContainerSpec,
    args: &[String],
    env: &[String],
    cwd: &str,
    hostname: &str,
    mounts: &[Mount],
    log: &std::fs::File,
    archive: Option<&ArchiveOperation>,
    uid: u32,
    gid: u32,
) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;

    let plan = &spec.plan;

    // **The readiness marker**, opened here and written just before the command runs (see below): the path
    // is a host path, and after the pivot it is not reachable — so the descriptor is what carries it across.
    let ready = if archive.is_none() {
        Some(
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(plan.bundle.join("started"))
                .map_err(|err| {
                    format!(
                        "cannot open '{}': {err}",
                        plan.bundle.join("started").display()
                    )
                })?,
        )
    } else {
        None
    };

    // Output is the container's log, and its input is nothing: a container that reads stdin reads /dev/null
    // until a surface attaches something.
    if archive.is_none() {
        let null = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
            .map_err(|err| format!("cannot open /dev/null: {err}"))?;
        if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0
            || unsafe { libc::dup2(log.as_raw_fd(), 1) } < 0
            || unsafe { libc::dup2(log.as_raw_fd(), 2) } < 0
        {
            return Err(format!(
                "cannot redirect the container's output ({})",
                std::io::Error::last_os_error()
            ));
        }
    }

    // `-i`/`-t`: a real stdin instead of /dev/null, and the far end reported to the manager over the
    // plan's second report descriptor. Both halves happen **after the pivot** (below): the container's
    // own descriptors are installed only just before `execve` so the helper's diagnostics still reach the
    // log, and the pty itself is allocated there because a pty belongs to the **devpts instance it is
    // allocated in**. Opening `/dev/ptmx` before the container's `/dev/pts` is mounted allocates in the
    // host's instance, and the slave is then a path this container cannot name: `test -t 0` says it is a
    // terminal, while `tty` answers *"not a tty"* (measured with `docker run -it`).

    // The container's place on the machines' network, before anything else: a container that believed
    // it was on the wire while the relay never got its tap would be worse than a refusal, and the relay
    // attaches the peer while the root filesystem is still being built.
    if archive.is_none() {
        if let Some(network) = &spec.plan.network {
            join_the_network(network)?;
        }
    }

    // Nothing this container mounts may leak back into the host's mount namespace.
    mount_raw(None, "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;

    // The root filesystem: the image's flattened tree as the read-only lower, this container's own upper
    // and work. `userxattr` is what an unprivileged overlay mount needs when the lower may not carry
    // `trusted.*` xattrs — measured on this host, and harmless where it is not required.
    std::fs::create_dir_all(&plan.rootfs)
        .map_err(|err| format!("cannot create '{}': {err}", plan.rootfs.display()))?;
    let data = format!(
        "lowerdir={},upperdir={},workdir={},userxattr",
        plan.image_tree.display(),
        plan.upper.display(),
        plan.work.display()
    );
    mount_raw(
        Some("overlay"),
        &plan.rootfs.to_string_lossy(),
        Some("overlay"),
        0,
        Some(&data),
    )
    .map_err(|err| {
        format!(
            "{err}\n(the image tree is {}, the upper is {})",
            plan.image_tree.display(),
            plan.upper.display()
        )
    })?;

    // The image's **non-root ownership**, applied now that the overlay is mounted and while this
    // process is namespace root: `chown` copies the file up into the container's own upper layer, so
    // the shared lower tree is untouched and the container sees the uids the image meant. It runs
    // before the document's mounts so a volume is never chowned by surprise.
    apply_owners(&plan.rootfs, plan.owners.as_deref());

    // Every mount the document names, inside the new root: the container's /proc, /dev, /sys, its own
    // resolver and hosts files, and its volumes. Doing this *before* the pivot is what makes them
    // impossible to change from inside.
    for entry in mounts {
        let target = inside(&plan.rootfs, &entry.destination)?;
        prepare_destination(&target, &entry.source)?;
        mount_one(entry, &target)?;
    }

    // A device tree of the container's own: a tmpfs (mounted above, from the document) with the host's
    // standard nodes bound into it — see `populate_dev` for why they cannot be created here.
    populate_dev(&inside(&plan.rootfs, "/dev")?)?;

    // The container's hostname is its name on the workspace's network (`ctr-<name>`).
    let name =
        std::ffi::CString::new(hostname).map_err(|_| "the hostname has a NUL in it".to_string())?;
    if unsafe { libc::sethostname(name.as_ptr(), hostname.len()) } != 0 {
        return Err(format!(
            "cannot set the container's hostname ({})",
            std::io::Error::last_os_error()
        ));
    }

    // Pivot: the container's root becomes `/`, and the old root is detached so nothing inside can walk
    // back to the host's filesystem.
    std::fs::create_dir_all(plan.rootfs.join(".oldroot"))
        .map_err(|err| format!("cannot create the pivot point: {err}"))?;
    let root = std::ffi::CString::new(plan.rootfs.to_string_lossy().as_bytes())
        .map_err(|_| "the rootfs path has a NUL in it".to_string())?;
    if unsafe { libc::chdir(root.as_ptr()) } != 0 {
        return Err(format!(
            "cannot enter '{}' ({})",
            plan.rootfs.display(),
            std::io::Error::last_os_error()
        ));
    }
    let new_root = std::ffi::CString::new(".").expect("a literal");
    let old_root = std::ffi::CString::new(".oldroot").expect("a literal");
    if unsafe { libc::syscall(libc::SYS_pivot_root, new_root.as_ptr(), old_root.as_ptr()) } != 0 {
        return Err(format!(
            "cannot pivot into the container's root ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::umount2(old_root.as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(format!(
            "cannot detach the old root ({})",
            std::io::Error::last_os_error()
        ));
    }
    let _ = std::fs::remove_dir(".oldroot");

    let cwd_text = cwd;
    let cwd = std::ffi::CString::new(cwd_text)
        .map_err(|_| "the working directory has a NUL in it".to_string())?;
    if unsafe { libc::chdir(cwd.as_ptr()) } != 0 {
        let error = std::io::Error::last_os_error();
        // **A working directory that is not there is created**, which is what Docker does: measured
        // against a real dockerd, `docker run --rm -w /does/not/exist alpine pwd` prints the path and
        // exits 0. An image may also name a workdir in its metadata that its layers never carried. It is
        // made here, as the container's root, before the image's own user takes over — so it belongs to
        // the container's upper layer, never to the image — and the sentence names the path, because
        // *"cannot enter the container's working directory"* without it sends the operator hunting for a
        // bug in an image that is fine.
        if error.raw_os_error() != Some(libc::ENOENT) {
            return Err(format!("cannot enter the container's working directory '{cwd_text}' ({error})"));
        }
        std::fs::create_dir_all(cwd_text).map_err(|error| {
            format!("cannot create the container's working directory '{cwd_text}': {error}")
        })?;
        if unsafe { libc::chdir(cwd.as_ptr()) } != 0 {
            return Err(format!(
                "cannot enter the container's working directory '{cwd_text}' ({})",
                std::io::Error::last_os_error()
            ));
        }
    }

    // A one-shot archive operation has the overlay mounted, its volumes in place and the container's root
    // as `/`; tar it now and exit, without starting the image's process (or its network peer).
    if let Some(operation) = archive {
        return perform_archive(operation);
    }

    // The container's interactive stdio, prepared and installed now that every diagnostic has been
    // written to the log: a terminal's slave (or a pipe's read end) becomes the container's stdin, and for
    // a terminal its stdout and stderr too. `TIOCSCTTY` makes it the container's controlling terminal,
    // which is what makes an interactive shell on it work. The pty is allocated **here**, with the
    // container's own `/dev/ptmx` in place, so its slave is a name this container can resolve.
    let mut stdio = if archive.is_none() && plan.wants_stdio {
        let terminal = spec.oci["process"]["terminal"].as_bool().unwrap_or(false);
        Some(prepare_stdio(plan, terminal)?)
    } else {
        None
    };
    if let Some(stdio) = stdio.as_mut() {
        install_stdio(stdio)?;
    }

    // The container is **up**: its namespaces exist, its root filesystem is mounted and pivoted into, and
    // the only thing left is `execve`. This is what `ProcessRuntime::spawn` waits for before it reports a
    // running container — without it, an `exec` (or any other join) can arrive while the mount namespace is
    // still the host's, and `setns` then answers `EPERM` or, worse, succeeds against the host's mounts
    // (measured: `/proc/1` answered `systemd` and `/etc/motd` was the host's). One byte, written once.
    {
        use std::io::Write as _;
        let mut ready = ready.as_ref().expect("a normal run has a readiness marker");
        ready
            .write_all(b"1")
            .map_err(|err| format!("cannot mark the container started: {err}"))?;
        let _ = ready.flush();
    }

    // The container's own **user**, when the document named one this mapping can represent: a `USER app`
    // image runs as that uid (inside a uid range it is a real id outside, from the operator's subuid block),
    // and everything the container writes on the host belongs to that id. The helper's supplementary
    // groups are the host operator's, not the image user's; the image has no extra groups unless Docker's
    // request explicitly carried them (this runtime currently carries none). A one-uid mapping denies
    // setgroups; a range leaves it available, so clear the inherited list before dropping uid/gid.
    if plan.uid_range > 0 && unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(format!("cannot clear supplementary groups inside the container ({})", std::io::Error::last_os_error()));
    }
    // `setgid` first — a process that dropped the group could not come back — and the capability set is
    // unchanged: the user namespace still owns its own ids.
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

    // The container's process. The namespaced capabilities the document lists are already ours: a user
    // namespace grants its owner the full set inside itself, which is what the container's root works
    // with and what stops at the namespace's edge.
    let program_path = resolve_program(&args[0], &env);
    let program = std::ffi::CString::new(program_path.as_str())
        .map_err(|_| "the program has a NUL in it".to_string())?;
    let mut argv: Vec<std::ffi::CString> = Vec::with_capacity(args.len());
    for arg in args {
        argv.push(
            std::ffi::CString::new(arg.as_str())
                .map_err(|_| "an argument has a NUL in it".to_string())?,
        );
    }
    let mut pointers: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    let mut envp: Vec<std::ffi::CString> = Vec::with_capacity(env.len());
    for pair in env {
        envp.push(
            std::ffi::CString::new(pair.as_str())
                .map_err(|_| "an environment value has a NUL in it".to_string())?,
        );
    }
    let mut env_pointers: Vec<*const libc::c_char> =
        envp.iter().map(|pair| pair.as_ptr()).collect();
    env_pointers.push(std::ptr::null());

    unsafe { libc::execve(program.as_ptr(), pointers.as_ptr(), env_pointers.as_ptr()) };
    let err = std::io::Error::last_os_error();
    // 127 is "there is no such program", which is what a shell means by it and what a caller expects to
    // be able to distinguish from "the program ran and failed".
    let code = if err.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    };
    eprintln!("harness-container-exec: cannot run '{}': {err}", args[0]);
    unsafe { libc::_exit(code) };
}

/// The container's own side of its interactive stdio, held between `prepare_stdio` and the moment the
/// container's descriptors are installed (just before `execve`).
#[cfg(target_os = "linux")]
enum ContainerStdio {
    /// The pty's slave: it becomes stdin, stdout and stderr.
    Terminal(std::fs::File),
    /// A pipe's read end: it becomes stdin, and the output still goes straight to the log.
    Pipe(std::os::fd::OwnedFd),
}

/// Allocate the container's interactive stdio and report the **far end** to the manager.
///
/// A terminal container gets a pty; `-i` without `-t` gets a pipe. Only the far end is reported here —
/// the container's own descriptors are installed by [`install_stdio`] near `execve`, so the helper's
/// setup messages still land in the log rather than on the operator's terminal.
#[cfg(target_os = "linux")]
fn prepare_stdio(
    plan: &harness_docker_containers::spec::Plan,
    terminal: bool,
) -> Result<ContainerStdio, String> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    if terminal {
        let mut pty = open_terminal()?;
        // The manager owns the master from here; a copy in this process would keep the terminal alive
        // past the container's own end.
        harness_vm_network::tap::send_fd(plan.stdio_report_fd, pty.master().as_raw_fd())?;
        // A session of the container's own, so the pty can become its controlling terminal.
        if unsafe { libc::setsid() } < 0 {
            return Err(format!(
                "cannot give the container its own session ({})",
                std::io::Error::last_os_error()
            ));
        }
        let slave = pty
            .slave
            .take()
            .ok_or_else(|| "the pty has no slave to give the container".to_string())?;
        drop(pty);
        Ok(ContainerStdio::Terminal(slave))
    } else {
        let mut ends = [0i32; 2];
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(format!(
                "cannot make the container's stdin pipe ({})",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `pipe2` produced two fresh descriptors, and each `OwnedFd` takes exactly one of them.
        let read_end = unsafe { std::os::fd::OwnedFd::from_raw_fd(ends[0]) };
        let write_end = unsafe { std::os::fd::OwnedFd::from_raw_fd(ends[1]) };
        harness_vm_network::tap::send_fd(plan.stdio_report_fd, write_end.as_raw_fd())?;
        // The manager holds the write end; this process must not.
        drop(write_end);
        Ok(ContainerStdio::Pipe(read_end))
    }
}

/// Make the prepared stdio the container's own descriptors, just before it execs.
#[cfg(target_os = "linux")]
fn install_stdio(stdio: &mut ContainerStdio) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;
    match stdio {
        ContainerStdio::Terminal(slave) => {
            let slave_fd = slave.as_raw_fd();
            if unsafe { libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) } != 0 {
                return Err(format!(
                    "cannot make the pty the container's terminal ({})",
                    std::io::Error::last_os_error()
                ));
            }
            for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if unsafe { libc::dup2(slave_fd, fd) } < 0 {
                    return Err(format!(
                        "cannot attach the pty to the container ({})",
                        std::io::Error::last_os_error()
                    ));
                }
            }
        }
        ContainerStdio::Pipe(read_end) => {
            // `dup2` clears `FD_CLOEXEC` on the new stdin, which is what the container needs.
            if unsafe { libc::dup2(read_end.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
                return Err(format!(
                    "cannot give the container its stdin pipe ({})",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(())
}

/// Apply the image's recorded non-root ownership to the container's mounted root filesystem.
///
/// The file is `<image tree>.owners` (`harness_docker_containers::rootfs`), one `uid gid path` per
/// line, written by the unpacker because it cannot apply it itself: `chown` to another uid needs
/// `CAP_CHOWN` on the filesystem's own user namespace, which an unprivileged process does not have.
/// **This** process is namespace root, and the overlay it just mounted is the container's own, so the
/// `chown` works — it copies the file up into the container's upper layer first, which is why the
/// shared tree keeps its host ownership and one container's owners never leak into another's.
///
/// A path that is gone, a uid the container does not map and an unreadable records file are all
/// **lines in the log, not a failed container**: an image whose ownership cannot be applied is still
/// an image that should start, and the failure is the operator's to see.
fn apply_owners(rootfs: &std::path::Path, owners: Option<&std::path::Path>) {
    let Some(owners) = owners else { return };
    let Ok(contents) = std::fs::read_to_string(owners) else {
        return;
    };
    let mut applied = 0u32;
    let mut refused = 0u32;
    let mut first = String::new();
    for line in contents.lines() {
        let mut fields = line.splitn(3, ' ');
        let (Some(uid), Some(gid), Some(path)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(uid), Ok(gid)) = (uid.parse::<u32>(), gid.parse::<u32>()) else {
            continue;
        };
        let Ok(destination) = inside(rootfs, path) else {
            continue;
        };
        if !destination.symlink_metadata().is_ok() {
            // A later layer deleted it (or a whiteout removed it): nothing to own.
            continue;
        }
        match std::os::unix::fs::chown(&destination, Some(uid), Some(gid)) {
            Ok(()) => applied += 1,
            Err(err) => {
                refused += 1;
                if first.is_empty() {
                    first = format!("{path}: {err}");
                }
            }
        }
    }
    if applied > 0 || refused > 0 {
        eprintln!(
            "harness-container-exec: applied the image's owners to {applied} path(s){}{}",
            if refused > 0 { format!("; {refused} refused") } else { String::new() },
            if first.is_empty() { String::new() } else { format!(" (first: {first})") },
        );
    }
}
