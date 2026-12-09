# Contributing

Thanks for helping. This project is a Rust workspace with a React frontend.

## Before you start

- Rust 1.88 or newer and Node.js 18 or newer.
- The system packages the build links: a C compiler, `cmake`, `pkg-config`, and the
  development packages of **fontconfig**, **freetype2**, and **libxkbcommon**. QEMU,
  `swtpm`, `uidmap`, and the X keyboard database are needed only for the VM,
  container, and display features.
- `./install-system-deps.sh --check` reports what is missing without changing
  anything.

## Build and test

The frontend is embedded into the server at compile time, so build it first:

```sh
make build-frontend
cargo build
```

Run the suites:

```sh
cd frontend && npm test     # Vitest
cargo test --workspace      # Rust unit and integration tests
make system-test            # end-to-end HTTP test
```

Some Rust integration tests need Docker, QEMU, KVM, unprivileged user namespaces, or
the display libraries. They are documented in [docs/testing.md](docs/testing.md); a
plain `cargo test --workspace` may skip or refuse the ones this host cannot run.

## Style

- Match the surrounding code. The tree is not rustfmt-formatted and there is no
  formatting gate; do not reformat unrelated code in a functional change.
- Keep a change focused, add a test for a bug fix, and record user-visible behaviour
  in [docs/regression-coverage.md](docs/regression-coverage.md).
- Comments explain *why*; a test name should say what it pins.

## Pull requests

- Describe the behaviour, not only the files touched.
- Link the issue if there is one.
- Include the commands you ran and their result.
- By submitting a pull request you agree that your contribution is licensed under the
  [MIT license](LICENSE).

This project follows the [Code of Conduct](CODE_OF_CONDUCT.md).
