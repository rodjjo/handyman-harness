//! Path restrictions: the operator's global allow/block policy for agent file access.
//!
//! The agent may always read and write inside the session's **workspace**. Outside it
//! the policy is:
//!
//! - **read + execute** on the system runtime base ([`SYSTEM_READ_ROOTS`]) — without it
//!   a shell cannot even start;
//! - **read + execute** on `allow_read` (the operator's explicit re-includes, including a
//!   path *inside* a home — see [`PathPolicy::private_homes`]);
//! - **read + execute everywhere** (`/`) while the block list is empty — the default;
//! - with blocks, **read + execute on everything except the blocked subtrees**: a block
//!   *subtracts*, it does not switch the policy to allow-list mode. "Read everywhere that
//!   is not blocked" is what an operator means by adding a blocked path, and that is
//!   compiled into grants by [`PathPolicy::effective_read_roots`];
//! - **listing + traversal** (`ReadDir | Execute`) on `/` whenever anything is blocked
//!   ([`PathPolicy::effective_list_roots`]), so a directory that merely *contains* a
//!   blocked path can still be listed and walked into — see below for why this is a
//!   separate, weaker grant;
//! - **allow-list mode** ([`PathPolicy::allow_list_only`]: the explicit flag, or a block
//!   of `/` itself) for a strict policy where only the system base and `allow_read` remain;
//! - **write** is confined to the workspace, always.
//!
//! # Why "blocked" cannot carve a hole
//!
//! Landlock is *allow-only* and its rules **accumulate**: an access is granted if *any*
//! rule covering the file grants it, so a nested rule can add rights but never take them
//! away (measured, not assumed — granting the nested `/a/blocked` nothing while granting
//! `/a` read still leaves `/a/blocked` readable). A blocked path nested **inside** an
//! allowed one is therefore unenforceable — [`PathPolicy::validate`] rejects that
//! configuration rather than silently ignoring it. A blocked path that is an ancestor of
//! an allowed one is fine: the allow list re-includes the subtree (the "block `/`, allow
//! `/home/user/some-path`" shape).
//!
//! That is also why the grant is split in two tiers. A block removes the **contents** of
//! its subtree (`ReadFile` is never granted there: no file under a blocked path can be
//! opened or read). It cannot remove the subtree's **structure**: listing rights inherit
//! downwards, so granting a containing directory just enough to list it would otherwise
//! also hide the block's parent directory entirely — a read denial on a path the operator
//! never blocked, which is how "I blocked one project directory and now `ls` fails
//! everywhere above it" felt. So the containing directories are granted `ReadDir |
//! Execute` only: every directory stays listable and traversable, the blocked entry is
//! still visible *by name* in its parent's listing, and everything inside it stays
//! unreadable. The in-process tools ([`PathPolicy::check_path`]) enforce the same rule.
//!
//! The same decisions drive both the Landlock ruleset applied to the `bash`
//! subprocesses ([`crate::landlock`]) and the in-process check the filesystem tools
//! make ([`PathPolicy::check_path`]), so the two can never disagree.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

/// A shared, live path policy: the settings API replaces the value and the next tool
/// call (bash spawn or filesystem check) picks it up.
pub type SharedPathPolicy = Arc<RwLock<PathPolicy>>;

/// Wrap an owned policy in a shared handle.
pub fn shared_policy(policy: PathPolicy) -> SharedPathPolicy {
    Arc::new(RwLock::new(policy))
}

/// Snapshot the policy (cloned, so no lock guard is ever held across an await).
pub fn policy_snapshot(shared: &SharedPathPolicy) -> PathPolicy {
    shared.read().expect("path policy lock poisoned").clone()
}

/// The system runtime base: read + execute, never write. A minimal shell and its
/// utilities need the interpreter, shared libraries, the dynamic-loader cache and
/// `/proc/self`. Removing one of these (by blocking it) can break `bash` entirely.
///
/// `/run` (and its `/var/run` alias) is in the base for one specific reason: **name
/// resolution is filesystem state**. `/etc/resolv.conf` is a symlink into `/run` on any
/// systemd-resolved or resolvconf host, and glibc's `nss-resolve`/`nscd`/`avahi` modules talk
/// to sockets there. Landlock cannot touch the network — sockets and `connect()` are not
/// filesystem rights — but opening the resolver's configuration *is*, so a read base that
/// omits `/run` makes a perfectly working network look like "no internet": `getent hosts`
/// returns nothing and `curl https://…` fails with "could not resolve host", while the same
/// `curl` to a raw IP succeeds. Nothing here is writable, so the operator's "no writes
/// outside the workspace" is untouched.
pub const SYSTEM_READ_ROOTS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc", "/opt", "/proc", "/sys", "/run", "/var/run",
];

/// Device nodes (and the PTY slave dir) a shell commonly needs. Read + write, because a
/// terminal allocates from `/dev/pts` and may open `/dev/tty`.
pub const SYSTEM_DEVICE_ROOTS: &[&str] = &["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random", "/dev/tty", "/dev/pts", "/dev/fd"];

/// The **name-resolution sockets**: the only part of the host's `/run` a sandbox keeps.
///
/// A resolver that speaks to a daemon needs one of these — `nss-resolve` talks to systemd-resolved
/// over `/run/systemd/resolve/io.systemd.Resolve`, `nss-mdns` to Avahi over
/// `/run/avahi-daemon/socket`, and nscd over `/run/nscd/socket` — and the wrapper **binds exactly
/// these** into the sandbox's own `/run` (`harness-sandbox-exec`, the private-tree work), so a
/// command resolves names as the host does while the rest of the runtime state does not exist for it.
///
/// The list is a list of *files* because `/run` itself is the hole: a sandbox that shares the host's
/// `/run` can connect to `/run/dbus/system_bus_socket` (mode `0666` — the system bus, which is the
/// whole system) and to `/run/docker.sock` (the `docker` group is root by another name). Measured on
/// this host, both connections succeeded from inside the sandbox — and **Landlock is not what stops
/// them**: `connect(2)` on a unix socket is not gated by Landlock's filesystem rights at all, only by
/// the inode's own mode. Hiding the tree is what works, and hiding it is what the wrapper does.
pub const RESOLVER_SOCKETS: &[&str] = &[
    // systemd-resolved: the varlink socket `nss-resolve` speaks to, and the directory that holds the
    // resolv.conf `/etc/resolv.conf` is usually a **symlink to** — a host whose resolver is configured
    // this way resolves nothing at all if the target is hidden (measured: `Temporary failure in name
    // resolution`, with `/etc/resolv.conf` dangling into a `/run` that no longer held it).
    "/run/systemd/resolve/io.systemd.Resolve",
    "/run/systemd/resolve/stub-resolv.conf",
    // nscd, and Avahi for `nss-mdns`.
    "/run/nscd/socket",
    "/run/avahi-daemon/socket",
];

/// The operator's global path policy (persisted as `path-restrictions.yml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathPolicy {
    /// Paths the agent may never access — read or write, whatever else allows them.
    /// A block **subtracts**: everything outside the workspace stays readable, and only an
    /// explicit [`PathPolicy::allow_read`] re-include (or the workspace itself) can override
    /// it. Blocking `/` means allow-list mode (see [`PathPolicy::allow_list_only`]).
    #[serde(default)]
    pub blocked: Vec<PathBuf>,
    /// Extra roots outside the workspace the agent may read (and execute).
    #[serde(default)]
    pub allow_read: Vec<PathBuf>,
    /// Force allow-list mode even with an empty block list (the agent gets only the
    /// system base plus [`PathPolicy::allow_read`], never a general read of `/`).
    #[serde(default)]
    pub allow_list_only: bool,
    /// Whether **every user's home is closed** to reads — the operator's own included.
    ///
    /// A home is the one tree where a person's documents, keys, histories and an editor's stored
    /// tokens live, and none of it is a workspace's business: not `~/.ssh`, not `~/.gitconfig`, not
    /// `~/.config/…`. It is a *built-in* rule rather than a block an operator writes, because the
    /// requirement is that it holds against a blanket grant: [`PathPolicy::allow_read`] may not name
    /// a home, or anything that contains one (Landlock rules accumulate, so "allow `/`" would be
    /// "allow every home"). What it **may** do is name a path *inside* one — `~/projects`, a
    /// checkout, a shared library — and that re-opens exactly that subtree, with the documents and
    /// credentials beside it still closed. That is the ordinary re-include the tab's *Allowed paths*
    /// list is for, and the one the operator asked for when a work tree lives under a home.
    ///
    /// The workspace is unaffected wherever it lives — it may be *under* a home, and it stays the
    /// agent's own area. Reads are what this closes: a write outside the workspace was already refused.
    ///
    /// On by default, and for a file written before the field existed it reads as `true`, which is the
    /// safer direction.
    #[serde(default = "homes_are_private")]
    pub private_homes: bool,
}

/// [`PathPolicy`]'s own default: nothing blocked, nothing granted, homes private.
///
/// Written by hand rather than derived so it cannot drift from the serde default above: a policy that
/// *forgot* to close the homes would be the one bug this field exists to prevent.
impl Default for PathPolicy {
    fn default() -> Self {
        PathPolicy { blocked: Vec::new(), allow_read: Vec::new(), allow_list_only: false, private_homes: true }
    }
}

/// The default of [`PathPolicy::private_homes`]: a home nobody has said anything about is private.
fn homes_are_private() -> bool {
    true
}

/// Why a policy is not enforceable (or self-contradictory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPolicyError {
    /// The same path is in both lists.
    AllowedAndBlocked { path: PathBuf },
    /// A blocked path sits inside an allowed one; Landlock cannot deny a subpath of a
    /// granted hierarchy, so this cannot be enforced.
    BlockedInsideAllowed { allowed: PathBuf, blocked: PathBuf },
    /// An allowed path is a home (or contains one). The built-in rule
    /// ([`PathPolicy::private_homes`]) refuses such a grant, and a save that ignored the entry
    /// silently would look exactly like an allowed path that does nothing — so it is refused with
    /// the shape that *does* work.
    AllowReadOpensAHome { path: PathBuf, home: PathBuf },
}

impl std::fmt::Display for PathPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PathPolicyError::AllowedAndBlocked { path } => {
                write!(f, "'{}' is both allowed and blocked", path.display())
            }
            PathPolicyError::BlockedInsideAllowed { allowed, blocked } => write!(
                f,
                "cannot block '{}': it is inside the allowed path '{}' (Landlock cannot deny a subpath of a granted one; allow the parent's other children or block the parent instead)",
                blocked.display(),
                allowed.display()
            ),
            PathPolicyError::AllowReadOpensAHome { path, home } => write!(
                f,
                "cannot allow '{}': it would open the whole home '{}' (a home's documents, keys and credentials are closed by the sandbox's own rule) — allow a path *inside* it instead, for example '{}/projects'",
                path.display(),
                home.display(),
                home.display()
            ),
        }
    }
}

impl std::error::Error for PathPolicyError {}

/// What the caller wants to do with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    /// Reading, listing, globbing or grepping.
    Read,
    /// Creating, writing, editing, truncating or removing.
    Write,
}

/// Why a path was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathDenied {
    /// The path is under a blocked root.
    Blocked { path: PathBuf, blocked: PathBuf },
    /// A write outside the session workspace.
    WriteOutsideWorkspace { path: PathBuf, workspace: PathBuf },
    /// A read outside the workspace in allow-list mode, from a path no rule grants.
    ReadNotAllowed { path: PathBuf },
}

/// The path a root is **granted** at: its existing prefix resolved through symlinks.
///
/// A Landlock rule is a rule on an inode, not on a name, so a root has to be compared and
/// granted by the path it really is. Two things depend on it: `/bin` *is* `/usr/bin` and
/// `/var/run` *is* `/run`, so granting the name as written hands out the same files under a
/// second name — and the second copy is invisible to the block arithmetic, which compares
/// paths as text (a block of `/usr` left `/bin` readable; a block inside `/run` was granted
/// back through `/var/run`).
fn granted_path(path: &Path) -> PathBuf {
    resolve_existing_prefix(path)
}

/// The directories under `dir` to grant so that everything **except** `blocked` is readable.
///
/// An entry that *is* blocked is skipped; an entry that merely *contains* a block is descended
/// into (its own children are granted, minus the blocked branch); everything else is granted
/// whole. Unreadable directories are skipped — a path this process cannot list is one this
/// process could not read anyway.
///
/// Each entry is resolved like a root ([`granted_path`]): a symlink that points at a blocked
/// path must be omitted, not granted under its own name (which would hand over the target by
/// inode).
fn deny_list_roots(dir: &Path, blocked: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for entry in entries.flatten() {
        let path = granted_path(&entry.path());
        if blocked.iter().any(|blocked| path.starts_with(blocked)) {
            continue;
        }
        if blocked.iter().any(|blocked| blocked.starts_with(&path)) {
            roots.extend(deny_list_roots(&path, blocked));
        } else {
            roots.push(path);
        }
    }
    roots
}

impl std::fmt::Display for PathDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PathDenied::Blocked { path, blocked } => {
                write!(f, "'{}' is blocked by the path policy (blocked: '{}')", path.display(), blocked.display())
            }
            PathDenied::WriteOutsideWorkspace { path, workspace } => write!(
                f,
                "writing '{}' is outside the session workspace '{}' (the agent may only write inside its workspace)",
                path.display(),
                workspace.display()
            ),
            PathDenied::ReadNotAllowed { path } => write!(
                f,
                "reading '{}' is not allowed: outside-reads are allow-list only and no allowed path covers it",
                path.display()
            ),
        }
    }
}

impl std::error::Error for PathDenied {}

/// Lexically normalize a path: drop `.`, resolve `..` against the preceding component.
/// No filesystem access (a path that does not exist still normalizes consistently).
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The normalized form of `path` with every existing ancestor resolved through symlinks
/// (the deepest existing prefix is canonicalized, the non-existent remainder appended).
/// This is what the in-process filesystem check must use: a lexical check would be
/// fooled by a symlink inside the workspace that points outside it.
pub fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let mut remainder: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = std::fs::canonicalize(current) {
            let mut resolved = canonical;
            for name in remainder.iter().rev() {
                resolved.push(name);
            }
            return normalize(&resolved);
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                remainder.push(name.to_os_string());
                current = parent;
            }
            // Reached the root (or a filesystem boundary) without an existing prefix.
            _ => return normalize(path),
        }
    }
}

impl PathPolicy {
    /// An empty policy: the default (read outside, write only the workspace).
    pub fn new() -> Self {
        PathPolicy::default()
    }

    /// Whether outside reads are restricted to the system base + [`PathPolicy::allow_read`].
    ///
    /// Only when the operator asked for it explicitly, or blocked `/` itself — there is
    /// nothing left to enumerate then. A block of *some* path is a subtraction, not a
    /// switch: "read everywhere except this" is what an operator means by adding a blocked
    /// path, and it is expressed by granting every entry under `/` that does not lead to a
    /// block (Landlock rules are allow-only, so `beneath("/") minus X` has to be written as
    /// its siblings — see [`deny_list_roots`]).
    pub fn allow_list_only(&self) -> bool {
        self.allow_list_only || self.blocked_normalized().iter().any(|blocked| blocked == Path::new("/"))
    }

    /// The normalized block list (canonical comparisons).
    fn blocked_normalized(&self) -> Vec<PathBuf> {
        let mut blocked: Vec<PathBuf> = self.blocked.iter().map(|p| normalize(p)).collect();
        // **Every user's home is blocked**, by the policy rather than by a document: see
        // [`PathPolicy::private_homes`]. A home already inside a block the operator wrote is not
        // named twice, and the merge is here so that every door — the tools' `check_path`, the
        // Landlock read tier, the sandbox's grants — reads one list.
        if self.private_homes {
            for home in crate::home::roots() {
                if !blocked.iter().any(|b| home.starts_with(b)) {
                    blocked.push(home);
                }
            }
        }
        blocked
    }

    /// Whether an `allow_read` root must be **refused** because honouring it would open a whole home.
    ///
    /// True when `root` *is* a home or an ancestor of one. Landlock's rules accumulate, so a grant of
    /// `/` — or of `/home`, or of `$HOME` itself — is a grant of every file under that home, and the
    /// built-in rule ([`PathPolicy::private_homes`]) would be a sentence rather than a rule. A grant
    /// **inside** a home is not refused: that is the operator's hole in exactly the subtree they named,
    /// which is what "the home is closed, except `~/projects`" means, and it is the one way to read
    /// something under a home without opening the documents and credentials beside it.
    ///
    /// The homes are [`crate::home::every_root`], not [`crate::home::roots`]: a `$HOME` nested under
    /// `/home` is dropped from the *mount* list (one tmpfs over one tree covers it) but is still a
    /// person's home, and a grant naming it must not re-open it wholesale.
    fn refuses_a_home(&self, root: &Path) -> bool {
        self.private_homes && crate::home::every_root().iter().any(|home| root == home || home.starts_with(root))
    }

    /// The normalized allow list (canonical comparisons).
    fn allow_read_normalized(&self) -> Vec<PathBuf> {
        self.allow_read.iter().map(|p| normalize(p)).collect()
    }

    /// Reject a policy Landlock cannot enforce: a blocked path nested inside an allowed
    /// one, the same path in both lists, or an allowed path the built-in home rule would
    /// ignore.
    pub fn validate(&self) -> Result<(), PathPolicyError> {
        for allowed in &self.allow_read {
            let allowed = normalize(allowed);
            // A whole-home grant is not "unenforceable" — it is refused by the policy itself
            // (`private_homes`), and a save that stored it anyway would leave the operator with an
            // *Allowed paths* entry that does nothing. Say so, and name the shape that works.
            let resolved = granted_path(&allowed);
            if self.refuses_a_home(&resolved) {
                let home = crate::home::every_root()
                    .into_iter()
                    .find(|home| resolved == *home || home.starts_with(&resolved))
                    .unwrap_or_else(|| resolved.clone());
                return Err(PathPolicyError::AllowReadOpensAHome { path: allowed, home });
            }
            for blocked in &self.blocked {
                let blocked = normalize(blocked);
                if allowed == blocked {
                    return Err(PathPolicyError::AllowedAndBlocked { path: allowed });
                }
                if blocked.starts_with(&allowed) {
                    return Err(PathPolicyError::BlockedInsideAllowed { allowed, blocked });
                }
            }
        }
        Ok(())
    }

    /// The roots outside the workspace granted read + execute.
    ///
    /// The rule the operator sees is **"read everywhere that is not blocked"**, and Landlock
    /// can only *grant* paths, so the rule is compiled into grants:
    ///
    /// * with no blocks, that is simply `/` (plus the system base);
    /// * with blocks, `/` cannot be granted, so every entry under it is granted *except* the
    ///   ones that lead to a block — descending only into those, since the block only denies
    ///   its own subtree and the rest of that directory must stay readable;
    /// * the system base is always granted, and a block aimed *inside* one of its roots
    ///   (`/usr/bin`) descends into that root the same way instead of being silently ignored;
    /// * the operator's [`PathPolicy::allow_read`] roots are added last, so an explicit
    ///   re-include always wins — "block `/`, allow `/home/x`" still works, and an
    ///   `allow_list_only` policy grants *only* the base and those roots.
    pub fn effective_read_roots(&self) -> Vec<PathBuf> {
        let blocked = self.blocked_normalized();
        // A block of `/` itself is not a block *of a base root*: the base is what keeps a shell
        // alive, so "block /" means allow-list mode — not a system with no `/usr` in it.
        let specific: Vec<PathBuf> =
            blocked.iter().filter(|b| *b != Path::new("/")).map(|b| granted_path(b)).collect();
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in SYSTEM_READ_ROOTS.iter().map(PathBuf::from) {
            // The grant is a rule on an inode, so the root is compared and granted by its
            // resolved path: `/bin` *is* `/usr/bin`, and a block of `/usr` has to cover it
            // (`granted_path`).
            let root = granted_path(&root);
            if specific.iter().any(|b| b == &root || root.starts_with(b)) {
                // The base root itself is blocked (or inside a blocked path): withdrawn.
                continue;
            }
            if specific.iter().any(|b| b.starts_with(&root)) {
                // A block lives inside this base root: grant its children instead, so the
                // block is enforced rather than swallowed by the wholesale grant.
                roots.extend(deny_list_roots(&root, &specific));
            } else {
                roots.push(root);
            }
        }
        if !self.allow_list_only() {
            if blocked.is_empty() {
                roots.push(PathBuf::from("/"));
            } else {
                let blocked: Vec<PathBuf> = blocked.iter().map(|b| granted_path(b)).collect();
                roots.extend(deny_list_roots(Path::new("/"), &blocked));
            }
        }
        // A grant the operator made: kept, so the read tier and the tools' gate say the same thing —
        // except one that would open a whole home (a home itself, or an ancestor of one), which
        // `private_homes` refuses. A grant *inside* a home is exactly the operator's hole in it.
        roots.extend(
            self.allow_read
                .iter()
                .map(|p| granted_path(p))
                .filter(|root| !self.refuses_a_home(root)),
        );
        roots.sort();
        roots.dedup();
        roots
    }

    /// The roots outside the workspace granted **write** (see
    /// [`PathPolicy::writable_outside_workspace`]).
    ///
    /// Writes outside the workspace are "the workspace and nothing else", with one exception:
    /// the resolver sockets in [`RESOLVER_SOCKETS`], because a unix-socket `connect()` checks
    /// write permission on the socket inode. The rule the operator sees is "the runtime state
    /// is writable unless it is blocked", and Landlock can only *grant* paths, so a block
    /// aimed *inside* a runtime root descends into it exactly as
    /// [`PathPolicy::effective_read_roots`] does: the blocked subtree is **omitted** rather
    /// than granted wholesale. That matters: [`PathPolicy::check_path`] denies a write under a
    /// blocked path, so a grant that covered it would quietly hand the subtree back (the
    /// operator's X cookie, withheld from a command, lives under `/run/user/<uid>`).
    ///
    /// A block of `/` is allow-list mode, not a blocked runtime state, so it is not applied
    /// here and the exemption survives the strictest policy there is.
    ///
    /// The write *roots* only say which trees may be written; how much may be done inside them
    /// (create, remove, truncate) is the Landlock caller's decision — see
    /// [`crate::landlock::restrict_roots_with`].
    pub fn effective_write_roots(&self) -> Vec<PathBuf> {
        let specific: Vec<PathBuf> = self
            .blocked_normalized()
            .into_iter()
            .filter(|b| *b != Path::new("/"))
            .map(|b| granted_path(&b))
            .collect();
        // **Nothing outside the workspace is granted any more.** The runtime state used to be, on the
        // theory that a resolver's `connect()` needed it; it does not (Landlock does not mediate
        // `connect(2)`, and the sockets are reached or not by their own mode bits), so the grant bought
        // nothing and handed the whole of `/run` — the system bus and the Docker socket included — to
        // every command. What remains is the caller's own explicit write roots (a machine's shared
        // folder), and the sandbox's private `/run`, which is a fresh tmpfs the command owns.
        let _ = &specific;
        Vec::new()
    }

    /// The roots granted **listing and traversal only** — `ReadDir | Execute`, never
    /// `ReadFile`. Empty unless something is blocked.
    ///
    /// A block removes its subtree's *contents*, and this is the weaker grant that keeps
    /// the world around it navigable. Without it, a directory that merely *contains* a
    /// blocked path gets no rule of its own (the enumeration grants its children instead),
    /// so `ls` of that directory — a read of a path nobody blocked — fails with
    /// `Permission denied`, and so does `ls /` itself once anything is blocked.
    ///
    /// It is `/` rather than the containing directories one by one because Landlock's
    /// listing rights inherit downwards: one rule is equivalent to granting each link of
    /// the chain, and cheaper to build. The consequence is deliberate and documented: a
    /// blocked path's *name* stays visible in its parent's listing, and the blocked
    /// directory itself can still be listed (its entries' names too) — only `ReadFile`
    /// stays denied, so no file under a blocked path can be opened. Landlock cannot
    /// express anything finer (see the module docs).
    ///
    /// Allow-list mode returns nothing: there, outside reads are already restricted to the
    /// system base and [`PathPolicy::allow_read`], and the file tree's shape is not
    /// something a strict policy should leak.
    pub fn effective_list_roots(&self) -> Vec<PathBuf> {
        if self.allow_list_only() || self.blocked.is_empty() {
            return Vec::new();
        }
        vec![PathBuf::from("/")]
    }

    /// Whether a **write** to `path` is allowed though it is outside the workspace.
    ///
    /// Only the resolver sockets in [`RESOLVER_SOCKETS`] are: everything else outside the workspace
    /// is read-only for the agent. See that constant for why they are the exception (a unix-socket
    /// `connect()` needs write on the socket inode) and why the *tree* they live in is not.
    pub fn writable_outside_workspace(&self, _path: &Path) -> bool {
        // Nothing outside the workspace is writable. The runtime state used to be the exception and is
        // not one any more: the sandbox mounts its **own** `/run` (with the resolver sockets bound
        // in), so the host's `/run` is not a place a command has any business writing — and the
        // sockets that made the grant look necessary were never protected by it.
        false
    }

    /// Decide whether the agent may access `path`.
    ///
    /// The rule set, in one place — this mirrors the Landlock ruleset exactly
    /// ([`crate::landlock`]):
    ///
    /// 1. **The workspace is never denied**, for reading or writing, even if a block covers it.
    /// 2. **An explicit re-include wins**: a read under [`PathPolicy::allow_read`] is allowed
    ///    even inside a blocked path ("block `/`, allow `/home/x`").
    /// 3. **A block is otherwise absolute**: a path under a blocked root is denied for reading
    ///    and writing alike. It is checked *before* the general read grant, because that grant
    ///    covers `/` for listing and would otherwise hand back the very subtree the block
    ///    removed. A block of `/` is the exception: it is allow-list mode, so it is left to
    ///    rules 4 and 5 rather than read as a block of every path on the host.
    /// 4. Otherwise **reads are allowed unless blocked** (the block list subtracts from an
    ///    everywhere-read; see [`PathPolicy::effective_read_roots`] and
    ///    [`PathPolicy::effective_list_roots`]).
    /// 5. Otherwise **writes are allowed only inside the workspace**, plus the runtime state in
    ///    [`RESOLVER_SOCKETS`] (see [`PathPolicy::writable_outside_workspace`]).
    ///
    /// `workspace` is the session's workspace root; both paths are resolved through symlinks
    /// first ([`resolve_existing_prefix`]).
    pub fn check_path(&self, workspace: &Path, path: &Path, access: PathAccess) -> Result<(), PathDenied> {
        let workspace = resolve_existing_prefix(workspace);
        let target = resolve_existing_prefix(path);
        // 1. The workspace is the agent's own area: never denied, blocked or not.
        if target.starts_with(&workspace) {
            return Ok(());
        }
        // 2. An explicit re-include outranks a block: "block /, allow /home/user/docs" is the
        //    documented allow-list shape, and `allow_read` is where the operator says so. It
        //    grants reads only (never writes outside the workspace). A grant that would open a
        //    whole home is not one of these (`private_homes`), so a home target falls through to
        //    the built-in block below; a grant *inside* a home re-includes exactly that subtree.
        if access == PathAccess::Read
            && self
                .allow_read_normalized()
                .iter()
                .filter(|root| !self.refuses_a_home(root))
                .any(|root| target.starts_with(root))
        {
            return Ok(());
        }
        // 3. An explicit block outranks everything below — including the read grant (which,
        //    with a block present, covers `/` for listing) and the runtime write exemption:
        //    `/run` is writable so a resolver's sockets work, not so a path the operator
        //    denied can be written. A block of `/` is not a block of any one path: it *means*
        //    allow-list mode (see `allow_list_only`), and steps 4 and 5 enforce it — the
        //    system base stays readable, the runtime state stays writable, nothing else does.
        if let Some(blocked) =
            self.blocked_normalized().into_iter().find(|b| b != Path::new("/") && target.starts_with(b))
        {
            return Err(PathDenied::Blocked { path: target, blocked });
        }
        // 4. Reads: allowed unless a block covers them (step 3 already removed those).
        let readable = self.effective_read_roots().into_iter().chain(self.effective_list_roots());
        if access == PathAccess::Read && readable.into_iter().any(|root| target.starts_with(root)) {
            return Ok(());
        }
        // 5. Writes: only the runtime state is writable outside the workspace.
        if access == PathAccess::Write && self.writable_outside_workspace(&target) {
            return Ok(());
        }
        match access {
            PathAccess::Write => Err(PathDenied::WriteOutsideWorkspace { path: target, workspace }),
            PathAccess::Read => Err(PathDenied::ReadNotAllowed { path: target }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    #[test]
    fn an_empty_policy_reads_everywhere_and_writes_only_the_workspace() {
        let policy = PathPolicy::new();
        assert!(!policy.allow_list_only(), "no blocks => read outside by default");
        let ws = p("/home/u/ws");
        assert!(policy.check_path(&ws, &p("/home/u/ws/a.txt"), PathAccess::Write).is_ok());
        assert!(policy.check_path(&ws, &p("/etc/hosts"), PathAccess::Read).is_ok(), "outside read allowed");
        assert_eq!(
            policy.check_path(&ws, &p("/etc/hosts"), PathAccess::Write),
            Err(PathDenied::WriteOutsideWorkspace { path: p("/etc/hosts"), workspace: ws.clone() }),
            "outside write denied",
        );
    }

    #[test]
    fn a_block_denies_only_the_blocked_subtree() {
        // The rule is "read everywhere that is not blocked": a block **subtracts**, it does not
        // switch the whole policy to allow-list mode. (It used to: one blocked directory made
        // every other outside path unreadable, which reads as the sandbox blocking everything.)
        let policy = PathPolicy {
            blocked: vec![p("/secret")],
            allow_read: vec![],
            allow_list_only: false,
            // Not this test's subject: the home rule has its own, and its fixtures are fiction
            // (`/home/u` is not a home on this host, and `check_path` answers about the real ones).
            private_homes: false,
        };
        assert!(!policy.allow_list_only(), "one blocked path is not an allow-list policy");
        let ws = p("/home/u/ws");
        // The blocked path is denied, for reading and for writing.
        assert!(matches!(policy.check_path(&ws, &p("/secret/x"), PathAccess::Read), Err(PathDenied::Blocked { .. })));
        assert!(policy.check_path(&ws, &p("/secret/x"), PathAccess::Write).is_err());
        // Everything else outside the workspace stays readable…
        assert!(policy.check_path(&ws, &p("/home/u/notes.txt"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&ws, &p("/srv/data/report.csv"), PathAccess::Read).is_ok());
        // …and the system base and the workspace too.
        assert!(policy.check_path(&ws, &p("/usr/bin/env"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&ws, &p("/home/u/ws/a"), PathAccess::Read).is_ok());
        // Writes outside the workspace are still refused (only `/run` and the devices are exempt).
        assert!(matches!(
            policy.check_path(&ws, &p("/home/u/notes.txt"), PathAccess::Write),
            Err(PathDenied::WriteOutsideWorkspace { .. })
        ));
    }

    #[test]
    fn a_directory_that_contains_a_block_stays_listable_while_the_block_does_not_read() {
        // The two-tier grant. A block removes its subtree's *contents* but cannot remove the
        // rest of the world's *structure*: without the listing tier, `/home/u/private` — a path
        // nobody blocked, that merely holds the blocked one — would be unlistable, and so would
        // `/` itself. That is the "I blocked one directory and now `ls` fails above it" symptom.
        let policy = PathPolicy { blocked: vec![p("/home/u/private")], allow_read: vec![], allow_list_only: false , private_homes: false, ..Default::default()};
        assert_eq!(policy.effective_list_roots(), vec![p("/")], "one weak grant keeps the tree navigable");
        assert!(!policy.effective_read_roots().contains(&p("/")), "contents are still granted per-branch");
        let ws = p("/home/u/ws");
        // The containing directories are readable — nobody blocked them.
        assert!(policy.check_path(&ws, &p("/"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&ws, &p("/home/u"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&ws, &p("/home/u/private/.."), PathAccess::Read).is_ok(), "the parent is not the block");
        // The blocked path is not, at any depth, for reading or for writing.
        assert!(matches!(policy.check_path(&ws, &p("/home/u/private"), PathAccess::Read), Err(PathDenied::Blocked { .. })));
        assert!(matches!(policy.check_path(&ws, &p("/home/u/private/key"), PathAccess::Read), Err(PathDenied::Blocked { .. })));
        assert!(matches!(policy.check_path(&ws, &p("/home/u/private/key"), PathAccess::Write), Err(PathDenied::Blocked { .. })));
        // Its sibling is readable as usual.
        assert!(policy.check_path(&ws, &p("/home/u/other"), PathAccess::Read).is_ok());
        // Allow-list mode grants no structure at all: it is the strict policy, and the tree's
        // shape is not something it should leak.
        let strict = PathPolicy { allow_list_only: true, ..PathPolicy::new() };
        assert!(strict.effective_list_roots().is_empty());
        let blocked_root = PathPolicy { blocked: vec![p("/")], allow_read: vec![], allow_list_only: false , private_homes: false, ..Default::default()};
        assert!(blocked_root.effective_list_roots().is_empty(), "a block of '/' is allow-list mode");
        assert!(blocked_root.check_path(&ws, &p("/home/u/other"), PathAccess::Read).is_err());
    }

    #[test]
    fn the_workspace_is_never_denied() {
        // Rule 1, and it outranks the block list: a workspace inside a blocked path is still
        // the agent's own area, readable and writable.
        let ws = p("/home/u/project/ws");
        let policy = PathPolicy { blocked: vec![p("/home/u/project")], allow_read: vec![], allow_list_only: false , ..Default::default()};
        assert!(policy.validate().is_ok(), "blocking the workspace's parent is a valid policy");
        assert!(policy.check_path(&ws, &p("/home/u/project/ws/src/main.rs"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&ws, &p("/home/u/project/ws/src/main.rs"), PathAccess::Write).is_ok());
        // The block still applies to the sibling the workspace does not cover.
        assert!(matches!(
            policy.check_path(&ws, &p("/home/u/project/other/x"), PathAccess::Read),
            Err(PathDenied::Blocked { .. })
        ));
        // …and blocking the workspace itself changes nothing about the workspace.
        let whole = PathPolicy { blocked: vec![ws.clone()], allow_read: vec![], allow_list_only: false , ..Default::default()};
        assert!(whole.check_path(&ws, &ws.join("a.txt"), PathAccess::Read).is_ok());
        assert!(whole.check_path(&ws, &ws.join("a.txt"), PathAccess::Write).is_ok());
    }

    #[test]
    fn nothing_outside_the_workspace_is_writable() {
        // Rule 3, and no exception any more. The runtime state used to be one, on the theory that a
        // resolver's `connect()` needed a write rule — it does not: Landlock does not mediate
        // `connect(2)` at all (the socket's own mode decides), so the grant bought nothing and handed
        // the whole of `/run` to every command. Measured from inside the sandbox on this host, with no
        // write rule, `connect()` to `/run/dbus/system_bus_socket` (0666) **and** `/run/docker.sock`
        // both succeeded. What a resolver needs is its own socket, and the wrapper binds exactly those
        // into the sandbox's private `/run` (`harness-sandbox-exec`) — a mechanism, not a permission.
        let policy = PathPolicy::new();
        let ws = p("/home/u/ws");
        for forbidden in [
            "/run/systemd/resolve/io.systemd.Resolve",
            "/run/nscd/socket",
            "/run/avahi-daemon/socket",
            "/run/dbus/system_bus_socket",
            "/run/docker.sock",
            "/var/run/docker.sock",
            "/run/user/1000/bus",
            "/run",
            "/var/run",
        ] {
            assert!(
                !policy.writable_outside_workspace(Path::new(forbidden)),
                "{forbidden} is not a place a command writes"
            );
            assert!(
                policy.check_path(&ws, Path::new(forbidden), PathAccess::Write).is_err(),
                "and a write there is refused"
            );
            let roots = policy.effective_write_roots();
            assert!(
                !roots.iter().any(|root| Path::new(forbidden).starts_with(root)),
                "{forbidden} is not granted to the wrapper either: {roots:?}"
            );
        }
        // The workspace itself stays the one writable hierarchy, and reads are untouched.
        assert!(policy.check_path(&ws, &ws.join("file.txt"), PathAccess::Write).is_ok());
        assert!(policy.check_path(&ws, &p("/etc/hostname"), PathAccess::Write).is_err());
        assert!(policy.check_path(&ws, &p("/etc/hostname"), PathAccess::Read).is_ok());
    }

    #[test]
    fn every_users_home_is_closed_to_reads_and_the_workspace_under_one_is_not() {
        // The requirement, in one test: no user's home is readable — not the operator's `~/.ssh`, not
        // another user's `~/.config` — and a workspace that happens to live *inside* a home stays the
        // agent's own area. `$HOME` is set for the duration so the rule is exercised against a home the
        // test controls (a host's real `/home` is not something a test may fill).
        let home = std::env::temp_dir().join(format!("harness-home-policy-{}", std::process::id()));
        let workspace = home.join("projects/checked-out");
        std::fs::create_dir_all(workspace.join("src")).expect("a workspace under a home");
        std::fs::create_dir_all(home.join(".ssh")).expect("a key directory");
        std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").expect("a key file");
        // SAFETY: one variable, set and removed inside this test, and the suite runs single-threaded per
        // test binary (as the sandbox tests already rely on for their own fixtures).
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };

        let policy = PathPolicy::new();
        assert!(policy.private_homes, "a policy nobody configured closes the homes");
        for target in [home.join(".ssh/id_ed25519"), home.join(".ssh"), home.join("notes.txt")] {
            let denied = policy.check_path(&workspace, &target, PathAccess::Read).expect_err("a home is closed");
            match denied {
                PathDenied::Blocked { blocked, .. } => assert!(home.starts_with(&blocked), "{blocked:?} is the home"),
                other => panic!("a home is refused as a block: {other:?}"),
            }
        }
        // …and the workspace inside that home is not affected by any of it.
        assert!(policy.check_path(&workspace, &workspace.join("src/main.rs"), PathAccess::Read).is_ok());
        assert!(policy.check_path(&workspace, &workspace.join("src/main.rs"), PathAccess::Write).is_ok());
        // **An allowed path inside the home re-opens exactly that subtree.** The operator's *Allowed
        // paths* list is how a work tree under a home stays readable while the documents and keys
        // beside it stay closed — the report this covers was a blocked home plus an allowed
        // `/home/<user>/projects` that did nothing at all.
        let shared = home.join("projects/shared");
        std::fs::create_dir_all(&shared).expect("an allowed directory inside the home");
        std::fs::write(shared.join("notes.md"), b"shared notes").expect("a file in it");
        let granted = PathPolicy { allow_read: vec![shared.clone()], ..PathPolicy::new() };
        assert!(
            granted.check_path(&workspace, &shared.join("notes.md"), PathAccess::Read).is_ok(),
            "the allowed subtree is readable: {:?}",
            granted.check_path(&workspace, &shared.join("notes.md"), PathAccess::Read)
        );
        for still_closed in [home.join(".ssh/id_ed25519"), home.join("notes.txt"), home.join("projects/other/x")] {
            assert!(
                granted.check_path(&workspace, &still_closed, PathAccess::Read).is_err(),
                "the rest of the home stays closed: {still_closed:?}"
            );
        }
        // The Landlock tier agrees — the allowed root is in it, and no other part of the home is.
        let roots = granted.effective_read_roots();
        assert!(roots.contains(&shared), "the allowed subtree is granted: {roots:?}");
        assert!(
            !roots.iter().any(|root| root.starts_with(&home) && !shared.starts_with(root)),
            "no other part of the home is granted: {roots:?}"
        );
        // A **whole home** cannot be re-opened: neither the home itself, nor an ancestor of it, nor a
        // blanket `/` — Landlock's rules accumulate, so any of those would grant every file under it.
        for wholesale in [home.clone(), PathBuf::from("/home"), PathBuf::from("/")] {
            let open = PathPolicy { allow_read: vec![wholesale.clone()], ..PathPolicy::new() };
            assert!(
                open.check_path(&workspace, &home.join(".ssh/id_ed25519"), PathAccess::Read).is_err(),
                "a grant of {wholesale:?} does not re-open a home"
            );
            assert!(
                !open.effective_read_roots().iter().any(|root| root == &wholesale),
                "…and is not in the read tier either: {:?}",
                open.effective_read_roots()
            );
            // It is refused **at save**, with the sentence the operator needs: an entry that were
            // stored and quietly ignored is exactly the "it is not working" report.
            assert!(
                matches!(open.validate(), Err(PathPolicyError::AllowReadOpensAHome { .. })),
                "a whole-home grant is refused: {:?}",
                open.validate()
            );
        }
        assert!(
            PathPolicy { allow_read: vec![shared.clone()], ..PathPolicy::new() }.validate().is_ok(),
            "an allowed path inside the home is a policy the operator may save"
        );
        // A deployment that needs one says so once, on the policy.
        let open = PathPolicy { private_homes: false, ..PathPolicy::new() };
        assert!(open.check_path(&workspace, &home.join(".ssh/id_ed25519"), PathAccess::Read).is_ok());
        assert!(open.effective_read_roots().iter().any(|root| home.starts_with(root) || root.starts_with(&home)));

        // A file written before the field existed reads as private, which is the safer direction.
        let older: PathPolicy = serde_yaml::from_str("blocked: []\nallow_read: []\nallow_list_only: false\n").expect("an older document");
        assert!(older.private_homes, "an older policy is read as private");
        let explicit: PathPolicy = serde_yaml::from_str("private_homes: false\n").expect("the switch");
        assert!(!explicit.private_homes);

        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_block_of_the_root_is_allow_list_mode_and_not_a_blocked_runtime_state() {
        // "block /" is how the operator asks for allow-list mode (`PathPolicy::allow_list_only`),
        // and the two must behave identically: the system base stays readable, the runtime state
        // stays writable, and nothing else does either.
        let ws = p("/home/u/ws");
        let strict = PathPolicy { blocked: vec![p("/")], allow_read: vec![], allow_list_only: false , ..Default::default()};
        let allow_list = PathPolicy { allow_list_only: true, ..PathPolicy::new() };
        for policy in [&strict, &allow_list] {
            assert!(policy.check_path(&ws, &p("/usr/bin/env"), PathAccess::Read).is_ok(), "the base stays readable");
            // No exception survives it, and none is needed: the sandbox's `/run` is its own, with
            // the resolver sockets bound in by the wrapper rather than granted by the policy.
            assert!(
                policy.check_path(&ws, &p("/run/systemd/resolve/io.systemd.Resolve"), PathAccess::Write).is_err(),
                "the runtime state is not a command's to write"
            );
            assert!(policy.check_path(&ws, &p("/home/u/other"), PathAccess::Read).is_err(), "nothing else is");
        }
        assert_eq!(
            strict.effective_write_roots(),
            PathPolicy::new().effective_write_roots(),
            "the runtime exemption survives the strictest policy"
        );
    }

    #[test]
    fn a_block_inside_a_system_base_root_is_enforced() {
        // The base is granted whole, so a block aimed *inside* one of its roots would be
        // swallowed by that grant: the enumeration descends into the base root instead.
        let policy = PathPolicy { blocked: vec![p("/usr/secret")], allow_read: vec![], allow_list_only: false , ..Default::default()};
        let roots = policy.effective_read_roots();
        assert!(!roots.contains(&p("/usr")), "the wholesale grant of /usr is replaced: {roots:?}");
        assert!(!roots.iter().any(|root| root.starts_with(p("/usr/secret"))), "the blocked subtree is not granted");
        assert!(roots.iter().any(|root| root == &p("/usr/bin") || root == &p("/usr/lib")), "its siblings are: {roots:?}");
        let ws = p("/home/u/ws");
        assert!(matches!(policy.check_path(&ws, &p("/usr/secret/x"), PathAccess::Read), Err(PathDenied::Blocked { .. })));
        assert!(policy.check_path(&ws, &p("/usr/bin/env"), PathAccess::Read).is_ok());
    }

    #[test]
    fn the_deny_list_walks_only_the_branches_that_hold_a_block() {
        // The enumeration is what makes "everything except X" expressible with allow-only
        // rules: siblings are granted whole, and only a directory that *contains* a block is
        // descended into.
        let root = std::env::temp_dir().join(format!("harness-deny-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("keeper/inner")).unwrap();
        std::fs::create_dir_all(root.join("branch/leaf")).unwrap();
        std::fs::create_dir_all(root.join("branch/other")).unwrap();
        std::fs::write(root.join("keeper/inner/f.txt"), "x").unwrap();
        let blocked = vec![normalize(&root.join("branch/leaf"))];

        let roots = deny_list_roots(&root, &blocked);
        assert!(roots.contains(&normalize(&root.join("keeper"))), "a branch with no block is granted whole: {roots:?}");
        assert!(roots.contains(&normalize(&root.join("branch/other"))), "the block's sibling is granted: {roots:?}");
        assert!(!roots.iter().any(|r| r.starts_with(normalize(&root.join("branch/leaf")))), "the block is not granted");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn block_root_then_allow_a_subtree_is_the_recommended_shape() {
        // "block /, allow /home/user/some-path": the block removes the general read of
        // '/', the allow re-includes the subtree, the system base keeps bash working.
        let policy = PathPolicy { blocked: vec![p("/")], allow_read: vec![p("/home/user/some-path")], allow_list_only: false , private_homes: false, ..Default::default()};
        assert!(policy.validate().is_ok(), "a blocked ancestor of an allowed path is fine");
        let roots = policy.effective_read_roots();
        assert!(!roots.contains(&p("/")), "the general read is gone");
        assert!(roots.contains(&p("/home/user/some-path")), "the allowed subtree is granted");
        assert!(roots.contains(&p("/usr")), "the system base is always granted");
        // Name resolution's configuration is part of the base: without `/run` a symlinked
        // `/etc/resolv.conf` is unreadable and the sandbox looks like it has no internet
        // (sockets are not a Landlock right; the resolver's *files* are).
        assert!(roots.contains(&p("/run")), "the resolver's runtime state is granted: {roots:?}");
        if let Ok(target) = std::fs::canonicalize("/etc/resolv.conf") {
            assert!(
                roots.iter().any(|root| target.starts_with(root)),
                "the resolver's configuration target {} must sit under a granted read root: {roots:?}",
                target.display()
            );
        }
        let ws = p("/home/user/ws");
        assert!(policy.check_path(&ws, &p("/home/user/some-path/doc.md"), PathAccess::Read).is_ok());
        assert!(
            policy.check_path(&ws, &p("/home/user/other"), PathAccess::Read).is_err(),
            "a path under the blocked '/' but not re-included is denied",
        );
    }

    #[test]
    fn blocking_a_subpath_of_an_allowed_root_is_rejected() {
        // The unenforceable shape: Landlock cannot deny a subpath of a granted root.
        let policy = PathPolicy { blocked: vec![p("/home/user/.ssh")], allow_read: vec![p("/home/user")], allow_list_only: false , ..Default::default()};
        assert_eq!(
            policy.validate(),
            Err(PathPolicyError::BlockedInsideAllowed { allowed: p("/home/user"), blocked: p("/home/user/.ssh") }),
        );
        let same = PathPolicy { blocked: vec![p("/data")], allow_read: vec![p("/data")], allow_list_only: false , ..Default::default()};
        assert_eq!(same.validate(), Err(PathPolicyError::AllowedAndBlocked { path: p("/data") }));
    }

    #[test]
    fn blocking_a_system_root_removes_its_grant() {
        let policy = PathPolicy { blocked: vec![p("/opt")], allow_read: vec![], allow_list_only: false , ..Default::default()};
        assert!(!policy.effective_read_roots().contains(&p("/opt")), "an explicit system block is honored");
        assert!(policy.effective_read_roots().contains(&p("/usr")), "the rest of the base stays");
    }

    #[test]
    fn no_policy_grants_anything_outside_the_workspace() {
        // `/var/run` is a symlink to `/run`, and the old grant had to canonicalize both names to avoid
        // granting the same tree twice (and, through the second name, handing back a blocked subtree).
        // There is no such grant any more: whatever the policy says, the only writable hierarchy is the
        // workspace, and the sandbox's own `/run` is mounted by the wrapper rather than granted here.
        for policy in [
            PathPolicy::new(),
            PathPolicy { blocked: vec![p("/run/secrets")], allow_read: vec![], allow_list_only: false , ..Default::default()},
            PathPolicy { blocked: vec![p("/")], allow_read: vec![], allow_list_only: false , ..Default::default()},
            PathPolicy { allow_list_only: true, ..PathPolicy::new() },
        ] {
            assert!(policy.effective_write_roots().is_empty(), "nothing outside the workspace: {policy:?}");
        }
    }

    #[test]
    fn normalization_resolves_dotdot_and_ignores_dot() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), p("/a/c/d"));
        assert_eq!(normalize(Path::new("/a/../../etc")), p("/etc"), "`..` never escapes the root");
    }

    #[test]
    fn traversal_via_dotdot_is_still_confined() {
        // Traversal, not homes: the fixture is fiction, and the home rule has its own test.
        let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
        let ws = p("/home/u/ws");
        // Lexically `/home/u/ws/../other` is `/home/u/other` — a write there is denied.
        assert!(matches!(
            policy.check_path(&ws, &p("/home/u/ws/../other"), PathAccess::Write),
            Err(PathDenied::WriteOutsideWorkspace { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_workspace_does_not_smuggle_a_write() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("harness-path-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target.txt"), "x").unwrap();
        // A symlink inside the workspace pointing at the outside directory.
        symlink(&outside, ws.join("escape")).unwrap();

        let policy = PathPolicy::new();
        let denied = policy.check_path(&ws, &ws.join("escape/target.txt"), PathAccess::Write);
        assert!(
            matches!(denied, Err(PathDenied::WriteOutsideWorkspace { .. })),
            "the symlink is resolved before the decision: {denied:?}",
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
