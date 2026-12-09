# Third-party licenses

This directory holds the license texts for the third-party software the release tarball
redistributes, plus the inventory below. The harness itself is MIT; see `../LICENSE`.

The tarball carries this directory as `LICENSES/`: this file is `LICENSES/README.md`, and each
text sits beside it. The same files are kept here in the source repository so a release can be
audited without building anything.

## The harness itself — MIT

`bin/handyman-harness`, `bin/handyman-cert`, `bin/handyman`, `bin/handyman-certificates`,
`bin/install-system-deps.sh` and `bin/scripts/*` are built from the handyman-harness project this
tarball's `VERSION` names. They are licensed under the MIT License; the full text ships with the
tarball as `LICENSE` (and is `../LICENSE` in this repository).

## QEMU — GPL-2.0-only

`bin/qemu-system-*`, `bin/qemu-img` and `share/qemu/*` are QEMU **11.1.1**, built from the official
release tarball:

- source: <https://download.qemu.org/qemu-11.1.1.tar.xz>
- SHA-256: `079ffbff8a7111bbc89022107cbabf3bbfd614d5fc9d7cc675991196aca12482`

QEMU is free software under the GNU General Public License, version 2. The complete corresponding
source is the tarball above, unmodified — `scripts/download-build-install-qemu.py` in the project
repository downloads exactly that file, verifies that digest, and builds it with the flags it
records. QEMU's own `COPYING` and `LICENSE` files ship as `QEMU-COPYING` (the GPL-2.0 text) and
`QEMU-LICENSE` (QEMU's note on the separate emulator and firmware licenses); the firmware licenses
are also recorded in QEMU's `pc-bios` source tree in that archive.

## BuildKit — Apache-2.0

`bin/buildkitd`, `bin/buildctl` and `bin/buildkit-runc` are the upstream BuildKit release
**v0.33.0**:

- source: <https://github.com/moby/buildkit/releases/download/v0.33.0/buildkit-v0.33.0.linux-amd64.tar.gz>
- SHA-256: `b6242896d343100808dcbe37565caf381e0a444a6a83d7255926bb1519248ead`
- source code: <https://github.com/moby/buildkit/tree/v0.33.0>

Licensed under the Apache License, Version 2.0; a copy ships as `BUILDKIT-LICENSE`. Upstream
v0.33.0 does not carry a separate `NOTICE` file.

## yserver — MIT

The vendored X server core in `third_party/yserver` (upstream <https://github.com/joske/yserver>,
pinned commit `61fec18ab92d7fbbe2fc351c50abf691a3baf7a5`) is MIT, copyright (c) 2026 Jos Dehaes.
A copy of its license ships as `YSERVER-LICENSE`.

## Rust and npm dependencies

The server binary links the crates pinned in `Cargo.lock`; the embedded frontend is built from the
packages pinned in `frontend/package-lock.json`. Those packages are used under their own licenses
(predominantly MIT and Apache-2.0), which their source distributions carry. The lockfiles are the
authoritative list of the versions a release was built from.

## Installed from the distribution, not shipped here

The runtime installer brings in `rootlesskit`, `slirp4netns` (both Apache-2.0), `swtpm`
(BSD-2-Clause), `uidmap` (shadow-utils, BSD-3-Clause), the X keyboard database, DejaVu fonts, and
the shared libraries the bundled binaries link. Those are the distribution's packages, under the
distribution's licenses, and they are not redistributed in this tarball.
