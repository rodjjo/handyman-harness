# AGENTS.md

Entry point for AI agents (and humans) working in this repository.

## Use `temp/` for scratch work

`temp/` at the project root is the scratch space for build caches, downloaded artifacts,
probes, and intermediate files. It is git-ignored; never commit anything from it.

Some sandboxes wipe `/tmp` between commands. If yours does, keep anything that must survive a
command under `temp/` instead.

## Build the frontend before Rust

`harness-httpd` embeds `frontend/build` at compile time (`include_dir!`). Building Rust before
the frontend exists fails to compile.

```sh
make build-frontend    # or: cd frontend && npm install && npm run build
cargo build
```

`make system-test` does both in the right order. `make build` assumes the frontend has
already been built.

## Toolchain and caches

- `make` uses `rustc` from `PATH` and Cargo's default home. If your sandbox makes `~/.cargo`
  read-only, point Cargo at a writable directory:

  ```sh
  CARGO_HOME="$PWD/temp/cargo" cargo build
  ```

  The Makefile detects a read-only `~/.cargo` and falls back to `temp/cargo` automatically.
- If `~/.npm` is read-only, pass a writable cache:

  ```sh
  npm install --cache "$PWD/temp/npm-cache"
  ```

  The Makefile and `scripts/system-test.sh` already do this when needed.
- Do not remove `temp/` from `.gitignore`.

## Running and testing

- The server is TLS-only. Run `cargo run --bin handyman-cert` once to create the pair it looks
  for (`temp/harness-db/tls`), or use `make run` / `make client-cert`.
- `scripts/system-test.sh` uses `SYSTEM_TEST_PORT` (default `8137`), not an ambient `PORT`.
- Full integration tests need Docker, QEMU, KVM, and Linux namespaces; see `docs/testing.md`.

## Internet access

Network access is available. Prefer a maintained crate or npm package over reimplementing a
library that already exists.

## Bugs

When you fix a bug, add a regression test. Record user-visible behaviour in
`docs/regression-coverage.md`.
