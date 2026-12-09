#!/usr/bin/env bash
# generate-dist.sh — assemble the release tarball an operator unpacks into `~/handyman-harness`.
#
# The tarball is self-contained on purpose: the server (with the front end compiled into it), the
# certificate helper, the QEMU the machines run on, the pinned BuildKit release, the runtime installer
# and the launcher all live inside it, laid out the way the programs find their own data — QEMU resolves
# its data directory relative to its own executable (`<root>/bin/../share/qemu`, measured), and the
# launcher resolves the deployment from its own path. Nothing on the target compiles, and nothing on the
# target downloads a program.
#
#   scripts/generate-dist.sh --version 0.1.66 --qemu target/qemu --buildkit target/buildkit
#
# The inputs are built by the Makefile (`make build-qemu`, `cargo build --release`, and
# `scripts/fetch-buildkit.sh`); this script only stages, orders and archives them, so it can be run
# again after any one of them changed.
set -euo pipefail

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
version=""
qemu_dir=""
buildkit_dir=""
release_dir="$ROOT/target/release"
out_dir="$ROOT/target/dist"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || { echo "generate-dist.sh: --version needs a value" >&2; exit 2; }
            version="$2"
            shift 2
            ;;
        --qemu)
            [ "$#" -ge 2 ] || { echo "generate-dist.sh: --qemu needs a directory" >&2; exit 2; }
            qemu_dir="$2"
            shift 2
            ;;
        --buildkit)
            [ "$#" -ge 2 ] || { echo "generate-dist.sh: --buildkit needs a directory" >&2; exit 2; }
            buildkit_dir="$2"
            shift 2
            ;;
        --release-dir)
            [ "$#" -ge 2 ] || { echo "generate-dist.sh: --release-dir needs a directory" >&2; exit 2; }
            release_dir="$2"
            shift 2
            ;;
        --out-dir)
            [ "$#" -ge 2 ] || { echo "generate-dist.sh: --out-dir needs a directory" >&2; exit 2; }
            out_dir="$2"
            shift 2
            ;;
        -h | --help) usage; exit 0 ;;
        *)
            echo "generate-dist.sh: unknown option '$1' (try --help)" >&2
            exit 2
            ;;
    esac
done

for required in version qemu_dir buildkit_dir; do
    if [ -z "${!required}" ]; then
        echo "generate-dist.sh: --${required//_/-} is required" >&2
        exit 2
    fi
done

case "$(uname -m)" in
    x86_64 | amd64) arch=amd64 ;;
    aarch64 | arm64) arch=arm64 ;;
    *)
        echo "generate-dist.sh: no name for this architecture ($(uname -m))" >&2
        exit 2
        ;;
esac

# The **directory inside the tarball** is `handyman-harness` and carries no version: unpacking it into
# `$HOME` gives the deployment at `~/handyman-harness`, which is where every path in the README and the
# launcher's own `$ROOT` expect it. The **version is in the file name**, and `--upgrade` replaces the
# programs in place while keeping `database/`.
name="handyman-harness"
tarball_name="handyman-harness-$version-$arch"
stage="$out_dir/$name"

# Everything the tarball must have, checked **before** anything is copied: a bundle that quietly misses
# its QEMU is the one failure worth being loud about, because the whole point of the bundle is that the
# target has none.
for required in \
    "$release_dir/handyman-harness" \
    "$release_dir/handyman-cert" \
    "$release_dir/harness-sandbox-exec" \
    "$release_dir/harness-container-exec" \
    "$release_dir/harness-buildkit-launcher" \
    "$qemu_dir/bin/qemu-system-x86_64" \
    "$qemu_dir/bin/qemu-img" \
    "$qemu_dir/share/qemu/keymaps" \
    "$buildkit_dir/bin/buildkitd" \
    "$ROOT/packaging/handyman" \
    "$ROOT/packaging/handyman-certificates" \
    "$ROOT/install-system-deps.sh" \
    "$ROOT/scripts/kvm-access.sh" \
    "$ROOT/scripts/sandbox-network.sh" \
    "$ROOT/scripts/fetch-buildkit.sh"; do
    if [ ! -e "$required" ]; then
        echo "generate-dist.sh: $required is missing — build it first (see 'make generate-dist')" >&2
        exit 1
    fi
done

echo "generate-dist: staging $name"
rm -rf "$stage"
mkdir -p "$stage/bin/scripts" "$stage/share/qemu" "$stage/database"

# The programs. `-a` keeps the `qemu-system-ppc64le -> qemu-system-ppc64` symlink a symlink.
install -m 0755 "$release_dir/handyman-harness" "$stage/bin/handyman-harness"
install -m 0755 "$release_dir/handyman-cert" "$stage/bin/handyman-cert"
install -m 0755 "$ROOT/packaging/handyman" "$stage/bin/handyman"
install -m 0755 "$ROOT/packaging/handyman-certificates" "$stage/bin/handyman-certificates"
install -m 0755 "$ROOT/install-system-deps.sh" "$stage/bin/install-system-deps.sh"
# The **helpers the server runs itself**. These are not optional: the server looks for each one *next to
# its own binary* (`current_exe()`), so a tarball that ships only the server would install cleanly and
# then refuse its first machine with "harness-sandbox-exec was not found next to the server binary" —
# measured, which is why they are required above and asserted in `make dist-check`.
install -m 0755 "$release_dir/harness-sandbox-exec" "$stage/bin/harness-sandbox-exec"
install -m 0755 "$release_dir/harness-container-exec" "$stage/bin/harness-container-exec"
install -m 0755 "$release_dir/harness-buildkit-launcher" "$stage/bin/harness-buildkit-launcher"
for script in kvm-access.sh sandbox-network.sh fetch-buildkit.sh; do
    install -m 0755 "$ROOT/scripts/$script" "$stage/bin/scripts/$script"
done

# The bundled QEMU: every `qemu-system-*` (with the ppc64le symlink), `qemu-img`, and QEMU's own data —
# which QEMU finds as `<bindir>/../share/qemu`, so it must sit exactly here.
for binary in "$qemu_dir"/bin/qemu-system-* "$qemu_dir"/bin/qemu-img; do
    [ -e "$binary" ] || continue
    cp -a "$binary" "$stage/bin/"
done
cp -a "$qemu_dir/share/qemu/." "$stage/share/qemu/"

install -m 0755 "$buildkit_dir/bin/buildkitd" "$stage/bin/buildkitd"
install -m 0755 "$buildkit_dir/bin/buildctl" "$stage/bin/buildctl"
install -m 0755 "$buildkit_dir/bin/buildkit-runc" "$stage/bin/buildkit-runc"

install -m 0644 "$ROOT/packaging/README.md" "$stage/README"
install -m 0644 "$ROOT/LICENSE" "$stage/LICENSE"
# The third-party texts and their inventory. A directory, not one file: QEMU's COPYING and
# LICENSE are separate, and the inventory names the file each section refers to.
install -d "$stage/LICENSES"
for file in README.md QEMU-COPYING QEMU-LICENSE BUILDKIT-LICENSE YSERVER-LICENSE; do
    install -m 0644 "$ROOT/licenses/$file" "$stage/LICENSES/$file"
done
printf '%s\n' "$version" >"$stage/VERSION"

# The deployment's own state lives here, and it is the operator's: the tarball ships the directory
# empty, with nothing in it to overwrite a database that is already there.
chmod 700 "$stage/database"
: >"$stage/database/.keep"

echo "generate-dist: archiving $tarball_name.tar.gz"
tarball="$out_dir/$tarball_name.tar.gz"
rm -f "$tarball"
# `--sort=name` and a fixed owner make the archive reproducible; extracting as a user gives the user's
# ownership either way, which is what an install into `$HOME` wants.
tar --sort=name --owner=0 --group=0 --numeric-owner -czf "$tarball" -C "$out_dir" "$name"
(cd "$out_dir" && sha256sum "$tarball_name.tar.gz" >"$tarball_name.tar.gz.sha256")

echo
echo "generate-dist: $(du -h "$tarball" | cut -f1)  $tarball"
echo "  $(cat "$out_dir/$tarball_name.tar.gz.sha256")"
echo
echo "install it on a machine with:"
echo "  tar xzf $tarball_name.tar.gz -C ~ && ~/handyman-harness/bin/install-system-deps.sh && handyman"
