# Our changes to the vendored `yserver` snapshot

Everything here is a local edit on top of commit `61fec18ab92d7fbbe2fc351c50abf691a3baf7a5` (see
`UPSTREAM`). A rebase re-applies this list; nothing else in the tree is ours.

## 2026-09-19 — trim the XDMCP service (spec §4.2, `TRIM.md`)

| File | Change |
|---|---|
| `crates/yserver-core/src/core_loop/xdmcp.rs` | **deleted** (1222 lines) |
| `crates/yserver-protocol/src/xdmcp/` | **deleted** (3 files) |
| `crates/yserver-core/src/core_loop/mod.rs` | the module selection is unconditional: `#[path = "xdmcp_stub.rs"] pub mod xdmcp;`, and the `#[cfg(feature = "xdmcp")] pub use xdmcp::{XdmcpMode, XdmcpSetup};` line is gone. The stub keeps the same API, so `run.rs` and friends stay free of `cfg`. |
| `crates/yserver-core/Cargo.toml` | `xdmcp = ["yserver-protocol/xdmcp"]` removed from `[features]` |
| `crates/yserver-protocol/Cargo.toml` | `xdmcp = []` removed from `[features]` |
| `crates/yserver-protocol/src/lib.rs` | `#[cfg(feature = "xdmcp")] pub mod xdmcp;` removed |

Verification for a rebase: `cargo check -p yserver-core` **and** `cargo test --no-run` must both be
green with zero warnings. Anything that references `xdmcp::XdmcpMode`/`XdmcpSetup` or
`yserver_protocol::xdmcp::*` outside a `#[cfg(feature = "xdmcp")]` block is a rebase conflict to
resolve by re-trimming, not by restoring the feature.

## Not a patch, but ours

`../Cargo.toml` (the vendored workspace root) is written by us rather than copied: it keeps
upstream's package metadata, members and lints, and drops the `yserver` binary crate's GPU
dependencies. See its header comment.

## 2026-09-19 — keys propagate up from a `PointerRoot` focus (key_fanout.rs)

`focused_walk_target` walked from the deepest window under the pointer up the ancestor chain, but
**stopped at the focus window**. With `PointerRoot` — the default focus of a bare server, and what a
session has (there is no window manager) — the focus *is* that deepest window, so the walk stopped at
the window it started from: if that leaf selected nothing, the key went nowhere. That is exactly what
toolkit child windows are, and it is not what Xorg does: `DeliverFocusedEvent` propagates a key from
the pointer window up the ancestors until a client has selected it.

Measured before the fix: the viewer's and the tools' keys were dropped whenever the pointer was over
such a child (`xev`'s inner event box), while a click at the same spot was delivered — buttons take a
different path. After it, the walk only stops at the focus when the focus is a *different* window
(the explicit-focus case). Regression test: `xserver_input.rs::a_viewers_keystroke_...` types into
both an outer window and its non-selecting child.

## 2026-09-19 — a stopped server disconnects its clients (run.rs, process_disconnect.rs)

| File | Change |
|---|---|
| `crates/yserver-core/src/core_loop/process_disconnect.rs` | new `shutdown_clients(state)`: shut down every established client's socket (`Shutdown::Both` on its writer clone) and send its reader `ReaderControl::Shutdown`, then clear the map |
| `crates/yserver-core/src/core_loop/run.rs` | the `Message::Shutdown` arm calls it after `setup_thread::shutdown_all` |

`Message::Shutdown` tore down connections still in the *handshake* (the setup registry) and then
returned. Every client **past** the handshake has a reader thread holding a clone of its stream, so
those threads stayed parked in `read()` until the process exited: the peer never saw `EOF`, kept
running against a server that no longer existed, and the reader threads and their fds stayed with the
process.

That is invisible in upstream's own life cycle — its server *is* the process — but not in ours: the
in-process backend stops **one** screen while the harness keeps running (a deleted session, a
workspace having its desktop switched off, and the operator's Stop button, which stops a session's
screen). Live, before the fix: a session was asked for `gnome-calculator` as a background job, the
operator stopped the session, the screen stopped and its runtime directory went away — and the
application, and the job that started it, went on forever. Regression test:
`harness-display/tests/xserver_shutdown.rs::stopping_the_server_disconnects_a_connected_client`
(spawns `xev`, waits for its handshake banner, stops the server, requires the client to exit; it was
red without this patch).

A *reset* is a different path and keeps the process, so it still goes through
`process_disconnect_reporting` per client to free resources; `shutdown_clients` deliberately does
none of that bookkeeping, because the whole `ServerState` is dropped immediately after it.


## 2026-09-19 — a screen with no window manager gives an application the keyboard (process_request.rs, pointer_fanout.rs)

| File | Change |
|---|---|
| `crates/yserver-core/src/core_loop/process_request.rs` | `handle_map_window`: a newly mapped **managed top-level** (root child, viewable, not `override_redirect`) takes the core input focus (`emit_core_focus_transition` + `revert_to: RevertToPointerRoot`), and `handle_xtest_request`: fake keys carry the keyboard's modifier state, from the new `xtest_modifier_state` |
| `crates/yserver-core/src/core_loop/pointer_fanout.rs` | new `take_keyboard_for_click`: a `ButtonPress` gives the keyboard to the managed top-level it landed in |

**The focus.** X's default focus is `PointerRoot`: a key goes to whatever is under the pointer, and a
screen that has just started has its pointer at (0,0) — the root. A session's screen has no window
manager, so nothing ever moved the keyboard: an application that had just been opened received no
keystroke at all. Measured live: a model opened GNOME Calculator and typed `59*120`, and the
calculator stayed blank while the `keyboard` tool reported six keystrokes sent. Delivering anyway is
not enough either — **GTK ignores key events for a window that is not focused**, so the whole screen
is unusable for typing until something sets a real focus. The server now does the minimum a window
manager does, and only for windows one manages: a new top-level takes the keyboard (`focus new
windows`), and a press gives it to the top-level it landed in (`click-to-focus`); a menu, a tooltip
or a drag icon (`override_redirect`) never takes it, and `PointerRoot` is still the revert target
when the focused window goes away. An explicit `SetInputFocus` from a client is honoured until a new
window maps or someone clicks.

**The modifiers.** `XTEST FakeInput` is a *producer*: Xorg runs a client's fake key through the same
pipeline as a physical one, so a fake Shift press updates the modifier state and the next fake key
reports it. We handed every fake key on with `state: 0`, so every modifier a client injected with
XTEST vanished — measured: `xdotool type '59*120'` typed `598120` (on the US layout `*` is Shift+8)
and `xdotool key ctrl+a` typed a plain `a`. The mask is now every modifier keycode currently down,
read through the modifier map clients are served, from the bitmap the key fanout already keeps for
`QueryKeymap` (`state.keys_down`). XTEST-injected **lock** keys (Caps Lock, Num Lock) still do not
latch: a lock needs the XKB behaviour, and the harness's own `keyboard` tool models them on the
producer side (`xserver::input::LOCKS`).

Regression tests: `harness-display/tests/xserver_input.rs` —
`an_application_that_has_just_opened_receives_a_keystroke_without_the_pointer_on_it` (red without
the map rule), `clicking_a_window_gives_it_the_keyboard` (red without the click rule, and it pins
that the *other* window no longer sees the keystroke), and the `shift+8`-is-an-asterisk assertion in
`xtest_input_from_a_command_reaches_the_application` (red without the modifier fix).
