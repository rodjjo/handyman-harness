# Feature spec — `harness-display`: an in-process X server and its own VNC server

**Status:** research / proposal, **direction decided**. Nothing here is implemented.

> **Implemented, and then simplified (2026-09-19).** S0–S6 landed: the screen is the vendored
> `yserver` core forked into the harness with our framebuffer backend, served to the browser by our
> own RFB server on `/ws/vnc`. The `Xvfb` + `x11vnc` fallback this document keeps as a rollback was
> **removed on the operator's instruction** — there is one backend, and a screen that cannot start
> fails with its reason. So the "fallback" rows below are history: `HARNESS_DISPLAY_BACKEND`,
> `HARNESS_DESKTOP_BIN_DIR`, `HARNESS_DESKTOP_LOG_DIR`, `DesktopManager`, the short-symlink dance,
> the websockify bridge and the three-binary probe are all gone from the tree, and a workspace may
> now choose its own screen resolution (`Workspace.desktop_geometry`; see `docs/running.md`).
**Decision:** the screen is produced by **our own X server, forked from
[`yserver`](https://github.com/joske/yserver) and vendored into this repository so we can optimize it
as we go** (half **A**), and shipped to the browser by **our own RFB/noVNC server speaking directly
on the harness's WebSocket** (half **B**). `Xvfb` and `x11vnc` become optional (a per-application
fallback and a test oracle), not dependencies.
**Platform:** Linux only (Ubuntu 22.04 / 24.04), matching `specs/new-feature-fs-redirection.md`.
**Owner surface:** new workspace member `internal_libs/harness-display`, a vendored
`third_party/yserver/`, and small changes in `harness-httpd` (`desktop.rs`, `/ws/vnc`),
`harness-core`, and four user-visible strings in the front end.
**Related:** `specs/new-feature-fs-redirection.md` (session `/tmp`, the process sandbox, and the
lifetime rule — unchanged by this document), `docs/architecture.md` ▸ *The operator desktop view*.
**Answer to "how difficult":** §0.3 — the RFB half is 1–2 weeks; the X-server half is a ~6-month
project (**≈8–9 months including software GL**, §4.6) with a large maintenance tail, which is why the
old path stays as a fallback until parity is proven on the acceptance suite.
**Two invariants shape everything below:** the framebuffer is **long-lived, main-application state**
(one per session, created with the screen and never per command — §7.7), and **no GL implementation
lives on our side** (the client's software Mesa draws; we transport and present it — §4.6).

---

## 0. The decision

### 0.1 What we are building

```text
app ──(X11 + GLX/EGL)──► harness-display              (the main application; one thread per session)
                          ├─ X server core + FramebufferBackend   (pixman → Vec<u32>, one persistent frame)
                          ├─ DRI3 (SHM) + Present                 ← software GL clients present into it here
                          └─ RFB server ──► /ws/vnc?session_id=… ──► noVNC
   no Xvfb, no x11vnc, no VNC socket; the frame lives as long as the session's screen
```

Two halves, deliberately separable, so each can be built, tested and shipped on its own:

- **A — the display.** An X11 server whose backend draws into a framebuffer **we own**. Built by
  forking [`yserver`](https://github.com/joske/yserver) (MIT): we take its protocol core and write
  the third backend implementation, replacing its Vulkan/DRM renderer with `pixman` over our own
  `Vec<u32>`.
- **B — the transport.** An RFB (VNC) **server** in Rust, serving noVNC directly on the WebSocket
  the harness already upgrades. No `x11vnc`, no unix socket, no websocket bridge.

### 0.2 Why `yserver`, and not "write it ourselves" or "use Wayland"

| | Fork `yserver` (chosen) | Write from scratch | Wayland compositor |
|---|---|---|---|
| X11 compatibility | the whole point: it already runs GTK, Qt, SDL, Electron, desktops (§4.1) | years to reach | needs `Xwayland` anyway |
| What we write | **one `Backend` impl** (224 methods, §4.3) + B | protocol core *and* backend | a compositor's policy + B |
| What we own afterwards | ~4–5 MB of vendored Rust + our patches | everything | smithay + our shell |
| Agent tooling (`xdotool`, `xwininfo`, `import`, XTEST) | works (yserver implements XTEST) | we implement it | stops working (`grim`/`wtype`) |
| "Optimize as we go" | exactly what vendoring gives us | trivially | partially (upstream moves) |

The requirement — *base it on yserver's source so we can optimize the code as we go* — is what makes
this the right shape: a decade-scale protocol implementation as the starting point, and the part we
own from day one is the part that determines our performance and behaviour (the drawing backend, the
damage model, the RFB path).

### 0.3 Honest difficulty

| Stage | Scope | Estimate (one developer, this repo's standards) |
|---|---|---|
| S0 | B alone: RFB server + a synthetic framebuffer, proven in the real front end | **1–2 weeks** |
| S1 | Vendor `yserver`; core boots with our backend; `xdpyinfo`, `xclock`, `xterm` on our `:0`; **the frame survives command → command** | **3–6 weeks** |
| S2 | GTK-class clients: RENDER, glyphs, COPY_AREA, SHAPE, COMPOSITE/DAMAGE bookkeeping — `gnome-calculator` in the viewer | **2–4 months** |
| S3 | Input (RFB + XTEST), clipboard, cursor, resize, MIT-SHM, performance pass | **1–2 months** |
| S4 | **GL transport**: DRI3 (SHM flavour) + Present + xshmfence — an EGL/GLES client renders and presents | **3–6 weeks** |
| S5 | **GLX**: configs, contexts, swap bookkeeping, and the GLX-on-DRI3 (or DRI2) path | **2–4 weeks** |
| S6 | `harness` becomes the default; `Xvfb` demoted to a per-app fallback; docs and prompts updated | **2–4 weeks** |

**≈6 months** to replace `Xvfb` for the common case and **≈8–9 months including software GL**, with
the old path available throughout. These are judgement, anchored on the vendored core's size (§4.2),
the 224-method backend trait (§4.3), the 4.16 MB Vulkan render engine we replace (§4.4) and the GL
measurements in §4.6.

### 0.4 What this buys, per stage

- **After S0:** the browser path is ours end to end (no `x11vnc`, no VNC socket) — but it shows a
  synthetic buffer, so it is a development milestone, not a shipped one.
- **After S2:** `Xvfb` is no longer required for the applications that matter (GTK/Qt/xterm-class),
  and the external-display-process complexity in `desktop.rs` is gone.
- **After S5:** software GL/GLES applications render on our server too — the last thing that kept
  `Xvfb` necessary for an ordinary desktop.
- **After S6:** `x11vnc` and `libvncserver` are gone from the docs; `Xvfb` survives only as an
  explicitly-opted fallback for hardware-GL and legacy clients.

---

## 1. What the two dependencies are, and what they cost us

```text
app ──(X11: /tmp/.X11-unix/X0)──► Xvfb ──(framebuffer)──► x11vnc ──(AF_UNIX /tmp/vnc.sock)──┐
                                                                                             │
                                  harness: /ws/vnc ──(byte-for-byte bridge)───────────────────┘ ──► noVNC
```

- **`Xvfb`** is the full X.Org server core (on this host it links `libpixman`, `libXfont2`, `libGL`,
  `libXau`, `libXdmcp`, `libsystemd`, `libgcrypt`, `libunwind`, `libselinux`) built with the `vfb`
  DDX: X11, RENDER, XKB, XInput2, MIT-SHM, GLX, XTEST, core fonts. We get that behaviour for the
  price of one process — and that is exactly what the fork is for: keep the behaviour, own the code.
- **`x11vnc`** is an X **client** (`libX11`, `libXtst`, `libXfixes`, `libXdamage`, `libXrandr`,
  `libXinerama`) that reads the root window and republishes it as RFB through `libvncserver`,
  injecting the viewer's input back with XTEST.

Everything awkward in today's desktop code follows from those two processes and the socket between
them. What the new design deletes:

| Workaround in today's code | Because |
|---|---|
| The short-symlink dance (`/tmp/harness-vnc-<uid>/…`), the `socket` vs `vnc_socket` split, the 0600/0700 verification | An `AF_UNIX` path is capped near 107 bytes and the pair's runtime dir lives under the database |
| `-noshm` on `x11vnc` | MIT-SHM does not cross mount namespaces; this host's SysV segments are exhausted |
| `xauth` as a third required binary; the cookie inside the session's `/tmp` | `xauth` locks the file's *directory*; the X authority file must be writable by the sandboxed `xauth` |
| The availability gate on three binaries; the tab disabled with a reason | The feature depends on packages the operator may not have |
| `SpawnRequest` + the process-lifetime spawner thread, pidfd/`PR_SET_PDEATHSIG` reasoning, the X-socket-then-`x11vnc` ordering, the failure path that reads a log tail, the deadlock in `fail()` | Two external processes that must not outlive the harness and cannot start in parallel |
| `HARNESS_DESKTOP_BIN_DIR` / `LOG_DIR` / `GEOMETRY`, per-session log files, `log_tail` | Finding and diagnosing two external binaries |
| The websockify bridge (`bridge_vnc`) and its clipped close reason | RFB must reach the browser as WebSocket frames; `x11vnc` only speaks `AF_UNIX` |
| The per-session network namespace for the pair; the "host serves `:0`" warning | Two X servers both on `:0` collide on the *abstract* socket unless their net namespaces differ |
| ~~The front end's copy — `The desktop view needs Xvfb and x11vnc on this machine.`, `x11vnc serves it on …`, `x11vnc · <socket>`~~ | **Done:** the UI says "served by the harness itself", with the screen's size |

**Kept:** the per-session runtime directory (the session's `/tmp` + `/dev/shm`, with its own
lifetime), the `DISPLAY=:0` + `XAUTHORITY` injection into the agent's commands, the per-session
status and lazy start, the `/ws/vnc?session_id=…` route, and the lifetime rule of
`new-feature-fs-redirection.md` §6. The X *display* socket stays (that is how applications reach a
display); the **VNC** socket disappears.

---

## 2. Goals and non-goals

**Goals**

1. `harness-display` owns a framebuffer that all drawing lands in — a `Vec<u32>` plus a `pixman`
   image over it, not a file someone else writes (§4.3).
2. An X11 server in that library (vendored `yserver` core, our backend), listening on the session's
   pathname socket inside its runtime directory, so `DISPLAY=:0` keeps working for every application
   and for the agent's tooling.
3. The RFB/noVNC protocol implemented **inside** the library, served **directly on the harness's
   WebSocket**: no VNC socket, no `libvncserver`, no bridge.
4. **One thread per session**, started lazily, dying with the session (and with the harness).
5. No dependency on `Xvfb`, `x11vnc` or `xauth`. `Xvfb` stays as an explicit per-application
   fallback and as the differential test oracle (§3.2).
6. The front end keeps working: same route, same noVNC usage; four binary-naming strings change.
7. **Software GL/GLES support** (§4.6): EGL/GLES *and* GLX applications render with the client's
   software Mesa and appear on the session's screen — with no GL implementation and no GPU on our
   side; hardware GL is refused with a reason, not faked.
8. **One persistent framebuffer per session, in the main application** (§7.7): created with the
   screen, shared by every command and every viewer, and never allocated per bash call.
9. **The agent drives the screen through tool calls, not external binaries** (§15): capture, pointer,
   buttons, wheel, keys, text, window lookup and clipboard, all implemented against our own state.

**Non-goals**

- **Hardware GPU acceleration** (`/dev/dri`, dma-buf rendering, video decode) and the GPU-backed
  parts of DRI3/Present/GLX remain out of scope **here**: the sandbox has a private `/dev` (§7.2) and
  a CPU frame. Software GL/GLES **is** in scope (§4.6): the server advertises exactly the transport it
  implements and no GPU capability it does not have. (Giving a *workspace* its GPU's device nodes for
  compute — a per-workspace switch, off by default — is specified separately in
  [`works-gpu-access-specs.md`](works-gpu-access-specs.md). Its stage B is precisely the
  DRI3/Present/dma-buf work this section keeps out of scope, and until it lands the switch does not
  change what the screen advertises.)
- A window manager or desktop environment. `Xvfb` has none either.
- XDMCP, TCP listeners, remote clients, seat/VT/logind/libinput, DRM/KMS. Not taken from `yserver`.
- Replacing `x11vnc`'s remote-access features (TLS, VNC passwords, repeaters, file transfer). We
  need exactly what noVNC drives.
- Audio, printing, colour management.

---

## 3. What we measured on this host

### 3.1 The framebuffer/damage and encoding economics

Probe: `temp/fbdir-probe/probe.py` (scratch, not committed); the images it produced are
`temp/fbdir-probe/*.png`.

Xvfb's `-fbdir` file (xwd format) gave exact numbers for everything downstream of the pixels:

| fact | value |
|---|---|
| pixel base in the xwd file | `header_size + ncolors × 12` = **3232** for 1280×800×24 (verified by geometry: a window at +60+40 first changes byte 166 636 = row 51, col 51) |
| format | 32 bpp, `LSBFirst`, TrueColor, masks `0x00ff0000/0x0000ff00/0x000000ff` (BGRA in memory) |
| live updates | yes: `gnome-calculator` appearing changed **627 590 bytes / 183 890 lit pixels = 18.0 %** of the screen |
| cursor in the mapping | **no** — moving the pointer changed 0 bytes |
| full-frame byte compare (numpy, 1.83 MiB) | **0.63 ms** (~1.4 ms at 1280×800) |
| RFB payload, `gnome-calculator` 1280×800 | Raw **3.91 MiB**; zlib-1 40.4 KiB in **6.8 ms**; zlib-6 17.1 KiB in 16.5 ms; PNG 18.9 KiB |

The last row is why B must offer a compressed encoding (ZRLE) and why it encodes *damaged tiles*
rather than full frames: a keystroke repaints a few KiB.

### 3.2 Why these measurements still matter after the decision

- **`-fbdir` is the oracle.** With our own server there is no file to read, but we can run the *same*
  application on `Xvfb` and on our `:0` and compare framebuffers pixel-for-pixel. Differential
  testing against the reference implementation is the strongest correctness tool available here, and
  it exists only because we measured how to read Xvfb's screen (§11).
- **The format is a live reference.** `LSBFirst` 32 bpp BGRA is what our own buffer will use, so the
  RFB encoder's pixel handling is already exercised against real pixels.
- **The cursor result is a requirement, not a curiosity.** Our server must ship the cursor as an RFB
  cursor pseudo-encoding (or composite it itself) — a design choice we can now make deliberately,
  because we know Xvfb's framebuffer does not contain it.
- **The old path is the fallback.** `Xvfb` + the RFB server (B) is a working configuration we can
  ship at any moment: S0 plus `-fbdir`. It is also what a GL application uses until S5, and what a
hardware-GL application uses permanently (§4.6).

---

## 4. The chosen architecture: vendored `yserver` + our backend + B

### 4.1 What `yserver` is (read from its source, 2026-09-18)

MIT-licensed, 572 stars, ~19.5 MB of repo, pushed the day this was written. Three crates:

| crate | what it holds | size |
|---|---|---|
| `yserver-protocol` | the X11 (and XDMCP) wire codec: own schema, generated parsers/serializers, no XCB XML | `src/x11/` |
| `yserver-core` | clients, resources, windows, properties, atoms, selections, input dispatch, RANDR, XFIXES, DAMAGE, COMPOSITE, XKB, XInput2, and the single-threaded core loop | `server.rs` 247 KiB, `resources.rs` 241 KiB, `core_loop/process_request.rs` **2.67 MB**, `pointer_fanout.rs` 268 KiB, `run.rs` 270 KiB, `randr.rs` 72 KiB, `damage_fanout.rs` 72 KiB, `nested.rs` 56 KiB, `key_fanout.rs` 51 KiB, `xdmcp.rs` 48 KiB, `auth.rs` 39 KiB … **≈4–5 MB** |
| `yserver` | the backends and binaries: `kms/` (382 KiB) and `kms/render/` (the Vulkan/DRM engine, **4.16 MB**) | not taken (§4.4) |

Facts that decide our integration:

- **The core is single-threaded by design** ("no `Arc<Mutex<ServerState>>`, no per-client pump
  threads", so the protocol invariants stay obvious). That is a *perfect* match for "one thread per
  session": one `ServerState` + one backend, owned by one thread.
- **Extensions implemented**: BIG-REQUESTS, COMPOSITE, DAMAGE, DPMS, DRI3, Generic Event, GLX
  (direct-rendering only), MIT-SCREEN-SAVER, **MIT-SHM**, PRESENT, RANDR, **RENDER**, SHAPE, SYNC,
  X-Resource, XC-MISC, XFIXES, XINERAMA, XInput2, **XKB**, **XTEST**.
- **`transport.rs`** already abstracts `UnixListener`/`UnixStream` (+ opt-in TCP) and offers
  `Transport::pair()` — listening on the session's pathname socket, and testing a client connection
  over a socketpair, are existing facilities.
- **`xauth.rs`** already decodes the Xau (`~/.Xauthority`) record format for both the client reader
  and the server-side MIT-cookie authorizer. We add the *writer* and drop the `xauth` binary.
- **Capabilities are first-class and compile-checked**: `BackendCapabilities::from_backend` snapshots
  what the backend can do and fails to compile when a new field is added. Declaring "no DRI3, no GLX,
  no Present, no scanout" is a supported configuration, not a hack.
- **`unix_fd.rs`** (12.9 KiB) suggests descriptor passing for SHM buffers — see §7.6.

### 4.2 What we take, and how we keep it

**Take:** `yserver-protocol` and `yserver-core`, vendored into `third_party/yserver/` as a git
subtree at a pinned commit, `exclude`d from our workspace and depended on by path. Every change we
make to it is an ordinary commit in our tree.

**Why vendor rather than depend:** the requirement is to *optimize the code as we go*. That means
editing the core (trimming paths we never enable, adapting the input model, adding backend hooks)
without waiting on upstream. A `git` dependency or a released crate would turn every optimization
into an upstream negotiation.

**Keeping it manageable (the maintenance tail is the real cost):**

1. **Trim on the way in** (decision 2): delete only XDMCP (+ `xdmcp_stub.rs`), the TCP listener, and
   `nested.rs`/`host_x11/` (the old nested-X drawing backend). **Keep the whole protocol surface** —
   DRI3, GLX, Present, COMPOSITE, DAMAGE, SHAPE, XFIXES, RANDR, XInput2, XKB, XTEST, MIT-SHM — because
   GL is in scope (§4.6) and our backend implements its own DRI3(SHM)/Present/GLX on top of that
   bookkeeping. **One file is taken from outside the core**: `crates/yserver/src/kms/xkb.rs`, the
   keymap compiler (pure keymap code, no GPU — decision 6). Document every change in
   `third_party/yserver/TRIM.md` so a rebase can re-apply it.
2. **Record our patches.** `third_party/yserver/PATCHES.md` lists every local change with its
   reason, and the rebase procedure (`git subtree pull` + re-apply + run the suite) is part of the
   definition of done for touching that tree.
3. **Upstream what is generic, after S2** (decision 3). An offscreen/pixman backend, and the trims
   that are not harness-specific, are plausible upstream contributions; sending them back permanently
   reduces the rebase cost. It is never a dependency and never a blocker — our tree is the source of
   truth, and a stale fork still builds. (yserver's design explicitly welcomes new backends.)
4. **Pin, and move deliberately** (decision 8). A **quarterly** rebase window, not continuous
   tracking, plus on-demand when a fix we want lands upstream. The pinned commit lives in
   `third_party/yserver/UPSTREAM`; the rebase checklist is subtree pull → re-apply
   `TRIM.md`/`PATCHES.md` → xts5 subset + rendercheck + our integration tests.

### 4.3 What we write: `FramebufferBackend`

The seam is `Backend` in `crates/yserver-core/src/backend/trait_def.rs`: **224 methods across 2760
lines** (111 KiB), with two implementations today — `HostX11Backend` (219 KiB; draws the protocol to
a *host X server*) and `RecordingBackend` (a test double, proving the trait can be implemented with
no display at all). Ours is the third:

```rust
/// One session's screen: an X server whose pixels are this struct's memory.
pub struct FramebufferBackend {
    pixels: Vec<u32>,                          // 1280x800x4 = 4.1 MiB, BGRA8888
    image: pixman::Image<'static, 'static>,    // from_slice_mut over `pixels`
    damage: DamageRegion,                      // rect merge, handed to the RFB server
    cursor: CursorState,                       // from XFIXES, shipped as an RFB cursor
    size: (u16, u16),
    clock: Instant,                            // Present/vblank pacing with no GPU
}
```

- **Drawing** is pixman over our slice: `fill_rectangles`/`fill_boxes`, `copy_area`,
  `put_image`/`get_image`, `render_composite`, `render_fill_rectangles`, `composite_glyphs`,
  `composite_trapezoids`/`composite_triangles`. `pixman::Image::from_slice_mut(format, w, h,
  &mut [u32], stride, clear)` is the constructor that makes `pixels` *ours* — no GPU, no dmabuf, no
  copy before the encoder.
- **Damage** is produced here (the core's DAMAGE/COMPOSITE bookkeeping drives it), so B gets native
  damage instead of diffing.
- **Capabilities are declared exactly as implemented.** At S1 this means `dpms_capable=false`,
  `supports_dmabuf_export=false`, and no DRI3/Present/scanout/GLX: those clients fail cleanly and are
  routed to the `Xvfb` fallback rather than being lied to. S4 turns on DRI3 (SHM) + Present, and S5
  turns on GLX, each by filling in the capability snapshot (§4.6) — never by advertising a surface
  that cannot swap.
- **Input** arrives from two sources that must converge: the RFB viewer (`KeyEvent`/`PointerEvent`)
  and `XTEST` requests from X clients (`xdotool`). In `HostX11Backend` input comes from the host X
  connection; with no host, we are the source. Prototype this first in S1, because
  `pointer_fanout`/`key_fanout`/`xi1_state_notify` encode a rich input model (crossings, grabs,
  XInput2 state) that must be fed correctly.
- **Present/vblank** has no CRTC: we synthesize a clock (the trait already has `PresentClockSource`),
  which also paces frame callbacks and `Present` completions for clients.

Estimated size: a first *drawing* backend that runs `xclock`/`xterm` is a few thousand lines, because
most of the 224 methods can start as honest "unsupported" and only the drawing, input and geometry
paths need real work; a GTK-capable backend (S2) is a multiple of that.

### 4.4 What we explicitly do not take

`crates/yserver/src/kms/` and `kms/render/` (**4.16 MB**: Vulkan + DRM + libinput + VT): the DRM
device, atomic modesetting, the Vulkan instance/device, per-drawable Vulkan images, the glyph atlas,
the scene compositor, page-flip retirement. Also `input_thread.rs` (62 KiB), `vt/`, `platform/`,
`present/`, `launch.rs` (55 KiB), `xdmcp`. **One exception** (decision 6): `kms/xkb.rs` — the keymap
compiler — is *taken*, because it is pure keymap code with no GPU in it, and it is where yserver
compiles keymaps with `xkbcommon` for the core to serve.

Two parts of that tree are *ideas* to re-implement on the CPU rather than code to take:
`render/region.rs` (33 KiB), `render/scanout_damage.rs` (27 KiB) and `render/scene_diff.rs`
(28 KiB) — damage-clipping is architecture, not Vulkan.

### 4.6 GL/GLX and EGL: in scope, presented into the session's frame

GL is part of the plan now, not a fallback-only concern. The implementation is **never on our side**:
every surviving path is *direct rendering*, where the client's Mesa draws (llvmpipe software) and the
server hands out configs, tracks contexts and moves buffers. Measured here (Xorg 1.21 `Xvfb`, Mesa
23.2.1, **no `/dev/dri`** in the sandbox; probes `temp/fbdir-probe/window_glx.py` and
`temp/fbdir-probe/window_gl.py`):

| experiment | result |
|---|---|
| `glXQueryVersion` / `glXChooseFBConfig` on Xvfb | GLX 1.4, **390 FBConfigs** |
| direct GLX context — pbuffer, then `glXCreateWindow` + `glXMakeCurrent` + `glXSwapBuffers` on a window | all succeed; renderer **`llvmpipe (LLVM 15.0.7, 256 bits)`**, GL 4.5; the cleared colour is in the framebuffer (read back as `(0,0,255,0)` — red in this BGRA buffer) |
| *indirect* GLX (`direct=0`) | **gone** — `BadValue` on `X_GLXCreateNewContext` |
| EGL/GLES2 where the server has **no GLX** (`-extension GLX`) | `eglInitialize`, 8 configs, context current, renderer llvmpipe |
| `eglSwapBuffers` on an X window | **fails** when the server has no **DRI3** (Xvfb has none — DRI3 needs a DRM device) |

That last row is the whole design driver: GLES rendering works without GLX, but **presentation needs a
buffer transport**, and the one that works without a GPU is DRI3 with a **shared-memory** buffer (the
fd clients pass is a memfd/shm, not a dma-buf). Three layers, in this order:

1. **DRI3 (SHM flavour) + Present + xshmfence** (S4, ≈3–6 weeks). `dri3_open` cannot hand out a DRM
   device — there is none — so we support the branch where the fd is shared memory: mmap it, blit it
   into our frame with pixman, mark damage. `present_pixmap` commits a frame, `present_notify_msc` /
   `present_select_input` and xshmfence serve vsync and idle notifications. yserver's own DRI3 is
   wired to its GPU renderer (the `kms/render` tree we are not taking), so this is ours to write.
2. **GLX bookkeeping** (S5, ≈2–4 weeks). A synthesized FBConfig/visual table, `GetVisualConfigs` /
   `GetFBConfigs`, create/destroy context (`GLX_ARB_create_context*`), make-current,
   `GetDrawableAttributes` / `ChangeDrawableAttributes`, `SwapBuffers` / `CopySubBuffer`, pbuffers,
   `GLX_EXT_texture_from_pixmap`, `GLX_MESA_query_renderer`, and the glvnd vendor handshake (Xvfb
   advertises 24 GLX extensions and no `GLX_EXT_libglx` — that list is the bar). Contexts are names;
   no GL command ever reaches us. DRI2 (`glxdriswrast` + swrast, Xorg's GPU-less path) is the
   alternative if a real client refuses DRI3 — see §13.
3. **Client environment.** The host needs Mesa's software driver (`libgl1-mesa-dri` →
   `swrast_dri.so`, present here) and the session sets `LIBGL_ALWAYS_SOFTWARE=1`, so clients never
   probe for a GPU the sandbox does not have. Nothing new to link on our side.

**How it attaches to our frame.** Every presented swap is composited into the **session's persistent
framebuffer** (§7.7) — the same frame every command draws into and every viewer reads — and marks
damage there, so GL output is served by B like any other drawing. A client's own GL buffer is
per-client and dies with the client (as today); the frame survives it. Hardware GL would need
`/dev/dri/renderD*` *inside the sandbox* plus dma-buf import into a CPU frame, so it stays out of
scope (§13, decision 11).

**Until each layer lands, advertise nothing.** A server that lists GLX and fails the swaps is worse
than one that omits it: GTK3/4 fall back to their software renderers when GL is absent, and GL-only
applications take the `Xvfb` fallback backend meanwhile (which has working GLX via DRI2 + swrast).

### 4.5 Risks and mitigations

| Risk | Mitigation |
|---|---|
| A 224-method trait with 2760 lines of contract | Start with the drawing/input subset; every unimplemented method is an honest capability negative. `RecordingBackend` shows "implement methods on demand" is the project's normal mode. |
| We now own ~4–5 MB of someone else's fast-moving code | Trim on entry, `PATCHES.md` + a rebase procedure, a monthly window, upstream the generic parts (§4.2). |
| The CPU renderer is too slow | `pixman` is what Xvfb uses server-side; measure against Xvfb on the same workload (§8) and clip every draw to the damage region. A workload that is still too slow gets the `Xvfb` backend. |
| GL/GLX is a 2–3-month sub-project of its own (§4.6) | Stage it (S4 transport, then S5 GLX) behind the `Xvfb` fallback; software GL only, and the server advertises nothing it cannot swap. |
| Our process now hosts a large parser that the sandboxed agent talks to | §7.2 — the security decision that must be taken explicitly. |
| Rebase conflicts make us stop updating | A stale fork still works (it is a self-contained X server); upstreaming is an optimization, not a dependency. |

---

### 4.7 The integration seam, measured (S1b's work list)

Read from the vendored tree now that it is in place (`third_party/yserver`), because the earlier
"224 methods" figure was every `fn` line in the 2760-line contract file, not the surface we must
implement:

| fact | value |
|---|---|
| `Backend` trait | **90 methods: 30 required, 60 with defaults** |
| The required 30 | identity, geometry, opcodes and queries — `window_id`, `root_visual_xid`, `argb_visual_xid`, `argb_colormap_xid`, `fb_dimensions`, `randr_providers`, `render_opcode`, `xkb_opcode`, `xkb_info`, `composite_opcode`, `render_format_for_ynest_id`, `ping`, `on_host_input`, `on_page_flip_ready`, `poll_fds`, `as_any`/`as_any_mut`, `map_subwindow`/`unmap_subwindow`/`unregister_host_window`, `xid_map`, `free_pixmap`, `close_font`, `clear_clip_rectangles`, `set_gc_fill_solid`, `render_query_version`, `query_pointer`, `get_modifier_mapping` |
| A non-GPU reference implementation | `crates/yserver-core/src/host_x11/trait_impl.rs` implements **101 methods with zero `unimplemented!()`** — it draws through X11 calls to a host server, so it is the template to translate into pixman. The Vulkan engine is *not* the reference (we do not take it). |
| The loop we drive | `core_loop::run::run_core(poll, rx, sender, state, backend: &mut dyn Backend, listeners, client_id_allocator, auth, reset_policy, xdmcp)` — **synchronous**, one `ServerState` + one backend, which is exactly "one thread per session": build the state, our backend, a `mio::Poll` and the session's pathname listener, then call it; a stop flag ends it. |
| Transport and tests | `transport::Transport::{Unix, Tcp}` plus `Transport::pair()` (a socketpair) and a `Listener` type the loop accepts. |
| XKB | the compiler is `taken-from-kms/xkb.rs` (the `xkbcommon` crate); the core's `core_loop/xkb_layout.rs` parses `_XKB_RULES_NAMES` and calls back into the backend, so ours implements the (re)compile. |

**The boot sequence is already written for us** — `yserver-core/src/nested.rs`'s launcher is 30
lines and transcribes directly, with our own listener and backend:

```rust
let listener = UnixListener::bind(<runtime>/tmp/.X11-unix/X0)?;   // pathname socket, no TCP
let mut backend = FramebufferBackend::new(width, height, frame_handle);
let _ = Backend::ping(&mut backend, None);
let topology = BackendTopology::from_backend(&mut backend);        // fb size, RANDR, capabilities
let mut state = topology.into_server_state();
install_backend_root_bindings(&mut state, &backend);               // root drawable ↔ our frame
let (poll, sender, rx) = core_loop::sender::channel()?;
run_core(poll, rx, sender, &mut state, &mut backend,
         vec![Listener::Unix(listener)], &ClientIdAllocator::new(),
         AuthState::new(None), ResetPolicy::NoReset, None)?;
```

**The scene is backend-owned — this is the shape of the backend.** `OriginContext` carries only
`{ client_id, nested_seq, opcode }`: **no geometry**. Window placement and stacking are the
backend's to track, through the trait's *defaulted* window hooks, which our backend overrides:
`create_subwindow`, `configure_subwindow`, `reparent_subwindow`, `change_subwindow_attributes`,
`register_subwindow`, `map_subwindow`/`unmap_subwindow` (the only two that are required),
`name_window_pixmap`, `paint_window_background_rect`, `set_window_scene_participation`,
`update_redirected_backing_geometry`, `on_window_became_top_level`. Drawing calls identify their
target only by `host_xid` and carry drawable-relative coordinates.

So our pixman backend mirrors the **architecture** of `kms/render/scene.rs` — a scene it composites
per damage — which §4.4 already called the part worth re-implementing on the CPU. The
implementation order that follows:

1. the 30 required methods (constants, the xid map the core already owns in `host_x11`, pointer
   queries, empty `poll_fds`),
2. the scene hooks above, keeping each window's geometry, stacking and buffer,
3. the drawing ops — `fill_rectangles`, `copy_area`, `put_image`, `create_pixmap`/`free_pixmap`
   first, then `render_fill_rectangles`/`render_composite`, then `get_image` and glyphs,
4. frame publication from damage: the backend marks it, the session thread publishes a snapshot,
   and B serves it.

Frame publication follows from damage: the backend marks it, the thread publishes a snapshot, and B
serves it.

**First milestone for S1b** is deliberately drawing-free: `xdpyinfo -display :0` connecting to our
server and describing it (setup, RANDR, the extension list, our geometry). That exercises the
handshake, the topology and the request path end to end; `xclock`/`xterm` rendering (drawing ops +
scene compositing) and the persistence test follow.

**S1b progress (2026-09-19).** The first milestone is met: `harness-display/src/xserver/` holds a
`FramebufferBackend` implementing all 94 methods the trait requires — real identity, geometry,
opcode, RANDR and pointer-query methods, honest "nothing drawn" stubs for the drawing ops — and
`XServer` drives the core's loop on one thread per session, on a pathname socket, stopped with
`Message::Shutdown` (the core's own exit path). Two tests prove it with real clients: `xdpyinfo`
reports 640x480, depth 24, the canonical masks and 19 extensions, and `xrandr` lists our
`harness-0` output and its mode; a second test stops and restarts on the same display.

What remains for S1b: the drawing ops (`fill_rectangle(s)`, `copy_area`, `put_image` first) and the
scene that composites them into the frame, frame publication from damage, the cookie writer
(`AuthState::new(Some(..))` instead of the current no-auth boot), wiring `XServer` into the
`harness` backend in place of the synthetic source, and the persistence test (draw in one sandboxed
command, see it in the next).

**S1b progress (2026-09-19, second milestone): the scene and the solid drawing ops are real.**
`xserver/frame.rs` adds `Screen` (the session's pixel buffer, `fill`/`copy`/`put_image` with
clipping and damage) and `Publisher` (a 33 ms thread that snapshots **only while a reader is
subscribed**, which is what keeps an unwatched screen at 0 % CPU). `backend.rs` keeps the scene —
create/configure/reparent/destroy/map/unmap and the window background — and implements
`fill_rectangle`, `poly_fill_rectangle`, `copy_area`, `put_image`, plus the `clear_area` and
`paint_window_background_rect` overrides that `xsetroot -solid` and every window background go
through. `XServer::source()` hands a viewer the published frames. Two tests drive real clients:
`xsetroot -solid '#ff0000'` must reach both `XServer::pixel` (the live screen) and a published
`Frame` with its damage; and the whole-screen clear is asserted at the far corner, not just one
pixel.

Measured on the way (all in `temp/`, with `examples/xserver_probe.rs` as the instrument):

| client | result |
| --- | --- |
| `xsetroot -solid` | 100 % of the screen painted, 1 damage rect, 1 published frame |
| `xeyes -geometry 300x300` | window created and mapped with its background: 29.3 % of the screen lit |
| `xclock` | **panicked the core loop** (below) |
| `xterm` | refused to start: "unable to locate a suitable font" |

Two findings worth recording:

1. **A backend contract violation can panic the vendored core.** `ListFonts` used to answer with an
   empty buffer; `handle_list_fonts` (`process_request.rs:27718`) indexes `reply[8]` without a
   length check, so the first client to ask for a font (`xclock`, `xterm`, `xlsfonts`) killed the
   core thread. The reply is a well-formed empty list now (`list_fonts_reply`, with unit tests), the
   `ListFontsWithInfo` case answers the terminating reply, and a real-client regression test
   (`a_client_that_lists_fonts_leaves_the_server_alive`) fails if it comes back. The core is also
   wrapped in `catch_unwind`: a future violation stops **that session's screen** and is logged,
   which is the §13.3 default exercised for real rather than on paper.
2. **Core fonts are a real gap, not a detail.** `xterm` will not start without a font catalogue, and
   `xclock` asks for fonts at startup. Our server currently reports an empty catalogue, which is
   honest but insufficient. Upstream's KMS backend answers this with **freetype-rs + fontconfig**
   (`crates/yserver/Cargo.toml`) plus a glyph atlas, and its `ListFonts`/`ListFontsWithInfo` return
   real XLFD names, resolving bare aliases like `fixed` through `XCreateFontSet`'s `XA_FONT`
   requirement. That is the lead S2 follows (see §10, S2).

**S1b progress (2026-09-19, third milestone): the `harness` backend *is* our X server.** The
synthetic source is gone from the harness path: `HARNESS_DISPLAY_BACKEND=harness` now creates one
`XServer` per session, in this process, on the session's runtime directory, and every command's
`DISPLAY=:0` lands on it through the sandbox mount of that directory as `/tmp`. What landed:

* **The cookie writer, with no `xauth` binary.** `xserver/auth.rs` generates a 128-bit
  MIT-MAGIC-COOKIE-1 cookie (`/dev/urandom`), writes the Xau records itself (a `FamilyLocal` record
  for this host plus a `FamilyWild` fallback, 0600) and hands the file to `AuthState`. A unit test
  decodes our file with the *core's own* `xauth::parse_records`; a real-client test proves the whole
  path: `xdpyinfo` with the session's `XAUTHORITY` is admitted, with `XAUTHORITY=/dev/null` it is
  refused with X.Org's own message, and the server survives the refusal. (This matters even on a
  pathname socket: the socket is a host path, so the cookie — not the namespace — is what keeps a
  client from attaching to a session's screen.)
* **The `bind(2)` 107-character problem, solved honestly.** A session's socket lives at
  `<runtime>/tmp/.X11-unix/X0`, and `<runtime>` is the *host* path of the sandbox's `/tmp`; under a
  home directory that is already ~114 characters, and the kernel measures the address string
  *before* resolving anything. `xserver::bindable` binds through a short symlink (in the temp
  directory, named after a hash of the real directory, refused if it points anywhere else), so the
  socket file stays exactly where the session looks for `:0` while the bindable path stays short.
  `a_long_socket_path_goes_through_a_short_symlink_to_the_same_file` starts a real server on a
  >100-character path; `a_host_side_socket_client_reaches_a_deeply_placed_screen` speaks the X
  setup request to it on the short path (libX11 can never be pointed at an arbitrary socket path:
  `DISPLAY` only ever names `/tmp/.X11-unix`).
* **The registry and the wiring.** `display_backend.rs`'s `SyntheticDisplays` became
  `HarnessDisplays`: one `XServer` per session, created with the session's runtime directory
  (0700 `tmp`/`shm`), stopped with it, reported by `desktop_status` as `harness-x11` with the real
  X socket path and geometry. `harness-core`'s command environment resolver now asks the
  *backend-aware* status, so a command gets `DISPLAY=:0` and `XAUTHORITY=/tmp/.Xauthority` on
  either backend.
* **The persistence test the S1 exit criteria asked for, with the real wrapper.**
  `a_sandboxed_command_draws_on_the_session_screen_and_the_next_one_still_sees_it` runs
  `harness-sandbox-exec` (bwrap + Landlock, `--isolate --tmp --shm`) twice: `xsetroot -solid
  '#3366cc'` draws in the first namespace, the pixel is read from the screen *after* that namespace
  is gone, a second fresh namespace's `xdpyinfo` still describes `:0`, and a command with
  `XAUTHORITY=/dev/null` is refused. That is §7.7 measured end to end rather than argued.
* `cargo test --workspace` covers all of it; the S0 RFB acceptance test now runs against a real X
  server's framebuffer instead of the synthetic pattern.

**S2 progress (2026-09-19, first milestone): a GTK application's interface is in the frame.**
Before this, a toolkit's drawing was lost: `gnome-calculator` connected and requested everything it
needs — 611 `PutImage`, 586 `GetImage`, 115 `CopyArea`, 52 `PolyFillRectangle`, 27 `CreatePixmap` —
and left the screen **black** (0 lit pixels), because cairo does not draw a widget onto the window. It
renders into a **pixmap**, `PutImage`s it and `CopyArea`s the result. `xsetroot`, which draws straight
onto the root, worked, and that contrast hid the gap. What landed:

* `xserver/canvas.rs`: an offscreen drawable — fill, overlap-safe copy, `PutImage` (depth 1/16/24/32,
  bitmap rows padded to 32 bits), `GetImage` (ZPixmap and XYPixmap), depth masking (a 1-bit drawable
  keeps bit 0), all clipped and *reporting the rectangle they wrote*.
* `Screen` is now a `Canvas` plus the damage log, so drawing into the screen and into a pixmap are
  the same code; `blit_from`/`read_into` connect them.
* `backend.rs` routes every drawing op by drawable: pixmaps get storage of their own, windows are
  drawn onto the screen at their absolute position, and **every op is clipped to its own drawable** so
  a window's oversized fill or copy cannot paint its parent. `create_pixmap`/`free_pixmap` are real,
  `copy_area` covers all four window/pixmap combinations, `CopyPlane` copies mask bits, and `GetImage`
  now returns a real reply (header + pixels) instead of `None`, which is what a client reading the
  screen back needs.

**Measured, same binary, same client:** `gnome-calculator` at 800×600 now paints **179 450 lit pixels
and 439 distinct colours** — the whole interface, keys, text and all (temp/probe/calc2.png). The
automated bar is `tests/xserver_gtk.rs::a_gtk_application_draws_into_our_frame` (≥5 % lit, >16
colours, a window-sized bounding box; it skips when the calculator is not installed), plus three
deterministic backend tests that pin the pixmap path itself, including the "no spill onto the parent"
rule.

Why it works without RENDER: our server advertises no RENDER extension, so cairo takes its X11
*software* path and blends glyphs itself before `PutImage`. The RENDER half of S2 is still ahead —
it is what a client with a GPU-flavoured cairo path (and every compositing toolkit) will ask for —
but the acceptance bar in §10's S2 row ("`gnome-calculator` renders in the viewer") is now met at the
pixel level, in-process.

**S2 progress (2026-09-19, second milestone): core fonts, and the viewer can drive the screen.**
Two gaps closed in one step, because they are the two halves of "a screen you can use":

* **The X font path is served.** `xserver/fonts.rs` reads `/usr/share/fonts/X11/{misc,75dpi}/fonts.dir`
  and `fonts.alias` — the same two files `Xvfb` reads — and loads the PCF bitmaps with freetype, so
  the names a core-font client asks for are the names this server can open: the `fixed`/`9x15`/… aliases
  from `fonts.alias`, the long XLFDs from `fonts.dir` (including the `cursor` font, which is listed
  under its bare name), and fontconfig's families on top for `sans`/`serif`/`monospace`. `OpenFont`
  returns real metrics (from the bitmap strike, not the outline), `ListFonts`/`ListFontsWithInfo`
  answer with those XLFDs and their properties, and `ImageText8/16`, `PolyText8/16` draw the glyphs
  monochrome, as the core protocol wants. **`xterm` starts and prints** — `HELLO WORLD` in the
  capture (`temp/probe/xterm5.png`); before this it exited with "unable to locate a suitable font",
  and the S1 exit criterion named `xterm` explicitly.
  Two bugs fell out of driving it: `GetModifierMapping` answered `(0, [0; 8])`, which panics the
  core's reply writer (`payload must be 8 * keycodes_per_modifier`) and killed the session's screen
  the first time a client asked — it answers the real US mapping now, with a regression test — and
  `GetKeyboardMapping` answered with an empty keymap, so every keycode a client received read as
  `NoSymbol`. Both are what a client needs before it can interpret an event at all.
* **Viewer input reaches the application.** `xserver/input.rs` is the session's input producer: it
  owns the pointer position, the button mask and the modifier state, and turns an RFB event into the
  core's `Message::HostInput` — the same shape a real device producer uses. Pointer motion, buttons
  (with X11's "state immediately before the event" rule), wheel notches as press+release pairs, and a
  keysym→keycode table for the US layout; the backend's `on_host_input` fans them out to the clients
  that selected for them (`pointer_fanout`/`key_fanout`, with the window under the pointer as the
  event target). The viewer path is wired end to end: the harness passes an `InputHandle` into
  `serve_rfb`, whose reader task decodes the wire and hands each event to the session's core.
  Verified with `xev`: a viewer's click arrives as `ButtonPress`/`ButtonRelease` on the client's
  window and a keystroke as `KeyPress`/`KeyRelease` with the right keysym
  (`tests/xserver_input.rs`).

Still open in this area: RENDER and the cursor (S2), and the screen tools of §15 (S3).

**S2/S3 progress (2026-09-19, third milestone): windows have backing stores, and the live screen is
interactive.** Two things the live test found, both fixed and both now tested:

* **A window keeps its pixels.** Drawing a window straight onto the screen (the "no compositor"
  shortcut) meant a *move* lost the content: dragging `gnome-calculator` in the live view left a hole
  where it had been and a blank window where it arrived. `Window` now owns a `Canvas`, every drawing
  op targets it, and a small compositor (`composite`/`paint_tree`/`present`) paints the scene —
  root background, then mapped windows and their children in mapping order — clipped to the rectangle
  that changed. Geometry changes (move, resize, map, unmap, destroy, reparent) recomposite; a drawing
  op recomposites just its own rectangle. This also made the drawing ops *simpler*: everything is
  buffer-to-buffer, and the only special case left is the root, whose pixels are the composited
  screen (which is what a screenshot of the root has to return). Regression test:
  `moving_a_window_keeps_what_was_drawn_in_it`.
* **The root's background is remembered.** `ClearArea`'s pixel is now recorded as the drawable's
  background, because the compositor repaints from that field — without it, `xsetroot -solid` (which
  reaches us through `ClearArea`, the root having no attribute path of its own) was painted once and
  then overwritten by the compositor's black.

**S2 progress (2026-09-19, fourth milestone): the core drawing primitives.** `xserver/draw.rs` is a
small software rasterizer — Bresenham-with-a-brush lines, scanline polygon fill (even-odd and
winding, which is the GC's `fill-rule`), rectangle outlines, and X11 arcs (axis-aligned ellipses,
1/64th-degree sweeps measured counter-clockwise on screen, closed as a chord or a pie slice per the
GC's `arc-mode`) — and `poly_line`, `poly_segment`, `poly_point`, `poly_rectangle`, `fill_poly`,
`poly_arc` and `poly_fill_arc` are wired to it. The backend keeps the GC state those requests need
but do not carry (`line-width`, `fill-rule`, `arc-mode`, alongside the font).

Measured on the same binary: **`xeyes` draws its eyes** (two thick ellipse outlines with filled
pupils) and **`xlogo` draws the X** — `temp/probe/xeyes.png`, `xlogo.png`. `xclock` draws its face,
ticks and hands (`xclock.png`), with one gap left open: it warns "Unable to load any usable fontset"
and so leaves the dial's numerals off, even though `xterm`'s `XCreateFontSet` path works — the
difference is a charset in the set libX11 asks for, and it is recorded here rather than papered over.
The test is `tests/xserver_clients.rs` (both clients, skipped when not installed).

The root window became an ordinary canvas in the same step: the compositor blits it as the bottom
layer instead of filling with a colour, which removed the last special case from `fill_at`,
`copy_area`, `put_image` and `blit_canvas`. Only `GetImage` on the root still reads the *composited
screen* — a screenshot of the root has to include the windows on it, and that is what `Xvfb`'s
framebuffer holds.

**Live, through the front end's own controls** (`temp/harness-backend-live/click.py`): the Desktop
view is opened, the "View only" toggle is switched to *Controls on*, and the browser clicks the
calculator's `7` key and then drags its title bar. The capture
(`frontend-final.png`) shows exactly that: the calculator at its **new** position with its interface
intact, and `7` in the display. The whole path is ours — browser pointer → RFB `PointerEvent` →
`/ws/vnc` → the session's input handle → the core → the application — with no `Xvfb`, `x11vnc` or
`xauth` anywhere.

**S3 progress (2026-09-19): XKB, and the tools that need it.** `XKEYBOARD` was the one extension whose
absence stopped a client dead: `xdotool` segfaulted inside `xdo_new_with_opened_display` the moment it
asked for the keymap, which is *the* tool §15 assumes and the one the S3 exit criteria name. It is
advertised now (20 extensions in `xdpyinfo`), and the replies come from a real keymap:

* `xserver/xkb.rs` is upstream's `taken-from-kms/xkb.rs` ported to this crate — the same wire builders,
  with the KMS `XkbRmlvo` replaced by a local type and the KMS test fixtures dropped. It compiles the
  layout from the system's `xkb-data` through libxkbcommon (`<rules>`, `pc105`, `us` by default).
* `xkb_proxy` answers `UseExtension`, `GetState`, `GetControls`, `GetMap`, `GetCompatMap`,
  `GetIndicatorMap`, `GetNames`, `PerClientFlags`, `GetDeviceInfo` and minimal replies where a minimal
  reply is honest; the core keeps handling `SelectEvents` and the group lock itself, and reads
  `current_group`/`current_xkb_mods` from the live xkbcommon state.
* `GetKeyboardMapping` now answers from that keymap (falling back to the built-in US layout on a
  machine with no `xkb-data`), so a client and the server agree about the layout.
* `warp_pointer`/`warp_pointer_root` record the pointer position — without them `xdotool mousemove`
  left `getmouselocation` answering `0,0` forever, and every later button event was reported at the
  wrong place. (`xdotool mousemove` is a `WarpPointer`, not an XTEST fake; both paths land in the same
  tracking now.)

Measured: `xdpyinfo` lists XKEYBOARD, `xmodmap -pke` prints the real map (`keycode 38 = a A`),
`setxkbmap -query` reads the layout, and — the point of it all — **`xdotool mousemove 123 45` followed
by `xdotool getmouselocation` reports `x:123 y:45`, and `xdotool mousemove … click 1` produces
`ButtonPress`/`ButtonRelease` on the client's window** (`tests/xserver_input.rs::xtest_input_from_a_command_reaches_the_application`).
Still open on this front: `XkbGetKbdByName` (so `setxkbmap de` would switch layouts at runtime) — the
ported module has `reply_get_kbd_by_name` and the symbols parser ready for it, and `_XKB_RULES_NAMES`
on the root follows from that path.

**S4/S5 progress (2026-09-19): software GL and GLES already render and present.** The plan assumed
DRI3(SHM) + Present + xshmfence was the road to "software GL/GLES supported". Measured with two C
probes (`internal_libs/harness-display/tests/gl/`), the road is shorter than that: Mesa's software
rasterizer draws for real and presents through **core protocol**, so the GL half of S4/S5 works on
this server today.

* **GLX** — `glXQueryVersion` 1.4, `glXChooseVisual` (0x105, depth 24), `glXCreateContext` +
  `glXMakeCurrent` giving **llvmpipe (LLVM 15.0.7) / 4.5 (Compatibility Profile), direct**, and
  `glXSwapBuffers` presenting a 200×150 window whose every pixel is the colour the client cleared to.
* **EGL/GLES2** — `eglInitialize`, `eglChooseConfig`, `eglCreateWindowSurface`, an ES2 context, and
  `eglSwapBuffers` presenting the same window the same way.
* What made it work is that a `drisw` context's swap is a `PutImage` of the client's buffer into its
  window (the core trace shows exactly that: `PutImage drawable=… 256x192 dst=(0,0) depth=24
  fmt=ZPixmap`), and our backend composites windows from their own canvases. No `/dev/dri`, no GPU, no
  external display process.

Driving it found one real bug: the fourth byte of a 32-bit image at depth 24 is *padding* — the wire
leaves it undefined and Mesa fills it with `0xff` — and we copied it into the canonical pixel, so a
GL frame's pixels read `0xffRRGGBB` instead of `0x00RRGGBB`. `Canvas::put_image` masks it now, which
keeps `Frame::pixel`, `GetImage` and every comparison in the tests exact.

The tests are `tests/xserver_gl.rs`: they compile the probes with the system `cc` (skipping when the
toolchain or the GL headers are absent), run them against a fresh server, and check the presented
pixels are exactly the window's rectangle in the client's colour.

**What is still open here:** DRI3(SHM) + Present + xshmfence (needed for *hardware* GL, for clients
that insist on DRI3 buffers rather than the `drisw` fallback, and for `Present`-based frame pacing);
MIT-SHM's `ShmPutImage` (Mesa used plain `PutImage` here — it queries MIT-SHM first, so the shared
path would cut the copy); indirect GLX (dispatch to a host context, which we have no host for); and a
GLX that reports our own FBConfigs rather than the core's synthetic table.

**Where the stages stand (2026-09-19).** Done and verified: S0 (RFB/noVNC in the front end), S1a
(vendored core, trimmed), S1b/S1c (our own X server on the session's `:0`, cookie auth, the harness
backend, the sandbox persistence test), S2's visibility half (pixmaps, `GetImage`, per-drawable
clipping, backing stores and a compositor, core fonts, the core drawing primitives), S3's viewer
half (pointer and keyboard input through the WebSocket) and **S6** (the in-process backend is the
default; `xvfb` is the named fallback; docs updated). S6's exit criteria are met in their testable
form: `DisplayBackend::from_name` makes the default ours and keeps `xvfb`/`xvfb-vnc` as the
fallback, a client with a **cleared environment** is served by a screen
(`xserver_boot.rs::a_screen_with_no_external_display_dependency_serves_a_client`), and a hub whose
desktop manager has **no `Xvfb`, `x11vnc` or `xauth`** still reports available and starts a screen
(`the_in_process_backend_needs_none_of_the_pairs_binaries`). The live form — the real binary with no
`HARNESS_DISPLAY_BACKEND` set, GTK and software GL — is the run recorded below.

**Still open, deliberately — and where each one is recorded.** Nothing here is an oversight: every
item has a reason it can wait, and the tests that will cover it are named where it lands. The display
surface is mapped to its *committed* tests in `docs/regression-coverage.md` (one row for the screen,
the RFB half and the screen tools, one for the `Xvfb` pair), so "what is covered" is not a claim made
only in this section.

| # | Open | Why it waits | Lands in |
|---|---|---|---|
| 1 | **`XkbGetKbdByName`** — runtime layout switching, and `_XKB_RULES_NAMES` with it | the ported module already has the builder; only the proxy wiring is missing. `setxkbmap` can already *read* the map (a warning, not a failure), so a client that switches layout at runtime is the trigger | §4.7, §13 #6 |
| 2 | **RENDER** (the `render_*` family over the same canvases) | not advertised at all, so cairo takes its X11 software path — which is exactly why `gnome-calculator` renders today. Toolkits that *insist* on RENDER, and every compositing client, need it: one that refuses the software path is the trigger | §4.3, §10 (S2) |
| 3 | **The `window` and `clipboard` tools** | both need a query path into the core's own resource tree and selection owner — plumbing, not display drawing. `screen_capture`, `pointer`, `mouse` and `keyboard` are in `harness-display-tools` | §15.1, §15.2, §15.6 |
| 4 | **`keyboard type`'s clipboard method** for characters the keymap cannot produce | the keysym path covers the layouts this host has (and reports what it could not deliver). The clipboard method is the specified honest fallback for arbitrary Unicode and long text; it is not implemented | §15.3 |
| 5 | **The application's own cursor shape** (the cursor as an RFB pseudo-encoding) | the pointer is **in the picture**: the screen composites an arrow into every frame it publishes, so the operator and the agent see where the pointer is (§15.1). What is left is the *shape the application asked for* (XFIXES `SetCursorImage` / cursor fonts), which needs the RFB Cursor pseudo-encoding, and `cursor:false` — the raw frame a differential test compares | §15.1, §13 #7 |
| 6 | **DRI3(SHM) + Present + xshmfence** (hardware GL, and clients that refuse `drisw`), **MIT-SHM `ShmPutImage`**, **indirect GLX** | the *software* path is measured and working (GLX and EGL/GLES2 through Mesa's llvmpipe and our `PutImage`). Hardware GL stays out of scope until a workflow needs it and cannot run on the `Xvfb` fallback | §4.6, §10 (S4/S5), §13 #11/#13 |
| 7 | **S7 — delete the old `x11vnc`/socket machinery** | deliberate sequencing, not a leftover: the fallback has to survive one release *as the fallback* before the code that makes it work is removed. S6 (ours is the default) is done | §10 |

**Closed since this record started** — each with its own committed tests and the gates green at its
commit: the §15 screen tools (`screen_capture`, `pointer`, `mouse`, `keyboard`; `cd9ba9f`), the
vendored-core key-propagation patch for a `PointerRoot` focus over a non-selecting child (`5e03e30`),
S6 itself (`80fb44b`), and the sandbox fix that a relative `--database-dir` forced — a relative
database root made every command in a session whose screen was up fail with exit 125 (`4391563`).

**Live verification (2026-09-19, P12's review beat).** The real binary on a spare port with
`HARNESS_DISPLAY_BACKEND=harness`, driven through the API and the browser's own tool path by a fake
provider (`temp/harness-backend-live/`, kept as scratch): the status names `harness-x11` with the
session's X socket and geometry, a sandboxed `xdpyinfo -display :0` reports *our* server (1280×800,
X.Org 1.24), `pgrep -a Xvfb; pgrep -a x11vnc; pgrep -a xauth` finds nothing, and a sandboxed
`xsetroot -solid` paints the screen. The browser's Desktop view then showed those exact pixels: the
noVNC canvas read back `#2266aa` on 100 % of its 1280×800 pixels, and after a second sandboxed paint
`#c8641e` — one distinct colour each time, footer "harness-x11 · in-process, no VNC socket"
(`frontend-blue.png`, `frontend-orange.png`).

**…and the same run with the application that matters (S2).** One sandboxed command backgrounds
`gnome-calculator`, reports the session's own view and holds the screen for the capture:

```text
RUNNING=… (pgrep truncates the name; the window tree is the proof)
xwininfo: 0x100003 "Calculator": ("gnome-calculator" "Gnome-calculator")  370x497+65+22
import -window root /tmp/calc.png   → 1280x800, 16 543 bytes
```

Both halves of the picture agree, and each is an independent path to the same pixels: the sandbox's
own `import` (`GetImage`, `sandbox-screenshot.png`) and the browser's noVNC canvas
(`frontend-calculator.png`, 286 distinct colours over the blue root, 78 % background). The calculator
was **opened by a command in the session, with `DISPLAY=:0`, and watched in the front end** — with no
`Xvfb`, `x11vnc` or `xauth` in the path. What is left of S2 is RENDER and cursor handling (our
software path works because no RENDER is advertised at all), and S3's input, so a viewer can click
the buttons they can now see.

**S6, live: the default, on a host with none of the three binaries.** The real binary started with
**no `HARNESS_DISPLAY_BACKEND` at all** (`display: sessions are served by harness-x11
(HARNESS_DISPLAY_BACKEND=<unset>)`), with `HARNESS_DESKTOP_BIN_DIR` pointing at an empty directory and
`Xvfb`/`x11vnc`/`xauth` replaced by shims that refuse to start and append to a log
(`temp/harness-backend-live/no-binaries.sh`, `shim/`). A session's Tool box tab then showed GNOME
Calculator, an `xclock`, a software GLX client and a software EGL client in real Chromium
(`s6-final-canvas.png`, `s6-final-canvas-page.png`: 286 distinct colours on the canvas, footer
`harness-x11 · in-process, no VNC socket`), and the shim log stayed **empty**: none of the three was
ever invoked. The colour path was measured end to end as well — a sandboxed `xsetroot` painted
`#2266aa`, `#c8641e`, `#ff0000` and `#00ff00`, and the browser's canvas read back each one exactly
(`s6-colour-*.png`).

Two findings from doing that, both recorded because they cost time:

- **A long-running application must be started as a background job in a live probe.** The `bash`
  tool's foreground deadline killed a command that held a calculator on screen for 120 s in the
  middle of the browser capture, so the window disappeared and the canvas went black — which looked
  exactly like a broken compositor. The watching run that compared the two sides
  (`temp/harness-backend-live/s6-watch.sh`) shows what really happens: the canvas carries the
  calculator for the ~28 s the client is alive, then goes black at the moment the sandbox is killed
  and the window is destroyed — which is correct: a *window's* pixels belong to its client, while the
  root's survive the command (§7.7). With the applications started as a job (`s6-final.sh`) they stay
  up for the whole capture.
- **"Black" is not evidence of a broken frame.** The same run's session, asked for its own picture
  (`import -window root` from inside the sandbox), returned the calculator as a 15 736-byte PNG while
  the browser was black, because the two were taken on opposite sides of the sandbox's death. The
  rule this leaves behind: when comparing two pictures of one screen, make sure both were taken while
  the thing being photographed was still alive — or photograph something that outlives the command.

## 5. The RFB / noVNC half (B)

Independent of A, buildable first (S0), and the part with a hard, verifiable contract.

### 5.1 What noVNC needs — verified in our own vendored copy

From `frontend/node_modules/@novnc/novnc`:

| Requirement | Evidence |
|---|---|
| RFB ≤ **3.8** (accepts 3.3/3.7/3.8); security type **None (1)**; a `SecurityResult` after it | `core/rfb.js:132`, `:59`, `_rfbInitState = "SecurityResult"` |
| Decodable encodings: Raw 0, CopyRect 1, RRE 2, Hextile 5, Zlib 6, Tight 7, ZRLE 16, TightPNG −260, JPEG 21, H264 50 | `core/encodings.js:9-20` |
| Announced preference order: CopyRect, [H264], Tight, TightPNG, ZRLE, JPEG, Hextile, RRE, Zlib, **Raw last** | `core/rfb.js:2228-2246` |
| Pseudo-encodings: QualityLevel0/9 (−32/−23), CompressLevel0 (−256), DesktopSize −223, LastRect −224, **Cursor −239**, DesktopName −307, ExtendedDesktopSize −308, Xvp −309, Fence −312, ContinuousUpdates −313, ExtendedMouseButtons −316, ExtendedClipboard `0xc0a1e5ce` | `core/encodings.js:21-37`, `rfb.js:2247-2267` |
| **Cursor is requested only at depth 24** and is rendered locally | `rfb.js:2264-2267`, `:2675` |
| `KeyEvent` carries an **X keysym** (not a scancode) unless QEMUExtendedKeyEvent was negotiated | `rfb.js:3077` |
| It sends `FramebufferUpdateRequest`; answering requests (never pushing unsolicited) is correct | message constructors |
| No WebSocket subprotocol is negotiated (`wsProtocols` defaults to `[]`); binary frames only | `core/websock.js:254` |

Minimum viable server: 3.8 + None + `ServerInit` + Raw + CopyRect + DesktopSize + Cursor, answering
`FramebufferUpdateRequest`. Add ZRLE before shipping (§3.1). Our front end already sits on this exact
seam: `desktopSocketUrl()` → `/ws/vnc?session_id=…` → `new RFB(target, url)`.

### 5.2 The wire flow (the whole protocol, for reference)

```text
S→C  "RFB 003.008\n"
C→S  "RFB 003.008\n"
S→C  [1]=1 security-type count, [1]=1 (None)
C→S  [1]=1
S→C  [4]=0 SecurityResult            ← 3.8 sends it even for None
C→S  [1] shared-flag
S→C  ServerInit: u16 w, u16 h, 16-byte pixel format, u32 name-len, name
     ── then forever ──
C→S  SetPixelFormat(0) │ SetEncodings(2) │ FramebufferUpdateRequest(3)
     │ KeyEvent(4) │ PointerEvent(5) │ ClientCutText(6)
S→C  FramebufferUpdate(0) │ SetColourMapEntries(1) │ Bell(2) │ ServerCutText(3)
```

A `FramebufferUpdate` is `[1] count` then rects of `u16 x, y, w, h`, `i32 encoding`, payload
(`Raw` = `w×h×bpp`; `CopyRect` = four bytes; `ZRLE` = a zlib stream of palette-encoded tiles).

### 5.3 Transport, pacing and input

- The `/ws/vnc` route hands the upgraded WebSocket to `harness_display::serve_rfb` instead of
  `bridge_vnc`; RFB is spoken **on** the WebSocket, which is a byte stream, not a message stream —
  one frame may hold one-and-a-half RFB messages, and a `FramebufferUpdate` spans many.
- **Backpressure**: keep exactly one pending dirty region per viewer and replace it rather than
  queue; never read the next request while a frame is unflushed.
- **Per-connection state**: `SetPixelFormat` can arrive mid-session; each viewer has its own format,
  encoding set and "last frame sent" (`CopyRect` depends on it — a late viewer gets a full update
  first).
- **view-only becomes server-enforced** (today it is a noVNC client flag).
- **Security**: RFB security type `None` means the WebSocket route is the only gate — same-origin,
  the harness's session credentials, a per-session token in the query string, and an `Origin` check.
  Today's equivalent is a `0600` unix socket with `-nopw`.
- **Input** goes to the display: RFB keysyms → our core's key state (keysym→keycode from the
  server's own keymap), pointer motion/buttons, clipboard via `ClientCutText`.

### 5.4 Reuse vs write

- [`rustvncserver`](https://docs.rs/rustvncserver/latest/rustvncserver/) (Apache-2.0, tokio, 11
  encodings, dirty-region framebuffer, input events out) is ~90 % of §5.1–5.3, but
  [`listen`](https://docs.rs/rustvncserver/latest/src/rustvncserver/server.rs.html) and
  `handle_client` are typed on `tokio::net::TcpStream` and it stores `OwnedWriteHalf` for shutdown —
  serving an existing WebSocket needs an upstream generic-over-`AsyncRead+AsyncWrite` patch, or a
  loopback TCP hop (works, but reintroduces a kernel socket).
- [`rfb-encodings`](https://github.com/rustvnc/rfb-encodings) has no such coupling.
- **Recommendation:** own the (small) connection state machine, reuse the encoders, offer the
  stream-genericity patch upstream. ~1k LOC with the crate, ~2–4k hand-rolled.

---

## 6. Layout and integration

### 6.1 Workspace

```text
third_party/yserver/            vendored yserver (git subtree, pinned commit, excluded from our workspace)
internal_libs/harness-display/  our crate: X server backend (A) + RFB server (B) + session plumbing
internal_libs/harness-httpd/    desktop.rs keeps the registry/status; ws_vnc serves RFB in-process
internal_libs/harness-core/     unchanged: DISPLAY/XAUTHORITY injection, session runtime resolver
frontend/                       no structural change; four binary-naming strings become backend-neutral
```

`harness-display`'s public surface, as a sketch:

```rust
pub enum Backend { Harness, Xvfb }          // §10 fallback, per session (later per application)
pub struct DisplayConfig { width: u16, height: u16, depth: u8, backend: Backend, runtime: PathBuf }

/// One session's screen: spawns the thread (or, for `Xvfb`, the fallback pair).
pub fn start(session: &str, cfg: &DisplayConfig) -> Result<Display, String>;
impl Display {
    pub fn frame(&self) -> Frame;                 // pixels + format (our buffer, or Xvfb's mapping)
    pub fn damage(&self) -> DamageRegion;         // native for our backend, diffed for the fallback
    pub fn input(&self, event: InputEvent);       // from RFB; converges with the core's XTEST path
    pub fn cursor(&self) -> CursorState;          // for the RFB cursor pseudo-encoding
    pub fn resize(&self, w: u16, h: u16);
    pub fn status(&self) -> DisplayStatus;        // backend, socket, xauthority, size, reason
    pub fn stop(self);                            // joins the thread / kills the fallback pair
}

/// Serve one upgraded WebSocket as an RFB connection. No socket, no bridge.
pub async fn serve_rfb(ws: WebSocket, display: Display, opts: RfbOptions);
```

### 6.2 What changes in the repo

| File | Change |
|---|---|
| `internal_libs/harness-httpd/src/desktop.rs` | `SessionDesktop` holds a `Display` instead of two `Child`s. **Deleted:** the `SpawnRequest` channel + spawner thread, `prepare_runtime`'s `xauth` call, all of `socket_path`/`vnc_socket_target`/`publish_socket`/`restrict_socket`/`link_dir`/`ensure_private_dir`, the two-process `log_file`/`log_tail`, `find_binary`, and the `HARNESS_DESKTOP_BIN_DIR`/`LOG_DIR` knobs. **Kept:** per-session runtime dirs, `status()`, `stop`, `stop_all`, lazy start, the lifetime rule. |
| `internal_libs/harness-httpd/src/lib.rs` | `ws_vnc` → `harness_display::serve_rfb`; the session-deletion path already calls `desktop.stop(id)` (fixed in `6bd116f`), which is the "thread dies with the session" requirement. |
| `internal_libs/harness-core/src/lib.rs` | Resolvers unchanged (`DISPLAY=:0`, `XAUTHORITY`, the session `/tmp` and `/dev/shm` are still bound per command), **plus** the new screen-tool group registered per session (§15) alongside `bash_tools(...)`. |
| `internal_libs/harness-display-tools/` (new) | The model-facing wrappers for §15 — JSON schemas, argument validation, attachment creation, audit logging — mirroring `harness-bash-tools`/`harness-filesystem-tools`. `harness-display` itself stays free of model concerns. |
| `frontend/src/Notebook.jsx`, `DesktopModal.jsx`, `client.js` | Four strings and their comments stop naming `Xvfb`/`x11vnc`; a `backend` status field drives the wording. |
| Docs | `docs/architecture.md` (new implementation section), `docs/running.md` (install nothing; fallback knobs), `docs/testing.md` + `docs/regression-coverage.md` (protocol and differential tests instead of process tests). |

### 6.3 Status shape

`DisplayStatus { backend, running, display, socket, geometry, reason, isolated, runtime_dir, xauthority, size }`
— `socket` is the X socket (ours or the fallback's); `vnc_socket` disappears; `backend` is
`"harness"` or `"xvfb"`; `reason` carries why a fallback was chosen.

---

## 7. Lifecycle, isolation and the sandbox

### 7.1 One thread per session, dying with the session

The vendored core is single-threaded by design, so "one thread per session" is its natural shape: one
`ServerState`, one `FramebufferBackend`, one thread. `Display::stop` signals the loop and joins;
`SessionHub::remove` already stops a session's screen (session deletion, workspace deletion,
`stop_all` on Ctrl-C), so the lifetime rule needs no new mechanism.

### 7.2 The security posture (decided: thread + Landlock)

The framebuffer and the X server live in the **main application** as one thread per session (§7.7), as
the request requires. That does mean the sandboxed agent talks to a large parser inside our process, so
the containment is explicit rather than inherited from the command wrapper (which still contains the
agent's *commands* — §7.5):

1. **The display thread installs its own Landlock ruleset** at thread start (rulesets are per-thread
   and inherited by children): read + execute on exactly the roots the command wrapper grants, and
   read-write on the session's runtime directory. No write anywhere else — including the workspace,
   which the display has no business touching.
2. **Panics and wedges are contained** by the supervisor (decision 9): a panic is caught, a stuck loop
   is detected by heartbeat, and in both cases the failure stops *that session's screen* with a reason
   in the status. The harness and every other session keep running.
3. **The process boundary is the fallback design, not the plan.** If a security review ever demands
   kernel-enforced containment of the X server, the same `harness-display` becomes a small binary run
   under the existing wrapper, and the pidfd lifetime machinery of today's pair comes back unchanged.
   That trigger is recorded in decision 1; nothing in S0–S6 depends on the outcome.

### 7.3 `:0` for every session — now solvable by construction

Today two sessions may share `:0` only because each pair has its own network namespace (the abstract
socket `@/tmp/.X11-unix/X0` cannot collide). Our own server **never has to create an abstract
socket**: it listens on the pathname socket inside the session's runtime directory, which is
per-session because the directory is. So `:0` stays correct for every session with no namespaces and
no display-number allocation. (The `Xvfb` fallback still needs its per-session net namespace, which
it already has.)

### 7.4 No `xauth` binary

`yserver`'s `xauth.rs` already parses the `~/.Xauthority` record format for both the client reader
and the server authorizer. We add the writer (~100 lines) and generate the MIT-MAGIC-COOKIE-1 with
`getrandom`. The third binary dependency disappears; the cookie still lives in the session's `/tmp`
so a sandboxed client can use it.

### 7.5 Sandbox, Landlock and `/tmp` are unchanged for commands

`bash` and `bash_persistent` keep the wrapper, the namespaces, Landlock and the session `/tmp`. The
display is simply what `DISPLAY=:0` points at: our server's pathname socket inside
`<runtime>/tmp/.X11-unix/X0`, visible to a sandboxed command because that directory is bound as its
`/tmp`. `new-feature-fs-redirection.md` §4–§7 stand as written.

### 7.6 MIT-SHM: descriptor passing only (decided)

We own the server, so SHM can work properly instead of being suppressed with `-noshm`. The decision
(§13, 5) is **descriptor-passing SHM only**: a client creates a memfd/`shm_open` buffer and sends the
fd over the X socket (`SCM_RIGHTS`), which crosses mount namespaces — including the session's private
`/dev/shm` — and needs no host-wide resource. **SysV `shmget` is deliberately unsupported**: this
host's segment table is exhausted by leaked segments, and nothing needs it. A client that insists on
SysV falls back to `PutImage`; both paths are tests (§11), and fd-based `xshmfence` covers Present's
idle notifications.

---
### 7.7 The framebuffer is main-application state, never per command

The framebuffer, the X server core and the display thread are **owned by the main application**: they
are created when the session's screen starts (`POST /api/desktop`), live inside the harness process
for the screen's whole lifetime, and are dropped only when the screen stops (session or workspace
deletion, `stop_all`, Ctrl-C). **No code path may allocate a framebuffer, an X server or a display
thread per command, per bash call, or per viewer.**

- A sandboxed command still gets fresh namespaces per call (§7.5), but it connects to the *same*
  long-lived X socket and draws into the *same* frame. Two commands minutes apart share the screen;
  so do two viewers that attach at different times.
- The per-session runtime dir (`<runtime>/tmp`, `/dev/shm`, the cookie, the X socket) is the
  **interface** to that frame, not its storage: the pixels are a `Vec<u32>` on the harness heap
  (§4.3). The directory's lifetime follows the screen's, per `new-feature-fs-redirection.md` §6.
- GL fits the same rule: a client's buffer (memfd/shm) is per client, and a client started by a
  command dies with that command unless it is a background job — exactly today's behaviour — but what
  it *presents* is committed into the persistent frame, so the screen keeps the last presented pixels.
- `Display::start` has exactly one caller (the screen lifecycle) and `Display::stop` exactly one
  teardown path; a test asserts the call counts, and the "draw in one command, see it in the next"
  test in §11 is the behavioural check.
- Memory follows: one frame per **session** (4.1 MiB at 1280×800), plus one "last sent" copy per
  viewer, plus a transient import buffer per presented GL frame (freed after the blit) — not per
  command and not per viewer.
- This settles §7.2 in the direction the request gave (the frame lives in the main application), so
  the **Landlock self-restriction** of the display thread is the mitigation to implement, and the
  process-per-screen variant stays only as a fallback design if a review demands it.


## 8. Performance and resource budget

Anchors measured on this host (800×600 and 1280×800 screens): full-frame byte compare **0.63 ms** at
1.83 MiB; RFB `gnome-calculator` frame: Raw 3.91 MiB, zlib-1 40.4 KiB in 6.8 ms, PNG 18.9 KiB.

| Item | Budget |
|---|---|
| Framebuffer | 4.1 MiB per session (1280×800×4), plus one "last sent" copy per viewer if damage is diffed rather than native |
| Drawing | `pixman` is the library `Xvfb` uses server-side, so parity on the same workload is the expectation — to be *measured*, not assumed (§11) |
| Damage | native from our backend (the core already has a damage fanout); the fallback diffs (0.63 ms/frame) |
| Encoding | per damaged tile, ZRLE; worst case a full frame at 6.8 ms (zlib-1) — budget one core at 10–30 fps for a busy screen, and coalesce |
| Threads | 1 per session (the X server) + 1 tokio task per viewer |
| Startup | no process spawn for our backend (the fallback spawns one); `Xvfb`'s up-to-8 s readiness wait disappears |
| Idle | must block with no viewer and no damage (poll loop with no clients, no timers) — today `x11vnc` polls |

### 8.1 Measured: ours against `Xvfb` (2026-09-19)

Both sides run the **same operations** on this machine at 1280×800, each by its own benchmark:

* ours — `cargo run --release -p harness-display --example xserver_bench -- 20` (in-process: it starts
  a real server, holds a viewer, and drives a real `xsetroot` client);
* `Xvfb` — `temp/harness-display-bench/xvfb_bench.py 20` (spawns `Xvfb -fbdir`, and `x11vnc` for the
  watched case, and polls the framebuffer file in-process so the poll is not what is measured).

| Metric | harness (ours) | `Xvfb` (+ `x11vnc`, where watched) |
|---|---|---|
| Startup (spawn/boot → answering) | **4.9 ms** | 62.4 ms |
| Idle CPU, no viewer | 0.67 % | 0.67 % |
| Idle CPU, one viewer | **0.33 %** | 0.67 % |
| Paint → visible frame, p50 | 8.1 ms | 2.7 ms |
| Paint → visible frame, p95 | 14.2 ms | 6.0 ms |
| Full-frame snapshot | **0.13 ms** | 0.85 ms (reading the `-fbdir` file) |

Read against §8's budgets: startup is 13× faster (no process, no readiness wait), idle is at or
below the fallback, and the frame latency is well inside the "capture ≤50 ms" line. The one number
that is *worse* is paint → visible frame, and the reason is structural rather than incidental: on the
`Xvfb` side the client writes straight into the shared framebuffer and nothing else runs, while ours
goes client → core → window canvas → compositor → publisher → viewer. The gap narrowed from 34 ms to
8 ms when the publisher stopped polling and started **waiting for damage** (a condvar the drawing ops
notify), and the snapshot went from 3.9 ms to 0.13 ms by copying once into the frame's `Arc<[u8]>`
instead of into a `Vec` and then into the `Arc`; both are worth keeping in mind when reading the
table above as "the price of having no other process in the path".

---

## 9. Dependencies and licences

| Dependency | Licence | Used for | Verified here |
|---|---|---|---|
| vendored `yserver` (`yserver-protocol`, `yserver-core`) | **MIT** | the X11 server core | source read: crate sizes, the 224-method `Backend` trait, `transport.rs`, `xauth.rs`, the capability model |
| [`pixman`](https://docs.rs/pixman/latest/pixman/struct.Image.html) 0.2 (wraps `libpixman`, present on both targets) | MIT | drawing into our `Vec<u32>` | `Image::from_slice_mut` confirmed |
| Mesa's software stack (`libgl1-mesa-dri` → `swrast_dri.so`, `libGL`/`libEGL`, glvnd) | MIT (client-side; we never link it) | the **client's** GL renderer for §4.6 | present on this host, exercised by the GL probes |
| `xkbcommon` (bindings to system `libxkbcommon`) | MIT | compiling/consuming keymaps in our backend (decision 6) | `libxkbcommon.so.0` present on this host; smithay 0.7 depends on `xkbcommon ^0.8` |
| `xkb-data` (system package, not a crate) | MIT | the RMLVO/keymap database under `/usr/share/X11/xkb` | v2.33-1 installed here; a documented runtime prerequisite on both targets |
| `flate2` (or `miniz_oxide`) | MIT/Apache | ZRLE/Tight compression on the RFB side | indirect (the zlib numbers above) |
| [`rustvncserver`](https://docs.rs/rustvncserver/latest/rustvncserver/) | Apache-2.0 | optional RFB state machine (TcpStream-bound, §5.4) | docs + source read |
| [`rfb-encodings`](https://github.com/rustvnc/rfb-encodings) | not verified here | optional RFB encoders | not verified |
| `tokio`, `axum` WebSocket (already in the tree) | MIT | the WebSocket half | in use today |
| `x11rb` | MIT/Apache | only if we need an X *client* (e.g. the fallback's input path) | not needed yet |

No copyleft. The vendored tree keeps yserver's `LICENSE` and copyright notice, with
`third_party/yserver/README.md` recording the upstream commit, our patches and the trim list.

---

## 10. Rollout, and the fallback that makes it safe

`HARNESS_DISPLAY_BACKEND=harness|xvfb|auto` exists from S0. At S6 the **default is `harness`**, and
`auto` is accepted as the same thing: an automatic per-session fallback to `xvfb` is not implemented,
because nothing has needed it — every capability the acceptance exercises (toolkits, software GL,
XTEST, RENDER-less cairo) works on ours, and a screen that cannot start reports its reason in the
status either way. If a real capability gap appears, `auto` becomes the place the policy lives; until
then, promising a fallback that never triggers would be a story rather than a mechanism.

| Stage | Deliverable | Exit criteria |
|---|---|---|
| **S0** | B: RFB server on a synthetic framebuffer, served at `/ws/vnc` | the real front end paints it (headless-Chromium probe); input round-trips; damage-only updates verified. `xvfb` remains the default backend. |
| **S1** | Fork vendored + trimmed; core boots with `FramebufferBackend`; pathname socket + cookie; `DISPLAY=:0` reaches it; the read-only screen tools (§15.6) | `xdpyinfo`, `xwininfo`, `xclock`, `xterm` run against our `:0`; the `Xvfb`-vs-ours screenshot diff is within tolerance; **a window drawn by one sandboxed command is still there for the next one** (§7.7); `screen_capture` returns the frame as an attachment |
| **S2** | Drawing completeness for toolkits: RENDER, glyphs, COPY_AREA, SHAPE, COMPOSITE/DAMAGE, cursor | `gnome-calculator` (today's live acceptance test) renders in the viewer; `import -window root` from inside the sandbox matches |
| **S3** | Input (RFB → core; XTEST → core), clipboard, resize, MIT-SHM, performance; the full screen-tool set (§15.6) | viewer input reaches the app; `xdotool mousemove`/`type` works from a sandboxed command; **the agent types into an `xterm` through `keyboard type` and it exits**; resize works; the differential benchmark is within an agreed factor of Xvfb |
| **S4** | **GL transport**: DRI3 (SHM flavour) + Present + xshmfence; `LIBGL_ALWAYS_SOFTWARE=1` in the session env | an EGL/GLES client renders and presents; the presented frame appears in the viewer; a swap marks damage only where it changed |
| **S5** | **GLX**: FBConfig table, contexts, make-current, swap bookkeeping, GLX-on-DRI3 (DRI2 only if needed) | a GLX client (`glxinfo`-class, `glxgears`-class) renders through our server with `llvmpipe`; the differential GL suite matches `Xvfb` |
| **S6** ✅ | `harness` becomes the default; `Xvfb` becomes a fallback; docs and prompts updated | the full acceptance suite passes on a host with **no `Xvfb`, `x11vnc` or `xauth` installed**, for a GTK-class app **and** a software-GL app. Met: the default is ours (`DisplayBackend::from_name`), the fallback is `HARNESS_DISPLAY_BACKEND=xvfb`, `a_screen_with_no_external_display_dependency_serves_a_client` serves a client with a cleared environment, `the_in_process_backend_needs_none_of_the_pairs_binaries` starts a screen from a hub with none of the three binaries, and the live run below (no backend variable set) shows GTK and software GL |
| **S7** | Delete the old path | `x11vnc` and the socket machinery removed from the code and docs; `Xvfb` documented as the optional fallback only |

**S2's first move, from S1b's measurements:** text is the difference between a server that draws and a
server a toolkit can use. Upstream's KMS backend already answers this with **freetype-rs +
fontconfig** for glyphs and real XLFD `ListFonts`/`ListFontsWithInfo` replies (bare aliases like
`fixed` resolved through `XA_FONT`, which is what libX11's `XCreateFontSet` requires); we follow that
lead rather than writing a PCF loader. The same milestone needs the software compositor for RENDER
(`composite`, glyphs, pictures) that today's `Screen` does not have.

No stage removes the previous one until its exit criteria pass, and today's live probes
(`temp/desktop-session-probe/e2e.sh`, `temp/real-model-test/frontend_probe.py`) keep running against
whichever backend is the default.

---

## 11. Test plan

**Conformance (the asset that comes with the fork).** yserver already runs the X.Org test suite
(`xts5`) and `rendercheck` against itself. We adopt both as the S2/S3 bar: far more thorough than
anything we would write about RENDER, and they turn "does GTK work?" into a number.

**Differential testing against `Xvfb` (§3.2).** Run the same client on the fallback backend and on
ours, read both framebuffers (`-fbdir` for Xvfb; our `Vec<u32>` directly), compare pixels. Start with
`xclock`/`xterm`, then `gnome-calculator`, then a scroll/drag interaction; allow a documented
tolerance only where the anti-aliasing stack differs.

**Protocol tests for B.** The state machine is testable against `tokio::io::duplex` — no X, no
browser: version handshake, `SetPixelFormat` (16/24/32 bpp), `SetEncodings` negotiation,
`FramebufferUpdateRequest` (incremental vs full), Raw/CopyRect round trips, ZRLE against a reference
decoder, `DesktopSize`, `Cursor`/`CursorPos`, input decode, unknown message → clean close. The
vendored core's `Transport::pair()` gives the X-side equivalent for client-connection tests.

**Browser end-to-end.** `temp/real-model-test/frontend_probe.py` (headless Chromium + real noVNC,
reading the canvas out of the page) becomes the acceptance test: open the Tool box tab, assert a known
colour at a known position, assert input reaches the application.

**Screen tools (§15.7).** Their own list: the `xterm`-typing round trip, the calculator click through
`screen_capture` + the differential oracle, window find/resize/close, capture variants
(scale/region/window/`cursor:false`), stuck-button safety, and the no-child-process assertion — this
is also how the display itself is regression-tested, so the list is not optional.

**GL (§4.6, S4/S5).** The existing probes become integration tests:
`temp/fbdir-probe/window_gl.py` (EGL/GLES) and `temp/fbdir-probe/window_glx.py` (GLX) each clear a
window to a known colour; the *present* path has to commit it, and the viewer's canvas — read in-page
as in the browser probe — has to show that colour at that position. No client-side screenshot is
allowed to stand in for presentation. Plus: `glxinfo`-class capability queries answer through our GLX;
a swap marks damage only in the swapped region; a client that dies mid-frame leaves the last presented
pixels intact; the same app on `Xvfb` (GLX + DRI2 + swrast) and on ours compares pixel-for-pixel; and
the client-side prerequisites (`swrast_dri.so`, `LIBGL_ALWAYS_SOFTWARE=1`) are asserted in the session
env.

**Framebuffer persistence (§7.7).** Draw in one sandboxed command (an `xterm`), then run a *second*
command in fresh namespaces: `xwininfo -root -tree` still lists the window and a viewer connecting
afterwards still sees it. Assert `Display::start`/`stop` are called once per screen (never per
command), and that stopping the *screen* — not a command — is what frees the frame.

**Lifecycle, isolation, leaks.** Start/stop 100 sessions: threads back to baseline, no runtime
directories, RSS flat; a panic in one display thread cannot kill the harness (fault injection); two
sessions' screens never contain each other's pixels; the display thread's Landlock ruleset (if §7.2
option 1) really denies a write outside the session directory.

**Decided policies (§13) get tests at the stage they land.** S1: the Landlock ruleset denies a write
outside the session directory and still lets GTK run (decision 10); `Display::start`/`stop` are called
once per screen (decision 1); a panic inside the display thread becomes a screen failure with the panic
message and the harness survives; a wedged loop is caught by the heartbeat within 10 s (decision 9); a
memfd-SHM client gets SHM while a SysV-only client still renders via `PutImage` (decision 5); the
session environment carries `LIBGL_ALWAYS_SOFTWARE=1` and nothing else is affected (decision 12). S4:
llvmpipe's DRI3 path under the sandbox (decision 13); the cursor arrives as an RFB pseudo-encoding and
`screen_capture` composites it (decisions 7 and 15).

**Agent tooling matrix.** Every tool the agent uses today must keep working on our `:0`: `xdpyinfo`,
`xwininfo -root -tree`, `xdotool search/mousemove/type`, `import -window root`, `gnome-calculator`,
`xterm`. This list is what keeps the promise "transparent to the processes".

**Fallback tests.** Force a missing capability (e.g. run a stage where GLX is not yet implemented, so
the server omits it) and assert the session is served by `Xvfb` with the reason in the status, and
that the viewer shows the application either way.

**Performance regression.** A benchmark (full-screen fill, glyph-heavy text, a scrolling window) run
on both backends on the same host, recorded per release, so "optimize as we go" has a number.

---

## 12. What this supersedes in `new-feature-fs-redirection.md`

| Old decision | Now |
|---|---|
| `Xvfb` + `x11vnc` are prerequisites | neither is a dependency; `Xvfb` survives as an opt-in fallback and the differential oracle |
| `-noshm`, and the MIT-SHM question | we own the server: SHM support is a design choice (§7.6), not a workaround |
| The short-symlink socket dance, the 107-byte limit | gone: no VNC socket |
| `xauth` as a required binary | gone: we write the cookie (§7.4) |
| The per-session network namespace *for the pair* | unnecessary for our server (no abstract socket, §7.3); still used by the `Xvfb` fallback |
| The "host serves `:0`" guard | unnecessary for our server (it never touches the host's `:0`) |
| `harness-desktop-exec` (`new-feature-fs-redirection.md` question 7) | unnecessary: `DISPLAY=:0` from any sandboxed command reaches our screen directly |

| `Xvfb` was also the GL provider (GLX via DRI2 + swrast), and EGL could not present at all (no DRI3) | we implement DRI3 (SHM flavour) + Present + GLX ourselves (§4.6), so software GL/GLES lands in the session's persistent frame; hardware GL is refused with a reason |

`new-feature-fs-redirection.md` remains the spec for the session `/tmp`, the process sandbox and the
screen's lifetime (§6); this document replaces how pixels are produced and delivered.

---

## 13. Decisions — every open question resolved

The questions this spec opened are closed here. Nothing in this section is pending; where a fact can
only come from a test, that test is named and its fallback is already specified (§13.1).

| # | Question | Decision | Why | Touches |
|---|---|---|---|---|
| 1 | Thread or process for the display? | **One thread per session inside the main application**, with a **Landlock self-restriction** installed by the display thread (read-only: the same roots the command wrapper grants; read-write: the session runtime dir only). A per-session *process* is rejected for v1, with one recorded trigger to revisit: a security review that demands kernel-enforced containment of the X server. | The framebuffer must be main-application state (§7.7); the vendored core is single-threaded by design; a thread keeps `Display::start/stop` trivial. | §7.2, §7.7 |
| 2 | How much of `yserver` do we trim? | **Take** `yserver-protocol`, `yserver-core`, and **`crates/yserver/src/kms/xkb.rs`** (keymap compilation is backend-side and pure keymap code — no GPU). **Delete** only: XDMCP + `xdmcp_stub.rs`, the TCP listener, `nested.rs` + `host_x11/` (the old nested-X drawing backend). **Keep** the whole protocol surface — DRI3, GLX, Present, COMPOSITE, DAMAGE, SHAPE, XFIXES, RANDR, XInput2, XKB, XTEST, MIT-SHM — because GL is in scope (§4.6) and our backend implements DRI3(SHM)/Present/GLX itself. Keep `RecordingBackend` (a `#[cfg(test)]` trait double) for contract tests. | GL changed the calculus: the core's GLX/DRI3/Present plumbing is exactly the bookkeeping we would otherwise rewrite. | §4.2, §4.4 |
| 3 | Upstream the offscreen backend? | **Yes, opportunistically, after S2** — never a dependency, never a blocker. Our tree stays the source of truth; a stale fork still builds. | Reduces the rebase cost permanently without betting the schedule on upstream. | §4.2 |
| 4 | GL transport order | **DRI3 (SHM flavour) + Present + xshmfence first.** DRI2 is a *conditional* task, only if an acceptance-matrix client refuses DRI3 (no estimate, no plan). | Measured: EGL cannot present without DRI3 (§4.6), and Mesa's GLX supports DRI3. | §4.6, §10 (S4) |
| 5 | MIT-SHM for sandboxed clients | **Descriptor-passing SHM only** (memfd + `SCM_RIGHTS`, plus `xshmfence` for Present). **No SysV** `shmget`: this host's segment table is exhausted and no GPU needs it. A client that insists on SysV falls back to `PutImage`; a test asserts both paths. | Works across mount namespaces and needs no host-wide resource. | §7.6 |
| 6 | XKB keymap source | **`libxkbcommon` through the `xkbcommon` crate** (system `libxkbcommon` is on both targets; smithay depends on `xkbcommon ^0.8`), reading system **`xkb-data`** (`/usr/share/X11/xkb`, v2.33 here). The XKB wire conversion is **vendored from `yserver/src/kms/xkb.rs`**. The core's `_XKB_RULES_NAMES` reload hook calls back into our backend for recompilation. `xkb-data` is a documented runtime prerequisite (both target releases ship it). | Verified: keymap construction lives in the **backend** (`kms/xkb.rs` uses `xkbcommon::xkb::{Keymap,State}`); the core only parses RMLVO and notifies clients. | §4.2, §4.4, §9 |
| 7 | Cursor ownership | **RFB cursor pseudo-encoding + `CursorPos`** to viewers; no cursor in the frame. `screen_capture` composites it on demand (`cursor:true` default) from the same XFIXES-derived state. yserver bundles cursor/nil2 fonts, so a host without an X cursor font is fine. | Measured: Xvfb's frame has no cursor (§3.1); drawing it into the frame would churn damage on every pointer move. | §4.3, §15.4 |
| 8 | Rebase cadence | Pinned commit recorded in `third_party/yserver/UPSTREAM`; a **quarterly rebase window**, plus on-demand when a fix we want lands upstream. Checklist: subtree pull → re-apply `TRIM.md`/`PATCHES.md` → xts5 subset + rendercheck + our integration tests. Owner recorded in `third_party/yserver/README.md`. | A stale fork still works; surprise rebases are the cost we are avoiding. | §4.2 |
| 9 | Wedged core | **Heartbeat + supervisor.** The core loop publishes a tick; a supervisor task in the main application checks it every second and, if it has not advanced for 10 s, logs it and **stops that session's screen** with the reason in the status ("the display stopped responding"). Panics are caught (`catch_unwind`) and become the same failure, carrying the panic message. No cgroup/CPU budget in v1. | One thread per session means a spin pins a core and a session, not the application; the agent gets a reason instead of a hang. | §7.1, §11 |
| 10 | Landlock vs legitimate clients | Ruleset as in decision 1. Known wart: fontconfig cache writes (`$HOME/.cache/fontconfig`) are denied, so font enumeration works but caches miss. Acceptable; if profiling shows it dominating, the follow-up is to point **clients'** `XDG_CACHE_HOME` at the session dir (they are separate processes). Test: GTK + a font-heavy client + capture under the ruleset. | Containment without inventing a new privilege for the display thread. | §7.2, §11 |
| 11 | Hardware GL | **Out of scope**, with a named trigger: a workflow that needs hardware GL and cannot run on the `Xvfb` fallback. Failure is explicit: `dri3_open` refuses with a reason, the status says so, and `LIBGL_ALWAYS_SOFTWARE=1` keeps clients from probing. | Needs a render node inside the sandbox *and* dma-buf readback into a CPU frame: two regressions for a case nobody has asked for. | §4.6, §7.2 |
| 12 | Where `LIBGL_ALWAYS_SOFTWARE=1` lives | In the **session's command environment** (`build_shell_env`, next to `DISPLAY`/`XAUTHORITY`), so every sandboxed command and the apps it starts inherit it. Never set for the harness process or the host. Knob: `HARNESS_DISPLAY_SOFTWARE_GL=0`. | Client-side, per session, no env conflicts. | §4.6, §7.5 |
| 13 | GL buffers and `/dev/shm` | memfd/`shm_open` + `SCM_RIGHTS` across the X socket (works across mount namespaces); we never require the host's `/dev/shm` and never touch SysV. **Confirmed by the S4 acceptance test** that llvmpipe's DRI3 path works this way under the sandbox; if a client refuses, `PutImage` is the specified fallback. | The fd path is the only one that works with a private `/dev/shm`. | §7.6, §11 |
| 14 | Typing fallback policy | `auto` **may** use the clipboard: it reports `method_used` and `clipboard_previous`, never interleaves with typed keys, and can be pinned with `method:"keysym"` or `HARNESS_DISPLAY_TYPE=keys-only`. The restore recipe is documented. | The clipboard is the only reliable path for arbitrary Unicode; hiding that would be worse. | §15.3 |
| 15 | `screen_capture` cursor default | **`cursor:true`** for the tool; the differential tests pass `cursor:false`. | A picture without the pointer confuses a human reader; tests want the raw frame. | §15.1, §11 |
| 16 | Keep `xdotool` in the sandbox? | **Yes, indefinitely.** XTEST is part of the X11 contract clients rely on, so it exists in our core regardless; the §15 tools are preferred in the prompt and docs, and XTEST is a documented compatibility path with no extra guarantees. | Removing it would break agents and scripts for no gain. | §15.5 |
| 17 | `screen_record` tool | **Deferred past v1** (trigger: after S6, or on demand for debugging). Constraint recorded now: captures and damage carry a `frame_seq`, so a recorder is additive — no new plumbing. | The frames are already ours; the value can wait for the display to be the default. | §15.2 |

### 13.1 What is left is not a decision, it is a test

Four facts cannot be settled on paper; each is an acceptance test with a specified fallback, so none of
them blocks implementation:

1. Does llvmpipe's DRI3 path use a memfd in the sandbox (decision 13)? *Fallback: `PutImage`.*
2. Does any client in our matrix refuse DRI3 for GLX (decision 4)? *Fallback: DRI2, as a conditional task.*
3. Does the display thread's Landlock ruleset break a real font-heavy client (decision 10)? *Fallback:
   grant read-only `$HOME/.cache/fontconfig`, and record why.*
4. Does the host's SysV segment exhaustion affect a client we care about (decision 5)? *Fallback: the
   client uses `PutImage`; if one hard-fails, a single SysV segment per session is the smallest grant.*

### 13.2 Implementation order (the first three PRs)

1. **S0 — the RFB server alone.** `harness-display` with a synthetic frame, protocol tests over
   `tokio::io::duplex`, and `/ws/vnc` serving it to the real front end. No fork, no X, no GL, and
   nothing in `desktop.rs` changes yet (`HARNESS_DISPLAY_BACKEND=xvfb` stayed the default until S6
   flipped it; that flip is now done — see §10 and "Where the stages stand").
2. **S1a — vendor and trim.** `third_party/yserver` at the pinned commit, with `TRIM.md`,
   `PATCHES.md` and `UPSTREAM`; the crates wired into the workspace; `cargo check` green with the
   trims applied.
3. **S1b — the backend boots.** `FramebufferBackend` (frame + pixman + damage), the pathname socket,
   the cookie writer, `Display::start/stop` wired into `SessionHub::remove`, and the persistence test
   (§11): `xdpyinfo` and `xclock` on our `:0`, still there in the next sandboxed command. The exact
   surface to implement, the loop to drive and the reference implementation to translate are in §4.7.

### 13.3 Pre-flight questions — and the defaults used if they are not answered

These are the choices an implementer can still get wrong in a way that costs days. Each has a default
so that work can start without an answer; overriding a default is a one-line change here.

| # | Question | Default until told otherwise |
|---|---|---|
| P1 | **How far in one run?** | S0 (RFB server + real front end, `xvfb` still the default) → S1a (vendor + trim) → S1b (our `:0` boots: `xdpyinfo`, `xclock`, persistence test) as far as the gates stay green; **never flip the default backend**; GL (S4/S5) only if S1–S3 land. One commit per stage, all gates green at each. |
| P2 | **What is the `xvfb` fallback — today's pair, or A1 (`Xvfb -fbdir` + our RFB server)?** | **A1**, implemented right after S0 (it is small: the header, pixel base and damage cost are measured in §3.1). That deletes `x11vnc`, the VNC socket and the short-symlink machinery at S1; today's pair stays reachable as `HARNESS_DISPLAY_BACKEND=xvfb-vnc` until S6. |
| P3 | **When does a session's screen start?** | On first need: the Tool box tab, a screen tool, **or the first sandboxed command** (`HARNESS_DISPLAY_AUTOSTART=1`). Never at session creation, and a session that never needs a screen allocates **no** frame. |
| P4 | **Geometry** | `1280x800x24` for every session (today's default); `HARNESS_DESKTOP_GEOMETRY` overrides the default; `POST /api/desktop {geometry}` may override per session. |
| P5 | **Agent input gating** | Agent input **enabled**, every call audited; `HARNESS_DISPLAY_AGENT_INPUT=0` disables it. No operator "take control" UI in this run (view-only remains viewer-side). |
| P6 | **Vendor mechanics** | `git subtree add --squash` into `third_party/yserver/` (one squashed commit, no upstream history), `UPSTREAM` recording the exact commit, upstream `LICENSE` kept, `TRIM.md`/`PATCHES.md` for rebases. |
| P7 | **New dependencies** | Yes: the crates named in §9 (`pixman`, `xkbcommon`, `flate2`; `image` is already in the tree), fetched through `temp/cargo`, with `Cargo.lock` updated. |
| P8 | **Conformance bar** | Our own protocol tests + the **Xvfb differential oracle** + the live browser probe. `xts5`/`rendercheck` need packages I cannot install (no sudo): they stay a documented manual/CI step. |
| P9 | **Performance targets** (1280×800) | Differential benchmark within **2×** `Xvfb`'s CPU; scrolling window ≥ **20 fps** in the viewer; `screen_capture` ≤ **50 ms**; agent input → damage ≤ **20 ms**; idle session **0 % CPU**. These become exit criteria. |
| P10 | **Front-end scope** | Only the four `x11vnc`-naming strings, and only when the backend is not the pair; no new UI this run. |
| P11 | **Branch and commit policy** | New branch **`harness-display` off `better-isolation`** (which is 4 commits ahead of `development` and unmerged); the two spec files committed first; one commit per stage; **no push, no tag, no merge**; no rebase if `better-isolation` lands while I work. |
| P12 | **Review rhythm** | After S0 and after S1b, stand up a live instance on a spare port, leave it running, and hand over the URL + screenshots; everything else is test output. |
| P13 | **If the fork stalls** | Stop, keep S0 + A1 (independently useful), and report exactly what blocked the core; never half-break the current desktop. |

**Assumptions taken without asking** (recorded so they are visible rather than implicit): one owner
thread per display; captures and the RFB encoder read a **published snapshot** (double buffer + damage +
`frame_seq`), never the live buffer; the RFB state machine is ours (Raw/CopyRect/ZRLE + DesktopSize +
Cursor) with `flate2`, no fork of `rustvncserver`; the agent tools live in a new
`internal_libs/harness-display-tools` crate registered per session by `harness-core`; captures become
attachments through the existing `harness-images` + `write_attachment` path (verified present); every
bug found gets a test, per the repository's rule.

## 14. Acceptance criteria

**For our backend replacing `Xvfb` (S6):**

- On a host with **no `Xvfb`, `x11vnc` or `xauth` installed**, a session's Tool box tab shows a real
  GTK application; input from the viewer reaches it; clipboard text crosses both ways.
- The agent, from inside its sandbox, can run `xdpyinfo`, `xwininfo`, `xdotool` and
  `import -window root` against `DISPLAY=:0` and get the same answers it gets today.
- The differential suite (§11) passes for the documented client matrix, with any tolerance justified
  and recorded.
- `DELETE /api/sessions/{id}` (and workspace deletion, and Ctrl-C) stops the display **thread** and
  removes the runtime directory — no leftover sockets, threads or memory.
- Two sessions side by side: both watchable, neither sees the other's pixels or files, both on `:0`.
- An idle session with no viewer uses no measurable CPU, and a viewer that stops reading cannot grow
  harness memory.
- `HARNESS_DISPLAY_BACKEND=xvfb` still works end to end (the fallback, with its own tests), and the
  default is ours. `auto` is accepted as the default rather than as a policy that could fall back:
  nothing has needed a fallback, and §10 says why promising one would be a story rather than a
  mechanism (the fallback is one variable away, which is what makes the rollback safe).
- The front end's only diff is the four strings that stop naming the two binaries.

- **The frame is the session's, not the command's** (§7.7): a window drawn by one sandboxed command
  is still on the screen for the *next* command and for a viewer that attaches later, and no code path
  allocates a framebuffer, an X server or a display thread per command or per viewer (asserted by test
  and by construction).
- **Software GL renders through us** (§4.6): a GLX client and an EGL/GLES client each draw with
  `llvmpipe`, the presented frame appears in the viewer, and the server contains no GL implementation
  and no GPU device; a hardware-GL request is refused with a reason rather than faked.
- **The agent can drive the screen with no external tool** (§15): it captures the screen, reads and
  moves the pointer, clicks (left/middle/right), scrolls, types text and chords, locates and manages
  windows, and reads/writes the clipboard — every one of `xdotool`'s commands either has an equivalent
  or an explicit "not applicable, because…". The whole path spawns no process and opens no X client
  connection, and the operator watches the same screen (§15.7).

**For B (S0), acceptable earlier:** the real front end paints a synthetic 1280×800 framebuffer,
updates only the damaged region, round-trips pointer/keyboard events, enforces view-only server-side,
and needs no VNC socket on the filesystem (`ss -xl` and a `/tmp` walk show nothing `vnc*`).

---

## 15. The agent's screen tools — xdotool parity inside the process (advanced)

The agent should not drive the screen by shelling out. `xdotool`, `import`, `xwd`, `xclip` and
friends are external processes that today need an X client connection, XTEST, a socket and the
sandbox's `DISPLAY`/`XAUTHORITY` dance — and they do not exist on a minimal host. Because the X
server *is* `harness-display` (§4), every one of their jobs is a **direct method call on our own
state**: read our frame, poke our pointer/keyboard model, walk our window tree. So they become
**tool calls** (§6.1), in the same registry as `bash` and `read`.

What that buys, concretely:

- **No external tool, no X client, no round trip.** A capture is a blit from the persistent frame
  (§7.7), not `XGetImage` over a socket; input is an injection into our own core, not an XTEST
  request; window search is a walk of our own resource tree, not N round trips.
- **Works where the binaries are not installed**, and where a sandboxed command could not connect at
  all (the tools run in the main application, per session, §7.7).
- **Structured and observable.** Results are JSON (window ids, geometry, what actually happened),
  every call is logged, and a capture comes back as a **session attachment** — the image path the
  front end already renders (an attached image opens in the viewer's file dialog, as established).
- **No WM required.** Our sessions have no window manager; the tools do not pretend otherwise
  (§15.5).
- **It is also our own test harness**: the acceptance tests for the display (S1–S5) are written in
  these tools, so the agent-facing surface and the test surface are the same code.

**Progress (2026-09-19): `screen_capture` exists.** `internal_libs/harness-display-tools` is the
crate for §15's tools, and the first one is the tool the S1 exit criteria name. It reads the
session's **own framebuffer** (`XServer::capture`, which snapshots the live screen *without* taking
the damage a viewer is waiting for) and writes a PNG the front end and a vision route can use:

* arguments: `file_path` (**required**, relative to the workspace), `region {x,y,width,height}`,
  `scale` (0 < scale ≤ 1, nearest neighbour). The path has no default on purpose: a capture writes a
  file into the workspace, so the caller says where it goes rather than the tool choosing for it;
* returns the structured attachment block `read_image` returns (`type`/`source`/`format`) plus
  `width`, `height`, `scale`, `frame_seq`, `cursor: false` and `bytes`. `cursor` is a fact, not a
  setting: the cursor is not drawn into the framebuffer yet (§15.1's `cursor?: true` default arrives
  with the cursor work), and saying so beats pretending;
* no client process, no `import`, no `xwd`, no `scrot`: the picture comes from the pixels the harness
  already owns, which is the point of building the server in-process. On the `xvfb` fallback there is
  no in-process framebuffer, and the tool says exactly that.

The resolver is injected (harness-core wires it to the hub's display registry), so the tool crate
knows nothing about display backends. Tests cover the capture, a region+scale, a path escape attempt
and the no-in-process-screen message.

**Progress (2026-09-19, second tool milestone): `pointer`, `mouse`, `keyboard`.** The three input
tools drive the session's **own input producer** — the same one the operator's browser drives — so
they inject host input into the session core (§7.7): no `xdotool`, no client connection, no process
spawned, and the viewer and the agent agree about where the pointer is and which buttons are held
(the pointer/button/modifier state is now **per screen**, shared by every producer, rather than living
inside one viewer's handle).

* `pointer`: `get` (position, screen size, buttons, modifiers) and `move` (absolute or `relative`,
  clamped to the screen by default).
* `mouse`: `click` (with `count`, `interval_ms`, `hold_ms`, `at`, `modifiers`), `down`/`up` (holding is
  a request, and `up` is how it ends) and `scroll` (up/down/left/right, `amount` notches as the
  press+release pairs X models the wheel with, buttons 4/5/6/7).
* `keyboard`: `key` (a key or a combination — `ctrl+shift+t`, or a list), and `type` (text, with
  Return/Tab/Backspace and the ASCII/Latin-1 keysyms, reporting `method_used` and the characters it
  could not deliver).

The two rules §15.4 asks for are in the code and tested: **nothing stays held** (every path that is
not a deliberate `down` releases what it pressed, including the failure paths), and **typing says what
it did** (`untypeable` is a list, not a silent drop).

The tools' own acceptance (`tests/input_tools.rs`) runs real clients against a real server:

* **`keyboard type "exit\n"` into an `xterm` makes the process exit** — the S3 exit criterion, and the
  only proof that does not lean on OCR or screenshots;
* `mouse click` reaches an `xev` window as `ButtonPress`/`ButtonRelease`, at the coordinates asked for,
  with nothing held afterwards;
* a held button is released when a later call fails (the stuck-button rule);
* `pointer move` clamps at the screen edge and `pointer get` reports it;
* text outside the keymap is reported in `untypeable`;
* **no tool call spawns a process** (`/proc/self/task/<pid>/children` is empty before and after a
  sequence that moves, clicks, scrolls and types).

**A finding from driving the tools live, and a core patch.** The agent's `keyboard` tool reached
nothing when the pointer was over `xev`'s inner event box — a child window that selects no events —
even though a click at the same spot was delivered. The vendored core's `focused_walk_target` walked
from the deepest window under the pointer up the ancestors but **stopped at the focus window**, and
with `PointerRoot` (the default focus of a server with no window manager) the focus *is* that deepest
window, so the walk stopped where it started and the key went nowhere. Xorg propagates from there up
until a client has selected the key. Patched in `key_fanout.rs`, recorded in
`third_party/yserver/PATCHES.md`, with the child-window case added to the viewer's keystroke test —
this is not an edge case: a toolkit's child windows are exactly this shape.

**A field finding, from the front end:** an application started by a *foreground* `bash` command
loses its window the instant the command returns, because the command's sandbox is a PID namespace and
the app is a process in it. The screen is then black, `screen_capture` returns a black frame, and the
agent — reasonably — concludes the application failed and starts debugging. Measured end to end: with
the calculator started by a **background job** (`bash(run_in_background: true)`), the session's own
capture is 12 692 bytes and the browser's canvas carries 285 colours (the calculator), while the
foreground form leaves 5 921 bytes of black. The one-shot shell's tool guidance therefore says so in
its own words; §15.6's prompt rule extends to it.

**A finding for the sandbox, not the display:** a *terminal* cannot run from a sandboxed command yet.
`xterm` exits with `open ttydev: No such file or directory` inside the session's sandbox even though
it starts its own `devpts` (the fresh `/dev/pts` instance does not give a nested process a usable
slave pty). That blocks the S3 acceptance in its live form ("the agent types into an `xterm`"), and it
is a `harness-sandbox` matter; the acceptance is met with a client that needs no pty (the test uses
`xterm` outside the sandbox, the live probe uses `xev`).

What is left of §15: the `window` and `clipboard` tools (they need the core's own resource tree and
selection owner, which is the next plumbing step), `keyboard type`'s clipboard method for characters
outside the keymap, and `pointer get`'s `window` field.

### 15.1 The tool surface

Six tools, each with an `action` where it has more than one job. Names follow the repo's short tool
naming (`bash`, `read`, `job_output`).

| Tool | Arguments | Returns |
|---|---|---|
| `screen_capture` | `file_path` (**required**, workspace-relative — no default: the caller names where the file goes), `region?: {x,y,width,height}`, `scale?: 0<x≤1` (the spec's `source`/`window`/`cursor`/`format` variants are not implemented yet) | a session attachment (the image) plus `{width,height,scale,frame_seq,source_kind,screen_started,cursor:true,bytes}`. The operator sees the same picture the agent did. |
| `pointer` | `action: "get"\|"move"`, `x?,y?`, `relative?: bool`, `window?: <id>` (window-relative), `clamp?: bool` (default true) | for `get`: `{x,y,screen:{width,height},window:{id,name,class}\|null,buttons:[…down…]}`; for `move`: the resulting position + whether it was clamped |
| `mouse` | `action: "click"\|"down"\|"up"\|"scroll"`, `button?: "left"\|"middle"\|"right"\|1..9`, `count?: n`, `interval_ms?`, `direction?: "up"\|"down"\|"left"\|"right"` (scroll), `amount?: n` (scroll notches), `at?: {x,y}` (move first), `modifiers?: "ctrl+shift"`, `hold_ms?` | what was injected: button(s), coordinates used, modifiers held, click count |
| `keyboard` | `action: "key"\|"type"`, `keys?: "ctrl+shift+t"` or `["ctrl+c","alt+F4"]`, `text?: "…"`, `delay_ms?: n`, `method?: "auto"\|"keysym"\|"clipboard"`, `window?: <id>`, `clear_modifiers?: bool` (default true) | `{sent, method_used, text?, untypeable:[…], clipboard_previous?}` |
| `window` | `action: "list"\|"find"\|"active"\|"geometry"\|"info"\|"focus"\|"activate"\|"move"\|"resize"\|"raise"\|"close"\|"kill"\|"map"\|"unmap"`, plus the action's own fields (`name?`, `class?`, `pid?`, `only_visible?: bool`, `max_depth?`, `id?`, `x?,y?`, `width?,height?`, `first?: bool`) | `list`/`find`: `[{id,name,class,pid,geometry,mapped,focused,depth}]`; `geometry`: `{x,y,width,height,border,screen,mapped}`; `info` (no id): `{display,width,height,depth,viewers,focused_window,pointer}`; the mutating actions return the new state |
| `clipboard` | `action: "get"\|"set"`, `selection?: "clipboard"\|"primary"` (default clipboard), `text?` | `{selection,text,owner}` — we own the selection in our own server, so `set` is bookkeeping and `get` reads the current owner |

### 15.2 Full xdotool parity

Every command `xdotool --help` lists, mapped. "N/A" rows are deliberate, with the reason.

| xdotool | Our tool call | Notes |
|---|---|---|
| `mousemove`, `mousemove_relative` | `pointer move` (`relative`) | direct pointer-state injection; crossings and grabs are computed by the core |
| `getmouselocation` | `pointer get` | also returns the window under the pointer and the buttons held |
| `click` | `mouse click` (with `count`, `interval_ms`, `at`, `modifiers`) | buttons 1/2/3 and 8/9 pass through as-is |
| `mousedown`, `mouseup` | `mouse down` / `mouse up` | with stuck-button safety on stop (§15.4) |
| *(no xdotool equivalent)* | `mouse scroll` | xdotool users click buttons 4/5; ours is explicit but injects the same buttons, and can scroll horizontally (6/7) |
| `key`, `keydown`, `keyup` | `keyboard key` (`action: key\|down\|up`) | XKB-aware: layout group, modifier order, `clear_modifiers` |
| `type` | `keyboard type` | Unicode-aware; reports the method used and anything it could not deliver (§15.3) |
| `search` | `window find` | regex/substring on name/class/role, `only_visible`, `max_depth`, `pid`; walks **our** window tree, no round trips |
| `getactivewindow`, `getwindowfocus` | `window active` / `window find {focused:true}` | focus is our own core state |
| `getwindowname` | `window info {id}` / in any `window` result | `name` and `class` are already in every window record |
| `getwindowpid` | `window info {id}` | from `_NET_WM_PID` when the client sets it, else `null` |
| `getwindowgeometry` | `window geometry` | `--shell`-style fields are just the JSON keys |
| `getdisplaygeometry` | `window info` (no id) | `{display,width,height,depth}` |
| `set_window` | *(no equivalent — windows are addressed per call)* | every window action takes `id`; implicit "current window" state is a footgun |
| `windowactivate`, `windowfocus` | `window activate` / `focus` | no WM exists here: activate = `XSetInputFocus` + raise; `_NET_ACTIVE_WINDOW` is sent only if a WM is listening (§15.5) |
| `windowmove`, `windowsize` | `window move` / `resize` | direct `ConfigureWindow`; the client is notified as usual |
| `windowraise` | `window raise` | |
| `windowmap`, `windowunmap` | `window map` / `unmap` | |
| `windowclose` | `window close` | `WM_DELETE_WINDOW` if the client advertises it, else `XKillClient` — the result says which |
| `windowkill` | `window kill` | `XKillClient`, unconditionally, for a wedged client |
| `windowreparent` | `window reparent` | rarely needed (no WM to fight); included for parity |
| `windowminimize` | `window minimize` | requires a WM to iconify; without one it returns `unsupported` with that reason rather than doing nothing silently |
| `selectwindow`, `behave`, `behave_screen_edge` | N/A | interactive/daemon behaviours; the agent is the actor here, and `window find` + a loop replaces them |
| `set_num_desktops`, `get_num_desktops`, `set_desktop`, `get_desktop`, `set_desktop_for_window` | N/A | X11 desktops are a WM concept; the session has one screen and no WM |
| `exec`, `spawn`, `sleep` | N/A | `bash` and the job tools already do this, under the sandbox |
| `record`, `play` | future `screen_record` | we hold every frame, so a recorder is a small addition; deliberately not in v1 |
| `getwindowname` (alias) | see above | |
| *(no xdotool equivalent)* | `clipboard get/set` | replaces `xclip`/`xsel`, which the agent would otherwise need as external tools |
| *(no xdotool equivalent)* | `screen_capture` | replaces `import`/`xwd`/`scrot`; returns an attachment, not a file path |

### 15.3 Typing text, honestly

Injecting arbitrary text into X11 is the one place where "just send keys" is not enough, so the
policy is explicit and the result always says what happened:

1. **`auto` (default):** each character is looked up in the current XKB keymap. If a keycode+modifier
   combination produces it, synthesize key events (with `clear_modifiers` first, so a chord from a
   previous call cannot leak). Latin/ASCII/German/French-layout text works this way.
2. **Unicode characters not in the keymap** are sent as the Unicode keysym (`0x01000000 | codepoint`),
   which GTK/Qt clients accept through their input method. If the client echoes the character back —
   observable, because we own the frame and the window's state — the call reports success.
3. **Fallback: `method:"clipboard"`** (decided, 14: allowed under `auto`, and it can be pinned with
   `method:"keysym"` or `HARNESS_DISPLAY_TYPE=keys-only`) — set the `CLIPBOARD` selection to the whole string and send
   `ctrl+v` to the target window. This is the reliable path for arbitrary Unicode and long text, and
   it is **never interleaved** with keysym typing (no half-typed strings). Because it clobbers the
   selection, the result includes `clipboard_previous` so the agent can restore it with
   `clipboard set`.
4. **What we do not do in v1:** input methods (XIM/ibus), compose/dead-key sequences, and predictive
   editors. `type_text` says which characters it could not deliver (`untypeable`) instead of silently
   dropping them.
5. **Into which window:** with no `window`, keys go to whatever holds the input focus. A screen with
   no window manager has no focus to give — X's default is `PointerRoot`, and a session's screen
   starts with the pointer on the root — so the **server** gives the keyboard to the application: a
   newly mapped top-level takes it, and a press gives it to the window under the pointer (§15.4,
   "Focus, because there is no window manager"). Typing into the application the agent just opened
   therefore needs no preparation, which is what a live run found missing (a model opened GNOME
   Calculator, typed `59*120`, and the calculator stayed blank: GTK ignores keys delivered to a
   window that is not focused). `window: <id>` uses `XSendEvent` for clients that accept synthetic
   events (some toolkits ignore them); the result says which route was used, because "the text did
   not appear" is otherwise indistinguishable from "the toolkit refused it".

### 15.4 Implementation notes (all in-process)

- **The pointer is part of the picture.** The screen composites a 12x19 arrow at the pointer into
  every frame it publishes and every capture it takes, and damages the two places a move covers — the
  one it left and the one it reached. The arrow is *not* drawn into the canvas, so it can never
  destroy what is under it, and the canvas stays exactly what the applications drew. The shape is
  ours, not the application's: XFIXES cursor shapes are still open (see "Still open").
- **Capture** reads the persistent frame (§7.7) — the same pixels the viewer gets — or, for
  `source:"window"`, the window's own drawable (COMPOSITE-aware), and reports the difference that
  matters: a screen capture includes whatever overlaps the window. The cursor is **composited by us**
  when `cursor:true`, because the frame itself does not contain it (§3.1); `cursor:false` is the
  exact frame, which is what the differential tests compare.
- **Pointer and buttons** inject into the core's pointer state: position, button state, motion
  history, crossings, implicit grabs and XInput2 state all follow the same path a real viewer's input
  takes (§5.3), so a client cannot tell agent input from viewer input — except that we tell the
  viewer: `CursorPos` and damage updates flow to connected viewers, which is how the operator watches
  the agent work.
- **Keys** go through the same keymap the core serves clients (`XKB`), so a client that remaps or
  switches layout sees the right thing.
- **The lock keys are locks.** Caps Lock and Num Lock **toggle** their modifier bit on the press and
  keep it (XKB's `LockMods`), and both are in the keymap the tools and the viewer send against —
  `Num_Lock` was missing from it entirely, so every press was dropped and the keypad stayed on
  navigation keys ("num lock is not working"). The keyboard tool names `Num_Lock`, `Caps_Lock` and
  `Scroll_Lock`; `pointer get` reports the latched bits.
- **Windows** are answered from our own resource/window tree: names, classes (`WM_CLASS`), roles,
  `_NET_WM_PID`, geometry, map state, focus. No X client connection exists anywhere in this path.
- **Safety:** every injected button and modifier is tracked; on tool error, on `Display::stop`, and on
  session teardown we **release everything we hold** (a stuck button or modifier would break the
  session), and the audit log records the release. A `hold_ms` that outlives the call is bounded.
- **No filesystem authority:** a capture becomes a session attachment (the path the upload/vision
  pipeline already uses); there is no path argument anywhere in these tools, because the sandbox —
  not the display — is what may touch files.
- **Session-scoped:** the tool group is registered per session with that session's `Display` handle
  (§6.1). A tool call can only ever reach the session's own screen; the host's `:0` is not addressable.
- **Auto-start:** a tool call against a session whose screen is not running starts it (the lazy
  behaviour the desktop pair had) rather than failing with "no screen". `screen_capture` says so in
  its result — `screen_started: true`, meaning the picture is the blank screen this call brought up
  and not a failed application — while the input tools record the start in the log, because their
  results describe the events that were injected.
- **No `fork`/`exec`:** the implementations take `&Display` and never spawn a process. A test asserts
  that a scripted sequence of every tool spawns no child (the same check the old `import`/`xdotool`
  path would fail).

- **Focus, because there is no window manager.** A session's screen has no WM, and X's default
  focus is `PointerRoot` (keys go to whatever is under the pointer — the root, on a screen that has
  just started). That left an application that had just been opened unable to receive a keystroke,
  and a toolkit is stricter still: **GTK ignores key events for a window that is not focused**, so
  "deliver it anyway" does not work. Our server therefore does the two things a window manager does
  and nothing else: a newly mapped **managed** top-level takes the input focus
  (`override_redirect` windows — menus, tooltips, drag icons — never do), and a button press gives
  the keyboard to the managed top-level it landed in. `PointerRoot` stays the revert target, and a
  client's own `SetInputFocus` is honoured until a window maps or someone clicks. This is a
  deliberate deviation from Xorg (which would drop the key); it is recorded in
  `third_party/yserver/PATCHES.md`.
- **The keys the tools can send are the keys the screen has.** `keyboard` names the lock keys, the
  arrows, the function keys **and the numeric keypad** (`KP_0`…`KP_9`, `KP_Multiply`, `KP_Add`,
  `KP_Subtract`, `KP_Divide`, `KP_Decimal`, `KP_Separator`, `KP_Equal`, `KP_Enter`), and it refuses a
  name the session's layout has no keycode for instead of injecting nothing and reporting `sent`
  (`xserver::input::has_keycode`). Two gaps found this way: the keypad was not in the table at all
  (a model asked for `["5","9","KP_Multiply","1","2","0","KP_Enter"]` and was told the names were not
  keys it knows), and `Scroll_Lock` was nameable but had no keycode on the screen.

### 15.5 What changes for the agent and the operator

- **`xdotool` keeps working** (decided, 16): XTEST is part of the X11 contract and exists in our core
  regardless, so the compatibility path costs nothing — it is simply not the preferred one.
- **The system prompt** gains a section describing these tools (the registry already has a
  tool-system-prompt mechanism) and says to prefer them over `xdotool`/`import`; `docs/running.md`
  and `docs/architecture.md` list them. `xdotool` inside the sandbox keeps working (XTEST in our
  server), so nothing breaks for an agent that ignores them — but the tools are cheaper, Unicode-safe
  and available when the binaries are not installed.
- **Window management:** our sessions have **no window manager**, so "activate" is focus + raise, and
  EWMH requests are sent only when a WM is present to receive them. Tools that only a WM can honour
  (`minimize`, desktops) return `unsupported` with the reason instead of pretending.
- **The operator sees everything**: a capture is a normal conversation attachment (image modal), and
  agent-driven pointer/keyboard events show up in the Tool box tab through damage + `CursorPos`. The
  viewer's *view-only* flag is about the viewer's input, never about the agent's (§5.3).

### 15.6 Where this lands in the rollout (§10)

| Stage | Tools that become possible |
|---|---|
| S1 | `screen_capture` (frame read), `pointer get`, `window list/find/active/geometry/info`, `clipboard get` |
| S2 | `mouse click/down/up/scroll`, `pointer move`, `window focus/activate/move/resize/raise/map/unmap/close/kill` |
| S3 | `keyboard key` (XKB), `keyboard type` (all three methods), `clipboard set`, `window reparent/minimize` (with their honest `unsupported` answers) |
| S4/S5 | nothing new to add — captures and clicks simply see and reach GL-presented frames, because they live in the same frame |

### 15.7 Tests and acceptance

- **Text round trip:** `keyboard type "exit\n"` into an `xterm` and assert the **process exits** (an
  observable end-to-end proof that the keystrokes reached the client, with no OCR and no screenshot
  heuristics); a second test types a string with a character outside the keymap and asserts the
  reported `method_used`/`untypeable` match what the client actually received.
- **Mouse round trip:** `mouse click` on a `gnome-calculator` button and assert the result through
  `screen_capture` + the differential oracle (§11) — the same recipe as today's live probe.
- **Windows:** `window find --name xterm` returns the id; `window resize` changes the geometry both in
  our answer and inside the sandbox (`xwininfo`); `window close` makes the client exit; a wedged
  client answers `window kill`.
- **Capture:** dimensions/format/scale/region; `cursor:false` equals the raw frame; a capture of a
  `source:"window"` reports the window's own size; the attachment is retrievable by the front end.
- **Safety:** a failed call after `mouse down` leaves no button held (assert the pointer state);
  `Display::stop` releases everything.
- **No external process:** a scripted sequence of every tool spawns no child process, and no X client
  connection is opened by the tool path (the whole point).

## 16. References

- `yserver` — [repository](https://github.com/joske/yserver),
  [high-level design](https://raw.githubusercontent.com/joske/yserver/master/docs/high-level-design.md).
  The sizes and structure in §4.1 were read from the repository the day this spec was written:
  `crates/yserver-core/src/backend/{mod,trait_def,recording}.rs`, `core_loop/`, `transport.rs`,
  `xauth.rs`, `host_x11/`, `crates/yserver/src/kms/`.
- `pixman` `Image::from_slice_mut` — [docs](https://docs.rs/pixman/latest/pixman/struct.Image.html).
- RFB 3.8 — [RFC 6143](https://datatracker.ietf.org/doc/html/rfc6143).
- noVNC requirements in §5.1 — read from `frontend/node_modules/@novnc/novnc` (`core/rfb.js`,
  `core/encodings.js`, `core/websock.js`).
- `rustvncserver` — [docs](https://docs.rs/rustvncserver/latest/rustvncserver/),
  [server.rs](https://docs.rs/rustvncserver/latest/src/rustvncserver/server.rs.html);
  `rfb-encodings` — [repo](https://github.com/rustvnc/rfb-encodings).
- Xvfb `-fbdir` and the xwd file format — local `Xvfb(1)` (FILES) and `X11/XWDFile.h`; the field
  values in §3.1 are measured on this host.
- GL probes (§4.6): `temp/fbdir-probe/window_gl.py` (EGL/GLES) and
  `temp/fbdir-probe/window_glx.py` (GLX) — scratch, not committed.
- Reproductions: `temp/fbdir-probe/probe.py` (Xvfb framebuffer, damage and encoding numbers),
  `temp/real-model-test/frontend_probe.py` (headless Chromium + noVNC), `temp/desktop-session-probe/`
  (per-session screens) — scratch, not committed.
