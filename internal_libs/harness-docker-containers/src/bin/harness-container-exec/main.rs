//! `harness-container-exec` — the half of a container that touches the kernel.
//!
//! One invocation per container: the manager writes the OCI `config.json` and our `plan.yml` into the
//! bundle and runs this. The helper
//!
//! 1. creates a **user namespace** with a single mapping by default, `0 <the operator> 1`, so the
//!    container has a real root inside and everything it writes on the host is the operator's own file.
//!    That mapping is the one an unprivileged process may always write, which is why the default needs no
//!    `newuidmap`/`/etc/subuid` (§7.2). With `--container-uid-range`, a parent writes the additional
//!    `1..=N` mappings from the operator's subuid/subgid blocks before the child execs, so the container
//!    can use its own users without losing the default root mapping. It is *not* the identity mapping the
//!    sandbox wrapper uses: a command wants `getpwuid(getuid())` to name the operator, a container wants to be root;
//! 2. creates the **mount, PID, UTS, IPC and network** namespaces. The PID namespace is what makes
//!    "kill the container" mean "kill everything it left behind" — the container's process is PID 1
//!    there, and the namespace dies with it. The network namespace is ours to create (an unprivileged
//!    process can never join one the host owns), which is exactly the hand-off §5 describes: the tap is
//!    created here and reported back, so the container is born on our wire;
//! 3. assembles the **root filesystem**: the image's flattened tree as the overlay's read-only lower,
//!    the container's own upper and work, and every mount the OCI document names (the container's
//!    `/proc`, `/dev`, `/dev/pts`, `/dev/shm`, `/sys`, its own resolver and hosts files, and its named
//!    volumes) — mounted *before* the pivot, so nothing can be added from inside;
//! 4. **pivots** into it and executes the process the document describes, with the document's
//!    arguments, environment and working directory. Output goes to the bundle's log, which is what
//!    `docker logs` reads. Just before that `execve` it writes one byte to `<bundle>/started`: the marker
//!    the manager waits for before it calls the container **running**, so that a later `--join` (an
//!    `exec`) can never arrive while the namespaces are still the host's.
//!
//! **`--join <pid>` is the other half**: instead of starting a container, run *one command inside* one
//! that is already running (`docker exec`, the agent's `container_exec` tool). The helper opens the
//! container's namespace descriptors, joins them — the **user** namespace first, because that is what
//! grants the capabilities the others are checked against — forks (the PID namespace applies to children,
//! so the command is born inside the container while this process stays outside to report its exit
//! status), and executes the command with the container's own environment and working directory.
//! `--tty` gives it a **pty** inside the container instead of pipes, for `docker exec -it`: the helper
//! relays the terminal to its own stdin/stdout, so the client on the other side of the harness's socket
//! drives a real terminal.
//!
//! Exit codes follow the OCI runtime convention, because a caller switching from `crun` should not have
//! to learn a new one: **125** a runtime failure (this process could not set the container up), **126**
//! the container's program could not be executed, **127** it was not found.

#[cfg(target_os = "linux")]
mod userns;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod command;
#[cfg(target_os = "linux")]
mod archive;
#[cfg(target_os = "linux")]
mod terminal;
#[cfg(target_os = "linux")]
mod join;
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
use userns::*;
#[cfg(target_os = "linux")]
use mounts::*;
#[cfg(target_os = "linux")]
use command::*;
#[cfg(target_os = "linux")]
use archive::*;
#[cfg(target_os = "linux")]
use terminal::*;
#[cfg(target_os = "linux")]
use join::*;
#[cfg(target_os = "linux")]
use container::*;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("harness-container-exec is Linux-only");
    std::process::exit(125);
}

#[cfg(target_os = "linux")]
fn main() {
    let code = run();
    std::process::exit(code);
}

/// The OCI runtime convention: a failure to set the container (or an `exec`'d command) up is 125. The
/// runtime half reads that number as *a refusal with a sentence* rather than a command's own exit status,
/// which is why it lives in one place.
#[cfg(target_os = "linux")]
const RUNTIME_FAILURE: i32 = harness_docker_containers::EXIT_RUNTIME_FAILURE;

/// The private argument used only by the parent-mapped uid-range re-exec.
#[cfg(target_os = "linux")]
const INSIDE_USERNS_ARG: &str = "--internal-userns-child";

#[cfg(target_os = "linux")]
fn run() -> i32 {
    let mut invocation = match parse_args() {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("{message}");
            return RUNTIME_FAILURE;
        }
    };
    if let Some(ArchiveOperation::UpperOut { owners }) = invocation.archive.as_mut() {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        if let Err(err) = std::io::stdin().read_to_end(&mut bytes) {
            eprintln!("harness-container-exec: cannot read build file owners: {err}");
            return RUNTIME_FAILURE;
        }
        *owners = match serde_json::from_slice(&bytes) {
            Ok(owners) => owners,
            Err(err) => {
                eprintln!("harness-container-exec: build file owners are invalid: {err}");
                return RUNTIME_FAILURE;
            }
        };
    }
    // A range-mapped re-exec starts with an empty id map and cannot yet read its host-owned bundle. Wait
    // before even loading the OCI plan; the parent writes both maps as soon as this namespace appears.
    if invocation.inside_userns {
        if let Err(err) = wait_for_the_map() {
            eprintln!("harness-container-exec: {err}");
            return RUNTIME_FAILURE;
        }
    }
    let spec = match harness_docker_containers::manager::load_spec(&invocation.bundle) {
        Ok(spec) => spec,
        Err(err) => {
            eprintln!("{err}");
            return RUNTIME_FAILURE;
        }
    };
    if let Some(operation) = &invocation.archive {
        // Both helper paths `_exit` with the archive operation's status on success: a stopped bundle
        // mounts its own overlay; a running container is joined in the same namespaces as `exec`.
        let result = match &invocation.mode {
            Mode::Run => archive_stopped(&spec, operation, invocation.inside_userns),
            Mode::Join { pid, .. } => archive_running(&spec, *pid, operation),
        };
        return match result {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("harness-container-exec: {err}");
                RUNTIME_FAILURE
            }
        };
    }
    match instantiate(&spec, &invocation) {
        Ok(()) => RUNTIME_FAILURE, // unreachable: both paths exit with a status
        Err(err) => {
            eprintln!("harness-container-exec: {err}");
            RUNTIME_FAILURE
        }
    }
}

/// Do what this invocation asked for: start the container, or join a running one.
#[cfg(target_os = "linux")]
fn instantiate(
    spec: &harness_docker_containers::ContainerSpec,
    invocation: &Invocation,
) -> Result<(), String> {
    match &invocation.mode {
        Mode::Run => set_up(spec.clone(), None, invocation.inside_userns),
        Mode::Join { pid, tty } => {
            join(spec, *pid, *tty, &invocation.command, &invocation.env, None)
        }
    }
}

/// What this invocation was asked to do.
#[cfg(target_os = "linux")]
enum Mode {
    /// Start the container the bundle describes: namespaces, rootfs, pivot, exec.
    Run,
    /// Run one command **inside** a container that is already running, by joining its namespaces.
    Join { pid: u32, tty: bool },
}


/// One invocation: the bundle, what to do with it, and (for `--join`) the command to run and the
/// environment the caller wants to add to it.
#[cfg(target_os = "linux")]
struct Invocation {
    bundle: std::path::PathBuf,
    mode: Mode,
    command: Vec<String>,
    /// `NAME=value` pairs the caller passes **over** the container's own environment: `docker exec -e`,
    /// and the agent's `container_exec` with an `env` argument. The container's own values are the base,
    /// exactly as Docker's own `exec` behaves.
    env: Vec<String>,
    /// A one-shot copy, either mounting a stopped bundle or joining a running container's namespaces.
    archive: Option<ArchiveOperation>,
    /// Internal re-exec after a parent created this process's user namespace.
    inside_userns: bool,
}

/// `--bundle <dir>` [**`--join <pid>`** [`--tty`] `-- <command…>`]: what to run, and where.
///
/// Without `--join` this starts the container the bundle describes. With it, it runs the command after
/// `--` inside the container whose process is `<pid>` — the container is already up, and its namespaces
/// are the ones this process joins.
#[cfg(target_os = "linux")]
fn parse_args() -> Result<Invocation, String> {
    const USAGE: &str = "usage: harness-container-exec --bundle <dir> [--join <pid> [--tty] [--env NAME=value]… -- <command…>]";
    let mut args = std::env::args().skip(1);
    let mut bundle = None;
    let mut pid = None;
    let mut tty = false;
    let mut command = Vec::new();
    let mut env = Vec::new();
    let mut archive: Option<ArchiveOperation> = None;
    let mut inside_userns = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bundle" => bundle = args.next().map(std::path::PathBuf::from),
            "--join" => {
                pid = Some(
                    args.next()
                        .and_then(|value| value.parse::<u32>().ok())
                        .ok_or_else(|| {
                            format!("--join needs the container's process id ({USAGE})")
                        })?,
                )
            }
            "--tty" => tty = true,
            "--internal-userns-child" => inside_userns = true,
            "--archive-upper-out" => {
                if archive.replace(ArchiveOperation::UpperOut { owners: std::collections::BTreeMap::new() }).is_some() {
                    return Err("one archive operation may be requested at a time".to_string());
                }
            }
            "--prepare-upper-removal" => {
                if archive.replace(ArchiveOperation::PrepareUpperRemoval).is_some() {
                    return Err("one archive operation may be requested at a time".to_string());
                }
            }
            "--archive-out" => {
                let path = args
                    .next()
                    .ok_or_else(|| format!("--archive-out needs a container path ({USAGE})"))?;
                if archive.replace(ArchiveOperation::Out { path }).is_some() {
                    return Err("one archive operation may be requested at a time".to_string());
                }
            }
            "--archive-in" => {
                let path = args
                    .next()
                    .ok_or_else(|| format!("--archive-in needs a container path ({USAGE})"))?;
                if archive.replace(ArchiveOperation::In { path }).is_some() {
                    return Err("one archive operation may be requested at a time".to_string());
                }
            }
            "--archive-stat" => {
                let path = args
                    .next()
                    .ok_or_else(|| format!("--archive-stat needs a container path ({USAGE})"))?;
                if archive.replace(ArchiveOperation::Stat { path }).is_some() {
                    return Err("one archive operation may be requested at a time".to_string());
                }
            }
            "--env" => {
                let pair = args
                    .next()
                    .ok_or_else(|| format!("--env needs NAME=value ({USAGE})"))?;
                if !pair.contains('=') {
                    return Err(format!("--env takes NAME=value, and '{pair}' has no '='"));
                }
                env.push(pair);
            }
            // Everything after `--` is the command and its arguments, verbatim: a leading `-` in an
            // argument must not be read as a flag of ours.
            "--" => {
                command = args.by_ref().collect();
                break;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}' ({USAGE})")),
        }
    }
    let bundle = bundle.ok_or_else(|| format!("--bundle is required ({USAGE})"))?;
    if pid.is_none() && (!command.is_empty() || tty || !env.is_empty()) {
        return Err(format!(
            "a command (and --tty/--env) belong with --join ({USAGE})"
        ));
    }
    if archive.is_some() && (tty || !env.is_empty() || !command.is_empty()) {
        return Err(
            "an archive operation cannot also be an exec command, `--tty` or `--env`".to_string(),
        );
    }
    Ok(Invocation {
        bundle,
        mode: match pid {
            Some(pid) => Mode::Join { pid, tty },
            None => Mode::Run,
        },
        command,
        env,
        archive,
        inside_userns,
    })
}


#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The range a container may map comes from the operator's own line in `/etc/subuid`, matched by
    /// name **or** by numeric id — a system may write either — and a file without a line for it grants
    /// nothing (which the caller turns into a sentence rather than an empty mapping).
    /// A range wider than the operator's blocks is **refused**, never narrowed: a silent clamp would fail
    /// much later, inside a `chown` in some build, with a kernel sentence instead of one about the block.
    #[test]
    fn named_users_are_resolved_only_from_the_image_database() {
        let root = std::env::temp_dir().join(format!("harness-user-lookup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("etc")).expect("etc");
        std::fs::write(
            root.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nlocal:x:1000:1000:Local:/home/local:/bin/false\n",
        )
        .expect("passwd");
        std::fs::write(root.join("etc/group"), "root:x:0:\nlocal:x:1000:\nusers:x:100:\n").expect("group");
        assert_eq!(resolve_user_ids(&root, Some("local"), 0, 0).expect("named user"), (1000, 1000));
        assert_eq!(resolve_user_ids(&root, Some("local:users"), 0, 0).expect("named group"), (1000, 100));
        assert_eq!(resolve_user_ids(&root, Some("1000:users"), 1000, 0).expect("numeric user"), (1000, 100));
        let refused = resolve_user_ids(&root, Some("missing"), 0, 0).expect_err("no host fallback");
        assert!(refused.contains("image's /etc/passwd"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_range_wider_than_the_operators_blocks_is_refused_rather_than_narrowed() {
        assert_eq!(
            available_range(1000, 65536, 65536, "operator").expect("it fits"),
            1000
        );
        let refused = available_range(65536, 1000, 65536, "operator").expect_err("too wide");
        assert!(refused.contains("65536"), "{refused}");
        assert!(refused.contains("1000"), "{refused}");
        assert!(refused.contains("usermod --add-subuids"), "{refused}");
        let refused =
            available_range(65536, 65536, 100, "operator").expect_err("the gid block is too small");
        assert!(refused.contains("/etc/subgid"), "{refused}");
        let refused = available_range(10, 0, 0, "operator").expect_err("no block");
        assert!(refused.contains("no id range"), "{refused}");
    }

    #[test]
    fn the_operator_s_subuid_block_is_read_by_name_or_by_id() {
        let text = "# a comment\nother:200000:65536\noperator:100000:65536\n";
        assert_eq!(subid_range_in(text, "operator", 1000), (100000, 65536));
        assert_eq!(
            subid_range_in(text, "nobody", 1000),
            (0, 0),
            "a user with no line has no range"
        );
        let numeric = "1000:300000:4096\n";
        assert_eq!(
            subid_range_in(numeric, "operator", 1000),
            (300000, 4096),
            "a numeric line matches the id"
        );
        let broken = "operator:not-a-number:65536\n";
        assert_eq!(
            subid_range_in(broken, "operator", 1000),
            (0, 0),
            "a line that is not numbers grants nothing"
        );
    }
}

/// One line into the container's log, so an operator can see what was mapped.
#[cfg(target_os = "linux")]
fn harness_log_line(line: String) {
    eprintln!("harness-container-exec: {line}");
}

/// The operator's own name and uid, for the refusal an image with another user gets.
#[cfg(target_os = "linux")]
fn whoami() -> String {
    format!("uid {} outside", unsafe { libc::getuid() })
}

/// A `wait` status as the exit code the container's process reported.
#[cfg(target_os = "linux")]
fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        RUNTIME_FAILURE
    }
}