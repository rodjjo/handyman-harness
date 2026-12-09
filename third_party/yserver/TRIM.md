# What we trimmed, what we kept, and why

`specs/harness-display.md` §4.2 planned to "delete what we never enable: XDMCP and the TCP
listener, `nested.rs`/`host_x11/` (the old drawing backend)". Measuring the tree before cutting
changed that plan, and this file records the result so a rebase does not re-litigate it.

## Trimmed

| What | Size | Why it was safe |
|---|---|---|
| `crates/yserver-core/src/core_loop/xdmcp.rs` | 1222 lines, 48 KiB | It was entirely behind `#[cfg(feature = "xdmcp")]`, and the crate compiled against `xdmcp_stub.rs` (99 lines, the same API) with the feature off. Selecting the stub unconditionally is a `core_loop/mod.rs` edit, not a rewrite — see `PATCHES.md`. |
| `crates/yserver-protocol/src/xdmcp/` | 3 files, 164 KiB | Only the service above used it; nothing in `yserver-core` reaches the protocol's XDMCP types outside `#[cfg(feature = "xdmcp")]` blocks. |
| the `xdmcp` cargo feature (both crates) | — | With the code gone, the feature only produced a `cfg` warning (`unexpected cfg condition value: xdmcp`). |

Result: `cargo check -p yserver-core` and `cargo test --no-run` are green in this tree, with **zero
warnings**, on rustc 1.98.1 (edition 2024).

## Kept — and why the plan changed

| What | Coupling we measured | Decision |
|---|---|---|
| `crates/yserver-core/src/core_loop/host_x11/` | Imported by **11 files** outside itself: `core_loop/{pointer_fanout,key_fanout,process_request,fanout,run,message}.rs`, `server.rs`, `lib.rs`, `backend/{trait_def,recording}.rs` — e.g. `pointer_fanout` takes `HostPointerEvent`/`HostXidMap`/`PointerEventKind` as its input vocabulary. | **Keep.** This is the core's *current* input model, not dead weight: it is live code that our `FramebufferBackend` will replace in S1b/S2. Deleting it first would mean rewriting the input model before we have a replacement. |
| `crates/yserver-core/src/nested.rs` | **139 references** from the rest of the core, including real calls (`crate::nested::shape_kind_is_set`, `XF86VIDMODE_FIRST_ERROR`/`MAJOR_OPCODE`) — the pre-refactor request handler's helpers that `process_request.rs` still uses. | **Keep** for the same reason, and revisit when our backend lands. |
| `Transport::Tcp` (`transport.rs`, a few match arms in `core_loop/run.rs`) | Small, and inert unless a TCP listener is bound — which our launcher never does: our server listens on a **pathname socket inside the session's runtime directory** (spec §7.3). | **Keep the enum, never bind it.** Trimming it would touch the poller and listener setup for no functional gain; recorded here so nobody wonders why the variant is still there. |

## Taken from outside the core

`taken-from-kms/xkb.rs` — the **keymap compiler** (spec §13, decision 6). Upstream it lives in the
KMS backend, but it is pure keymap code (`xkbcommon`: `Keymap`, `State`, keycode bounds, the XKB
wire layout of `KeySymMap`/`KeyTypes`/`KeyBehaviors`) with no GPU in it. `harness-display` wires it
into `FramebufferBackend` at S1b; `xkb-data` on the host (`/usr/share/X11/xkb`) is the runtime
prerequisite, and `libxkbcommon` is present on both target releases.
