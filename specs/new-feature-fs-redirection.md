# Feature spec — session-private `/tmp` and a transparent virtual screen

**Status:** **implemented** on the branch `better-isolation` (rollout steps 1–3 complete; not merged
to `development` yet). Deviations from this text, found while building it, are listed under
*Implementation status* below.
**Platform:** **Linux only — Ubuntu 22.04 LTS and 24.04 LTS** (see §3). No macOS, no Windows, no BSD.
**Owner surface:** `harness-sandbox`, `harness-bash-tools` (`harness-sandbox-exec`), `harness-httpd` (`desktop.rs`).
**Related:** `docs/architecture.md` ▸ *The path sandbox (Landlock)*, `packages/shell/bash-sandbox` of the reference implementation (the model we are copying for the process namespaces).
**Supersedes:** the earlier draft of this file (operator-configurable `path-redirections.yml`, cross-platform). Redirection is **not** an operator surface any more: it is built-in session semantics that exist **only** while the session's virtual screen runs.

> **Superseded in one respect (display implementation).** This file specifies the session `/tmp`, the
> process sandbox and the screen's *lifetime* — all still current. **How the pixels are produced and
> delivered is now specified in [`specs/harness-display.md`](harness-display.md)**: an in-process X
> server forked from `yserver` (vendored, with a pixman framebuffer backend) plus our own RFB/noVNC
> server on the harness's WebSocket. `Xvfb` + `x11vnc` were to become an opt-in fallback; that
> fallback has since been **removed entirely** (2026-09-19), so the `-noshm`, VNC-socket, `xauth` and
> per-session-net-namespace workarounds described below are gone from the tree. Read the two together: this one owns *where a session's files live
> and what its commands may touch*, `harness-display.md` owns *what is on the screen and how the
> browser sees it*.

> **The guarantees in this spec do not hold for a workspace with full access**
> (`specs/full-access-specs.md`): a workspace the operator has switched to `full_access: enabled` runs
> its commands as the operator, on the host — no wrapper, no Landlock, no namespaces, no private
> `/tmp`, `/dev` or `/proc`, no empty home, no session screen and no workspace network — and its file
> tools keep the operator's own `path-restrictions.yml` while losing only the built-in home rule. Every
> "the sandbox ..." sentence below is about a **sandboxed** workspace, which is every workspace that
> does not name the field.

---

## Implementation status (branch `better-isolation`)

| Rollout step | State |
|---|---|
| 1. **Wrapper** — user/mount/PID namespaces, fresh `/dev` + `/proc`, pidfd die-with-parent, `--tmp`/`--shm` binds, the writable Landlock tier for redirected roots, ABI/`full`/`partial` reporting | **done** (`harness-bash-tools/src/bin/harness-sandbox-exec.rs`, `harness-sandbox/src/{exec,landlock}.rs`), tested by `tests/sandbox_exec.rs` |
| 2. **Plumbing** — the profile through `BashRuntime`/`PtyRuntime` (both modalities), the session-runtime resolver, `Database::session_runtime_dir`, and the one profile every element's namespaces and workspace-network tap are built from | **done** (`harness-bash-tools/src/{lib,sandbox,pty_session}.rs`, `harness-database`, `harness-core`) |
| 3. **The desktop pair per session** — its own mount + network namespace, `Xauthority`, always `:0`, per-session VNC socket, creating and removing the session's `runtime/{tmp,shm}`, and the display-scan removal of §5.4 | **done** (`harness-httpd/src/{desktop,lib}.rs`, `harness-core`, `frontend/src/{client,Notebook,DesktopModal}.jsx`): the pair starts lazily on `POST /api/desktop?session_id=…`, creates the runtime dirs, runs under `SandboxProfile::desktop` (`--isolate --unshare-net --tmp … --shm …`) and removes them on stop; the scan, its cache and `harness-desktop-display` are gone |
| 4. **Ops** — the AppArmor profile, the 22.04-GA `partial` reporting, docs | **reporting and docs done**, the AppArmor profile is documented (`docs/running.md`) but **not shipped as a file**, and unverified on 24.04 (this host is 22.04.5) — see deviations |

**Exit status of the rollout:** with step 3 in place a session that opens its desktop gets a
private `/tmp`/`/dev/shm`, `DISPLAY=:0`, its own auth cookie and its own pair; a session that
never opens one has no runtime directory and its commands keep the host's read-only `/tmp`
(§6). The commands themselves still keep the host network and have no cgroup/CPU isolation —
that was never this spec's scope.

### Deviations from this text (found while implementing)

Recorded so the spec and the code do not drift: each was a decision the earlier draft could not
have made.

1. **No deprecation flag for the scan (§5.4, §11.3).** The environment was the only user of
   `HARNESS_DESKTOP_DISPLAY` (a feature branch, no compatibility promise), so the scan, its
   process-wide cache, the bound `:99..=:500`, the `display is already in use` report and the
   `harness-desktop-display` file were deleted outright instead of being kept behind a flag.
2. **`xauth` is a third required binary.** The cookie is written *by the harness* (not inherited
   from the operator), so availability now requires `Xvfb`, `x11vnc` **and** `xauth`; a missing
   `xauth` disables the tab with that reason.
3. **The VNC socket is reached through a short symlink, not directly.** The pair binds
   `/tmp/vnc.sock` in its namespace, which on the host is
   `<db>/runtime/<session>/tmp/vnc.sock`. A `PF_UNIX` path is capped near 107 bytes and the cap
   applies to the caller's string, and the real `x11vnc` died in libvncserver's fixed buffer
   (`*** buffer overflow detected ***`) when handed such a path, so the harness connects through
   `$TMPDIR/harness-vnc-<uid>/<session>.sock` (a symlink), which the kernel resolves. That
   directory is created `0700` and verified (`symlink_metadata`, owner and mode) before the link
   is written: a name planted by another local user in a world-writable directory would be a way
   into the viewer, and the socket it points at is `0600`. The status reports both (`socket`,
   `vnc_socket`).
4. **The auth cookie lives inside the session's `/tmp`** (`<runtime>/tmp/.Xauthority`, seen as
   `/tmp/.Xauthority` in the namespace), not in the runtime root: `xauth` locks *the directory*,
   and the session `/tmp` is the one directory a sandboxed command may write — elsewhere it can
   read the cookie but not relock it ("timeout in locking authority file").
5. **MIT-SHM is off (open question 2 resolved negatively):** `x11vnc` is passed `-noshm`. Shared
   memory is not shared across mount namespaces in the way the experiment hoped, and the host's
   SysV segments are exhausted here (`shmget: No space left on device`), so the pair uses the
   socket transport it can rely on.
6. **Only the pair unshares the network.** Commands keep the host's network (as §4 intended), so
   `curl`/DNS are unaffected; the pair's own net namespace is what makes "always `:0`" safe.
7. **Lazy start (open question 1, recommendation taken):** the pair starts on the first
   `POST /api/desktop`, not with the session, and `GET` never starts it.
8. **No `harness-desktop-exec` helper (open question 7):** not shipped; the operator's routes are
   the Tool box tab and a sandboxed command.
9. **Host `:0`: warn and continue (open question 8, recommendation taken).** The harness logs a
   warning when the *host* serves `:0`; the per-session cookie is what refuses the attach.

---

## 1. The problem

The harness runs shell commands under **Landlock**, which decides *what may be opened* and cannot
mount anything or create a path that does not exist. Three consequences today:

1. **`/tmp` is not writable in the sandbox** (only the workspace and `/run`/`/var/run` are), and it
   is the *host's* `/tmp` — shared with the harness, with other sessions and with everything else on
   the machine. Even the one thing a GUI app needs, a unix-socket `connect()` to its display, is
   refused: `connect()` checks **write** permission on the socket inode.
2. **The display number has to be scavenged.** `desktop.rs` probes `/tmp/.X<n>-lock`,
   `/tmp/.X11-unix/X<n>` and the abstract socket to find a free display in `:99..=:500`, because
   every session on the host shares one socket directory. The number is process-wide, published in
   `harness-desktop-display`, and a collision is a race against whatever else lives on the host.
3. **Mount-based hiding is only half a boundary without a PID namespace.** Once we start hiding the
   host's `/tmp` behind a mount, `/proc/<pid>/root/tmp` of a process *outside* our mount namespace
   is a way back to the real one. Landlock is inode-based and is not bypassed that way, but the
   mount layer is — which is why the reference bwrap profile unshares the PID namespace and mounts
   a fresh `/proc`, and we do the same here.

What we want instead: a virtual screen that is **transparent** to the session's processes (`:0`,
`/tmp/.X11-unix/X0`, `DISPLAY=:0`, nothing to configure) and **isolated** from every other session,
with a `/tmp` that exists exactly as long as the session's display stack does.

## 2. Goals and non-goals

**Goals**

1. A session's `Xvfb` + `x11vnc` pair runs on **`:0`**, always, in its own mount and network
   namespace — no display scan, no `harness-desktop-display`, no shared socket directory.
2. Every command of that session sees the same `/tmp`, so `/tmp/.X11-unix/X0` connects to *that*
   session's server. `:0` is the display of the session, regardless of what the host runs.
3. Commands run in a **private mount + PID namespace** with a fresh `/dev` and a fresh `/proc`, and
   `PR_SET_PDEATHSIG`-equivalent lifetime (die with the harness) — the reference bwrap profile's
   boundaries.
4. The private `/tmp` is created **with the pair** and removed with it; when no pair is running,
   `/tmp` behaves exactly as it does today (the host's, read-only inside the sandbox).
5. Failure is fail-closed and honest: no namespace, no mount, no Landlock ⇒ the command is refused
   with a reason, and partial Landlock enforcement (see §3) is **reported**, never silently
   downgraded.

**Non-goals**

- No general, operator-editable redirection policy (`path-redirections.yml` is dropped). The only
  redirects are the desktop's own: `/tmp` and `/dev/shm`.
- No network namespace for the **commands**: the agent keeps the host network (DNS, `curl`, `pip`)
  exactly as today. Only the **desktop pair** gets a private one (§5.2).
- No cgroups, no user-visible root, no GPU/`/dev/dri`, no Wayland.
- Not a container runtime; no `setns`-shared long-lived mount namespace (§5.3 explains why).

## 3. Platform support and verified facts

| | Ubuntu 22.04 LTS | Ubuntu 24.04 LTS |
|---|---|---|
| Kernel (GA) | 5.15 → Landlock **ABI v1** | 6.8 → Landlock **ABI v4** |
| Unprivileged user namespaces | enabled (`kernel.unprivileged_userns_clone=1`) | enabled, but **AppArmor-restricted**: `kernel.apparmor_restrict_unprivileged_userns=1` |
| Extra install step | none | an AppArmor profile for the wrapper (or the sysctl), because unconfined programs may not create a user namespace; `bwrap` ships one, ours must too |
| Landlock consequence | ABI v1 cannot govern `TRUNCATE` (v3) or `REFER` (v2): write denial is **partial** | v4 governs truncate/refer; still **partial** against the wrapper's ABI V6 target (missing `IOCTL_DEV`) |

**Recommendation:** require a **6.8+ kernel on both releases** (22.04.5's HWE kernel qualifies) and
report the negotiated ABI per run, so a 5.15 host degrades to a documented `partial` instead of a
silent hole.

**Verified on this checkout's host (Ubuntu 22.04.5, kernel 6.8.0-138, `apparmor_restrict=0`):**

```text
unshare --user --map-user=<uid> --map-group=<gid> --mount --pid --fork bash -c '…'
  uid inside        : the operator's own (identity map; `--map-root-user` was the earlier shape and is
                      no longer what the wrapper writes — see §4 and the note below)
  fresh /dev (tmpfs) + bind /dev/null + fresh /dev/shm + fresh /dev/pts (newinstance) : ok
  tmpfs on /tmp     : ok          → host /tmp invisible (host marker not seen, /tmp empty)
  fresh /proc       : ok          → 4 pids visible, own pid 1, children share the namespace
AF_UNIX pathname socket reachable from a private mnt+pid+NET ns (dir bound at /tmp) : ok
AF_UNIX pathname socket reachable from a private mnt+pid ns (same net ns)           : ok
```

The last two lines are the load-bearing ones: **AF_UNIX pathname sockets cross network and mount
namespaces** (AF_UNIX *abstract* names do not). That is what lets the session's X server live in a
private network namespace while its clients stay in the host's.

## 4. The command sandbox (reference parity)

Each command is spawned through `harness-sandbox-exec`, which now does this, in this order:

```text
0. read the session's runtime dirs from the tool's argv (--session-tmp <dir> [--session-shm <dir>])
1. unshare(CLONE_NEWUSER); **restore dumpability** (`prctl(PR_SET_DUMPABLE, 1)`), then write
   /proc/self/setgroups="deny", then gid_map and uid_map
   ("<uid> <uid> 1", "<gid> <gid> 1")  ── an unprivileged single-uid map with the operator's **own** uid
   on both sides. Dumpability has to come back because `unshare(CLONE_NEWUSER)` commits new
   credentials, and a credential change resets it to `/proc/sys/fs/suid_dumpable` — 0 on a host that
   has not raised it. A non-dumpable process's own `/proc/self/{setgroups,uid_map,gid_map}` belong to
   **root**, so the three writes below fail with `Permission denied` and every sandboxed command is
   refused (the reported failure; it hits containers and hosts on the default `suid_dumpable=0`).
   Restoring it is not a privilege: dumpability only decides whether same-uid processes may inspect
   this one, and a launcher holds nothing to protect. The mounts below need the namespace's
   capabilities, which `unshare(CLONE_NEWUSER)`
   grants whatever the mapping is, so mapping to root bought nothing and cost two things: a command
   that reads the passwd database — `ssh` and `git` expand `~` through `getpwuid(getuid())->pw_dir` —
   looked in `/root/.ssh` instead of the operator's, which is what made `git clone git@github.com:…`
   fail with *Host key verification failed* while the operator's readable `~/.ssh` sat unused; and the
   uid a command saw was not the uid its files get. Identity is also what makes a created file the
   operator's own by construction.
2. unshare(CLONE_NEWNS | CLONE_NEWPID)
3. fork()                           ── a PID namespace only takes effect for children, so the mounts
   └─ child:                            and the exec happen in the child; the parent waits and
      3a. mount("", "/", MS_REC|MS_PRIVATE)        forwards the exit status and signals
      3b. fresh /dev:   tmpfs at /dev, then bind the host's nodes into it (null, zero, full, random,
                        urandom, tty — opened by fd *before* /dev is covered), tmpfs at /dev/shm or
                        the session's shm dir (§6), devpts `newinstance` at /dev/pts, /dev/fd →
                        /proc/self/fd
      3c. fresh /proc:  mount proc at /proc          (now shows only this namespace's processes)
      3d. redirects:    bind the session's tmp dir at /tmp, when the session has one (§6)
      3e. Landlock:     the existing ruleset, plus write rights on the redirects (§7)
      3f. pidfd-armed "die with parent" (§4.2)
      3g. execvp(bash, …)
   parent: forward SIGTERM/SIGINT/SIGKILL to the child, wait, exit with the child's status
   (125 = the sandbox could not be applied, the command did NOT run — unchanged contract)
```

Notes that matter to the implementation:

- **Order.** User namespace first (so the maps can be written while unprivileged), then mount and PID
  namespaces, then the mounts, then Landlock, then exec. Landlock is irreversible and must see the
  final tree; the device nodes must be opened *before* `/dev` is covered by the fresh tmpfs, or they
  are unreachable (bind them via `/proc/self/fd/<n>`).
- **`/dev`**: this replaces today's `SYSTEM_DEVICE_ROOTS` special case (granting the host's
  `/dev/null`, `/dev/urandom`, `/dev/tty`, `/dev/pts`, `/dev/fd` read+write). The sandbox now has its
  own device tree, so Landlock grants it as a normal path and the host's `/dev` is out of reach.
  This is also why the CUDA experiment failed before and why GPU access is explicitly out of scope:
  a private `/dev` cannot see `/dev/nvidia*`. **Opening the sources by plain `open` is not enough for
  `/dev/tty`**: it answers `ENXIO` to a caller with no controlling terminal, which is how the harness
  spawns the wrapper (pipes), so the node was dropped and a password prompt driven through a pty
  (`sshpass`, which relies on OpenSSH's `read_passphrase` opening `/dev/tty`) could never
  authenticate. The six nodes are now resolved with `open(path, O_PATH | O_CLOEXEC)` when a real open
  fails — `O_PATH` reaches the inode without calling the driver, and `MS_BIND` consumes only the
  inode — so `/dev/tty` is always bound. The node stays harmless to hand over because the command is
  `setsid()`-ed before `exec`: it can never inherit the harness's controlling terminal, so `/dev/tty`
  names only a terminal the command acquired itself, and a command without one still gets `ENXIO`
  (this is the sandbox's one route to the operator's terminal, so it is closed by construction rather
  than by a rule). Pinned by `harness-bash-tools/tests/sandbox_exec.rs`
  `a_command_can_open_dev_tty_only_through_a_terminal_it_owns_itself`.
- **`/proc`**: fresh procfs in a private PID namespace; `/proc/<pid>/root` can no longer name a tree
  the mount layer has hidden, and the command cannot see host processes at all.
- **PID 1.** The command becomes PID 1 in its namespace: it must reap orphans, and the kernel will
  not deliver default-action signals to PID 1 — the wrapper's parent must therefore relay
  SIGTERM/SIGKILL explicitly (the existing `KillGroupOnDrop`/process-group kill keeps working, and
  the group is inside the namespace).
- **Network and PID are independent**: the command keeps the host network namespace.

### 4.2 Die with parent

The reference bwrap profile uses `--die-with-parent`. We cannot use `PR_SET_PDEATHSIG` directly: it fires
when the parent **thread** exits, and our commands are spawned from tokio worker threads that retire
independently of the harness — the same trap `desktop.rs` already documents for the X pair. Instead
the wrapper opens a **pidfd on its parent process** and watches it; when the harness dies, it kills
its own process group and exits. This closes the known orphan gap (a `SIGKILL`ed harness currently
leaves tool children running).

### 4.3 Cost

A per-command `fork` + ~6 mounts + a pidfd watcher. Measured against a 30 s tool-call budget this is
noise, but it makes `bash` no longer a "cheap" spawn: the implementation must keep the fast path
(no session, no desktop ⇒ no mounts) and must not regress the existing timeout/drain tests.

## 5. The virtual screen

### 5.1 One pair per session, always `:0`

```text
<db>/sessions/<session_id>/runtime/
    tmp/          ← bound at /tmp inside the pair's ns and every command's ns   (created with the pair)
    shm/          ← bound at /dev/shm in both, so MIT-SHM works across ns and leaks nowhere
    x11/          ← (optional) the socket lives inside tmp/.X11-unix, not here
    Xauthority    ← per-session MIT-MAGIC-COOKIE
    vnc.sock      ← x11vnc's unix socket, read by the harness's websocket proxy
```

The pair is started **through the wrapper**, in its own mount **and network** namespace, with the
same `/tmp` and `/dev/shm` binds as the commands:

```text
harness-sandbox-exec --desktop --session-tmp <rt>/tmp --session-shm <rt>/shm \
    -- Xvfb :0 -screen 0 1280x800x24 -nolisten tcp -auth <rt>/Xauthority
harness-sandbox-exec --desktop --session-tmp <rt>/tmp --session-shm <rt>/shm \
    -- x11vnc -display :0 -unixsock <rt>/vnc.sock -rfbport 0 -forever -shared -nopw -quiet
```

The commands get `DISPLAY=:0` and `XAUTHORITY=<rt>/Xauthority`, so a GUI app started by the agent
lands on the session's screen with no ceremony, and the operator watches it over the existing VNC
socket (`-rfbport 0`, no TCP anywhere; X is `-nolisten tcp`).

### 5.2 Why the pair needs its own network namespace

An X server binds **both** `/tmp/.X11-unix/X0` (a filesystem socket) **and** the abstract socket
`@/tmp/.X11-unix/X0`. Abstract names live in the **network** namespace; the filesystem name does
not. If every session's pair shared the host's network namespace, the second session's `:0` would
collide on the abstract name (and clients could attach to another session's server).

So: **the pair unshares the network namespace** (abstract names private to the session), and the
**commands keep the host's**:

- the command reaches the display through the *pathname* socket `/tmp/.X11-unix/X0`, which §3
  verified works across network namespaces;
- the harness reaches `vnc.sock` the same way, from the host;
- the command keeps DNS and the internet, because its network namespace is untouched;
- two sessions can each run `:0` simultaneously and neither can see the other's server.

**Caveat to detect and document:** if the *host* itself serves `:0` (an operator's desktop), a
sandboxed client asking for `:0` tries the abstract name first and would attach to the operator's
screen. The per-session **X auth cookie** makes that attach fail the MIT-MAGIC-COOKIE handshake
instead of drawing on a foreign display; the desktop start additionally probes the host's `:0` and
logs a warning naming the cause. (Today Xvfb runs with no auth at all, which is precisely why this
would bite; the cookie is a required part of this spec, not an option.)

### 5.3 Why not a shared mount namespace (and not a RAM-backed `/tmp`)

A single per-session mount namespace that every command `setns`es into would let the session's
`/tmp` be a real **tmpfs** created once by the pair and shared by all commands. It is rejected
because a shared mount namespace also shares `/dev` and `/proc`: mounting a fresh `/dev` or
`/proc` per command would be visible to the X server and to concurrent commands (and would race).
Per-command fresh `/dev` and `/proc` are a goal (§2), so the shared namespace loses.

`/tmp` is therefore a **directory on disk** inside the session runtime, bind-mounted per command and
per pair — temporary in *lifetime* (created with the pair, deleted with it, 0700, inside the
harness's own database directory), not in backing store. RAM-backing it is possible later via the
`setns` design, at the cost in this paragraph. **No quota in v1** (session teardown removes it);
an operator who wants RAM can put the database directory on a tmpfs.

**A command's `/tmp` is private even without a screen, and the host's is never it.** A session whose
screen is up gets its own directory bound at `/tmp` (above); one without gets a **fresh tmpfs**. The
host's `/tmp` is where the operator's X sockets live (`/tmp/.X11-unix/X<n>` — a path a command could
simply name) and where every other program's temporary files are, and neither is a command's
business. The one exception is a **workspace that lives under `/tmp`**: there the private tree
replaces only `/tmp/.X11-unix`, because hiding the directory the command works in would fail every
command with "not a directory" (a workspace under `/tmp` is unusual but legal).

**Every display number is the session's screen.** X names its sockets after the display number, so
the wrapper re-links the session's `X0` under `X1`…`X63` inside the session's own `/tmp`, and the
authority file carries the cookie for each of those numbers (libX11 selects a record by the number it
was asked for). A script with `DISPLAY=:7` baked in therefore draws on the session's screen.

**What that still cannot close — and the switch that does.** An X server also listens on an
*abstract* socket (`@/tmp/.X11-unix/X<n>`), which lives in the **network namespace**: no mount can
hide it, no path policy can deny it (Landlock has no rule for `connect`), and a **permissive** server
needs no credentials either. Measured on a real deployment: a session command running
`env DISPLAY=:1 gnome-calculator` opened a window on the operator's desktop, because that desktop's X
server accepted the connection with no cookie at all. The containment that holds by construction is the
element's own network namespace: every command gets one (it is what carries the workspace's tap, and
the wrapper brings it up), so the host's abstract name does not exist there. The session's own screen
stays reachable — a pathname socket is a file — and `DISPLAY=:<anything>` then resolves to it. The
internet is unaffected: the namespace carries the tap, and the relay's NAT is the way out.

**The operator's X credentials are withheld from the sandbox**: `XAUTHORITY` and `~/.Xauthority` are
added to the policy's block list for commands (not for the file tools), because Landlock is
allow-only and a cookie readable under a read-everywhere policy is enough to authenticate to the
operator's server. The Wayland compositor socket (`$XDG_RUNTIME_DIR/wayland-0`, which libwayland uses
**by default** even when `WAYLAND_DISPLAY` is unset) is a pathname socket, so the wrapper binds
`/dev/null` over it inside the command's namespace: `connect()` fails with `ENOTSOCK`.

**The runtime tree does not grow.** A session's directory is removed when its screen stops — on both
backends, and it was the in-process one that forgot, which is why an operator saw
`<database-dir>/runtime/*/tmp/.X11-unix/X0` accumulate one per session that ever opened a screen. A
crash leaves the directory behind (nothing runs on the way down), so the tree is also **cleared once
at start-up**, before the first screen can exist: a directory whose `owner` file names a *live*
process is left alone (two harnesses may share a database directory), and anything unowned or owned
by a dead pid goes. `Database::runtime_root` names the tree; `sweep_runtime_dirs` is the rule.

**Those paths are absolute.** Everything derived from the database root is handed to processes whose
working directory is not the harness's — the sandbox wrapper runs in the session's workspace — so a
relative root (`--database-dir temp/harness-db`) would name one place to the harness and a missing one
to the wrapper, which is fail-closed: `refusing to run 'bash': the session directory … does not
exist`, exit 125, for every command in a session whose screen was up. `Database::new` now makes the
root absolute (as a *workspace* path was already normalized), and the sandbox profile makes the
session directories absolute whatever its resolver returned; both are pinned by tests
(`a_relative_database_root_is_opened_absolute`,
`a_session_directory_that_arrives_relative_is_still_bound`).

### 5.4 The display scan goes away (what is deleted, what replaces it)

Today the display number is a **host-global resource** — one `/tmp/.X11-unix`, one `/tmp/.X<n>-lock`,
one abstract name per display, one X server per harness process — so `desktop.rs` has to *allocate*
a free one: `resolve_display()` (a process-wide `OnceLock`) → `find_free_display(99, 500)` →
`first_free_with(…, display_in_use)` → `display_in_use` (lock file, socket file, abstract socket),
with `DEFAULT_DISPLAY = ":99"` as a last resort and `HARNESS_DESKTOP_DISPLAY` to pin it. With the
pair in its own **mount** namespace (the socket directory is the session's) and its own **network**
namespace (the abstract name is the session's), no shared slot exists, so there is nothing to
allocate: the display is the constant **`:0`**.

**Removed outright** (with their tests — e.g. `a bound abstract socket is an occupied display`):

- `find_free_display`, `first_free_with`, `display_in_use`, and the scan's bounds
  `FIRST_DISPLAY`/`LAST_DISPLAY`/`DEFAULT_DISPLAY`;
- the `DISPLAY: OnceLock` and `resolve_display()` — the number was process-wide because it was a
  shared resource; `:0` is a constant per session;
- `HARNESS_DESKTOP_DISPLAY` (the pin exists only to arbitrate the shared space);
- the shared VNC socket: `DEFAULT_SOCKET = /tmp/myvncsocket` and `ENV_SOCKET`, together with the
  stale-socket `remove_file` before every start — the socket becomes `<runtime>/vnc.sock` per
  session. This is the *second* host-global coordination the change removes: two harness instances
  on one host can no longer fight over either the display or the VNC socket.

**Kept, but for a different job**: the abstract-socket probe (`abstract_display_in_use`) survives as
a **guard, not an allocator** — at desktop start it asks "does the *host* already serve `:0`?". If it
does, we log the warning of §5.2 and lean on the per-session `Xauthority` cookie; we never pick a
different number because of it.

**Not kept at all** (deviation 1 under *Implementation status*): the first draft planned a
one-release deprecation flag for the shared-display mode, but the only user of
`HARNESS_DESKTOP_DISPLAY` was the feature branch itself, so the scan, the pin, `DEFAULT_SOCKET`
and the shared-socket dance were deleted in the same change that made the pair per session.

**Two consequences to settle at the same time:**

1. `DesktopManager` is one process-wide singleton today (a single `State`, one `OnceLock` spawner,
   one display). The pair is now **per session**, so the manager becomes per-session state — the
   spawner-thread and PDEATHSIG reasoning in `desktop.rs` still applies, but the *keyed* state does
   not. `DesktopStatus.display` becomes the constant `:0`.
2. `harness-desktop-display` exists so an operator can put an app on the screen from their own
   shell: `DISPLAY=$(cat <file>) gnome-calculator`. That file, and the workflow, die with the
   shared number — a host shell cannot address a display that only exists inside the session's
   namespaces. **As implemented** the replacement is the Tool box tab plus a sandboxed command;
   the `harness-desktop-exec <session-id> -- <cmd>` helper sketched here was **not** shipped
   (deviation 8), and the docs tell the operator that a program started from their own shell
   lands on their own `:0`, not the session's.

## 6. `/tmp` lifetime — "only when the session is running"

The rule, in full:

1. The session's desktop pair is taken up **lazily** (the operator opens the Tool box tab, or a
   command needs a display) and may be stopped.
2. Starting the pair creates `<rt>/tmp` and `<rt>/shm` (0700) and brings up `/dev/shm`.
3. **While the pair is running**, every command of that session binds them at `/tmp` and `/dev/shm`.
4. Stopping the pair (or the session ending, or the harness exiting) **removes both directories**,
   contents included. Nothing is left on the host, and the next start begins empty.
5. **With no pair running there is no redirection**: `/tmp` inside the sandbox is the host's `/tmp`
   under today's Landlock rules (readable, not writable), and `/dev/shm` is the fresh private tmpfs
   from step 3b. No session silently gains a writable temp area it did not ask for.

Consequence worth stating in the docs: `/tmp` inside a session is *ephemeral by design* — a file
written there is gone after the desktop stops. Scratch that must outlive the screen belongs in the
workspace (which is where the agent's durable output already goes).

## 7. Landlock interaction

The ruleset is unchanged except for the redirects, which need write rights — the one deliberate
relaxation of "writes only inside the workspace", bounded to the session's runtime directory:

| Path | Before | After |
|---|---|---|
| workspace | all rights | all rights |
| `--read` roots (system base, `allow_read`, `/` by default) | read + execute | unchanged |
| `--list` roots (around a blocked path) | `ReadDir\|Execute` | unchanged |
| host devices `/dev/null`, `/dev/urandom`, … | read + write, special-cased | **removed** — the sandbox has its own `/dev` |
| `/run`, `/var/run` | read + write | unchanged |
| the session's `tmp`/`shm` dirs | — | **all rights**, only while the pair runs |

Also required by §3: the wrapper must **report** what it enforced. `restrict_roots` already returns
`Applied { fully_enforced, no_new_privs }` and the wrapper discards it; it must instead pass it back
(`--enforcement full|partial` on the tool result, one log line per session), so a 22.04 GA kernel
(`ABI v1`, no `TRUNCATE`) shows up as `partial` rather than as a silent hole.

## 8. Failure modes and operations

| Condition | Behaviour |
|---|---|
| unprivileged user namespaces unavailable (24.04 AppArmor restriction without a profile, `unprivileged_userns_clone=0`) | wrapper exits `125`, command **not run**, reason names the fix (`/etc/apparmor.d/harness-sandbox-exec` or the sysctl) |
| a mount fails (tmpfs, devpts, proc, the session binds) | same: refuse, never run half-confined |
| the session has no pair running | no redirect at all — today's behaviour (§6.5) |
| Landlock ABI older than the target | run, **report `partial`**, log the negotiated ABI |
| the harness dies mid-command | the pidfd watcher kills the command's group (§4.2) |
| the pair dies | the session's `/tmp` is removed and commands fall back to no-redirect |

Installation note for 24.04 (and for `bwrap`-style setups): ship an AppArmor profile granting our
wrapper `userns,` — the same shape Ubuntu's `bubblewrap` package uses — because
`kernel.apparmor_restrict_unprivileged_userns=1` otherwise refuses the namespace creation for
unconfined binaries. The startup probe must distinguish "no userns" from "no Landlock" and say which.

## 9. Observability

- per session, at desktop start: `desktop view: :0 (isolated: mnt+net namespace, Xauthority <path>)`;
- per command, once per session: the negotiated Landlock ABI and `full`/`partial`;
- when the pair stops: `/tmp` removed, with the path;
- a `WARNING` when the host already serves `:0` (the cookie caveat of §5.2);
- the Tool box tab's status carries `display: :0`, `isolated: true`, and the enforcement fact.

## 10. Test plan

**Unit (no privileges)**: argv building for `--session-tmp/--session-shm/--desktop`; the runtime
paths and their 0700 mode; the `/tmp`-lifetime state machine (no pair ⇒ no bind); the pidfd watcher's
decision logic; AppArmor/userns/Landlock probe classification.

**Wrapper integration (child processes, like the existing `sandbox_exec.rs`)** — as implemented in
`harness-bash-tools/tests/sandbox_exec.rs` (`--` is the state at the time of writing):

- the command's `id -u` is 0 *mapped* while a file it creates in the workspace is owned by the real
  user — **covered indirectly**: the tests run the wrapper as an ordinary user and the workspace
  stays writable (`isolation_preserves_the_exit_status_and_the_session_is_not_needed`);
- a session `/tmp` is empty inside even though the host's has a marker, and a write there does not
  appear on the host — `a_session_tmp_is_private_empty_and_bounded_to_its_directory`, which also
  pins the directory bound (a file written outside it is not visible);
- the fresh `/dev` has `null`, `zero`, `random`, `urandom`, a `pts` and an `shm`, and **no** host
  device, and `/dev/shm` is private — `isolation_creates_a_minimal_dev_and_a_private_shm`;
- `/proc` shows only the namespace's processes and a host pid does not exist —
  `isolation_gives_the_command_its_own_pid_namespace_and_proc`. (The command is **PID 2**, not 1:
  the wrapper's reaper is PID 1, which is what relays signals and reaps orphans;). The flip side is
  pinned too: a descendant cannot outlive its namespace
  (`isolation_ends_a_descendant_when_the_command_does`);
- a unix socket created outside is connectable at a bound path inside, including from a namespace
  with its own network namespace (the §3 result) — **live only**: it is what the desktop bridge
  does, and `temp/desktop-session-probe/e2e.sh` proves it end to end; not a `sandbox_exec` test.
  The in-process test that pins the *short name* is in `harness-httpd` instead;
- the command keeps the host network even when isolated — `a_block_keeps_name_resolution_working`;
  the pair's `--unshare-net` is exercised by the live probe;
- dropping the harness's parent kills the command (pidfd watcher) — **not covered by an automated
  test** (it needs a short-lived parent process); the workspace's job and `--isolate` tests plus the
  live desktop probe are what run that path today;
- fail-closed: a wrapper that cannot unshare exits `125` with nothing executed —
  `a_session_directory_that_does_not_exist_refuses_the_command` covers the refusal path; a host
  that refuses the *namespace* is the same exit path, verified by hand on this host (the tool logs
  the reason and the command is not run);
- `--enforcement` reflects an older ABI (forced via a test seam) — **not implemented as a flag**.
  `Enforcement`/`enforcement()` classify the kernel's Landlock ABI and the tools log
  `enforcement().summary()` once per process (`log_enforcement_once`); on this host (ABI v4 against
  the wrapper's v6 target) that line really does say `partial`, which is the live evidence — there
  is no seam to force an older ABI in a test.

**Live X probe (one script, real Xvfb/x11vnc)** — `temp/desktop-session-probe/e2e.sh` (kept out of
version control; the run is recorded in `docs/regression-coverage.md`):

- two sessions, both on `:0`, each with its own pair — **done**: each session's `xdpyinfo` succeeds
  against its own screen, and the host sees neither `X0` socket;
- `/tmp` listings inside each session differ, and after stopping the pair both directories are gone
  from the host — **done** for "differ" and "the host sees neither"; removal on stop is covered by
  the assertion inside `a_vnc_server_that_dies_fails_the_start_instead_of_hanging_it` (a failed
  start leaves no session `/tmp` behind) and by the manager's teardown;
- a GUI app started **by the agent inside the sandbox** draws in that session's frame — **not run**;
  it is the one acceptance criterion this branch did not verify live (the probe starts the GUI from
  the harness side, with the session's cookie);
- `curl`/DNS still work inside the sandbox command (host network untouched) —
  `a_block_keeps_name_resolution_working`;
- a restart brings the session back on `:0` with a fresh `/tmp` — **not run** (the probe starts each
  pair once).

**Regression**: the whole `harness-bash-tools` suite (timeout, drain, background, kill-tree,
persistent PTY) and the desktop tests, with and without a pair running.

## 11. Rollout

1. **Wrapper**: userns/mnt/pid namespaces, fresh `/dev` + `/proc`, pidfd watcher, `--session-tmp`
   binds, ABI/enforcement reporting. No behaviour change when no session dirs are passed.
2. **Lifetime**: the runtime dirs, creation/removal tied to the pair, the no-pair fallback.
3. **Pair namespaces**: the desktop pair in its own mnt+net namespace, per-session `Xauthority`,
   `DISPLAY=:0`; the display scan and `harness-desktop-display` removed outright (deviation 1),
   with the short-socket-symlink and in-session-cookie adjustments of deviations 3–4.
   *Interim implementation:* this step is what is on the branch today. Its replacement — no pair at
   all, one in-process X server and our own RFB server — is specified in
   [`specs/harness-display.md`](harness-display.md) (stages S0–S5), and it deletes the socket, the
   cookie binary, `-noshm` and the pair's net namespace rather than refining them.
4. **Ops**: the AppArmor profile, the 22.04-GA `partial` reporting, docs.

## 12. Open questions (and how they were settled)

> Questions 2, 7 and 8 below are about the *pair* (MIT-SHM, the host-side launch helper, the host-`:0`
> policy). `specs/harness-display.md` re-opens and re-answers them for the in-process server
> (its §7.3, §7.6 and §13): SHM becomes a supported design choice instead of `-noshm`, the host `:0`
> guard disappears because our server never touches the host's `:0`, and the launch helper is
> unnecessary because `DISPLAY=:0` from a sandboxed command reaches our screen directly.

1. **Lazy vs eager pair** → **lazy**: `POST /api/desktop?session_id=…` starts it; `GET` only
   reports (deviation 7).
2. **MIT-SHM** → **not shared across mount namespaces, so not used**: `x11vnc` runs with
   `-noshm` and the pair uses socket transport (deviation 5). The `shm/` bind stays, because a
   private `/dev/shm` is still what a sandboxed X client needs.
3. **`/tmp` quota and spill** → **still open**: no cap and no sweep in v1. A session that fills
   its own `/tmp` fills the database's filesystem, which is at least visible to the operator.
4. **Should ordinary commands see the session `/tmp`?** → **yes, while the pair runs** — that is
   the whole point of the lifetime rule (§6): the writable area exists exactly as long as the
   screen that justifies it.
5. **PID-namespace side effects** → documented in `docs/running.md` next to the Landlock hint.
6. **22.04 GA (5.15)** → `partial` reporting is implemented and named in the log line; the
   desktop is not refused there. Untested on 5.15 (this host runs 6.8).
7. **Host-side launch helper** → **not shipped** (deviation 8).
8. **Host `:0` policy** → **warn and continue**, leaning on the per-session cookie
   (deviation 9).

## 13. Acceptance criteria

- Two sessions run side by side, each with `DISPLAY=:0` and `/tmp/.X11-unix/X0`, and neither can see
  the other's windows or files; **no display number is ever allocated** (the only probe left is the
  §5.4 warning that the *host* already serves `:0`).
- A GUI application started by the agent *inside the sandbox* appears in that session's VNC frame.
- Inside a sandboxed command: `/tmp` is the session's own (host `/tmp` invisible, writes confined),
  `/dev` is private and minimal, `/proc` shows only its own processes, and `curl` still works.
- When the session's pair is not running, a command's `/tmp` is exactly today's (host, read-only) and
  no session directory exists on the host.
- Stopping the pair removes its `/tmp` and `/dev/shm`; nothing survives on the host.
- A host without unprivileged user namespaces, or with a failed mount, refuses the command with a
  reason that names the fix (`125`) rather than running it unconfined.
- On a kernel older than the wrapper's Landlock target, the result says `partial` and names the ABI.
