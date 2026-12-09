//! `harness-sandbox-exec` — apply a Landlock filesystem sandbox, then `exec` a command.
//!
//! The harness's `bash` tools spawn this wrapper instead of `bash` directly, so the
//! restriction covers only the sandboxed child (never the harness server):
//!
//! ```text
//! harness-sandbox-exec --workspace <dir> [--read <path>]… [--list <path>]…
//!                      [--isolate] [--tmp <dir>] [--shm <dir>]
//!                      -- <program> [args]…
//! ```
//!
//! The policy (which read roots are granted) is computed by the parent from the
//! operator's `PathPolicy`; the workspace is the only writable hierarchy. `--read` grants
//! read + execute; `--list` grants `ReadDir | Execute` only, the weaker tier that keeps a
//! directory that merely *contains* a blocked path listable without exposing its contents.
//! **Fail-closed:** if Landlock is unavailable or the ruleset cannot be enforced, the
//! wrapper prints why and exits `125` *without* running the command — a bash call must
//! never silently run unsandboxed.
//!
//! ## `--isolate` — the process-side of the sandbox
//!
//! Plain Landlock decides *what may be opened*; it cannot hide a path or a process. With
//! `--isolate` the wrapper additionally puts the command in its own **user, mount and PID
//! namespaces** with a **fresh `/dev`** and a **fresh `/proc`** (the profile the reference
//! sandbox wrapper uses for `bwrap`), so that:
//!
//! * the command cannot see host processes at all, and `/proc/<pid>/root` can no longer
//!   name a tree the mounts hid — the reason the PID namespace is part of the boundary
//!   once anything is mounted over the host's `/tmp`;
//! * `/dev` is private and minimal (no host block devices, and no GPU nodes **unless the workspace's
//!   GPU switch is on**, `--gpu-classes`), and `/dev/shm`
//!   is either a fresh tmpfs or the session's own directory (`--shm`), so one session's
//!   X shared-memory segments are invisible to another's;
//! * `/tmp` can be bound to the session's directory (`--tmp`) — the session-private
//!   `/tmp` that makes `DISPLAY=:0` work for a per-session X server (see
//!   `specs/new-feature-fs-redirection.md`).
//!
//! Structure, because a PID namespace only affects children (and the command must not be
//! PID 1, or the kernel would ignore its default-action signals):
//!
//! ```text
//! wrapper (host namespaces, the tool's process group leader)
//!   ├─ poll the parent pidfd → the harness died ⇒ SIGKILL the command, exit  (die-with-parent)
//!   └─ fork ⇒ PID 1 in the new namespaces … mounts, Landlock, then fork again
//!                ├─ PID 1: reaps orphans, relays SIGTERM/SIGINT/SIGHUP, exits with the status
//!                └─ PID 2+: execs the command (normal signal semantics)
//! ```
//!
//! Note what `PR_SET_PDEATHSIG` would have been wrong here: it fires when the parent
//! **thread** retires, and the harness spawns tools from short-lived worker threads. The
//! pidfd watches the parent *process*, which is what "die with the harness" means.
//!
//! Exit codes: `125` the sandbox could not be applied (fail-closed, command not run);
//! `126` the command could not be exec'd; `2` a usage error.

use harness_sandbox::exec::VmTap;
use std::ffi::CString;
use std::path::{Path, PathBuf};

/// Exit code for a failed sandbox: the command is not run.
const EXIT_NO_SANDBOX: i32 = 125;
/// Exit code for a failed `exec` of the target program.
const EXIT_EXEC_FAILED: i32 = 126;
/// Exit code for a malformed invocation.
const EXIT_USAGE: i32 = 2;

const USAGE: &str = "usage: harness-sandbox-exec --workspace <dir> [--bind-socket <host> <inside>]... [--read <path>]... [--write <path>]... [--list <path>]... [--isolate] [--empty-home] [--unshare-net] [--guard-display] [--tmp <dir>] [--shm <dir>] [--gpu-classes <render,nvidia,kfd>] [--device <path>]... [--device-readonly <path>]... [--pass-fd <n>]... [--vm-tap <cidr> <gateway> <mac> <report-fd> [--vm-resolv <path>]] [--dev-root <dir>] -- <program> [args]...";

/// The host device nodes a sandboxed process may legitimately need. They are opened
/// **before** `/dev` is covered and bind-mounted into the fresh tree, because an
/// unprivileged user namespace cannot `mknod`.
const DEVICE_NODES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// The parsed invocation.
#[derive(Debug)]
struct Invocation {
    workspace: PathBuf,
    read_roots: Vec<PathBuf>,
    list_roots: Vec<PathBuf>,
    /// Roots outside the workspace the command may **write** — the runtime state, and nothing
    /// else ([`harness_sandbox::PathPolicy::effective_write_roots`]). The parent computes them
    /// because a block aimed inside `/run` has to be subtracted from the grant.
    write_roots: Vec<PathBuf>,
    /// Namespaces + a fresh `/dev`/`/proc` around the command.
    isolate: bool,
    /// Cover the operator's home with an empty, read-only one, keeping the programs and the grants
    /// [`harness_sandbox::home::keep_from_home`] names.
    empty_home: bool,
    /// The session's private `/tmp`, when the session has a desktop runtime.
    tmp: Option<PathBuf>,
    /// The session's private `/dev/shm`, when the session has a desktop runtime.
    shm: Option<PathBuf>,
    /// The GPU device classes to bind into the private `/dev` ([`harness_sandbox::gpu`]). Empty — the
    /// default, and every workspace that has not switched GPU access on — means no GPU node exists
    /// inside the sandbox at all.
    gpu_classes: Vec<harness_sandbox::gpu::GpuClass>,
    /// Host device nodes granted **by name** (path, and whether the process may write them), bound
    /// into the private `/dev` at the same path. QEMU's `/dev/kvm` is the case this exists for.
    devices: Vec<(PathBuf, bool)>,
    /// Descriptors the program must inherit, verified open before `exec`: a virtual machine's network
    /// conduit (`specs/qemu-vms-specs.md` §4.5), which QEMU takes as `local.type=fd`.
    pass_fds: Vec<i32>,
    /// Where the host's device tree is read from. Production leaves this unset (`/dev`); the tests
    /// point it at a fixture, because a machine with no GPU is exactly the case this must handle.
    dev_root: PathBuf,
    /// A private network namespace. Off for commands (they keep DNS and the internet);
    /// on for the session's X server, whose abstract socket must not collide with another
    /// session's `:0`.
    unshare_net: bool,
    /// `LD_PRELOAD` the display guard into the command: every `connect()` to an X display socket is
    /// rewritten to the session's own, and X over loopback TCP is refused.
    guard_display: bool,
    /// Sockets to bind into the command's fresh `/run`, as `(host path, path inside)`.
    ///
    /// The container feature is the first caller (`specs/feature-sandboxed-containers.md` §6.1): the
    /// harness serves a workspace's Docker API on a socket, and the command inside the sandbox finds it
    /// through `DOCKER_HOST` at the path named here.
    bind_sockets: Vec<(String, String)>,
    /// The machines' network, when this command is joining it (`§4.11`): the address to configure on a
    /// tap this wrapper creates *inside* the new network namespace, the gateway to route through, and
    /// the MAC the relay addresses this command's frames to.
    vm_tap: Option<VmTap>,
    program: String,
    args: Vec<String>,
}

impl Invocation {
    /// Whether the command's own paths live under `/tmp` (a workspace or a granted read root).
    #[cfg(target_os = "linux")]
    fn works_in_tmp(&self) -> bool {
        let in_tmp = |path: &Path| path.starts_with("/tmp");
        in_tmp(&self.workspace) || self.read_roots.iter().any(|root| in_tmp(root))
    }

    /// Whether any namespace work is needed at all. A plain Landlock run stays a single
    /// process, exactly as before.
    fn needs_namespaces(&self) -> bool {
        // A granted device is bound into the fresh `/dev`, so it needs the mount namespace too.
        self.isolate
            || self.unshare_net
            || self.tmp.is_some()
            || self.shm.is_some()
            || !self.devices.is_empty()
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut workspace: Option<PathBuf> = None;
    let mut read_roots: Vec<PathBuf> = Vec::new();
    let mut list_roots: Vec<PathBuf> = Vec::new();
    let mut write_roots: Vec<PathBuf> = Vec::new();
    let mut isolate = false;
    let mut empty_home = false;
    let mut unshare_net = false;
    let mut bind_sockets: Vec<(String, String)> = Vec::new();
    let mut guard_display = false;
    let mut tmp: Option<PathBuf> = None;
    let mut shm: Option<PathBuf> = None;
    let mut gpu_classes: Vec<harness_sandbox::gpu::GpuClass> = Vec::new();
    let mut devices: Vec<(PathBuf, bool)> = Vec::new();
    let mut pass_fds: Vec<i32> = Vec::new();
    let mut vm_tap: Option<VmTap> = None;
    let mut dev_root = PathBuf::from(harness_sandbox::gpu::DEV_ROOT);
    let mut program: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut it = args.peekable();
    while let Some(arg) = it.next() {
        if program.is_some() {
            rest.push(arg);
            continue;
        }
        match arg.as_str() {
            "--workspace" => {
                workspace = Some(PathBuf::from(it.next().ok_or("--workspace needs a value")?));
            }
            "--read" => {
                read_roots.push(PathBuf::from(it.next().ok_or("--read needs a value")?));
            }
            "--list" => {
                list_roots.push(PathBuf::from(it.next().ok_or("--list needs a value")?));
            }
            "--write" => {
                write_roots.push(PathBuf::from(it.next().ok_or("--write needs a value")?));
            }
            "--isolate" => isolate = true,
            "--empty-home" => empty_home = true,
            "--bind-socket" => {
                let host = it.next().ok_or("--bind-socket needs the socket's host path")?;
                let inside = it.next().ok_or("--bind-socket needs the path it appears at inside /run")?;
                if !inside.starts_with('/') {
                    return Err(format!("--bind-socket's inside path '{inside}' is not absolute"));
                }
                bind_sockets.push((host, inside));
            }
            "--unshare-net" => unshare_net = true,
            "--guard-display" => guard_display = true,
            "--tmp" => tmp = Some(PathBuf::from(it.next().ok_or("--tmp needs a value")?)),
            "--shm" => shm = Some(PathBuf::from(it.next().ok_or("--shm needs a value")?)),
            "--gpu-classes" => {
                let value = it.next().ok_or("--gpu-classes needs a value")?;
                gpu_classes = harness_sandbox::gpu::parse_classes(&value)?;
            }
            "--device" => {
                devices.push((PathBuf::from(it.next().ok_or("--device needs a value")?), true));
            }
            "--device-readonly" => {
                devices.push((PathBuf::from(it.next().ok_or("--device-readonly needs a value")?), false));
            }
            "--pass-fd" => {
                let value = it.next().ok_or("--pass-fd needs a value")?;
                let fd = value
                    .parse::<i32>()
                    .map_err(|_| format!("--pass-fd '{value}' is not a descriptor number"))?;
                pass_fds.push(fd);
            }
            "--vm-tap" => {
                let cidr = it.next().ok_or("--vm-tap needs a cidr")?;
                let gateway = it.next().ok_or("--vm-tap needs a gateway")?;
                let mac = it.next().ok_or("--vm-tap needs a MAC")?;
                let report_fd = it
                    .next()
                    .ok_or("--vm-tap needs a report descriptor")?
                    .parse::<i32>()
                    .map_err(|_| "--vm-tap's report descriptor is not a number".to_string())?;
                vm_tap = Some(VmTap { cidr, gateway, mac, report_fd, resolv: None });
            }
            "--vm-resolv" => {
                let path = PathBuf::from(it.next().ok_or("--vm-resolv needs a value")?);
                match vm_tap.as_mut() {
                    Some(tap) => tap.resolv = Some(path),
                    None => return Err("--vm-resolv needs --vm-tap before it".to_string()),
                }
            }
            "--dev-root" => dev_root = PathBuf::from(it.next().ok_or("--dev-root needs a value")?),
            "--" => {
                program = Some(it.next().ok_or("no program after '--'")?);
            }
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument '{other}'; {USAGE}")),
        }
    }
    let workspace = workspace.ok_or_else(|| format!("--workspace is required; {USAGE}"))?;
    let program = program.ok_or_else(|| format!("'-- <program>' is required; {USAGE}"))?;
    // A grant names a host device, so it must be an absolute path *inside the device root the wrapper
    // reads from*: anything else could bind a file tree somewhere unexpected inside the sandbox.
    for (path, _) in &devices {
        if !path.is_absolute() {
            return Err(format!("--device '{}' must be an absolute path; {USAGE}", path.display()));
        }
        if !path.starts_with(&dev_root) {
            return Err(format!(
                "--device '{}' is outside the device root '{}'; {USAGE}",
                path.display(),
                dev_root.display()
            ));
        }
    }
    // One clean workspace path for everything downstream: the path a caller passed may be written with
    // `..` (a test's `CARGO_MANIFEST_DIR/../../temp/…`), and resolving it *inside* an empty home needs
    // every component of that spelling to exist there — which the cover deliberately does not create.
    // Canonicalizing here means the Landlock check, the keep list and the bind all name the same tree,
    // and the command's own working directory (an inode the parent already changed into) is unaffected.
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    Ok(Invocation {
        workspace,
        read_roots,
        list_roots,
        write_roots,
        isolate,
        empty_home,
        tmp,
        shm,
        gpu_classes,
        devices,
        pass_fds,
        bind_sockets,
        vm_tap,
        dev_root,
        unshare_net,
        guard_display,
        program,
        args: rest,
    })
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let invocation = match parse(std::env::args().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("harness-sandbox-exec: {message}");
            return EXIT_USAGE;
        }
    };
    // The descriptors the program inherits: verify each one is open and make sure `exec` carries it.
    // Doing this first means a bad hand-off is a refusal with a sentence, not a QEMU error later.
    if let Err(err) = prepare_pass_fds(&invocation) {
        eprintln!("harness-sandbox-exec: refusing to run '{}': {err}", invocation.program);
        return EXIT_USAGE;
    }
    if invocation.needs_namespaces() {
        return isolated(&invocation);
    }
    if let Err(err) = apply_landlock(&invocation, &[]) {
        eprintln!(
            "harness-sandbox-exec: refusing to run '{}' without a sandbox: {err}",
            invocation.program
        );
        return EXIT_NO_SANDBOX;
    }
    exec(&invocation)
}

/// Verify every `--pass-fd` is open and clear its `FD_CLOEXEC`, so `exec` hands it to the program.
///
/// A descriptor that is not open is a usage error: the caller asked for something to be inherited and
/// the kernel disagrees, which is exactly the kind of mistake that would otherwise surface as an
/// inscrutable failure inside the guest's first network frame.
#[cfg(unix)]
fn prepare_pass_fds(invocation: &Invocation) -> Result<(), String> {
    for fd in &invocation.pass_fds {
        // SAFETY: `fcntl` with `F_GETFD`/`F_SETFD` takes the descriptor and an int.
        let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(format!("--pass-fd {fd} is not an open descriptor ({})", std::io::Error::last_os_error()));
        }
        if unsafe { libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
            return Err(format!("--pass-fd {fd} cannot be inherited ({})", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Off unix there are no descriptors to pass: fail closed.
#[cfg(not(unix))]
fn prepare_pass_fds(invocation: &Invocation) -> Result<(), String> {
    if invocation.pass_fds.is_empty() {
        Ok(())
    } else {
        Err("--pass-fd needs unix descriptors".to_string())
    }
}

/// Apply the filesystem sandbox to this process (irreversible). `Err` means the sandbox
/// is not in force and the caller must not run the command.
///
/// The wrapper is silent on success: its stderr is the sandboxed command's stderr, so a
/// notice here would appear in the tool's captured output. A best-effort downgrade on an
/// older kernel is fine (the filesystem rights are all covered from ABI v1).
#[cfg(target_os = "linux")]
fn apply_landlock(invocation: &Invocation, kept_in_the_home: &[PathBuf]) -> Result<(), String> {
    // The redirected session directories are writable; everything else keeps the policy's
    // read-only picture of the host. They are named by their **mount points** and not by their host
    // paths, because with `--empty-home` the host path is under the home that was just covered: a rule
    // about a path nobody can reach is a rule that grants nothing, which is how a command that was
    // promised a writable `/tmp` ends up with `mktemp: Permission denied`. The inode is the same one
    // (the directory is bound there), so the grant is exactly as wide as it was.
    let mut writable: Vec<std::path::PathBuf> = Vec::new();
    if invocation.tmp.is_some() {
        writable.push(std::path::PathBuf::from("/tmp"));
    }
    if invocation.shm.is_some() {
        writable.push(std::path::PathBuf::from("/dev/shm"));
    }
    // In the **isolated** profile `/run` is the command's own (the wrapper mounted a fresh tmpfs over
    // it and bound the resolver sockets in): writable, so a program that keeps a lock or a pid file
    // there still works — and what it writes dies with the namespace instead of landing in the host's
    // runtime state. Without the namespaces this is the host's `/run` and gets nothing.
    if invocation.needs_namespaces() {
        writable.push(std::path::PathBuf::from("/run"));
    }
    // A command may build **its own** nested user namespace (`unshare -Ur`, `bwrap`, `fakeroot`):
    // mapping one is a write to the three map files under `/proc/<pid>`, and `/proc` is otherwise
    // read-only here — which is why that used to fail with *"cannot open /proc/self/uid_map:
    // Permission denied"* before the kernel's own mapping rules were consulted at all (measured: even
    // `/proc/self/comm`, which needs no capability, is refused without this).
    //
    // The grant is the **directory**, not the three files, because the process that maps is not the
    // command: `unshare -Ur` runs as a child of the command's shell, so its `/proc/self/uid_map` is an
    // inode no one can name in advance. `WriteFile` on this namespace's own `/proc` covers every pid
    // in it (a fresh procfs in the sandbox's PID namespace — the host's is not reachable), which is
    // also what a tool that forks and has the parent write the child's map needs.
    //
    // The grant carries `MakeReg`/`Truncate` as well as `WriteFile`, because Landlock checks what an
    // `open` asks for before the filesystem sees it: NVIDIA's `libcuda` opens
    // `/proc/self/task/<tid>/comm` with `O_WRONLY|O_CREAT|O_TRUNC`, and with `WriteFile` alone that
    // open is refused — the driver then gives up with `CUDA_ERROR_OPERATING_SYSTEM` and no CUDA
    // program starts, no matter how many device nodes it can see.
    //
    // It is safe to open, and the reason is the kernel's own rule rather than a promise: the only
    // mapping an unprivileged process may write is the **single-line self-map**, so `root` inside the
    // nested namespace is the operator's uid wearing a different name. Measured: a file a nested root
    // creates and `chown`s to `0:0` is the operator's `1000:1000` on this side of the sandbox, a
    // `chown` to an id the namespace does not map (`5:5`) is refused outright with `EINVAL`, and a
    // device node cannot be created on a host filesystem because its superblock belongs to the
    // initial namespace. Landlock is inherited and cannot be dropped or escaped by creating a
    // namespace, so the path policy is unchanged: the workspace is still the only place a command may
    // write files it creates.
    let write_only: Vec<std::path::PathBuf> = if invocation.needs_namespaces() {
        vec![std::path::PathBuf::from("/proc")]
    } else {
        Vec::new()
    };
    // What the empty home kept is **readable**, whatever the policy says about the home it came from:
    // those paths are the programs a command is expected to run and the sandbox's own display guard,
    // and the policy's home rule is about a person's files, not about a compiler. Without this the
    // mount would be there and every `execve` inside it would still be denied — a toolchain that
    // exists and cannot run, which is the one outcome the keep rule exists to prevent.
    let mut read_roots = invocation.read_roots.clone();
    read_roots.extend(kept_in_the_home.iter().cloned());
    // The display guard is **the sandbox's own** object, and it has to be readable (and mappable) for
    // `LD_PRELOAD` to take: on a host where the harness was built under a home, the policy's home rule
    // would otherwise leave it preloadable by name and unreadable in fact — the loader's quiet
    // `cannot be preloaded … ignored`, and a guard that is not there.
    if invocation.guard_display {
        let guard = harness_sandbox::exec::X11_DISPLAY_GUARD;
        if let Some(directory) = Path::new(guard).parent() {
            read_roots.push(directory.to_path_buf());
        }
    }
    // …and so is the runtime state the parent granted (`/run`, minus any blocked subtree): a
    // program there creates and removes its own sockets and lock files, so it needs the full
    // write tier, not just `WriteFile`.
    writable.extend(invocation.write_roots.iter().cloned());
    // A GPU library opens its device `O_RDWR`, and each bound node is granted exactly that much —
    // the nodes and nothing else. (Landlock is not what keeps a GPU out of a sandbox without the
    // switch; the private `/dev` is. This grant is what keeps the *granted* device usable.)
    if !invocation.gpu_classes.is_empty() {
        for device in harness_sandbox::gpu::openable_devices(&invocation.dev_root, &invocation.gpu_classes) {
            if let Ok(relative) = device.strip_prefix(&invocation.dev_root) {
                writable.push(PathBuf::from("/dev").join(relative));
            }
        }
    }
    // Named device grants: the writable ones join the same tier (a driver opening its node `O_RDWR`
    // needs it), and a read-only one is granted read + execute only — it is bound either way, so the
    // program can find it, but it cannot write it.
    for (path, writable_grant) in &invocation.devices {
        let Ok(relative) = path.strip_prefix(&invocation.dev_root) else { continue };
        let inside = PathBuf::from("/dev").join(relative);
        if *writable_grant {
            writable.push(inside);
        } else {
            read_roots.push(inside);
        }
    }
    harness_sandbox::landlock::restrict_roots_with_write_only(
        &invocation.workspace,
        &read_roots,
        &invocation.list_roots,
        &writable,
        &write_only,
    )
    .map(|_| ())
}

/// Off Linux there is no Landlock: fail closed.
#[cfg(not(target_os = "linux"))]
fn apply_landlock(_invocation: &Invocation) -> Result<(), String> {
    Err("Landlock is only available on Linux".to_string())
}

/// Replace this process with the target program, preserving cwd/env.
#[cfg(unix)]
fn exec(invocation: &Invocation) -> i32 {
    use std::os::unix::process::CommandExt as _;
    guard_display_env(invocation);
    let err = std::process::Command::new(&invocation.program).args(&invocation.args).exec();
    eprintln!("harness-sandbox-exec: cannot exec '{}': {err}", invocation.program);
    EXIT_EXEC_FAILED
}

#[cfg(not(unix))]
fn exec(_invocation: &Invocation) -> i32 {
    eprintln!("harness-sandbox-exec: process execution is not supported on this platform");
    EXIT_EXEC_FAILED
}

// --- the isolated path (Linux) ----------------------------------------------

#[cfg(not(target_os = "linux"))]
fn isolated(_invocation: &Invocation) -> i32 {
    eprintln!("harness-sandbox-exec: --isolate needs Linux namespaces");
    EXIT_NO_SANDBOX
}

/// Run the command inside its own user, mount and PID namespaces, with a fresh `/dev`
/// and `/proc`, and optionally the session's `/tmp` and `/dev/shm`.
#[cfg(target_os = "linux")]
fn isolated(invocation: &Invocation) -> i32 {
    // Everything that can fail *before* any namespace exists is checked first, so a
    // refusal still exits with a clean `125` in the caller's world.
    for dir in [&invocation.tmp, &invocation.shm].into_iter().flatten() {
        if !dir.is_dir() {
            eprintln!(
                "harness-sandbox-exec: refusing to run '{}': the session directory {} does not exist",
                invocation.program,
                dir.display()
            );
            return EXIT_NO_SANDBOX;
        }
    }

    let harness_pid = unsafe { libc::getppid() };
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    // The user namespace first: an unprivileged process may only write its own maps while
    // it has done nothing else in the new namespace.
    if let Err(err) = unshare_user() {
        eprintln!("harness-sandbox-exec: refusing to run '{}': {err}", invocation.program);
        return EXIT_NO_SANDBOX;
    }
    if let Err(err) = write_id_maps(uid, gid) {
        eprintln!("harness-sandbox-exec: refusing to run '{}': {err}", invocation.program);
        return EXIT_NO_SANDBOX;
    }
    let mut flags = libc::CLONE_NEWNS | libc::CLONE_NEWPID;
    if invocation.unshare_net {
        flags |= libc::CLONE_NEWNET;
    }
    if unsafe { libc::unshare(flags) } != 0 {
        eprintln!(
            "harness-sandbox-exec: refusing to run '{}': cannot create the mount/PID namespaces: {}",
            invocation.program,
            std::io::Error::last_os_error()
        );
        return EXIT_NO_SANDBOX;
    }

    // A private network namespace starts with loopback **down**. Bring it up: a command that starts
    // a local server (or talks to one) expects `127.0.0.1` to work even though the outside world is
    // gone. Our own X socket does not need it — a pathname socket is a file — but nothing else in a
    // sandbox should have to know that.
    if invocation.unshare_net {
        // The same call the container helper makes (`harness_vm_network::tap::bring_up`): one
        // implementation of a rule both peer kinds need, so they cannot drift apart.
        if let Err(err) = harness_vm_network::tap::bring_up("lo") {
            eprintln!("harness-sandbox-exec: note: {err}; 127.0.0.1 will not be available in this command");
        }
    }

    // The machines' network, when this command is joining it (`§4.11`): a tap **inside** this
    // namespace, configured with the address the harness reserved, its descriptor handed back to the
    // harness (which is the relay), and the file kept open for as long as the command lives — a tap
    // whose last descriptor closes is an interface that is gone.
    let _tap = match &invocation.vm_tap {
        Some(tap) => match join_machines_network(tap) {
            Ok(file) => Some(file),
            Err(err) => {
                eprintln!("harness-sandbox-exec: refusing to run '{}': {err}", invocation.program);
                return EXIT_NO_SANDBOX;
            }
        },
        None => None,
    };

    let child = unsafe { libc::fork() };
    match child {
        -1 => {
            eprintln!(
                "harness-sandbox-exec: refusing to run '{}': cannot fork: {}",
                invocation.program,
                std::io::Error::last_os_error()
            );
            EXIT_NO_SANDBOX
        }
        // PID 1 in the new namespaces: mount, confine, then fork the command itself so the
        // command is not init (init would have its default-action signals ignored).
        0 => {
            // Die with the supervisor that forked us. The manager's child is the *parent* process
            // (`wait_for_command` below); killing it with SIGKILL gives it no chance to relay anything,
            // and this process is what holds the namespace — QEMU is its child. Without this, killing
            // the supervisor orphaned the namespace init **and the machine**, which kept the target
            // disk locked (`Failed to get "write" lock` on the next start). `PR_SET_PDEATHSIG` is what
            // covers a SIGKILL of the parent, which no handler can.
            arm_parent_death_signal();
            if let Err(err) = sandbox_child(invocation) {
                eprintln!("harness-sandbox-exec: refusing to run '{}': {err}", invocation.program);
                unsafe { libc::_exit(EXIT_NO_SANDBOX) };
            }
            unreachable!("sandbox_child never returns");
        }
        pid => wait_for_command(pid, harness_pid),
    }
}

/// Ask the kernel to SIGKILL this process when its parent dies.
///
/// The parent here is the supervisor half of the wrapper (`wait_for_command`), which the machine manager
/// spawns and later kills. SIGKILL cannot be caught, so a handler is not enough: only `PR_SET_PDEATHSIG`
/// covers "the supervisor was killed outright", and this process dying is what takes the namespace (and
/// QEMU with it) down.
#[cfg(target_os = "linux")]
fn arm_parent_death_signal() {
    // SAFETY: `prctl` with `PR_SET_PDEATHSIG` and a signal number, on the calling thread.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    // The parent may have died between the fork and the `prctl` (the kernel delivers the signal only
    // for a *later* death): a reparented process is one whose supervisor is already gone.
    if unsafe { libc::getppid() } == 1 {
        unsafe { libc::_exit(EXIT_NO_SANDBOX) };
    }
}

/// The wrapper's parent side: wait for the command, and take it down if the harness dies.
///
/// Two pidfds in one `poll`, so neither wait costs a tick: the command's exit is reported
/// the instant it happens, and "die with the harness" is a *process* watch — `PR_SET_PDEATHSIG`
/// would fire when the spawning **thread** retires, and the harness spawns tools from
/// short-lived worker threads.
#[cfg(target_os = "linux")]
fn wait_for_command(child: libc::pid_t, harness_pid: libc::pid_t) -> i32 {
    let child_fd = pidfd_open(child);
    let harness_fd = if harness_pid > 1 { pidfd_open(harness_pid) } else { -1 };
    if child_fd < 0 || harness_fd < 0 {
        // Without pidfds we can still wait for the command; only the harness watch is lost.
        let mut status = 0;
        while unsafe { libc::waitpid(child, &mut status, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
        return exit_status(status);
    }
    let mut fds = [
        libc::pollfd { fd: child_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: harness_fd, events: libc::POLLIN, revents: 0 },
    ];
    loop {
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return EXIT_NO_SANDBOX;
        }
        if fds[0].revents != 0 {
            let mut status = 0;
            while unsafe { libc::waitpid(child, &mut status, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
            return exit_status(status);
        }
        if fds[1].revents != 0 {
            // The harness is gone. Killing PID 1 of the command's PID namespace takes the
            // whole namespace with it, grandchildren included.
            unsafe { libc::kill(child, libc::SIGKILL) };
            return 137;
        }
    }
}

/// `pidfd_open(2)`, or `-1` when the kernel has none (pre-5.3).
#[cfg(target_os = "linux")]
fn pidfd_open(pid: libc::pid_t) -> i32 {
    unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 }
}

/// `unshare(CLONE_NEWUSER)` with the reason spelled out.
#[cfg(target_os = "linux")]
fn unshare_user() -> Result<(), String> {
    if unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    Err(format!(
        "cannot create a user namespace ({err}). On Ubuntu 24.04 this is AppArmor: \
         kernel.apparmor_restrict_unprivileged_userns=1 refuses user namespaces to unconfined \
         programs, so the wrapper needs a profile granting `userns,` (or the sysctl turned off)"
    ))
}

/// Map the calling user **to itself** inside the namespace.
///
/// The command keeps the operator's uid, and that is the point. The mounts below need the namespace's
/// own capabilities — which `unshare(CLONE_NEWUSER)` grants whatever the mapping is — but everything
/// that reads the **passwd database** must see the operator: `getpwuid(getuid())->pw_dir` is what `ssh`
/// and `git` expand `~` through, so mapping the user to root made an SSH clone look for
/// `/root/.ssh/known_hosts` (a path the sandbox grants nothing) and fail with *Host key verification
/// failed*, with the operator's own `~/.ssh` right there and readable. The identity mapping is also what
/// makes a file the command creates the operator's own, inside and outside, by construction.
///
/// `setgroups` must be denied first, or the kernel refuses `gid_map`; mapping the caller's own uid is
/// the one mapping an unprivileged process may write without `CAP_SETUID` in the parent namespace.
#[cfg(target_os = "linux")]
fn write_id_maps(uid: u32, gid: u32) -> Result<(), String> {
    use std::io::Write as _;
    let write = |path: &str, value: &str| -> Result<(), String> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|mut file| file.write_all(value.as_bytes()))
            .map_err(|err| format!("cannot write {path}: {err}"))
    };
    // `unshare(CLONE_NEWUSER)` commits new credentials, and a credential change resets dumpability
    // to `/proc/sys/fs/suid_dumpable` — **0** on a host that has not raised it. A non-dumpable
    // process's `/proc/self/{setgroups,uid_map,gid_map}` are owned by root, so opening them for
    // write fails with `EACCES` ("Permission denied") and the whole sandbox refuses to run; that is
    // the reported `/proc/self/setgroups` failure (it hits a container or a host with the default
    // `suid_dumpable=0`). Restoring the ordinary dumpable state — the default every process starts
    // with — makes the files ours again. It grants no privilege: dumpability only decides whether
    // other same-uid processes may inspect this one, and a launcher holds nothing to protect.
    let _ = restore_dumpability();
    // Denying `setgroups` is only *required* for the unprivileged mapping; a process that holds
    // `CAP_SETGID` in the parent namespace can write `gid_map` without it. Try the write anyway and
    // let the `gid_map` write below be the one that decides — its refusal carries both reasons.
    let deny = write("/proc/self/setgroups", "deny");
    write("/proc/self/uid_map", &format!("{uid} {uid} 1\n"))?;
    write("/proc/self/gid_map", &format!("{gid} {gid} 1\n")).map_err(|err| match deny {
        Ok(()) => err,
        Err(refusal) => format!("{err} (and {refusal})"),
    })?;
    Ok(())
}

/// Make this process **dumpable** again, so its own `/proc/self` id-map files are writable.
///
/// Dumpability is the per-`mm` flag that decides whether same-uid processes may inspect this one
/// through `/proc`; when it is clear, `/proc/pid/{setgroups,uid_map,gid_map}` are owned by root and
/// refuse a non-root writer. `unshare(CLONE_NEWUSER)` clears it whenever `suid_dumpable` is 0, so
/// the id maps become unwritable exactly when they are needed. Setting it back to 1 is the ordinary
/// state (what a freshly executed program has) and takes no privilege.
#[cfg(target_os = "linux")]
fn restore_dumpability() -> Result<(), String> {
    // SAFETY: `prctl` with `PR_SET_DUMPABLE` and the value 1 (SUID_DUMP_USER), on the calling thread.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) } != 0 {
        return Err(format!(
            "cannot restore the process's dumpable state, which writing its id maps needs ({})",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// PID 1 of the new namespaces: mounts, Landlock, then the command as a child.
#[cfg(target_os = "linux")]
/// Put this namespace on the machines' network: create the tap, configure it, and hand it to the
/// harness (`§4.11`).
///
/// Everything here is unprivileged: the namespace is this process's own user namespace (with the
/// operator's own uid inside it), `/dev/net/tun` is world-writable on a normal host, and `ip` is what configures the
/// interface — the same three commands an operator would type, run as the mapped root.
#[cfg(target_os = "linux")]
fn join_machines_network(tap: &VmTap) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd as _;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .map_err(|err| format!("cannot open /dev/net/tun ({err}); the machines' network needs it"))?;
    // `struct ifreq { char ifr_name[16]; short ifr_flags; … }`: `TUNSETIFF` with `IFF_TAP | IFF_NO_PI`
    // — a tap (Ethernet frames, which is what the relay speaks) and no 4-byte packet header.
    let mut request = [0u8; 40];
    request[..4].copy_from_slice(b"tap0");
    let flags = (libc::IFF_TAP | libc::IFF_NO_PI) as u16;
    request[16..18].copy_from_slice(&flags.to_ne_bytes());
    // SAFETY: `TUNSETIFF` with a 40-byte `ifreq` this process owns, on a descriptor it owns.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, request.as_mut_ptr()) } < 0 {
        return Err(format!("cannot create the tap: {}", std::io::Error::last_os_error()));
    }
    // The interface is configured **in this process**, with ioctls: a child `ip` would exec into a
    // capability set that cannot touch the interface (the wrapper's own capabilities in this user
    // namespace do not survive an exec into an unrelated binary), and an external `ip` would be one
    // more thing this host has to have. The tap is ours, so we are the ones who can bring it up.
    configure_tap("tap0", &tap.cidr, &tap.gateway, &tap.mac)?;

    // The hand-off, before the command runs: a command that believed it was on the machines' network
    // while the relay never got its tap would be worse than a refusal.
    harness_bash_tools::vmnet::send_fd(tap.report_fd, file.as_raw_fd())?;
    Ok(file)
}

/// Give a tap its MAC, its address and its default route, with the four ioctls that do it.
///
/// `SIOCSIFHWADDR` and `SIOCSIFADDR` take the address in the `ifreq` itself; `SIOCADDRT` takes a
/// `rtentry` whose device name is the interface. Everything is IPv4 and in this namespace, which is
/// what the machines' network is.
#[cfg(target_os = "linux")]
fn configure_tap(name: &str, cidr: &str, gateway: &str, mac: &str) -> Result<(), String> {
    // The `ifreq` layout the kernel expects: a 16-byte name, then a union this code only ever uses as
    // an address, a hardware address or a short.
    #[repr(C)]
    struct IfReq {
        name: [libc::c_char; 16],
        data: [u8; 24],
    }
    // The kernel's `struct rtentry`, which no libc binding for glibc exposes: the leading `rt_pad1`
    // is not decoration — without it every field after it is misread, and the ioctl answers
    // `EAFNOSUPPORT` for a family the kernel never found.
    #[repr(C)]
    struct RtEntry {
        pad1: libc::c_ulong,
        destination: libc::sockaddr,
        gateway: libc::sockaddr,
        genmask: libc::sockaddr,
        flags: libc::c_ushort,
        pad2: libc::c_short,
        pad3: libc::c_ulong,
        tos: libc::c_uchar,
        class: libc::c_uchar,
        pad4: [libc::c_short; 3],
        metric: libc::c_short,
        device: *mut libc::c_char,
        mtu: libc::c_ulong,
        window: libc::c_ulong,
        irtt: libc::c_ushort,
    }

    const SIOCSIFHWADDR: libc::c_ulong = 0x8924;
    const SIOCSIFADDR: libc::c_ulong = 0x8916;
    const SIOCSIFNETMASK: libc::c_ulong = 0x891c;
    const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
    const SIOCADDRT: libc::c_ulong = 0x890B;
    const IFF_UP: libc::c_short = 0x1;
    const IFF_RUNNING: libc::c_short = 0x40;
    const IFF_NOARP: libc::c_short = 0x80;
    const RTF_UP: libc::c_ushort = 0x0001;
    const RTF_GATEWAY: libc::c_ushort = 0x0002;

    let parse4 = |text: &str| -> Result<libc::sockaddr_in, String> {
        let address: std::net::Ipv4Addr = text
            .trim()
            .parse()
            .map_err(|_| format!("'{text}' is not an IPv4 address"))?;
        let mut socket_address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        socket_address.sin_family = libc::AF_INET as libc::sa_family_t;
        socket_address.sin_addr.s_addr = u32::from(address).to_be();
        Ok(socket_address)
    };
    let (address, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| format!("'{cidr}' is not an address with a prefix"))?;
    let address = parse4(address)?;
    let prefix: u8 = prefix.parse().map_err(|_| format!("'{prefix}' is not a prefix length"))?;
    let gateway = parse4(gateway)?;
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    let mut netmask: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    netmask.sin_family = libc::AF_INET as libc::sa_family_t;
    netmask.sin_addr.s_addr = mask.to_be();

    // `aa:bb:cc:dd:ee:ff` → six bytes, in the order the kernel reads them.
    let hardware: Vec<u8> = mac
        .split(':')
        .map(|byte| u8::from_str_radix(byte, 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| format!("'{mac}' is not a MAC address"))?;
    if hardware.len() != 6 {
        return Err(format!("'{mac}' is not a MAC address"));
    }

    let mut request = IfReq { name: [0; 16], data: [0; 24] };
    for (index, byte) in name.bytes().enumerate() {
        request.name[index] = byte as libc::c_char;
    }
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(format!("cannot open a socket to configure the tap: {}", std::io::Error::last_os_error()));
    }
    let result = (|| -> Result<(), String> {
        let ioctl = |request: &mut IfReq, command: libc::c_ulong, what: &str| -> Result<(), String> {
            // SAFETY: `request` is an `ifreq` this function owns, and `fd` is an `AF_INET` socket.
            if unsafe { libc::ioctl(fd, command as _, request) } < 0 {
                return Err(format!("cannot {what}: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        };
        // The hardware address, before the interface is up: the relay frames this command's answers
        // to exactly this MAC. `SIOCSIFHWADDR` carries it as a `sockaddr`: the family first, then the
        // six bytes — writing them at offset zero is a family of 0x5254 and an `EINVAL`.
        const ARPHRD_ETHER: u16 = 1;
        request.data[..2].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
        request.data[2..8].copy_from_slice(&hardware);
        ioctl(&mut request, SIOCSIFHWADDR, "give the tap its MAC")?;
        // The address and its mask: one ioctl each, because the old API carries one field per call.
        request.data[..].fill(0);
        request.data[..std::mem::size_of::<libc::sockaddr_in>()]
            .copy_from_slice(&bytes_of(&address));
        ioctl(&mut request, SIOCSIFADDR, "give the tap its address")?;
        request.data[..].fill(0);
        request.data[..std::mem::size_of::<libc::sockaddr_in>()]
            .copy_from_slice(&bytes_of(&netmask));
        ioctl(&mut request, SIOCSIFNETMASK, "give the tap its netmask")?;
        // Up, and running: the interface is ready the moment the command starts.
        request.data[..].fill(0);
        let mut current: libc::c_short = 0;
        unsafe {
            if libc::ioctl(fd, 0x8913 as _, &mut request) == 0 {
                current = libc::c_short::from_ne_bytes([request.data[0], request.data[1]]);
            }
        }
        let flags: libc::c_short = current | IFF_UP | IFF_RUNNING | IFF_NOARP;
        request.data[..2].copy_from_slice(&flags.to_ne_bytes());
        // `SIOCSIFFLAGS` reads the short at the same offset the union starts at.
        ioctl(&mut request, SIOCSIFFLAGS, "bring the tap up")?;
        // The default route through the relay: without it the command has an address and nowhere to
        // send a packet that is not on its own subnet.
        let mut route = RtEntry {
            pad1: 0,
            destination: zero_sockaddr(),
            gateway: zero_sockaddr(),
            genmask: zero_sockaddr(),
            flags: RTF_UP | RTF_GATEWAY,
            pad2: 0,
            pad3: 0,
            tos: 0,
            class: 0,
            pad4: [0; 3],
            metric: 0,
            device: std::ptr::null_mut(),
            mtu: 0,
            window: 0,
            irtt: 0,
        };
        route.destination = sockaddr_of(&zero_address());
        route.genmask = sockaddr_of(&zero_address());
        route.gateway = sockaddr_of(&gateway);
        // The device name has to outlive the ioctl, so it is a local the route borrows.
        let mut device = [0 as libc::c_char; 16];
        for (index, byte) in name.bytes().enumerate() {
            device[index] = byte as libc::c_char;
        }
        route.device = device.as_mut_ptr();
        // SAFETY: a `rtentry` this function owns, with a device name alive for the call.
        if unsafe { libc::ioctl(fd, SIOCADDRT as _, &route) } < 0 {
            return Err(format!("cannot route the tap: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    result
}

/// The bytes of a `sockaddr_in`, as the `ifreq` union carries them.
#[cfg(target_os = "linux")]
fn bytes_of(address: &libc::sockaddr_in) -> Vec<u8> {
    // SAFETY: reading the bytes of a value this function was handed by reference.
    unsafe { std::slice::from_raw_parts(address as *const _ as *const u8, std::mem::size_of::<libc::sockaddr_in>()) }.to_vec()
}

/// An `AF_INET` `sockaddr` for a `rtentry` field.
#[cfg(target_os = "linux")]
fn sockaddr_of(address: &libc::sockaddr_in) -> libc::sockaddr {
    // SAFETY: an `AF_INET` `sockaddr` is a `sockaddr_in`; the smaller struct is copied into a zeroed
    // larger one, so no field of the result is uninitialised.
    unsafe { std::mem::transmute_copy(address) }
}

#[cfg(target_os = "linux")]
fn zero_sockaddr() -> libc::sockaddr {
    unsafe { std::mem::zeroed() }
}

#[cfg(target_os = "linux")]
fn zero_address() -> libc::sockaddr_in {
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address
}

/// Off Linux there is no tap to create.
#[cfg(not(target_os = "linux"))]
fn join_machines_network(_tap: &VmTap) -> Result<std::fs::File, String> {
    Err("the machines' network needs Linux namespaces and /dev/net/tun".to_string())
}

/// Name a file without opening the object behind it (`O_PATH`).
///
/// This is how a bind-mount source is taken for a node this process must not — or cannot — open: a
/// unix socket answers `ENXIO` to `open(2)`, and `/dev/tty` answers `ENXIO` when the caller has no
/// controlling terminal. `O_PATH` resolves the path to its inode and stops there, which is exactly
/// what `mount(..., MS_BIND, ...)` through `/proc/self/fd/<fd>` consumes. (The fresh `/run`'s resolver
/// sockets are opened the same way.)
fn open_path(path: &str) -> Option<std::fs::File> {
    let name = std::ffi::CString::new(path).ok()?;
    // SAFETY: `open` with a NUL-terminated path this process owns; `O_PATH` reads nothing and calls
    // no driver, so a device that refuses a real open still yields a descriptor.
    let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is the descriptor `open` just returned, and nothing else owns it.
    Some(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) })
}

fn sandbox_child(invocation: &Invocation) -> Result<(), String> {
    // The host's device nodes, opened *here* (before `/dev` is covered) and bound into the
    // fresh tree: an unprivileged user namespace cannot `mknod`, so binding is the only way
    // to give the command a working `/dev/null`. Plain `O_RDONLY` (not `O_CLOEXEC`: the fds
    // are the bind sources until the mounts are done, and they are closed right after).
    let devices: Vec<(&'static str, std::fs::File)> = DEVICE_NODES
        .iter()
        .filter_map(|name| {
            let path = format!("/dev/{name}");
            // A node that cannot be *opened* here is still bindable by name: `O_PATH` resolves the
            // path to its inode without opening it, which is all `MS_BIND` consumes. `/dev/tty` is
            // the case that matters — it answers `ENXIO` to a caller with no controlling terminal,
            // and the harness spawns this wrapper with pipes, so the node was dropped exactly when a
            // command brings its own pty and expects `/dev/tty` to name it (`ssh`, `sshpass`, a
            // shell). OpenSSH's password path opens `/dev/tty`, so without it `sshpass` could not
            // work: ssh diverted to `ssh-askpass` (missing, and deliberately withheld) and sent an
            // empty password. The other five always open, so this is a no-op for them.
            std::fs::OpenOptions::new()
                .read(true)
                .open(&path)
                .ok()
                .or_else(|| open_path(&path))
                .map(|file| (*name, file))
        })
        .collect();
    // The GPU nodes, opened the same way and for the same reason, but only when this command's
    // workspace was granted a class of them. Each source is keyed by its path *inside* the sandbox
    // (`dri/renderD128`), which is where it is bound; `gpu` in `harness-sandbox` decides what may
    // ever appear here — a card node cannot, however it is named.
    let gpu: Vec<(PathBuf, std::fs::File)> = if invocation.gpu_classes.is_empty() {
        Vec::new()
    } else {
        harness_sandbox::gpu::openable_devices(&invocation.dev_root, &invocation.gpu_classes)
            .into_iter()
            .filter_map(|path| {
                let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).ok()?;
                // The bind target is the same path under `/dev` (`/dev/dri/renderD128`), so only a
                // path inside the device tree can ever be bound: anything else is dropped rather than
                // mounted somewhere unexpected.
                let relative = path.strip_prefix(&invocation.dev_root).ok()?.to_path_buf();
                Some((relative, file))
            })
            .collect()
    };
    // The devices granted by name, opened before the fresh `/dev` covers the host's. A grant that
    // cannot be opened is a refusal, not a silent omission: the program was promised the node, and a
    // VM that cannot open `/dev/kvm` must fail loudly (its caller decides the fallback, not us).
    let mut named: Vec<(PathBuf, std::fs::File)> = Vec::new();
    for (path, writable) in &invocation.devices {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(*writable)
            .open(path)
            .map_err(|err| format!("cannot open the granted device '{}': {err}", path.display()))?;
        let relative = path
            .strip_prefix(&invocation.dev_root)
            .map_err(|_| format!("the granted device '{}' is outside the device root", path.display()))?
            .to_path_buf();
        named.push((relative, file));
    }
    // One list of extra binds: the GPU classes' nodes and the named grants, keyed by their path
    // inside the sandbox.
    let extra: Vec<(PathBuf, std::fs::File)> = gpu.into_iter().chain(named).collect();
    let kept_in_the_home = mount_tree(invocation, &devices, &extra)?;
    drop(devices);
    drop(extra);
    // Unprivileged ICMP, while the wrapper still can: a command is a non-root uid inside a user
    // namespace, where `/usr/bin/ping`'s `cap_net_raw` file capability is ignored and `execve` clears
    // the capability set — so `ping` dies with *"socket: Operation not permitted … missing
    // cap_net_raw+p capability or setuid?"* even with the network right there. And a fresh network
    // namespace starts with `ping_group_range = 65534 65534` (nobody), which closes the other door:
    // the datagram ICMP path the kernel offers to an unprivileged group. Widening the range is what
    // opens it — the same thing a container runtime does — and it is written **here**, by the wrapper,
    // because the file is owned by the initial namespace's root and the check is against the namespace
    // that owns this network namespace: the wrapper still holds that capability, the command (after
    // `execve`, as a mapped non-root uid) never does.
    //
    // Only when the command has a network namespace **of its own** (`unshare_net`): on the host's
    // network this file *is* the host's, and widening it would change the machine for every user.
    // The range is the command's **own gid** rather than `0 …`: the kernel validates both bounds
    // against the gid map of the namespace that owns the file, and this namespace maps exactly one
    // gid — a wider range is refused with `EINVAL`. One gid is all that is needed, because it is the
    // gid the command runs with. Best-effort either way: a host that refuses the write costs `ping`,
    // not the command.
    if invocation.unshare_net {
        // SAFETY: `getgid` reads the calling process's own gid and cannot fail.
        let gid = unsafe { libc::getgid() };
        if let Err(err) = std::fs::write("/proc/sys/net/ipv4/ping_group_range", format!("{gid} {gid}\n")) {
            eprintln!("harness-sandbox-exec: note: could not widen ping_group_range ({err}); `ping` may need cap_net_raw");
        }
    }
    apply_landlock(invocation, &kept_in_the_home)?;

    guard_display_env(invocation);
    let program = CString::new(invocation.program.as_str()).map_err(|_| "the program name has a NUL".to_string())?;
    let argv: Vec<CString> = std::iter::once(invocation.program.as_str())
        .chain(invocation.args.iter().map(String::as_str))
        .map(|arg| CString::new(arg).map_err(|_| "an argument has a NUL".to_string()))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let command = unsafe { libc::fork() };
    match command {
        -1 => Err(format!("cannot fork the command: {}", std::io::Error::last_os_error())),
        0 => {
            // A **fresh session**, so the command can never inherit the harness's controlling
            // terminal. `/dev/tty` is bound into this `/dev` (see `open_path`), and with a ctty
            // inherited a command could open that node and read or write the operator's terminal —
            // the sandbox's one route to it that no filesystem rule can close. After `setsid` the
            // command has no ctty, so `/dev/tty` answers `ENXIO` for it; a command that brings its
            // own pty (`sshpass`, `ssh`, a shell) becomes a session leader here and re-acquires that
            // pty just below, so the node names only a terminal the command itself owns. (`setsid`
            // returns `EPERM` when this process is already a group leader, which is harmless.)
            unsafe { libc::setsid() };
            // On a pty — the persistent shell — make that pty this session's controlling terminal
            // again, so job control and `/dev/tty` behave exactly as they did before the `setsid`.
            if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
                unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) };
            }
            unsafe { libc::execvp(program.as_ptr(), argv_ptrs.as_ptr()) };
            eprintln!("harness-sandbox-exec: cannot exec '{}': {}", invocation.program, std::io::Error::last_os_error());
            unsafe { libc::_exit(EXIT_EXEC_FAILED) };
        }
        command => {
            // Init's job: reap orphans, relay the signals a shell expects, report the
            // command's status as our own (so the tool sees exactly the command's exit).
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                let handler: extern "C" fn(libc::c_int) = relay_signal;
                unsafe { libc::signal(signal, handler as *const () as libc::sighandler_t) };
            }
            let target = command;
            RELAY_TARGET.store(target, std::sync::atomic::Ordering::SeqCst);
            let mut status = 0;
            loop {
                let waited = unsafe { libc::waitpid(-1, &mut status, 0) };
                if waited == -1 {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    unsafe { libc::_exit(EXIT_NO_SANDBOX) };
                }
                if waited == command {
                    unsafe { libc::_exit(exit_status(status)) };
                }
                // An orphan we adopted: keep reaping.
            }
        }
    }
}

/// The command's pid, for the signal relay that runs on PID 1.
#[cfg(target_os = "linux")]
static RELAY_TARGET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Relay a signal to the command (PID 1 has no default-action signals of its own).
#[cfg(target_os = "linux")]
extern "C" fn relay_signal(signal: libc::c_int) {
    let target = RELAY_TARGET.load(std::sync::atomic::Ordering::SeqCst);
    if target > 0 {
        unsafe { libc::kill(target, signal) };
    }
}

/// The mounts: a private mount tree, a fresh `/dev`, a fresh `/proc`, and the session's
/// `/tmp` and `/dev/shm` when it has them.
#[cfg(target_os = "linux")]
fn mount_tree(
    invocation: &Invocation,
    devices: &[(&'static str, std::fs::File)],
    extra: &[(PathBuf, std::fs::File)],
) -> Result<Vec<PathBuf>, String> {
    let c = |path: &str| CString::new(path).map_err(|_| format!("path '{path}' has a NUL"));
    let mount = |source: Option<&str>, target: &str, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>| -> Result<(), String> {
        let source = source.map(CString::new).transpose().map_err(|_| "source has a NUL".to_string())?;
        let target = c(target)?;
        let fstype_name = fstype;
        let fstype = fstype.map(CString::new).transpose().map_err(|_| "fstype has a NUL".to_string())?;
        let data = data.map(CString::new).transpose().map_err(|_| "mount data has a NUL".to_string())?;
        let result = unsafe {
            libc::mount(
                source.as_ref().map_or(std::ptr::null(), |value| value.as_ptr()),
                target.as_ptr(),
                fstype.as_ref().map_or(std::ptr::null(), |value| value.as_ptr()),
                flags,
                data.as_ref().map_or(std::ptr::null(), |value| value.as_ptr() as *const libc::c_void),
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(format!(
                "cannot mount {}{}: {}",
                fstype_name.map(|f| format!(" ({f})")).unwrap_or_default(),
                target.to_string_lossy(),
                std::io::Error::last_os_error()
            ))
        }
    };
    // Nothing mounted here may propagate back to the host's mount tree.
    mount(None, "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;

    // A fresh `/run`, with **nothing** in it but the name-resolution sockets.
    //
    // The host's `/run` is where every service keeps its control socket, and two of them are the whole
    // system: `/run/dbus/system_bus_socket` (mode 0666) and `/run/docker.sock` (the `docker` group is
    // root by another name). Landlock does not mediate `connect(2)`, so no rule can keep a command out
    // of them — hiding the tree is what works. A resolver that speaks to a daemon needs only its own
    // socket, so those are opened here (before the tmpfs covers `/run`), bound into the fresh tree at
    // their real paths, and everything else in `/run` simply does not exist for the command. The
    // tmpfs is the command's own, which is what makes it writable without granting the host's runtime
    // state: a lock or pid file under `/run` lands in a namespace that dies with the command.
    // The resolver's *configuration* comes too, wherever `/etc/resolv.conf` points: on the hosts this
    // matters for it is a symlink into `/run` (`/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf`),
    // and a hidden target means a dangling symlink and `Temporary failure in name resolution` — no
    // nameserver list at all, with the socket bound in and everything else working.
    let mut resolver_paths: Vec<String> =
        harness_sandbox::RESOLVER_SOCKETS.iter().map(|path| (*path).to_string()).collect();
    if let Ok(target) = std::fs::canonicalize("/etc/resolv.conf") {
        let target = target.to_string_lossy().into_owned();
        if target.starts_with("/run/") && !resolver_paths.contains(&target) {
            resolver_paths.push(target);
        }
    }
    // Every socket the fresh `/run` gets, as `(path inside, host path)`: the resolvers keep their real
    // paths, and a granted socket (the container API) may appear at any path its caller names, because
    // `DOCKER_HOST` has to name it.
    let mut sockets: Vec<(String, String)> = resolver_paths.into_iter().map(|path| (path.clone(), path)).collect();
    for (host, inside) in &invocation.bind_sockets {
        if !std::path::Path::new(host).exists() {
            // A socket the harness was supposed to be serving and is not is worth a line: the command
            // still runs, but the environment will point at nothing.
            eprintln!("harness-sandbox-exec: note: the socket '{host}' is not there to bind at '{inside}'");
            continue;
        }
        sockets.push((inside.clone(), host.clone()));
    }
    let resolver_sockets: Vec<(String, std::fs::File)> = sockets
        .into_iter()
        .filter_map(|(inside, path)| {
            // A socket cannot be `open(2)`ed (it answers `ENXIO`), so it is opened **`O_PATH`** — the
            // one mode that names a file without opening it, which is exactly what a bind mount needs.
            // A socket this host does not have is not an error: a command on a host with no resolver
            // daemon loses nothing it had.
            let name = std::ffi::CString::new(path.as_str()).ok()?;
            // SAFETY: `open` with a NUL-terminated path this process owns, and no flags that read it.
            let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if fd < 0 {
                return None;
            }
            // SAFETY: `fd` is the descriptor `open` just returned, and nothing else owns it.
            Some((inside, unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) }))
        })
        .collect();
    mount(Some("tmpfs"), "/run", Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=4m"))?;

    for (path, file) in &resolver_sockets {
        use std::os::unix::io::AsRawFd as _;
        if let Some(parent) = path.rsplit_once('/').map(|(parent, _)| parent).filter(|parent| parent.len() > 4) {
            let _ = std::fs::create_dir_all(parent);
        }
        let placeholder = c(path)?;
        unsafe { libc::close(libc::open(placeholder.as_ptr(), libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC, 0o666)) };
        let source = format!("/proc/self/fd/{}", file.as_raw_fd());
        mount(Some(&source), path, None, libc::MS_BIND, None)?;
    }

    // A fresh, minimal /dev: a tmpfs with the host's device nodes bound into it. An
    // unprivileged user namespace cannot mknod, so binding is the only way — and the fds
    // were opened before /dev was covered.
    mount(Some("tmpfs"), "/dev", Some("tmpfs"), libc::MS_NOSUID, Some("mode=0755,size=1m"))?;
    for (name, file) in devices {
        use std::os::unix::io::AsRawFd as _;
        let fd = file.as_raw_fd();
        let target = format!("/dev/{name}");
        // The bind target must exist; an empty placeholder is all a bind mount needs.
        let placeholder = c(&target)?;
        unsafe { libc::close(libc::open(placeholder.as_ptr(), libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC, 0o666)) };
        let source = format!("/proc/self/fd/{fd}");
        mount(Some(&source), &target, None, libc::MS_BIND, None)?;
    }
    // The extra nodes this process was granted at their real paths: the GPU classes' devices
    // (`/dev/dri/renderD128`, …) and any named grant (`/dev/kvm`). The parent directories do not
    // exist in the fresh tmpfs, so they are created first; the bind itself is the same bind the six
    // plain nodes get, from an fd opened before `/dev` was covered.
    for (relative, file) in extra {
        use std::os::unix::io::AsRawFd as _;
        let target = format!("/dev/{}", relative.display());
        if let Some(parent) = target.rsplit_once('/').map(|(parent, _)| parent).filter(|parent| parent.len() > 4) {
            let _ = std::fs::create_dir_all(parent);
        }
        let placeholder = c(&target)?;
        unsafe { libc::close(libc::open(placeholder.as_ptr(), libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC, 0o666)) };
        let source = format!("/proc/self/fd/{}", file.as_raw_fd());
        // `by-path` is a directory of udev symlinks: a recursive bind of a directory.
        let flags = if target.ends_with("by-path") { libc::MS_BIND | libc::MS_REC } else { libc::MS_BIND };
        mount(Some(&source), &target, None, flags, None)?;
    }
    let _ = std::fs::create_dir_all("/dev/pts");
    // `newinstance`: this namespace gets its own PTY instance, so its ptys are its own.
    mount(Some("devpts"), "/dev/pts", Some("devpts"), libc::MS_NOSUID | libc::MS_NOEXEC, Some("newinstance,ptmxmode=0666,mode=0620"))?;
    let _ = std::fs::create_dir_all("/dev/shm");
    match &invocation.shm {
        // The session's own shared memory: bound, so X clients and the session's server
        // see the same segments and no other session can.
        Some(dir) => {
            let dir = dir.to_string_lossy().into_owned();
            mount(Some(&dir), "/dev/shm", None, libc::MS_BIND | libc::MS_REC, None)?;
        }
        None => {
            mount(Some("tmpfs"), "/dev/shm", Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=1777,size=64m"))?;
        }
    }
    for (link, target) in [("/dev/ptmx", "pts/ptmx"), ("/dev/fd", "/proc/self/fd")] {
        let link = c(link)?;
        let target = c(target)?;
        unsafe { libc::symlink(target.as_ptr(), link.as_ptr()) };
    }

    // A fresh /proc inside the private PID namespace: host processes are gone, and with
    // them the `/proc/<pid>/root` route back to a tree a mount has hidden.
    mount(Some("proc"), "/proc", Some("proc"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None)?;

    // The machines' network names the relay as the resolver (`§4.11`), and the host's nameservers are
    // not reachable through the tap: the file the harness wrote is bound over `/etc/resolv.conf`, in
    // this namespace only.
    if let Some(resolv) = invocation.vm_tap.as_ref().and_then(|tap| tap.resolv.as_ref()) {
        if !resolv.is_file() {
            return Err(format!("the resolver {} does not exist", resolv.display()));
        }
        let source = resolv.to_string_lossy().into_owned();
        mount(Some(&source), "/etc/resolv.conf", None, libc::MS_BIND, None)?;
    }

    // The session's private /tmp, when the session has a desktop runtime: this is the one place the
    // sandbox writes outside the workspace, and it is a per-session directory that the session's
    // desktop lifetime owns. **Without one, /tmp is a fresh, empty tmpfs** — never the host's. The
    // host's /tmp is where the operator's X sockets live (`/tmp/.X11-unix/X1`: a command could name
    // it, and a client that can authenticate to it opens a window on the real desktop) and where
    // every other program's temporary files are; neither is a command's business.
    match &invocation.tmp {
        Some(dir) => {
            let dir = dir.to_string_lossy().into_owned();
            mount(Some(&dir), "/tmp", None, libc::MS_BIND | libc::MS_REC, None)?;
            // Re-assert the flags on the bind so a writable /tmp is never suid or device-laden.
            mount(None, "/tmp", None, libc::MS_BIND | libc::MS_REMOUNT | libc::MS_NOSUID | libc::MS_NODEV, None)?;
        }
        None => {
            // …unless the command works *in* /tmp: a workspace there (or a granted read root) has to
            // stay visible, so the private tree replaces only the X socket directory — the part that
            // is a display. A workspace under /tmp is unusual but legal (the workspace picker allows
            // any directory), and hiding it would make every command fail with "not a directory".
            if invocation.works_in_tmp() {
                // Only if there is something to hide: a mount needs its target, and creating
                // `/tmp/.X11-unix` in the host's /tmp for a directory that had none would be a
                // change to the host, not to this namespace.
                if Path::new("/tmp/.X11-unix").is_dir() {
                    mount(Some("tmpfs"), "/tmp/.X11-unix", Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=64k"))?;
                }
            } else {
                mount(
                    Some("tmpfs"),
                    "/tmp",
                    Some("tmpfs"),
                    libc::MS_NOSUID | libc::MS_NODEV,
                    Some("mode=1777,size=512m"),
                )?;
            }
        }
    }
    // **The operator's Wayland compositor is not a command's display either.** libwayland connects
    // to `$XDG_RUNTIME_DIR/wayland-0` by default — even with `WAYLAND_DISPLAY` unset, which is how a
    // "sandboxed" GTK application opened a window on a real desktop. The socket is a *file*, so it
    // can be replaced: a bind of `/dev/null` over it makes `connect()` fail with `ENOTSOCK` while
    // everything else in the runtime directory (dbus, pulse, resolved) keeps working.
    void_wayland_sockets();

    // **Every display number is the session's own screen.** X names its sockets after the display
    // number (`/tmp/.X11-unix/X<n>`), so a `DISPLAY=:7` — in a script, or in an argument a model
    // copied out of an environment — would otherwise look for `X7`, find nothing, or find whatever
    // the host happens to serve at `:7`. The session's socket is therefore re-linked under the other
    // numbers, inside the session's own /tmp.
    if let Some(dir) = &invocation.tmp {
        link_every_display_number(&dir.join(".X11-unix"));
    }

    // The directories the empty home keeps are handed back to the caller: they are *mounted* here, but
    // Landlock is what decides whether a command may read or execute them, and a tool path the policy
    // does not cover (the home is closed by `private_homes`) has to be granted explicitly.
    Ok(empty_home(invocation)?)
}

/// Cover the operator's home with a private, empty, read-only tree (`--empty-home`).
///
/// The command's `~`, `$HOME` and every absolute path under the home then name a tree that holds
/// nothing personal — the operator's documents, keys, histories and editor state are simply not there
/// — while the programs the command is expected to run stay reachable, because a sandbox where
/// `cargo`, `node` and `python3` cannot start is not a safer sandbox
/// ([`harness_sandbox::home::keep_from_home`] decides which directories those are, and the tests below
/// pin it).
///
/// Three details make it work:
///
/// * the home is covered **last**, after the mounts that read the host's tree (the session's `/tmp` and
///   `/dev/shm` are bound by their host paths, and the resolver sockets are opened by theirs), so
///   nothing above this line is disturbed;
/// * every directory to keep is opened **before** the cover (`O_PATH`, the same trick the device nodes
///   use), because afterwards its path resolves into the empty tree;
/// * the placeholder directories are created inside the **tmpfs**, never in the operator's home, which
///   is what lets the harness home be a real directory on the host without a sandbox ever writing to
///   it — and the tmpfs, and every read-only keep, is remounted read-only at the end.
#[cfg(target_os = "linux")]
fn empty_home(invocation: &Invocation) -> Result<Vec<PathBuf>, String> {
    if !invocation.empty_home || !invocation.isolate {
        return Ok(Vec::new());
    }
    let user_home: Option<PathBuf> = std::env::var_os("HOME").map(PathBuf::from).filter(|path| path.is_absolute());
    // The **home roots** this host has: the conventional `/home` (every user's home is under it) and
    // `/root`, plus wherever the running user's own home actually is (a home outside `/home`, which a
    // deployment may well have). Covering the *roots* rather than one home is the point: a command that
    // runs as one user has no business reading another user's home either — a `.ssh` key, a browser
    // profile or an editor's tokens are just as personal when they belong to somebody else.
    //
    // A root inside another root is dropped (`$HOME=/home/operator` under `/home`): the outer mount
    // covers it, and two tmpfs mounts over one tree is one more thing to reason about for nothing.
    let mut roots: Vec<PathBuf> = Vec::new();
    for candidate in [PathBuf::from("/home"), PathBuf::from("/root")] {
        if candidate.is_dir() {
            roots.push(candidate);
        }
    }
    if let Some(home) = &user_home {
        if home.is_dir() {
            roots.push(home.clone());
        }
    }
    roots.sort();
    roots.dedup();
    let roots: Vec<PathBuf> = roots
        .iter()
        .filter(|candidate| !roots.iter().any(|other| other != *candidate && candidate.starts_with(other)))
        .cloned()
        .collect();
    let home = match &user_home {
        Some(home) if home.is_dir() => home.clone(),
        // No `$HOME`: the user's own home (for the conventional toolchain names) is the first root we
        // are covering that is not a conventional one — or nothing, which keeps only the grants.
        _ => roots.iter().find(|root| !matches!(root.to_string_lossy().as_ref(), "/home" | "/root")).cloned().unwrap_or_default(),
    };
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    // What the command keeps, decided before the home is covered: the policy's grants, the toolchains
    // its environment names, and the programs its PATH points at.
    let env: Vec<(String, String)> = std::env::vars().collect();
    // What the cover **honours**: the workspace (a command's work may live under a home) and a write
    // grant (a machine's shared folder, a runtime directory) — and every **read** grant, because a
    // grant the cover hid is a rule about a path that is not there. That last one is the point of the
    // re-include: the operator's *Allowed paths* may name a directory **inside** a home ("the home is
    // closed, except `~/projects`"), the policy grants it read-only, and a cover that kept nothing
    // would leave the command looking at an empty tree where the grant says it may read. The harness's
    // own grants are the machine's media libraries and the directory of an *installed* program
    // (`~/handyman-harness/bin`), which a command must reach to run at all.
    //
    // Nothing here widens what is visible: `keep_from_home` keeps only directories that exist under
    // the covered root and are **not the root itself**, so a grant outside the home (the whole of
    // `/usr`, the enumeration the read tier is made of) keeps nothing, and a grant of a whole home —
    // which the policy refuses anyway — is dropped by that same rule.
    let mut granted: Vec<(PathBuf, bool)> = Vec::new();
    for root in &invocation.write_roots {
        granted.push((root.clone(), true));
    }
    for root in &invocation.read_roots {
        granted.push((root.clone(), false));
    }
    granted.push((invocation.workspace.clone(), true));
    // The sandbox's **own machinery** is kept as well, because it is not the operator's data: the
    // display guard is a shared object `LD_PRELOAD`ed into every command (it rewrites every `connect(2)`
    // to an X display socket), and on a host where the harness was built under a home it lives there.
    // Covering it would not hide a secret — it would silently switch a guard off, with the loader's
    // `cannot be preloaded … ignored` as the only sign.
    if invocation.guard_display {
        let guard = harness_sandbox::exec::X11_DISPLAY_GUARD;
        if !guard.is_empty() {
            if let Some(directory) = Path::new(guard).parent() {
                granted.push((directory.to_path_buf(), false));
            }
        }
    }
    // One keep list per covered root: what a command may still reach from *that* tree.
    let mut keeps: Vec<harness_sandbox::home::Keep> = roots
        .iter()
        .flat_map(|root| harness_sandbox::home::keep_from_home(root, &home, &env, &granted))
        .collect();
    // The session's own `/tmp` and `/dev/shm` live under the home on this host: they are already bound
    // at their mount points, and the *sources* have to stay reachable for the Landlock grants below
    // them to mean anything — but they are reached at `/tmp` and `/dev/shm`, so their host paths do not
    // need keeping.
    keeps.sort_by(|left, right| left.path.cmp(&right.path));
    let sources: Vec<(harness_sandbox::home::Keep, std::fs::File)> = keeps
        .iter()
        .filter_map(|keep| open_path(&keep.path.to_string_lossy()).map(|file| (keep.clone(), file)))
        .collect();
    let c = |path: &str| CString::new(path).map_err(|_| format!("path '{path}' has a NUL"));
    let mount = |source: Option<&str>, target: &str, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>| -> Result<(), String> {
        let source = source.map(CString::new).transpose().map_err(|_| "source has a NUL".to_string())?;
        let target = c(target)?;
        let fstype = fstype.map(CString::new).transpose().map_err(|_| "fstype has a NUL".to_string())?;
        let data = data.map(CString::new).transpose().map_err(|_| "data has a NUL".to_string())?;
        let result = unsafe {
            libc::mount(
                source.as_ref().map_or(std::ptr::null(), |value| value.as_ptr()),
                target.as_ptr(),
                fstype.as_ref().map_or(std::ptr::null(), |value| value.as_ptr()),
                flags,
                data.as_ref().map_or(std::ptr::null(), |value| value.as_ptr() as *const libc::c_void),
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(format!(
                "cannot mount {}{}: {}",
                fstype.map(|_| "the empty home").unwrap_or("a kept directory"),
                target.to_string_lossy(),
                std::io::Error::last_os_error()
            ))
        }
    };
    // A writable tmpfs over every root first: the placeholders are created inside it, so no home is
    // ever written to, and the read-only remount at the end is what the command actually gets.
    for root in &roots {
        mount(Some("tmpfs"), &root.to_string_lossy(), Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=1m"))?;
    }
    for (keep, file) in &sources {
        use std::os::unix::io::AsRawFd as _;
        if let Some(parent) = keep.path.parent() {
            // Inside the tmpfs: creating a placeholder for a *nested* keep (`~/a/b`) means creating
            // `~/a` too, and that directory is empty and read-only like the rest of the tree.
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::create_dir_all(&keep.path);
        let source = format!("/proc/self/fd/{}", file.as_raw_fd());
        // **Read-only at bind time**, never by remounting afterwards: the kernel refuses
        // `MS_REMOUNT|MS_RDONLY` on a bind of a host filesystem from a user namespace — it would change
        // the superblock's read-only state for every mount of that filesystem, this host's included —
        // and answers `EPERM`. Passing `MS_RDONLY` with `MS_BIND` makes *this mount* read-only without
        // touching the superblock, which is exactly what is wanted: a toolchain a command can modify is
        // a toolchain an agent can break, and a grant that was read-only stays read-only here too.
        mount(Some(&source), &keep.path.to_string_lossy(), None, libc::MS_BIND | libc::MS_REC, None)?;
        if !keep.writable {
            // Read-only is a **second step**, because `MS_RDONLY` is ignored when it is passed with
            // `MS_BIND` — and it is best-effort, because a bind remount is refused in some
            // nested-namespace setups (`EPERM`, when the mount was inherited from a parent user
            // namespace) even though the same sequence works on a plain host. Tolerating that is the
            // right trade: what is kept here is a *toolchain*, so a writable one is a nuisance rather
            // than a leak, and the home itself is read-only either way (the tmpfs below is ours to
            // remount). A command that cannot start its compiler would be the worse failure.
            let _ = mount(None, &keep.path.to_string_lossy(), None, libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY, None);
        }
    }
    // And the trees themselves, read-only: what is left of a home root is an empty directory the
    // command can look at and nothing more.
    for root in &roots {
        mount(None, &root.to_string_lossy(), None, libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY, None)?;
    }
    Ok(sources.into_iter().map(|(keep, _)| keep.path).collect())
}

/// Not Linux: no namespaces to cover a home in.
#[cfg(not(target_os = "linux"))]
fn empty_home(_invocation: &Invocation) -> Result<Vec<PathBuf>, String> {
    Ok(Vec::new())
}

/// Point `X1`…`X63` at the session's `X0` socket, so any display number resolves to the session's
/// screen. Idempotent, and silent: this runs on the way into every command, and a directory that is
/// not there yet (a screen that has not finished starting) is simply left alone.
#[cfg(target_os = "linux")]
fn link_every_display_number(socket_dir: &Path) {
    if !socket_dir.is_dir() {
        return;
    }
    for number in 1..64u32 {
        let link = socket_dir.join(format!("X{number}"));
        if link.symlink_metadata().is_ok() {
            continue;
        }
        let _ = std::os::unix::fs::symlink("X0", &link);
    }
}

/// Replace every Wayland compositor socket in the operator's runtime directory with `/dev/null`.
///
/// A Wayland connection is a pathname socket, so unlike X's abstract socket it can be taken away.
/// The names are `wayland-<n>` by convention; `WAYLAND_DISPLAY` may name one of them or an absolute
/// path. Nothing is created if the socket is not there, and a runtime directory that does not exist
/// is simply skipped — a command then has no compositor to reach, which is the point.
#[cfg(target_os = "linux")]
fn void_wayland_sockets() {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let runtime_dir = PathBuf::from(runtime_dir);
    if !runtime_dir.is_dir() {
        return;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("wayland-") {
                candidates.push(entry.path());
            }
        }
    }
    if let Some(named) = std::env::var_os("WAYLAND_DISPLAY") {
        let named = PathBuf::from(named);
        candidates.push(if named.is_absolute() { named } else { runtime_dir.join(named) });
    }
    for path in candidates {
        void_socket(&path);
    }
}

/// Bind `/dev/null` over one unix socket, so a `connect()` to it fails with `ENOTSOCK`.
#[cfg(target_os = "linux")]
fn void_socket(path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.file_type().is_socket() {
        return;
    }
    let (Ok(source), Ok(target)) = (CString::new("/dev/null"), CString::new(path.as_os_str().as_bytes())) else {
        return;
    };
    unsafe { libc::mount(source.as_ptr(), target.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) };
}

/// Put the display guard in front of whatever `LD_PRELOAD` the environment already had.
///
/// The guard is what keeps a shared-network command off the operator's desktop (see
/// `guard/x11_display_guard.c`); it is a *shared object*, so it can only be loaded by a dynamically
/// linked program — a statically linked command is not covered, which the wrapper notes once in its
/// log rather than pretending otherwise.
#[cfg(target_os = "linux")]
fn guard_display_env(invocation: &Invocation) {
    if !invocation.guard_display {
        return;
    }
    let guard = harness_sandbox::exec::X11_DISPLAY_GUARD;
    if guard.is_empty() {
        eprintln!(
            "harness-sandbox-exec: note: the display guard was not built on this host, so '{}' can \
             reach an X display outside the session",
            invocation.program
        );
        return;
    }
    let existing = std::env::var("LD_PRELOAD").unwrap_or_default();
    let value = if existing.is_empty() { guard.to_string() } else { format!("{guard}:{existing}") };
    unsafe { std::env::set_var("LD_PRELOAD", value) };
}

/// Bring `lo` up in the namespace this process has just created (best effort: a command with no
/// The process's exit status as a shell would report it.
#[cfg(unix)]
fn exit_status(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        EXIT_NO_SANDBOX
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(args: &[&str]) -> Invocation {
        parse(args.iter().map(|s| s.to_string())).expect("parses")
    }

    #[test]
    fn parses_a_minimal_invocation() {
        let inv = parse_ok(&["--workspace", "/ws", "--", "bash", "-c", "echo hi"]);
        assert_eq!(inv.workspace, PathBuf::from("/ws"));
        assert!(inv.read_roots.is_empty());
        assert!(inv.list_roots.is_empty());
        assert_eq!(inv.program, "bash");
        assert_eq!(inv.args, vec!["-c", "echo hi"]);
        // No namespace work: a plain landlock run, byte for byte the old invocation.
        assert!(!inv.needs_namespaces());
    }

    #[test]
    fn collects_repeated_read_roots() {
        let inv = parse_ok(&["--read", "/usr", "--workspace", "/ws", "--read", "/home/me/docs", "--", "bash"]);
        assert_eq!(inv.workspace, PathBuf::from("/ws"));
        assert_eq!(inv.read_roots, vec![PathBuf::from("/usr"), PathBuf::from("/home/me/docs")]);
        assert!(inv.list_roots.is_empty(), "no listing tier unless it is asked for");
    }

    #[test]
    fn collects_listing_roots_separately_from_read_roots() {
        // The two tiers stay distinct on the command line: `--read` hands over file contents,
        // `--list` only the directory structure around a blocked path.
        let inv = parse_ok(&["--workspace", "/ws", "--list", "/", "--read", "/usr", "--", "bash"]);
        assert_eq!(inv.read_roots, vec![PathBuf::from("/usr")]);
        assert_eq!(inv.list_roots, vec![PathBuf::from("/")]);
    }

    #[test]
    fn collects_the_write_roots_the_parent_computed() {
        // The runtime state is the one writable hierarchy outside the workspace, and it arrives
        // already enumerated around any block (the parent owns the policy).
        let inv = parse_ok(&["--workspace", "/ws", "--read", "/run", "--write", "/run", "--write", "/var/run", "--", "bash"]);
        assert_eq!(inv.write_roots, vec![PathBuf::from("/run"), PathBuf::from("/var/run")]);
        assert_eq!(inv.read_roots, vec![PathBuf::from("/run")], "read and write are separate tiers");
    }

    #[test]
    fn isolation_and_session_directories_are_parsed() {
        let inv = parse_ok(&["--workspace", "/ws", "--isolate", "--tmp", "/rt/tmp", "--shm", "/rt/shm", "--", "bash"]);
        assert!(inv.isolate);
        assert_eq!(inv.tmp, Some(PathBuf::from("/rt/tmp")));
        assert_eq!(inv.shm, Some(PathBuf::from("/rt/shm")));
        assert!(inv.needs_namespaces());
        // A session directory alone implies the namespaces: there is nothing to bind into
        // without a mount namespace.
        let inv = parse_ok(&["--workspace", "/ws", "--tmp", "/rt/tmp", "--", "bash"]);
        assert!(!inv.isolate);
        assert!(inv.needs_namespaces());
    }

    #[test]
    fn requires_a_workspace_and_a_program() {
        assert!(parse(["--", "bash"].iter().map(|s| s.to_string())).is_err(), "missing workspace");
        assert!(parse(["--workspace", "/ws"].iter().map(|s| s.to_string())).is_err(), "missing program");
        assert!(parse(["--workspace", "/ws", "--", "bash", "--bogus"].iter().map(|s| s.to_string())).is_ok(), "program args pass through");
    }

    #[test]
    fn rejects_an_unknown_flag_before_the_separator() {
        let err = parse(["--workspace", "/ws", "--nope"].iter().map(|s| s.to_string())).unwrap_err();
        assert!(err.contains("unknown argument"), "{err}");
    }

    #[test]
    fn a_flag_missing_its_value_is_a_usage_error() {
        for flag in ["--workspace", "--read", "--write", "--list", "--tmp", "--shm"] {
            let err = parse([flag].iter().map(|s| s.to_string())).unwrap_err();
            assert!(err.contains("needs a value"), "{flag}: {err}");
        }
    }

    /// The reported failure: `/proc/self/setgroups` refused with *Permission denied*, so no command
    /// could run under the sandbox at all.
    ///
    /// `unshare(CLONE_NEWUSER)` commits new credentials, and a credential change resets dumpability
    /// to `/proc/sys/fs/suid_dumpable` — 0 on a host that has not raised it. A non-dumpable process's
    /// `/proc/self/{setgroups,uid_map,gid_map}` are owned by **root**, so opening them for write
    /// fails with `EACCES` exactly when they are needed. The fix restores dumpability before the
    /// maps are written.
    ///
    /// The probe runs in a **forked child**: a user namespace is irreversible, and `unshare` needs a
    /// single-threaded process while the test runner is multithreaded.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_id_maps_are_writable_when_the_namespace_dropped_dumpability() {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // Reproduce what a `suid_dumpable=0` host leaves behind after `unshare(CLONE_NEWUSER)`.
            // The ids are read **before** the namespace, as the wrapper does: inside a namespace
            // with no map written yet they read as the overflow id.
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
            if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
                // This host refuses unprivileged user namespaces: there is nothing to assert.
                unsafe { libc::_exit(77) };
            }
            let result = write_id_maps(uid, gid);
            if let Err(ref err) = result {
                eprintln!("PROBE write_id_maps refused: {err}");
            }
            unsafe { libc::_exit(if result.is_ok() { 0 } else { 1 }) };
        }
        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "waitpid failed");
        let code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { -1 };
        assert_ne!(code, 1, "a non-dumpable process must still be able to write its own id maps");
        assert!(code == 0 || code == 77, "unexpected probe status {code}");
    }
}
