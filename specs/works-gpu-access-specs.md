# Feature spec — per-workspace GPU access

**Status:** **stage A implemented** (the switch, the sandbox bind, the API and the dialog);
stage B (hardware GL on the screen) is untouched and remains a proposal.
**Decision:** a workspace gains a **`gpu` switch**, off for new workspaces and off for files that do
not name it, configured from the same settings dialog as the desktop switch. When it is on, the
sessions of that workspace get the host's **device nodes** — the DRM render nodes, and the NVIDIA and
KFD nodes where they exist — bound into their private `/dev`, so a command can use the GPU for
compute. When it is off, nothing changes from today: a session's `/dev` is a tmpfs with six harmless
nodes and no GPU exists inside the sandbox at all.
**Platform:** Linux only, matching `specs/new-feature-fs-redirection.md` and `specs/harness-display.md`.
**Owner surface:** `harness-database` (the field), `harness-httpd` (the API + the switch's semantics),
`harness-sandbox` + `harness-bash-tools` (the profile and the wrapper), `frontend`
(`WorkspaceSettingsModal.jsx`, `client.js`), and — for stage **B** only — `harness-display` and the
vendored core.
**Related:** `specs/new-feature-fs-redirection.md` (the sandbox and the session's `/tmp`),
`specs/harness-display.md` (§4.6 GL, §7.2 security posture, §7.5 commands, §7.7 the framebuffer).
**Answer to "how difficult":** **stage A is small** — a workspace flag, one bind list in the wrapper,
and the same UI/API plumbing the desktop switch already has (~1 week with tests). **Stage B (hardware
GL on the session's own screen) is large** — it is the DRI3/Present/dma-buf work `harness-display`
lists in its non-goals and its own multi-month project. This spec splits them deliberately:
the switch the operator asked for is A, and A alone is useful (CUDA/ROCm/OpenCL/Vulkan-compute,
`nvidia-smi`, headless work) without touching the display stack.

---

## 0. The decision

### 0.1 What we are building

A workspace attribute — like `desktop` and `desktop_geometry` — that decides whether the sessions of
that workspace may see the GPU:

```yaml
# workspace_<uuid>.yaml
name: train-a-model
path: /home/operator/work/train
desktop: true
desktop_geometry: 1920x1080
gpu: true            # <- new; absent means false
```

Enforcement is one idea in **two** places, because a session reaches a GPU by two different routes:

| route | who uses it | what it needs |
|---|---|---|
| **A. A command** (`bash`, a background job, a persistent shell) | CUDA, ROCm, OpenCL, Vulkan compute, `nvidia-smi`, a training script, a headless renderer | the device nodes inside the session's private `/dev` (`harness-sandbox-exec`) |
| **B. The session's screen** (an application started on the in-process X server) | a GUI application that wants hardware GL/GLX/EGL | A **plus** the DRI3 fd-passing / Present / dma-buf transport our X server does not implement today |

**Stage A is the feature request** ("a workspace can have access to GPU"). Stage B is a separate,
much larger piece of display work, and this spec is explicit that turning the switch on does *not*
buy it: on the screen, GL stays software (`llvmpipe`, presented with `PutImage`) either way, and the
UI/status must say so rather than letting an operator infer otherwise.

### 0.2 Why a workspace attribute, and why off

- **Off is the honest default.** Nothing is taken away by defaulting to off: the sandbox has never had
  a GPU node, and a workspace file written before the field existed read as "no GPU" then too. This is
  the *opposite* of the desktop switch, where an old file must read as **on** because a desktop was
  there before the field existed (`Workspace::desktop_enabled_when_absent`) — here there is nothing to
  preserve, so absence means off.
- **The GPU is a shared, privileged resource.** A render node lets a client ask the kernel driver to
  allocate, map and schedule on the device; the driver is the largest attack surface a session can
  reach, and the GPU is shared with the operator's own session (a busy GPU is a slow desktop). It is
  off until an operator says a particular workspace is worth it — the same shape as the desktop switch.
- **Per workspace, not per deployment.** A workspace of ML work needs the GPU; a workspace that edits
  documents does not. A deployment-wide flag would mean either giving every session the device or
  running two harnesses.

---

## 1. What "GPU access" means on Linux

The device surface is not one thing. The switch must be able to name precisely what it grants,
because the classes differ by orders of magnitude in privilege.

| node | who provides it | what it enables | privilege / risk |
|---|---|---|---|
| `/dev/dri/renderD128`, `renderD129`, … | Mesa drivers (Intel, AMD, NVIDIA's `nvidia-drm`, virtio-gpu) | OpenGL/Vulkan **render-only** contexts, compute (OpenCL/Level-Zero/VA-API encode), no modeset | **The one we want.** A render node needs no DRM master, cannot change the display mode, and is what `render`-group access is for |
| `/dev/dri/card0` | the same drivers | everything a render node does **plus** DRM master: modeset, page-flip, take over a seat | **Refused.** On a bare-metal host this is the operator's display; nothing a session does may need it |
| `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm` | NVIDIA proprietary | GL/Vulkan/CUDA on the proprietary stack | Broader: `nvidiactl` is an ioctl multiplexer with operations that are not render-scoped, and there is no render node on this stack. Allowed only as a class, documented as the weaker boundary |
| `/dev/kfd` | AMD ROCm | compute queues for HIP/ROCm | Compute only; pairs with a render node |
| `/dev/dri/by-path/*` | udev | symlinks to the above | Bound as-is when the target is bound (they are what a library scans first) |

**Measured on this host (2026-09-19):** there is **no `/dev/dri` and no `/dev/nvidia*`** at all — the
container this repository is developed in has an NVIDIA device on the PCI bus (`01:00.0`) and
`nvidia-smi` installed, but no device nodes passed in. So the acceptance runs for this feature need a
host (or a container) that actually exposes the GPU; everything below is written so that the switch
*works* on a host without one (it binds what exists, and reports what it bound).

---

## 2. The switch

### 2.1 The field

`harness-database`, exactly parallel to the desktop flag:

```rust
// harness-database/src/lib.rs — beside `desktop` and `desktop_geometry` on `Workspace`.
/// Whether this workspace's sessions may use the host's GPU devices.
///
/// Absent (a file written before the field existed) means **off**: unlike `desktop`, nothing is
/// lost on upgrade — the sandbox never had a GPU node to take away.
#[serde(default)]
pub gpu: bool,
```

- `create_workspace` writes `gpu: false`.
- `Database::configure_workspace(id, name, desktop, desktop_geometry, gpu)` gains the parameter (one
  write, one place — the settings dialog sends only what the operator changed).
- `SessionHub::configure_workspace(…)` validates nothing about the value (it is a bool) but, **when it
  turns off, stops nothing**: no process holds a device node open beyond its own life, and a running
  command keeps what it was started with (contrast the desktop switch, which must stop screens because
  a screen outlives commands). A command started before the switch went off keeps the GPU until it
  exits; the next command does not get it. That is stated in the UI hint.

### 2.2 The API

`PATCH /api/workspaces/{id}` already carries `name`, `action`, `desktop` and `geometry`
(`NameRequest`), so it gains `gpu: Option<bool>`, the reply grows `"gpu": bool`, and
`configure_workspace` passes it through. No new route.

### 2.3 The front end

`frontend/src/WorkspaceSettingsModal.jsx` gains a second checkbox beside **Desktop**:

```
[✓] Desktop
    With the desktop off, no session of this workspace starts a screen…
[ ] GPU
    With the GPU on, this workspace's commands can use the host's graphics devices
    (CUDA/ROCm/OpenCL/Vulkan compute). It does not make the session's screen render
    with the GPU: applications on the screen stay software-rendered.
```

- `client.js#configureWorkspace(id, { name, desktop, geometry, gpu })` puts `gpu` on the wire only
  when it changed, exactly like `geometry`.
- The hint is part of the contract: the two switches are independent (a GPU workspace may have its
  desktop off and vice versa), and the screenshot-able wording is what stops an operator expecting
  hardware GL on the screen.

---

## 3. Enforcement points

The desktop switch taught the shape: one place per layer, and a test per place. For GPU:

1. **`harness-database`** — the field, its absent-means-off serde default, and that a rename or a
   desktop change leaves it alone.
2. **`harness-bash-tools::sandbox_profile`** — both command modalities (`bash`, `bash_persistent`)
   build a `SandboxProfile` per call; it gains `gpu: bool`, resolved from the session's workspace
   (`resolve_workspace_gpu(session_id)`, the same resolver seam the display uses). The value is
   captured when the command starts, which is also what makes "changing the switch does not touch a
   running command" true by construction.
3. **`harness-sandbox-exec`** (the wrapper, `harness-bash-tools/src/bin/`) — the only place that
   decides what exists inside the sandbox's `/dev`:
   - `--gpu` joins the flags (`--isolate`, `--unshare-net`, `--tmp`, `--shm`, `--guard-display`);
   - `DEVICE_NODES` (today: `null`, `zero`, `full`, `random`, `urandom`, `tty`) gains the GPU classes,
     **only when `--gpu` is set**: the render nodes are enumerated at exec time (`/dev/dri/renderD*`
     — never `card*`), plus `/dev/nvidiactl`, `/dev/nvidia[0-9]*`, `/dev/nvidia-uvm`, `/dev/kfd` when
     they exist;
   - each node is opened **before** `/dev` is covered by the tmpfs and bind-mounted into the fresh
     tree, exactly as the six nodes are today (`mount_tree`, `harness-sandbox-exec.rs` ~491–500),
     because an unprivileged user namespace cannot `mknod`;
   - the group/ownership of the node is the host's: the command runs as the harness's user, mapped to
     root *inside* the user namespace, and the bind is a plain file bind — so whether the command can
     `open()` it is decided by the host's `render`/`video` group membership of the harness's user.
     That is deliberate: the harness does not chown or re-permission anything, and a host that does
     not grant its user the GPU does not grant the session it either.
4. **The screen's capability surface** — unchanged in stage A. Our `FramebufferBackend` keeps
   `Dri3Caps::unsupported()`, so `DRI3` stays out of the advertised extensions and a client's libGL
   picks the software (`drisw`) path it picks today. Nothing about a GPU workspace changes what the
   screen advertises. (Stage B is exactly this point, §6.)
5. **The model's tool list** — unchanged: there are no GPU tools, and the switch gates a *resource*,
   not a capability the model can call. `SCREEN_TOOL_NAMES` filtering stays keyed on `desktop`.
6. **The status surfaces** — `GET /api/desktop` is about the screen and stays so. The workspace list
   already returns the workspace's booleans; the settings dialog and the sessions panel read them. A
   session-scoped *GPU status* (what was actually bound for this session, and why not) is worth having
   — see §8.

---

## 4. The command path in detail

Today, for every command (`bash -c`, the persistent PTY shell, and background jobs alike — all three
go through `wrap_command_with`):

```
harness-sandbox-exec --workspace <ws> --read … --list … --isolate --guard-display
                     [--tmp <rt>/tmp] [--shm <rt>/dev/shm] -- bash -c <command>
        │
        ├─ unshare(CLONE_NEWUSER) + map the calling user to **itself** inside (identity)
        ├─ unshare(CLONE_NEWNS|CLONE_NEWPID)  (+ CLONE_NEWNET when asked)
        ├─ PID 1: mount tmpfs on /dev (mode 0755, size 1m)  ← the host's /dev disappears here
        │           bind /dev/{null,zero,full,random,urandom,tty} from fds opened before it
        │           bind <rt>/tmp → /tmp, <rt>/dev/shm → /dev/shm when the session has a screen
        ├─ Landlock: read everywhere outside the workspace except blocked paths, write only the workspace
        └─ execvp(the command)
```

With `--gpu` the middle step also binds the GPU nodes, so the sandbox's `/dev` looks like:

```
/dev/null /dev/zero /dev/full /dev/random /dev/urandom /dev/tty
/dev/dri/renderD128            (a real render node; no card*)
/dev/dri/by-path/…             (symlinks, when they resolve to a bound node)
/dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm     (NVIDIA hosts)
/dev/kfd                       (ROCm hosts)
```

**Landlock is not the GPU gate, and must not be mistaken for one.** Landlock rules are allow-only and
path-based: the harness's policy already grants *read* across the filesystem, so `/dev/dri/renderD128`
would be openable if it existed. It is the **private `/dev`** that makes the device absent, and the
bind list that makes it present — which is why the switch lives in the wrapper and not in the path
policy. (Landlock also does not mediate `ioctl`, so it could never be the gate for a device node.)

Notes that fall out of this design:

- **No `/dev/dri` on the host** ⇒ the bind list is empty and the command simply has no GPU. The switch
  is not an error; `nvidia-smi`/`clinfo` fail the way they do on any host without one. §8 turns that
  into something the operator can see.
- **The operator's own seat is untouched**: no card node, no DRM master, no input devices, no display
  variable. The display guard (`--guard-display`) keeps doing its own job.
- **Two sessions in the same GPU workspace** each get their own bind of the same nodes; the kernel
  arbitrates the device as it does between any two processes. The harness adds no scheduler and no
  cap.
- **A background job keeps the device for its lifetime** — as it should: a training run outlives
  the turn that started it (see `docs/running.md` on background jobs).
- **A session that has no screen** still gets the GPU if its workspace is on: the runtime `/tmp` bind
  is orthogonal to the device bind.

---

## 5. What a GPU-enabled session can do today (stage A)

| workload | stage A | why |
|---|---|---|
| `nvidia-smi`, `rocm-smi`, `clinfo`, `vulkaninfo` | **yes** | they open the device nodes the switch binds |
| CUDA / ROCm / OpenCL / Level-Zero / Vulkan **compute**, headless rendering to a file | **yes** | device nodes + (for Vulkan) a software WSI; no X involvement |
| a GUI app on the session's screen that asks for hardware GL/GLX/EGL | **no — software (llvmpipe)** | our X server does not advertise DRI3 and implements no fd-passing: the client's Mesa falls back to `drisw` (software), exactly as it does in a GPU-less session today |
| video decode/encode (VA-API) with the node bound | **yes for compute, no for display** | VA-API opens the render node directly; presenting the decoded frames on our screen is stage B again |
| an application that wants `/dev/dri/card0` (e.g. a full KMS client) | **no, by design** | card nodes are never bound |

The last row of the "no" entries is the one an operator will actually notice, so the modal's hint
(§2.3), the docs and the session's GPU status (§8) all say it in the same words.

---

## 6. Stage B — hardware GL on the session's screen

Not part of the switch, and not implemented by it. Recorded here so the decision is deliberate and the
work is sized.

Our screen's GL is `drisw`: the client's Mesa renders with llvmpipe and **presents a core-protocol
`PutImage`** of its buffer into its window — `harness-display/tests/xserver_gl.rs` says so in its own
header, and it is why a GL client works today with no `/dev/dri`, no DRI3 and no Present. Hardware GL
is a different transport, end to end:

1. **The extension** — `nested::EXTENSIONS` gates `DRI3` on `ExtensionAvailability::Dri3`, which reads
   the backend's `dri3_capabilities()`; the trait's default is `Dri3Caps::unsupported()` and our
   `FramebufferBackend` does not override it. Stage B starts by implementing that: fd passing
   (`DRI3Open` sends the client a render-node fd), `dri3_import_*` for dma-bufs, and the modifier
   negotiation the trait already models.
2. **Present** — buffer swaps from an imported dma-buf, with the completion/pacing the backend's
   `PresentClockSource` already synthesizes. A client that presents a GPU buffer must see it in the
   frame (and in `screen_capture`), with damage tracked as for any other content.
3. **The frame path** — an imported dma-buf has to reach the persistent framebuffer (`Vec<u32>` in the
   harness, §7.7): a copy on present (simplest, GPU→CPU per frame) or a GPU-side composite into our
   buffer (much larger). The spec's §4.6 assumed SHM-flavoured DRI3 for this reason.
4. **The sandbox side** — stage A already did this part: the client needs the render node, and the
   server (us) needs the same node plus `drmAuthMagic`/fd-passing support.
5. **Honesty until then** — `DRI3` stays unadvertised, `glxinfo` reports `llvmpipe`, and the docs say
   the screen is software-rendered **even in a GPU workspace**. Nothing advertises a cap we do not have.

A cheaper intermediate exists and should be evaluated before stage B: let Mesa use the hardware driver
for **offscreen** rendering while keeping the `PutImage` presentation (`LIBGL_ALWAYS_SOFTWARE` off but
`drisw` presentation). It removes the GPU→CPU copy from the *client's* perspective only for compute,
not for window swaps; for GLX-on-a-window it is not a supported Mesa path, so it is an experiment, not
a plan.

---

## 7. Security

Giving a sandboxed process a device node is a real widening of its reach, and the default-off switch is
the whole mitigation. What an operator is trusting when they turn it on:

| threat | mitigation |
|---|---|
| the session's app attacks the kernel driver (the main risk: a large, hard-to-fuzz surface) | opt-in per workspace; **render nodes only** (smaller ioctl surface than card nodes); no `card*`, no DRM master, no KMS |
| the session takes over the operator's display | structurally impossible: card nodes are never bound, and a render node cannot modeset |
| the session reads another process's GPU memory | the kernel isolates clients per DRM file description; known GPU side channels (cache/timing) remain, and are one of the reasons the default is off |
| a GPU workload starves the operator's desktop or another session | nothing in the harness schedules the device; the kernel does, as it does for the operator's own processes. Documented, not solved |
| the node's permissions leak a more privileged node | nodes are bound with the host's ownership/mode and the command runs as the harness's user — `render`/`video` group membership decides, and the harness never chowns |
| the switch is bypassed by another route (`/proc`, `/sys`, a driver's sysfs node) | `/dev` is the only device tree the command sees; `/proc` is a fresh instance; `/sys` is not bound; Landlock's read-everywhere grant is what makes this worth stating explicitly — a future `allow_read` block of `/sys/class/drm` is cheap insurance and a test |
| a GPU-enabled workspace is created by accident | it is off in every new workspace and off in every old file; the dialog is the only writer, and `git`-tracked intent is not involved |

Deployment-level knobs, because a paranoid host may want fewer classes than a workspace can ask for:

- `--gpu-classes <render|nvidia|kfd|none>` (env `RDH_GPU_CLASSES`, config file `gpu_classes`): the
  **ceiling** a workspace switch can reach; `none` disables the feature deployment-wide (the switch
  stays in the UI and reads "not available on this host" like the desktop's missing backend does).
  Default: `render,nvidia,kfd` — everything §1 lists as grantable.
- The allowlist applies in the wrapper (which is the only component that binds anything), so a
  compromised front end cannot widen it.

---

## 8. Failure and honesty

- **A GPU workspace on a host with no GPU**: the switch saves, commands run, the bind list is empty.
  Nothing pretends. `nvidia-smi: command not found` / `clinfo: no platforms` is the app's own message,
  and the harness's own status (§8.1) says "no GPU device was found on this host".
- **A GPU workspace whose device exists but is not openable** (the harness's user is not in `render`):
  the bind succeeds (the wrapper opens as the *harness* user — if that fails, the node is not bound at
  all), the command's `open()` fails with `EACCES`, and the status says which node was bound but
  unreadable. This is the case an operator will hit in practice, so the sentence must name the group.
- **`--auth`-style footguns are not introduced**: there is no "GPU tools" surface that could leak, and
  no change to what the model is offered (spec §3.5).

### 8.1 A session-scoped GPU status

The desktop switch's status is per session (`GET /api/desktop?session_id=…`); the GPU's equivalent is
what the *session's commands* got, which is only known after a command ran. Proposal:

```
GET /api/gpu?session_id=<id>
{
  "workspace": true,             // the switch
  "available": true,             // devices exist on this host AND the deployment allows a class
  "devices": ["/dev/dri/renderD128", "/dev/nvidiactl", "/dev/nvidia0"],
  "bound": ["/dev/dri/renderD128"],   // what the last command actually saw (empty before one ran)
  "reason": null                 // "no GPU device on this host", "the harness's user is not in the 'render' group", …
}
```

`bound` comes from the wrapper: it already logs what it mounts, so it is a matter of reporting the
list back to the harness (a line on stderr before `exec`, parsed by the bash tool, or a
`--report <fd>`). Worth doing in the same stage as the switch, because it is the difference between
"GPU access is a checkbox" and "GPU access is a checkbox I can verify".

---

## 9. Verification

**Unit / crate level**

| what | where |
|---|---|
| the field's absent-means-*off* default, rename keeps it, the API sets it | `harness-database` `a_new_workspace_has_no_gpu_and_a_file_without_the_key_reads_as_off` (next to the desktop/resolution test) |
| the API's `PATCH` and reply | `harness-httpd` `the_workspace_api_configures_the_gpu_switch` |
| the profile carries `gpu` only when the workspace says so | `harness-sandbox` `sandbox.rs` — `the_profile_decides_whether_the_wrapper_isolates` grows a `--gpu` case |
| **the wrapper binds the nodes, and only with `--gpu`** | `harness-bash-tools/tests/sandbox_exec.rs`, beside `isolation_creates_a_minimal_dev_and_a_private_shm`: `a_gpu_command_sees_a_render_node` (a host GPU or a fake node made with a `tmpfs`/bind fixture) and `a_workspace_without_gpu_has_no_dev_dri` (the negative test — this one is the whole feature) |
| no `card*` ever | a test asserting the bind list built for `--gpu` contains no `card` entry |
| the dialog | `frontend/tests/WorkspaceSettingsModal.test.jsx` (the checkbox renders, the hint says the screen stays software, `gpu` is sent only when changed) |
| the class ceiling | `--gpu-classes none` ⇒ the wrapper binds nothing even with `--gpu` |

**Live**

- `temp/gpu-live.sh`: a workspace with the switch on and one with it off, in the same database;
  `bash -c 'ls -l /dev/dri; nvidia-smi -L'` in each (the off one shows nothing), and — on a GPU host —
  `nvidia-smi`/`clinfo`/a Vulkan compute sample running for real, plus the harness's own status
  agreeing with the wrapper's log.
- A negative probe that matters more than the positive one: the **off** workspace's session cannot see
  the device even while a GPU session in the same harness is using it.
- `glxinfo` in both workspaces: both report the software renderer, which is how the docs' claim about
  the screen is checked rather than asserted.

---

## 10. Stages

| stage | what | exit criteria |
|---|---|---|
| **A1** | the field, the API, the dialog, the profile flag, the wrapper's bind list | the negative test (no `/dev/dri` without the switch) and the positive one (a render node visible with it) are green on a GPU host; the switch round-trips through the modal |
| **A2** | the class ceiling, the session GPU status (§8.1), the docs | `--gpu-classes none` binds nothing; the status reports `bound`/`reason` for a real session; `docs/running.md` has the operator's section (including the group-membership case) |
| **B** | DRI3 fd passing + Present + dma-buf import into our framebuffer, and the capability snapshot to match | `glxinfo` on a session's screen reports the **hardware** renderer, a hardware GL/EGL client presents into the frame (`xserver_gl.rs` gains a hardware twin), `screen_capture` shows it, and a GPU-less host is unaffected (DRI3 still unadvertised) |

A1+A2 is the request; B is its own project and is explicitly not promised by the switch.

---

## 11. Open questions

1. **NVIDIA without a render node.** The proprietary stack's boundary is weaker (§1). Do we grant it by
   default, or require `--gpu-classes nvidia` to be set explicitly? *Current lean: grant it, and say
   what it is.*
2. **`/dev/dri/by-path` symlinks**: bind the directory (simplest, and what libraries scan) or only the
   nodes it points at? *Lean: bind the directory when at least one target is bound.*
3. **`/sys` hardening.** A read-block on `/sys/class/drm` and `/sys/module/nvidia` is cheap; it also
   breaks some tools' device enumeration. Measured decision needed, not a guess.
4. **Per-session vs per-command binding.** Today's design binds at each command's start (the wrapper
   runs per command). A long-lived session could instead get a device-holding supervisor; nothing needs
   it yet, and per-command is what makes the switch's semantics easy to state.
5. **GPU memory limits.** Nothing in this design bounds a session's GPU allocation; cgroup v2 device
   controls bound *access*, not memory. If an operator needs "this workspace may use at most N MiB",
   that is a different feature (driver-level limits), and it should be its own spec.
6. **Multi-GPU selection.** A workspace that should see only `renderD129` would need a per-workspace
   device list rather than a boolean. Deferred until someone asks (`gpu_devices: [renderD129]` is the
   obvious shape).

---

## 12. What we measured on this host (for the record)

- `/dev/dri` **does not exist**; `/dev/nvidia*` **does not exist**; `nvidia-smi` is installed and
  `lspci` shows an NVIDIA VGA device at `01:00.0`. The development container has no GPU nodes, so the
  live acceptance runs of A1 need a different host.
- The sandbox wrapper mounts a **tmpfs on `/dev`** (`harness-sandbox-exec.rs`, `mount_tree`) and
  bind-mounts a fixed six-node list opened before the tmpfs covers the tree; the module header
  currently says, in so many words, "`/dev` is private and minimal (no host block devices, **no GPU
  nodes**)" — that sentence is the one this feature changes.
- The session's screen is **software GL, presented with `PutImage`**: `xserver_gl.rs`'s header states
  "No DRI3, no `Present`, no `/dev/dri`, no GPU", the vendored core's `dri3.rs` is an empty stub, and
  our `FramebufferBackend` leaves `Dri3Caps` at its `unsupported()` default (so `DRI3` is not in the
  advertised extensions).
