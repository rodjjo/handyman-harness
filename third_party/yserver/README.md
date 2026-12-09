# `third_party/yserver` — the vendored X server core

This is the fork snapshot `specs/harness-display.md` §4.2 decided on: the two `yserver` crates we
build on, copied into our tree so we can **optimize them as we go** (the upstream project is MIT,
very active, and its protocol core is exactly the starting point we wanted for `harness-display`).

| | |
|---|---|
| Upstream | <https://github.com/joske/yserver> |
| Pinned commit | `61fec18ab92d7fbbe2fc351c50abf691a3baf7a5` (2026-09-18) — recorded in `UPSTREAM` |
| Vendored | `crates/yserver-protocol`, `crates/yserver-core`, `taken-from-kms/xkb.rs`, `LICENSE` |
| Not vendored | `crates/yserver` (the backends: DRM/KMS + Vulkan + libinput, ~137k lines — spec §4.4) |
| Removed | the XDMCP service and its wire codec (`TRIM.md`) |
| Kept despite the trim list | `nested.rs` and `host_x11/`, because the core's input model is written against them (`TRIM.md` explains, with the counts) |

It is an **independent cargo workspace** (`Cargo.toml` here), and our root workspace `exclude`s it,
so `cargo test --workspace` at the repository root does not build 133k lines of X server unless
something depends on it. From S1b `harness-display` depends on `yserver-core` **by path**, at which
point it builds into our own `target/` like any other dependency.

## Working in here

```bash
# From this directory. If your cargo home is read-only (some sandboxes), prefix the
# commands with CARGO_HOME=../../../temp/cargo — see the root AGENTS.md.
cargo check -p yserver-core
cargo test  --no-run
```

Upstream ships an X.Org test suite (`xts5`) and `rendercheck` runbook; `specs/harness-display.md`
§11 adopts them as the S2/S3 conformance bar, but they are a manual/CI step (they need packages we
cannot install here — §13 P8).

## Changing the fork

1. Make the change as an ordinary commit in our repository (that is the point of vendoring).
2. Record it in `PATCHES.md` — what changed and why — so a rebase can re-apply it.
3. If it is generic (an upstream-worthy fix, an offscreen backend), keep it shaped like an upstream
   change: §4.2 wants those sent back after S2, which permanently reduces the rebase cost.
4. Rebase quarterly, or on demand when a fix we want lands upstream (§13, decision 8):
   copy the new snapshot over `crates/` + `taken-from-kms/`, update `UPSTREAM`, re-apply
   `TRIM.md` and `PATCHES.md`, and run the checks above.
