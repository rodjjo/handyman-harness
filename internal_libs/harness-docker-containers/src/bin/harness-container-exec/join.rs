//! Joining a running container: the namespace descriptors and the traced child.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

use super::*;

/// Run one command **inside** a container that is already running.
///
/// The whole mechanism is `setns`: the container's namespaces belong to the process the manager started
/// (the container's PID 1, whose parent is the helper invocation that created it), and this process —
/// the same operator, unprivileged — joins them. The order matters twice:
///
/// * the **user** namespace is joined first, because it is what grants the `CAP_SYS_ADMIN` the other
///   joins are checked against (each namespace is owned by that user namespace, and the kernel checks the
///   capability *in the owner*);
/// * the **PID** namespace only applies to children, so the command is forked: the child is born inside
///   the container, and this process stays outside to report its exit status — and to hold the pty for a
///   terminal session.
///
/// Everything is read **before** any join: the namespace descriptors are the host's `/proc/<pid>/ns/*`
/// paths, and after joining the mount namespace `/proc` is the container's. The command's environment and
/// working directory come from the same document the container was started with, so `exec` sees what the
/// container's own process sees.
#[cfg(target_os = "linux")]
pub(crate) fn join(
    spec: &harness_docker_containers::ContainerSpec,
    pid: u32,
    tty: bool,
    command: &[String],
    overrides: &[String],
    archive: Option<&ArchiveOperation>,
) -> Result<(), String> {
    if command.is_empty() && archive.is_none() {
        return Err("exec needs a command to run inside the container".to_string());
    }
    let oci = &spec.oci;
    let base: Vec<String> = oci["process"]["env"]
        .as_array()
        .map(|env| {
            env.iter()
                .filter_map(|pair| pair.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // What the caller passed wins over the container's own values, and a name the caller names **once**
    // appears once — the same merge the create path does, so `docker exec -e PATH=…` means what it says.
    let env = merge_environment(&base, overrides);
    let cwd = oci["process"]["cwd"].as_str().unwrap_or("/").to_string();
    let (uid, gid) = resolve_user_ids(
        &spec.plan.image_tree,
        oci["process"]["user"]["username"].as_str(),
        oci["process"]["user"]["uid"].as_u64().unwrap_or(0) as u32,
        oci["process"]["user"]["gid"].as_u64().unwrap_or(0) as u32,
    )?;

    // The descriptors, opened while the paths still mean what they say on the host.
    //
    // **The PID namespace is `pid_for_children`, not `pid`**, and that is the whole subtlety of joining a
    // container from outside: `unshare(CLONE_NEWPID)` applies to *children*, so the process the manager
    // recorded — the invocation that holds the container's namespaces — is itself still in the **host's**
    // PID namespace, and its children are the ones inside the container. `/proc/<pid>/ns/pid` therefore
    // names the host's namespace (and `setns` to it is refused with `EPERM`, because the check is against
    // the initial user namespace), while `/proc/<pid>/ns/pid_for_children` names the container's. The
    // other five namespaces do move the caller, so `ns/<name>` is the container's for those.
    let namespaces: [(&str, libc::c_int); 6] = [
        ("user", libc::CLONE_NEWUSER),
        ("mnt", libc::CLONE_NEWNS),
        ("uts", libc::CLONE_NEWUTS),
        ("ipc", libc::CLONE_NEWIPC),
        ("net", libc::CLONE_NEWNET),
        ("pid_for_children", libc::CLONE_NEWPID),
    ];
    // The container's **root**, as a descriptor: `/proc/<pid>/root` is a magic link the kernel resolves in
    // the *target's* mount namespace, which is the only way to name the container's root from outside —
    // see `become_the_command` for why joining the mount namespace is not enough.
    let root_path = format!("/proc/{pid}/root");
    let root = std::fs::File::open(&root_path)
        .map_err(|err| format!("cannot open the container's root ({root_path}): {err}"))?;

    let mut opened = Vec::with_capacity(namespaces.len());
    for (name, flag) in namespaces {
        let path = format!("/proc/{pid}/ns/{name}");
        let file = std::fs::File::open(&path).map_err(|err| {
            format!("cannot open the container's {name} namespace ({path}): {err} — is the container still running?")
        })?;
        opened.push((name, flag, file));
    }
    let upper_operation = matches!(archive, Some(ArchiveOperation::UpperOut { .. } | ArchiveOperation::PrepareUpperRemoval));
    for (name, flag, file) in &opened {
        if upper_operation && *name != "user" {
            // The upper is in the host's filesystem namespace. These internal build operations need the
            // container's uid map/capabilities, but must keep the host mount namespace to name its bundle.
            continue;
        }
        use std::os::fd::AsRawFd as _;
        if unsafe { libc::setns(file.as_raw_fd(), *flag) } != 0 {
            return Err(format!(
                "cannot join the container's {name} namespace: {}",
                std::io::Error::last_os_error()
            ));
        }
        trace_join(name);
    }

    // A terminal, when the caller asked for one: allocated **after** the joins, so it is a pty of the
    // container's own (its `/dev/pts` is mounted there, and the container's filesystem is what
    // `ptsname` names).
    let mut terminal = if tty { Some(open_terminal()?) } else { None };

    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!(
            "cannot fork the exec'd command ({})",
            std::io::Error::last_os_error()
        ));
    }
    if child == 0 {
        let code = if let Some(operation) = archive {
            let result = match operation {
                ArchiveOperation::UpperOut { owners } => perform_upper_archive(spec, owners),
                ArchiveOperation::PrepareUpperRemoval => {
                    harness_docker_containers::upper::make_bundle_removable(&spec.plan.bundle)
                }
                _ => chroot_to(&root).and_then(|()| perform_archive(operation)),
            };
            match result {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("harness-container-exec: {err}");
                    RUNTIME_FAILURE
                }
            }
        } else {
            match become_the_command(
                spec,
                command,
                &env,
                &cwd,
                uid,
                gid,
                terminal.as_mut(),
                &root,
            ) {
                Ok(()) => RUNTIME_FAILURE, // unreachable: a successful path execs
                Err(err) => {
                    eprintln!("harness-container-exec: {err}");
                    RUNTIME_FAILURE
                }
            }
        };
        unsafe { libc::_exit(code) };
    }

    // The parent lets go of the pty's **slave**, which only the command should hold: a reader on this side
    // would keep the terminal alive for ever, and the relay below would never see the command end (it ends
    // when the master reports the last slave closed). `fork` gave each side its own descriptors, so this
    // closes only the parent's copy.
    if let Some(terminal) = terminal.as_mut() {
        terminal.slave.take();
    }

    // The parent: the pty's relay for a terminal session, then the child's status. Without a terminal it
    // has nothing to do but wait, and the child's own stdio is the pipes the caller gave us.
    if let Some(terminal) = &terminal {
        // Where the API records a **new terminal size** (`POST /exec/{id}/resize`): the parent is the
        // process the client addresses (it relays the pty), and its filesystem is still the host's — the
        // child chroots, this process does not — so the bundle path is reachable here.
        let size_file = spec
            .plan
            .bundle
            .join(format!("exec-{}.size", std::process::id()));
        relay_terminal(terminal, &size_file);
    }
    let mut status: libc::c_int = 0;
    if unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
        return Err(format!(
            "cannot wait for the exec'd command ({})",
            std::io::Error::last_os_error()
        ));
    }
    let code = exit_code(status);
    unsafe { libc::_exit(code) };
}

/// Say (on stderr, only when `HARNESS_CONTAINER_EXEC_TRACE` is set) which namespace was joined and what
/// this process looks like inside it.
///
/// A join that fails is reported as `EPERM` however it failed, and which of the two capabilities the kernel
/// checks was missing is not in the error — so the trace prints the identity and the capability set after
/// each step. It is also the fastest way for an operator to see *why* an `exec` was refused on their host.
#[cfg(target_os = "linux")]
pub(crate) fn trace_join(name: &str) {
    if std::env::var_os("HARNESS_CONTAINER_EXEC_TRACE").is_none() {
        return;
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |key: &str| {
        status
            .lines()
            .find(|line| line.starts_with(key))
            .unwrap_or("(none)")
            .trim()
            .to_string()
    };
    eprintln!(
        "harness-container-exec: joined {name}: {} {}",
        field("Uid:"),
        field("CapEff:")
    );
}
