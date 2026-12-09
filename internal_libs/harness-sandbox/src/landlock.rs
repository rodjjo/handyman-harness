//! The Linux Landlock ruleset builder (Linux only).
//!
//! [`restrict`] turns a [`PathPolicy`] into an enforced Landlock domain for the calling
//! thread — and therefore for every process it goes on to `exec`. It is called by the
//! `harness-sandbox-exec` wrapper *after* it has forked, immediately before it `exec`s
//! the real `bash`, so the restriction covers only the sandboxed child.
//!
//! The ruleset:
//!
//! - **handles every filesystem right** (so anything not granted is denied);
//! - grants the **workspace** every right (read + write + create + remove);
//! - grants each [`PathPolicy::effective_read_roots`] entry **read + execute**;
//! - grants each [`PathPolicy::effective_list_roots`] entry **`ReadDir | Execute` only** —
//!   the weaker tier that keeps every directory listable and traversable without ever
//!   handing back `ReadFile` on a blocked subtree;
//! - grants the system device nodes read + write (a PTY/shell needs them);
//! - uses `CompatLevel::BestEffort`, so an older kernel silently enforces the subset it
//!   knows (the returned [`Applied::status`] says whether it was fully or partially
//!   enforced).
//!
//! A path that does not exist cannot be opened for a rule, so non-existent roots are
//! skipped (the path is denied, which is the safe direction). If the kernel does not
//! support Landlock at all, [`restrict`] returns `Err` — the wrapper then refuses to run
//! the command (fail-closed).

use std::path::{Path, PathBuf};

use landlock::{
    Access, AccessFs, ABI, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetStatus,
};

use crate::path_policy::{PathPolicy, SYSTEM_DEVICE_ROOTS};

/// The ABI this crate asks for; `CompatLevel::BestEffort` downgrades it to what the
/// running kernel supports (see the crate docs' warning about `BitFlags::all()`).
const TARGET_ABI: ABI = ABI::V6;

/// The numeric value of [`TARGET_ABI`], for reporting the negotiated ABI against it.
pub const TARGET_ABI_VERSION: i32 = ABI::V6 as i32;

/// How completely this host can enforce the ruleset we ask for.
///
/// `full` means the running kernel knows every access the wrapper handles; `partial` means an
/// older ABI governs only a subset — an Ubuntu 22.04 GA kernel (5.15, ABI v1) cannot govern
/// `TRUNCATE`, for instance, so a sandboxed `truncate()` on a file it may read is not denied.
/// Reporting it is the difference between a documented boundary and a silent hole
/// (`specs/new-feature-fs-redirection.md` §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enforcement {
    /// Every access the wrapper handles is governed.
    Full,
    /// The kernel's Landlock ABI is older than the wrapper's target.
    Partial { kernel_abi: i32 },
    /// This kernel has no Landlock at all: the wrapper fails closed.
    Unavailable,
}

impl Enforcement {
    /// Whether the kernel governs everything the ruleset asks for.
    pub fn is_full(&self) -> bool {
        matches!(self, Enforcement::Full)
    }

    /// One line for a log or a status surface.
    pub fn summary(&self) -> String {
        match self {
            Enforcement::Full => format!("Landlock ABI v{TARGET_ABI_VERSION} fully enforced"),
            Enforcement::Partial { kernel_abi } => format!(
                "Landlock ABI v{kernel_abi} (partial: the wrapper targets v{TARGET_ABI_VERSION}, so newer rights are ungoverned)"
            ),
            Enforcement::Unavailable => "no Landlock on this kernel (the sandbox fails closed)".to_string(),
        }
    }
}

/// The kernel's Landlock ABI version, or `None` when Landlock is unavailable.
///
/// This is `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`, the kernel's
/// own way to ask (and the same query the `landlock` crate makes): a version probe that does
/// not build a ruleset, so a caller may ask without confining itself.
pub fn abi_version() -> Option<i32> {
    /// `LANDLOCK_CREATE_RULESET_VERSION` (linux/landlock.h).
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    let result = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    (result > 0).then_some(result as i32)
}

/// What this host can enforce right now.
pub fn enforcement() -> Enforcement {
    match abi_version() {
        Some(abi) if abi >= TARGET_ABI_VERSION => Enforcement::Full,
        Some(abi) => Enforcement::Partial { kernel_abi: abi },
        None => Enforcement::Unavailable,
    }
}

/// The outcome of enforcing a ruleset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    /// The kernel enforced the whole ruleset (`true`) or only the subset it knows.
    pub fully_enforced: bool,
    /// Whether `no_new_privs` was set (always required for an unprivileged sandbox).
    pub no_new_privs: bool,
}

/// Whether the running kernel supports Landlock (probed by creating — never enforcing —
/// a minimal ruleset). Used to fail closed early.
pub fn is_supported() -> bool {
    Ruleset::default().handle_access(AccessFs::from_all(ABI::V1)).and_then(|ruleset| ruleset.create()).is_ok()
}

/// Enforce `policy` for the current thread and its future children.
///
/// Must be called in the process that is about to `exec` the sandboxed command: the
/// restriction is irreversible, so applying it to the harness server itself would
/// confine the whole deployment.
pub fn restrict(policy: &PathPolicy, workspace: &Path) -> Result<Applied, String> {
    restrict_roots_with(
        workspace,
        &policy.effective_read_roots(),
        &policy.effective_list_roots(),
        &policy.effective_write_roots(),
    )
}

/// Like [`restrict_roots`], with extra roots granted **every** right.
///
/// These are the hierarchies the parent decided are writable outside the workspace: the
/// redirected session directories (`/tmp`, `/dev/shm`), where the sandbox writes while the
/// session's desktop runs (`specs/new-feature-fs-redirection.md`), and the runtime state
/// ([`PathPolicy::effective_write_roots`], `/run` minus any blocked subtree), where a program
/// creates the sockets and lock files name resolution and its own clients need. Neither is a
/// general writable area.
pub fn restrict_roots_with(
    workspace: &Path,
    read_roots: &[PathBuf],
    list_roots: &[PathBuf],
    writable_roots: &[PathBuf],
) -> Result<Applied, String> {
    restrict_all(workspace, read_roots, list_roots, writable_roots, &[])
}

/// [`restrict_roots_with`], plus roots a caller may write to (including `O_CREAT`/`O_TRUNC`) without
/// opening files in them for reading.
///
/// The wrapper uses this for a command's own `/proc`: mapping a nested user namespace is a write to
/// `/proc/<pid>/{uid_map,gid_map,setgroups}`, the pid belongs to a program the command starts later,
/// and `/proc` is otherwise read-only here.
///
/// The rights are `WriteFile | MakeReg | Truncate`, and the two extras are not decoration: Landlock
/// checks the rights an `open` **asks for**, before the filesystem ever sees the call. A driver that
/// names its threads — NVIDIA's `libcuda` opens `/proc/self/task/<tid>/comm` with
/// `O_WRONLY|O_CREAT|O_TRUNC` — is therefore refused by `WriteFile` alone, and it gives up with
/// `CUDA_ERROR_OPERATING_SYSTEM`: measured, `cuInit` returned 304 in the sandbox and 0 on the host,
/// and granting these two rights is what makes it 0. (`MakeReg`/`Truncate` are inert on procfs, which
/// creates and truncates nothing, so the grant costs only the kernel's own per-file rules; on kernels
/// without the `Truncate` right the crate's `BestEffort` compatibility drops it, which is correct —
/// there `O_TRUNC` is not governed at all.) This tier stays deliberately narrower than
/// [`PathPolicy::effective_write_roots`], which is for directories a program creates files in.
pub fn restrict_roots_with_write_only(
    workspace: &Path,
    read_roots: &[PathBuf],
    list_roots: &[PathBuf],
    writable_roots: &[PathBuf],
    write_only_roots: &[PathBuf],
) -> Result<Applied, String> {
    restrict_all(workspace, read_roots, list_roots, writable_roots, write_only_roots)
}

/// Enforce a ruleset from an already-computed set of roots. The `harness-sandbox-exec`
/// wrapper uses this so the policy stays in the parent and the wrapper only applies the
/// result.
///
/// `read_roots` are granted read + execute; `list_roots` are granted `ReadDir | Execute`
/// only (see [`PathPolicy::effective_list_roots`] for why the weaker tier exists).
pub fn restrict_roots(workspace: &Path, read_roots: &[PathBuf], list_roots: &[PathBuf]) -> Result<Applied, String> {
    restrict_all(workspace, read_roots, list_roots, &[], &[])
}

/// Whether a path can be granted as a writable root.
///
/// It has to exist — Landlock cannot open a path that does not — and **any** kind of existing node
/// counts: a directory, a regular file, a **device node** (QEMU's `/dev/kvm`, a GPU render node) or a
/// FIFO. `is_dir() || is_file()` looks like the careful filter and is the opposite: a character device
/// is neither, so every device node the wrapper had just bound into the sandbox's private `/dev` was
/// dropped from the ruleset and the program that was promised the node got `Permission denied` when
/// it opened it.
fn writable_node(path: &Path) -> bool {
    path.exists()
}

/// The ruleset builder behind both entry points.
fn restrict_all(
    workspace: &Path,
    read_roots: &[PathBuf],
    list_roots: &[PathBuf],
    writable_roots: &[PathBuf],
    write_only_roots: &[PathBuf],
) -> Result<Applied, String> {
    if !workspace.is_dir() {
        return Err(format!("workspace '{}' is not a directory", workspace.display()));
    }
    // Landlock cannot open a non-existent path for a rule; drop those (denied => safe).
    let read_roots: Vec<PathBuf> = read_roots.iter().filter(|p| p.exists()).cloned().collect();
    let list_roots: Vec<PathBuf> = list_roots.iter().filter(|p| p.exists()).cloned().collect();
    // A **device node** is a legitimate writable root here, and so is a directory: the wrapper binds
    // the GPU render nodes and the named grants (QEMU's `/dev/kvm`) into the sandbox's private
    // `/dev`, and the program opens them `O_RDWR`. The filter is "does it exist" — Landlock cannot
    // open a path that does not — *not* `is_dir() || is_file()`: a character device is neither, and
    // that filter silently dropped every bound node, so a workspace granted `/dev/kvm` (or a GPU
    // render node) got the node and then `Permission denied` when it opened it. A fixture of
    // *regular* files hid it — found by `a_device_node_is_a_writable_root_not_just_a_regular_file`
    // and the real-node grant test in `harness-bash-tools`.
    let writable_roots: Vec<PathBuf> = writable_roots.iter().filter(|path| writable_node(path)).cloned().collect();
    let write_only_roots: Vec<PathBuf> = write_only_roots.iter().filter(|path| writable_node(path)).cloned().collect();
    let device_roots: Vec<PathBuf> = SYSTEM_DEVICE_ROOTS.iter().map(PathBuf::from).filter(|p| p.exists()).collect();

    let read_access = AccessFs::from_read(TARGET_ABI);
    // The listing tier: enough to `ls` and to walk into a directory, never enough to open a
    // file in it. This is what keeps a directory that merely *contains* a blocked path (and
    // `/` itself) usable.
    let list_access = AccessFs::ReadDir | AccessFs::Execute;
    // Device nodes are read + write (a terminal is written to), but nothing new may be created
    // in the device tree.
    let device_access = read_access | AccessFs::WriteFile;

    let ruleset: RulesetCreated = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .map_err(|err| format!("landlock: cannot handle the filesystem rights: {err}"))?
        .create()
        .map_err(|err| format!("landlock: cannot create a ruleset (unsupported kernel?): {err}"))?
        // The workspace is fully writable.
        .add_rules(landlock::path_beneath_rules([workspace], AccessFs::from_all(TARGET_ABI)))
        .map_err(|err| format!("landlock: cannot grant the workspace: {err}"))?
        // …and so are the session's redirected directories, when it has any.
        .add_rules(landlock::path_beneath_rules(writable_roots, AccessFs::from_all(TARGET_ABI)))
        .map_err(|err| format!("landlock: cannot grant the redirected session roots: {err}"))?
        // Outside it: read + execute on the base/allow roots…
        .add_rules(landlock::path_beneath_rules(read_roots, read_access))
        .map_err(|err| format!("landlock: cannot grant the read roots: {err}"))?
        // …listing + traversal on the containing directories, without the file contents…
        .add_rules(landlock::path_beneath_rules(list_roots, list_access))
        .map_err(|err| format!("landlock: cannot grant the listing roots: {err}"))?
        // …and write (create and truncate included) on the few roots a caller names: a command's own
        // `/proc`, so it can map a nested user namespace **and** so a driver can open its own
        // `/proc/self/task/<tid>/comm`. See `restrict_roots_with_write_only`.
        .add_rules(landlock::path_beneath_rules(
            write_only_roots,
            AccessFs::WriteFile | AccessFs::MakeReg | AccessFs::Truncate,
        ))
        .map_err(|err| format!("landlock: cannot grant the write-only roots: {err}"))?
        // …and read + write on the device nodes a shell needs.
        .add_rules(landlock::path_beneath_rules(device_roots, device_access))
        .map_err(|err| format!("landlock: cannot grant the device nodes: {err}"))?;

    let status = ruleset.restrict_self().map_err(|err| format!("landlock: cannot enforce the ruleset: {err}"))?;
    Ok(Applied { fully_enforced: matches!(status.ruleset, RulesetStatus::FullyEnforced), no_new_privs: status.no_new_privs })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the kernel supports Landlock (this host, Linux 6.8, does). The crate
    /// cannot enforce in its own test process (`restrict_self` is irreversible and would
    /// confine the test runner), so the end-to-end write-denial test lives in the
    /// `harness-sandbox-exec` binary, which runs the wrapper as a child.
    #[test]
    fn the_ruleset_builds_for_a_real_workspace() {
        if !is_supported() {
            eprintln!("skipping: Landlock is not available on this kernel");
            return;
        }
        let root = std::env::temp_dir().join(format!("harness-landlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let policy = PathPolicy::new();
        let read_roots: Vec<PathBuf> = policy.effective_read_roots().into_iter().filter(|p| p.exists()).collect();
        let ruleset: RulesetCreated = Ruleset::default()
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::from_all(TARGET_ABI))
            .unwrap()
            .create()
            .unwrap()
            .add_rules(landlock::path_beneath_rules([ws.as_path()], AccessFs::from_all(TARGET_ABI)))
            .unwrap()
            .add_rules(landlock::path_beneath_rules(read_roots, AccessFs::from_read(TARGET_ABI)))
            .unwrap();
        // The listing tier is part of the ruleset too: it needs a block to appear, and its
        // `ReadDir | Execute`-only shape must be a right set the kernel accepts.
        let blocked = PathPolicy {
            blocked: vec![root.join("secret")],
            allow_read: vec![],
            allow_list_only: false,
            private_homes: false,
        };
        let list_roots: Vec<PathBuf> = blocked.effective_list_roots().into_iter().filter(|p| p.exists()).collect();
        assert_eq!(list_roots, vec![PathBuf::from("/")], "a block yields the listing tier");
        let ruleset: RulesetCreated = ruleset
            .add_rules(landlock::path_beneath_rules(list_roots, AccessFs::ReadDir | AccessFs::Execute))
            .unwrap();
        // Drop without `restrict_self`: the ruleset is valid but not enforced here.
        drop(ruleset);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_device_node_is_a_writable_root_not_just_a_regular_file() {
        // The regression: `is_dir() || is_file()` dropped every **device node** from the writable
        // tier, so the wrapper bound `/dev/kvm` (or a GPU render node) into the sandbox's private
        // `/dev` and the program opened it to a `Permission denied` — the node was there and
        // ungranted. The GPU test's fixture nodes are *regular files*, which is exactly why it never
        // caught this.
        let node = Path::new("/dev/null");
        if !node.exists() {
            eprintln!("skipping: no /dev/null on this host");
            return;
        }
        assert!(!node.is_file(), "a character device is not a regular file (the old filter's blind spot)");
        assert!(writable_node(node), "…and is still a legitimate writable root");
        assert!(writable_node(&std::env::temp_dir()), "a directory is one too");
        assert!(!writable_node(Path::new("/harness-no-such-node")), "a path that does not exist cannot be granted");
    }
}
