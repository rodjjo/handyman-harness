//! The sandbox wrapper's contract: which binary confines a process, and the argv that wraps it.
//!
//! Both callers compute their **policy** (which read roots are granted) and their **profile**
//! (namespaces, a fresh `/dev` and `/proc`, the session's redirected directories) and hand them
//! to the tiny `harness-sandbox-exec` wrapper, which applies them and `exec`s the real program:
//!
//! ```text
//! harness-sandbox-exec --workspace <ws> [--read <root>]… [--list <root>]…
//!                      [--isolate] [--unshare-net] [--tmp <dir>] [--shm <dir>]
//!                      -- <program> [args]…
//! ```
//!
//! The caller is the bash tools: a command joins its workspace's network — the tap that carries it
//! lives in the namespaces `--unshare-net` makes — and gets the display guard. (The host's own
//! network is never given to it: DNS, `git` and `npm` reach the internet through the relay instead.)
//! The session's screen itself is a thread of the harness process and spawns nothing, so it is not
//! wrapped at all.
//!
//! The policy is a **shared, live handle**: the settings API replaces the value and the next
//! spawn picks it up. Enforcement is **fail-closed** — if the wrapper cannot be found or
//! Landlock is unavailable, [`wrap_command_with`] returns `Err` and the caller refuses to run
//! anything rather than running it unsandboxed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::PathPolicy;

/// The wrapper's file name, next to the server executable.
pub const WRAPPER_NAME: &str = "harness-sandbox-exec";

/// A unix socket a command must find inside its own `/run`, bound from a socket the harness serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketGrant {
    /// The socket on the host — the harness is the one listening on it.
    pub host: PathBuf,
    /// Where it appears inside the command's `/run` (`/run/harness-containers.sock`), which is also what
    /// the command's environment names.
    pub inside: String,
}

/// A file descriptor number (`i32` on unix; the type the wrapper's `--pass-fd` speaks).
pub type Descriptor = i32;

/// Locate the `harness-sandbox-exec` wrapper:
///
/// 1. `HARNESS_SANDBOX_EXEC` (an operator override);
/// 2. next to the running executable (production: both live in the same directory);
/// 3. one directory up (tests: the test harness runs from `target/debug/deps`).
pub fn wrapper_path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("HARNESS_SANDBOX_EXEC") {
        let path = PathBuf::from(configured);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidates = [dir.join(WRAPPER_NAME), dir.join("..").join(WRAPPER_NAME)];
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Whether a process can be run under a sandbox. `Err` carries the reason the fail-closed
/// caller reports.
pub fn enforcement_ready() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        if !crate::landlock::is_supported() {
            return Err("Landlock is not available on this kernel (the sandbox fails closed)".to_string());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        return Err("Landlock enforcement is only available on Linux (the sandbox fails closed)".to_string());
    }
    #[allow(unreachable_code)]
    wrapper_path().ok_or_else(|| format!("{WRAPPER_NAME} was not found next to the server binary"))
}

/// Prove, once at startup, that this host can make the namespaces a command's **workspace network**
/// lives in.
///
/// Every command joins that network (`specs/qemu-vms-specs.md` §4.11): the tap is configured inside
/// a network namespace, and the wrapper puts the command in it. There is no fallback — a command is
/// refused rather than run outside its workspace's network — so a host that cannot make the
/// namespaces cannot run a single shell. Asking here, at boot, turns that into one sentence naming
/// the host's problem instead of every `bash` call failing with the wrapper's refusal.
///
/// The probe runs the **real** wrapper with the real flags and `true` as the command: it exercises
/// the user, mount, PID and network namespaces and the loopback bring-up, which is everything the
/// network join needs that a kernel capability check could only guess at.
pub fn probe_workspace_network() -> Result<(), String> {
    let workspace = std::env::temp_dir();
    let policy = PathPolicy::new();
    // Isolation and the network namespace are exactly what a command gets; nothing else about the
    // profile can fail before `exec`, so nothing else is asked for.
    let profile = SandboxProfile { isolate: true, unshare_net: true, ..SandboxProfile::isolated() };
    let (program, argv) = wrap_command_with(&profile, &policy, &workspace, "true", &[])?;
    let out = std::process::Command::new(&program)
        .args(&argv)
        .current_dir(&workspace)
        .output()
        .map_err(|err| format!("could not run {}: {err}", program.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "{} could not make a command's namespaces on this host ({}): {}",
        program.display(),
        out.status,
        said.trim()
    ))
}

/// The process-side shape of one sandboxed run.
///
/// `isolate` adds the user, mount and PID namespaces with a fresh `/dev` and `/proc` (the
/// profile `specs/new-feature-fs-redirection.md` describes); `tmp`/`shm` additionally bind the
/// session's private `/tmp` and `/dev/shm` into it — the session directories that exist exactly
/// while its virtual screen does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxProfile {
    /// Namespaces + a private `/dev` and `/proc`.
    pub isolate: bool,
    /// The session's `/tmp`, when the session has a desktop runtime.
    pub tmp: Option<PathBuf>,
    /// The session's `/dev/shm`, when the session has a desktop runtime.
    pub shm: Option<PathBuf>,
    /// Put the process in its own network namespace **with nothing but loopback in it**, for a caller
    /// that is not joining the workspace's network. A command's namespace is not this flag: it comes
    /// with its tap ([`Self::vm_tap`]), which is what puts the command *on* the workspace's network
    /// rather than off every network. The session's X server is the caller that asks for a bare one,
    /// so its abstract socket `@/tmp/.X11-unix/X0` cannot collide with another session's.
    pub unshare_net: bool,
    /// `LD_PRELOAD` the display guard ([`X11_DISPLAY_GUARD`]): every `connect(2)` to an X display
    /// socket is rewritten to the session's own, and X over loopback TCP is refused, so a command
    /// cannot reach the operator's desktop even when a display name in the command's filesystem
    /// resolves to an X socket.
    pub guard_display: bool,
    /// The GPU device classes this command may see, from its workspace's switch and the deployment's
    /// ceiling ([`crate::gpu`]). **Empty means no GPU at all**, which is every command's default: the
    /// private `/dev` has no GPU node unless the wrapper binds one.
    pub gpu_classes: Vec<crate::gpu::GpuClass>,
    /// Host device nodes granted **by name**, on top of the fixed set every command gets. The GPU
    /// classes above are the enumerated, policed case (a class can never yield a card node); this is
    /// the explicit one, for a caller that knows the single node it needs — a virtual machine's QEMU
    /// opening `/dev/kvm`. Default: none, so an unaware caller grants nothing.
    pub devices: Vec<DeviceGrant>,
    /// Descriptors the program must **inherit**, already open in this process: a virtual machine's
    /// network conduit (`specs/qemu-vms-specs.md` §4.5), which QEMU takes as
    /// `-netdev dgram,local.type=fd,local.str=<n>`.
    ///
    /// The fd is passed by `exec` itself; the wrapper's job is to **verify** it is open and to clear
    /// `FD_CLOEXEC`, so a wrong hand-off is a refused start with a sentence rather than a QEMU error.
    pub pass_fds: Vec<Descriptor>,
    /// Unix sockets this process must be able to reach **inside its own `/run`**, bound in at a path of
    /// the caller's choosing.
    ///
    /// The fresh `/run` is what keeps a command out of the host's control sockets (`/run/dbus/…`,
    /// `/run/docker.sock`), so anything a command legitimately needs there has to be handed over
    /// explicitly. The container feature is the first caller: the harness serves a workspace's Docker API
    /// on a socket, and a `docker` command inside the sandbox finds it through `DOCKER_HOST` — a socket
    /// the harness itself serves, at a path the command can be told about.
    pub bind_sockets: Vec<SocketGrant>,
    /// Directories this process may **write** beyond the policy's own (the workspace and the runtime
    /// state). Empty for a command, and set by the one caller that needs it: a virtual machine whose
    /// **shared folder** (`specs/qemu-vms-specs.md` §3.8) lets the guest write into a host directory
    /// the operator designated. QEMU is the process that reads and writes those files, so QEMU is the
    /// process that needs the grant — and only the directory it was given, never its parent.
    pub write_roots: Vec<PathBuf>,
    /// Roots this process may **read** beyond what the policy grants.
    ///
    /// A command needs none: its reads are the policy's business. A *machine* is the caller this exists
    /// for — a QEMU process must read the media the harness hands it (an installation image, the base
    /// image its disk overlays), and those live in the harness's own library, which the policy has no
    /// reason to open to anybody (a command has no business reading the image library by path).
    pub read_roots: Vec<PathBuf>,
    /// Cover the operator's home with a **private, read-only, empty** one, keeping only what a command
    /// legitimately needs from it ([`crate::home::keep_from_home`]): the programs its `PATH` points at,
    /// the toolchains those belong to, and every root the policy granted inside it.
    ///
    /// This is what stops a command — and so an agent driving one — from reading the operator's
    /// personal files through `~`, `$HOME` or an absolute path: documents, keys, histories and an
    /// editor's stored tokens are simply not in the tree it is given. The window is the command's
    /// namespace only; the host and the harness process keep the real home.
    pub empty_home: bool,
    /// The machines' network, when this process is joining it (`specs/qemu-vms-specs.md` §4.11): the
    /// wrapper creates a tap **inside the new network namespace**, configures it with the address the
    /// harness reserved, and hands its descriptor back to the harness (the relay) over `report_fd`.
    ///
    /// It implies `unshare_net` — the tap is the namespace's interface — and it is what makes a
    /// command's `ping`/`ssh` reach the workspace's machines without the host gaining an interface.
    pub vm_tap: Option<VmTap>,
}

/// One host device node granted to a sandboxed process by name.
///
/// The path is at its real host location and is bound into the private `/dev` at the same path, so
/// the program inside needs no special argument. It must live under the device root the wrapper
/// reads from (`/dev`, or `--dev-root` in tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceGrant {
    /// The host path, e.g. `/dev/kvm`.
    pub path: PathBuf,
    /// Whether the process may **write** it. A character device whose driver is opened `O_RDWR`
    /// (KVM, TUN) needs this; a read-only grant gets read + execute and nothing else.
    pub writable: bool,
}

impl DeviceGrant {
    /// A device the program opens read-write (the common case: KVM, TUN).
    pub fn read_write(path: impl Into<PathBuf>) -> Self {
        DeviceGrant { path: path.into(), writable: true }
    }

    /// A device the program only reads.
    pub fn read_only(path: impl Into<PathBuf>) -> Self {
        DeviceGrant { path: path.into(), writable: false }
    }
}

/// A process's place on the machines' network (`specs/qemu-vms-specs.md` §4.11).
///
/// The harness reserves the address **before** the namespace exists (the lease belongs to the
/// machines' network hub), so the wrapper is told exactly what to configure. The tap is handed back to
/// the harness, which is the relay: a tap nobody reads is a command that can send and never hear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmTap {
    /// The address to configure on the tap, with its prefix (`10.177.0.60/16`).
    pub cidr: String,
    /// The gateway: the relay's own address on the machines' subnet.
    pub gateway: String,
    /// The MAC to give the tap. The relay frames this process's answers to exactly this address, and
    /// the kernel drops a frame addressed to another one.
    pub mac: String,
    /// The descriptor the tap is sent to (the harness's end of a socketpair), by `SCM_RIGHTS`.
    pub report_fd: Descriptor,
    /// A `resolv.conf` to bind over `/etc/resolv.conf`: the harness writes one naming the relay's
    /// resolver, because the namespace would otherwise inherit the host's nameservers — which are not
    /// reachable through the tap.
    pub resolv: Option<PathBuf>,
}

/// The absolute path of the built display guard, or `""` when this host had no C compiler.
///
/// The wrapper prepends it to `LD_PRELOAD` for a guarded command; an empty path means the wrapper
/// cannot guard and says so in its log rather than pretending.
pub const X11_DISPLAY_GUARD: &str = env!("HARNESS_DISPLAY_GUARD");

impl SandboxProfile {
    /// Let this process write inside `directory` as well as the workspace (`§3.8`).
    ///
    /// The path is handed to the wrapper as its own `--write` grant, so it is the *wrapper* that
    /// enforces it: a caller that never asks for it gets nothing beyond the workspace, whatever the
    /// policy says.
    pub fn with_write_root(mut self, directory: impl Into<PathBuf>) -> Self {
        self.write_roots.push(directory.into());
        self
    }

    /// Join the machines' network of this session's workspace (`§4.11`).
    /// Hand this process a unix socket at `inside` (a path under `/run`), served on the host at `host`.
    pub fn with_socket_grant(mut self, host: impl Into<PathBuf>, inside: impl Into<String>) -> Self {
        self.bind_sockets.push(SocketGrant { host: host.into(), inside: inside.into() });
        self
    }

    pub fn with_vm_tap(mut self, tap: VmTap) -> Self {
        self.unshare_net = true;
        self.vm_tap = Some(tap);
        self
    }

    /// Let this process read `directory` as well as the policy's own roots (`§1.3`).
    pub fn with_read_root(mut self, directory: impl Into<PathBuf>) -> Self {
        self.read_roots.push(directory.into());
        self
    }

    /// Give this process an **empty, read-only home** (`--empty-home`).
    pub fn with_empty_home(mut self) -> Self {
        self.empty_home = true;
        self
    }

    /// The profile every command runs under: isolated, with no session directories.
    pub fn isolated() -> Self {
        SandboxProfile {
            isolate: true,
            tmp: None,
            shm: None,
            bind_sockets: Vec::new(),
            unshare_net: false,
            guard_display: true,
            gpu_classes: Vec::new(),
            devices: Vec::new(),
            read_roots: Vec::new(),
            write_roots: Vec::new(),
            empty_home: false,
            vm_tap: None,
            pass_fds: Vec::new(),
        }
    }

    /// Grant one more host device node (see [`DeviceGrant`]).
    pub fn with_device(mut self, device: DeviceGrant) -> Self {
        self.devices.push(device);
        self
    }

    /// Hand one more descriptor to the program (see [`SandboxProfile::pass_fds`]).
    pub fn with_pass_fd(mut self, fd: Descriptor) -> Self {
        self.pass_fds.push(fd);
        self
    }
}

/// Whether a sandboxed process gets an **empty, read-only home** (`--empty-home`).
///
/// On by default: the home is where an operator's personal data lives — documents, keys, histories,
/// the tokens an editor stores — and none of it is a command's business. What a command *does* need
/// from it (the programs its `PATH` names, the toolchains they belong to) is bound back by the
/// wrapper, so the toolchain keeps working while the data does not exist
/// ([`crate::home::keep_from_home`]).
///
/// `HARNESS_SANDBOX_EMPTY_HOME=0` turns it off for a host whose commands need the real home (a
/// workflow that reads `~/.gitconfig` or clones with the operator's own `~/.ssh`, say), which is a
/// deliberate trade: the same tree that holds those holds everything else.
pub fn empty_home_enabled() -> bool {
    match std::env::var("HARNESS_SANDBOX_EMPTY_HOME") {
        Ok(value) => !matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

/// Build the wrapper argv for `program args…` under `policy` in `workspace`.
///
/// Returns the wrapper path plus its arguments (the program and its args follow a `--`
/// separator). The workspace is the only writable hierarchy; the policy's effective read roots
/// are granted read + execute, its listing roots only `ReadDir | Execute` (the weaker tier
/// that keeps a directory containing a blocked path usable), and its effective write roots —
/// the runtime state, and nothing else outside the workspace — are granted write.
pub fn wrap_command_with(
    profile: &SandboxProfile,
    policy: &PathPolicy,
    workspace: &Path,
    program: &str,
    args: &[&str],
) -> Result<(PathBuf, Vec<OsString>), String> {
    let wrapper = enforcement_ready()?;
    Ok(wrap_command_at(&wrapper, profile, policy, workspace, program, args))
}

/// The argv builder, with the wrapper handed in: the caller has already decided which binary
/// confines the process (the desktop may be configured with one, and a test may pass a stub).
pub fn wrap_command_at(
    wrapper: &Path,
    profile: &SandboxProfile,
    policy: &PathPolicy,
    workspace: &Path,
    program: &str,
    args: &[&str],
) -> (PathBuf, Vec<OsString>) {
    let read_roots = policy.effective_read_roots();
    let list_roots = policy.effective_list_roots();
    // The runtime state (`/run`, minus any blocked subtree) is the one hierarchy outside the
    // workspace the command may write; the wrapper turns each of these into a write grant.
    let write_roots = policy.effective_write_roots();
    let mut argv: Vec<OsString> =
        Vec::with_capacity(8 + (read_roots.len() + list_roots.len() + write_roots.len()) * 2 + args.len() + 2);
    argv.push("--workspace".into());
    argv.push(workspace.as_os_str().to_os_string());
    for root in read_roots {
        argv.push("--read".into());
        argv.push(root.into_os_string());
    }
    for root in list_roots {
        argv.push("--list".into());
        argv.push(root.into_os_string());
    }
    for root in write_roots {
        argv.push("--write".into());
        argv.push(root.into_os_string());
    }
    // The caller's own **read** grants (a machine's media library, `§1.3`): the wrapper unions them with
    // the policy's, and Landlock is grant-only — a path inside a subtree the policy does not grant (a
    // home, say) is readable when it is named here, which is exactly what these are for.
    for root in &profile.read_roots {
        argv.push("--read".into());
        argv.push(root.as_os_str().to_os_string());
    }
    // **The program the caller named is runnable.** Its own directory is granted read + execute, which
    // is what an *installed* deployment needs: the tarball's programs live in one directory —
    // `~/handyman-harness/bin` — that is inside a home, and the policy closes every home (a command has
    // no business reading one), so without this the QEMU a machine was configured to run is refused with
    // `cannot exec '…/qemu-system-x86_64': Permission denied` (measured: the bundle installed cleanly,
    // created a machine, and then failed its first start). This is not a widening: the caller decided to
    // run this program, and the grant is the directory it is in — the harness's own programs — never the
    // home around it. A **bare name** (`ls`, looked up on `PATH`) has no parent to name and needs none:
    // the `PATH` directories are the policy's own read roots.
    if let Some(directory) = Path::new(program).parent().filter(|parent| !parent.as_os_str().is_empty()) {
        argv.push("--read".into());
        argv.push(directory.as_os_str().to_os_string());
    }
    // The caller's own write grants (a machine's shared folder, `§3.8`), after the policy's: the
    // wrapper unions them, and a path inside them that the policy blocks stays blocked — its ruleset
    // builder subtracts the blocks from whatever it is granted.
    for root in &profile.write_roots {
        argv.push("--write".into());
        argv.push(root.as_os_str().to_os_string());
    }
    // The session directories imply the namespaces: there is nothing to bind without them.
    let vm_net = profile.vm_tap.is_some();
    if profile.isolate || profile.unshare_net || vm_net || profile.tmp.is_some() || profile.shm.is_some() {
        argv.push("--isolate".into());
    }
    if profile.unshare_net || vm_net {
        argv.push("--unshare-net".into());
    }
    if profile.guard_display {
        argv.push("--guard-display".into());
    }
    if profile.empty_home {
        argv.push("--empty-home".into());
    }
    if let Some(tmp) = &profile.tmp {
        argv.push("--tmp".into());
        argv.push(tmp.as_os_str().to_os_string());
    }
    if let Some(shm) = &profile.shm {
        argv.push("--shm".into());
        argv.push(shm.as_os_str().to_os_string());
    }
    // The GPU classes, when the workspace's switch and the deployment's ceiling left any. The wrapper
    // binds the devices these name out of the host's `/dev` (never a card node — see `crate::gpu`).
    if !profile.gpu_classes.is_empty() {
        argv.push("--gpu-classes".into());
        argv.push(crate::gpu::classes_to_flag(&profile.gpu_classes).into());
    }
    // Devices granted by name, each with the one access it was asked for. The wrapper opens them
    // before `/dev` is covered and binds them at their own path, exactly as it does the GPU nodes.
    for device in &profile.devices {
        argv.push(if device.writable { "--device" } else { "--device-readonly" }.into());
        argv.push(device.path.as_os_str().to_os_string());
    }
    // Descriptors the program inherits (a machine's network conduit): named so the wrapper can verify
    // them before `exec`, and carried by `exec` itself.
    for fd in &profile.pass_fds {
        argv.push("--pass-fd".into());
        argv.push(fd.to_string().into());
    }
    // Sockets the wrapper binds into the command's fresh `/run`: the container feature's Docker API is
    // the first, and the path inside is the caller's because `DOCKER_HOST` has to name it.
    for grant in &profile.bind_sockets {
        argv.push("--bind-socket".into());
        argv.push(grant.host.as_os_str().to_os_string());
        argv.push(grant.inside.clone().into());
    }
    // The machines' network: the tap the wrapper makes inside the command's namespace, and where to
    // send it. The address and the MAC are the ones the engine reserved, so the relay and the kernel
    // agree on who this process is.
    if let Some(tap) = &profile.vm_tap {
        argv.push("--vm-tap".into());
        argv.push(tap.cidr.clone().into());
        argv.push(tap.gateway.clone().into());
        argv.push(tap.mac.clone().into());
        argv.push(tap.report_fd.to_string().into());
        if let Some(resolv) = &tap.resolv {
            argv.push("--vm-resolv".into());
            argv.push(resolv.as_os_str().to_os_string());
        }
    }
    argv.push("--".into());
    argv.push(program.into());
    for arg in args {
        argv.push((*arg).into());
    }
    (wrapper.to_path_buf(), argv)
}
