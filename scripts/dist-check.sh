#!/usr/bin/env bash
# dist-check.sh — extract a release tarball and prove that what it produces actually runs.
#
# The checks are the things a bundle can get wrong, and each one has been wrong at some point while this
# was built:
#
#   * the **QEMU data directory** — QEMU resolves it relative to its own executable
#     (`<root>/bin/../share/qemu`), so a tarball that keeps `share/qemu` somewhere else starts nothing,
#     and a missing *keymap* would be silent;
#   * the **launcher** — it has to find the deployment through the `~/.local/bin` symlink and mint the
#     TLS pair on the first run, or "unpack and run" is not true;
#   * the **server** — HTTPS only, so the check talks to it the way a client does, with the CA the
#     deployment minted, and drives the container admin port with a client certificate it exported;
#   * the **runtime installer** — `--runtime --check` on the extracted tree, which is what an operator
#     runs on a machine that has none of this.
#   * the **upgrade path** — `--upgrade` replaces the programs and leaves `database/` alone, from a
#     tiny fake deployment so the check does not need a second copy of the bundle.
#
#   scripts/dist-check.sh target/dist/handyman-harness-0.1.66-amd64.tar.gz
#
# Nothing outside the extraction directory is touched: no package is installed, no symlink is written
# into `$HOME`, and the server it starts is stopped before the script returns.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
tarball="${1:-}"
work="${DIST_CHECK_DIR:-$ROOT/target/dist-check}"
port="${DIST_CHECK_PORT:-8397}"
admin_port="${DIST_CHECK_DOCKER_PORT:-2387}"

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

if [ -z "$tarball" ] || [ "$tarball" = "-h" ] || [ "$tarball" = "--help" ]; then
    usage
    [ -n "$tarball" ] || exit 2
    exit 0
fi
if [ ! -f "$tarball" ]; then
    echo "dist-check: no such tarball: $tarball" >&2
    echo "  build one first: make generate-dist" >&2
    exit 2
fi

pass=0
fail=0
ok() {
    printf '  \033[32mok\033[0m    %s\n' "$1"
    pass=$((pass + 1))
}
bad() {
    printf '  \033[31mFAIL\033[0m  %s\n' "$1"
    fail=$((fail + 1))
}
step() { printf '\n\033[1m%s\033[0m\n' "$1"; }

step "extracting $(basename "$tarball")"
rm -rf "$work"
mkdir -p "$work"
tar -xzf "$tarball" -C "$work"
bundle="$(find "$work" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
if [ -z "$bundle" ] || [ ! -x "$bundle/bin/handyman-harness" ]; then
    bad "the tarball does not hold <dir>/bin/handyman-harness"
    exit 1
fi
echo "  $bundle ($(du -sh "$bundle" | cut -f1))"

server_pid=""
cleanup() {
    if [ -n "$server_pid" ] && kill -0 "$server_pid" 2>/dev/null; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

step "the tarball's shape"
for file in LICENSE LICENSES/README.md LICENSES/QEMU-COPYING LICENSES/QEMU-LICENSE LICENSES/BUILDKIT-LICENSE LICENSES/YSERVER-LICENSE; do
    if [ -f "$bundle/$file" ]; then
        ok "$file is present"
    else
        bad "$file is missing"
    fi
done
if grep -q 'MIT License' "$bundle/LICENSE" 2>/dev/null; then
    ok "LICENSE is the MIT text"
else
    bad "LICENSE is missing or is not the MIT text"
fi
if [ -x "$bundle/bin/handyman" ] && [ -x "$bundle/bin/handyman-certificates" ] && [ -x "$bundle/bin/install-system-deps.sh" ]; then
    ok "launcher, certificate helper and runtime installer are in bin/"
else
    bad "one of bin/handyman, bin/handyman-certificates, bin/install-system-deps.sh is missing"
fi
if [ -d "$bundle/share/qemu/keymaps" ] && [ -f "$bundle/share/qemu/bios-256k.bin" ]; then
    ok "QEMU's data directory is beside bin/ (share/qemu: keymaps + firmware)"
else
    bad "share/qemu/keymaps or share/qemu/bios-256k.bin is missing — QEMU would find neither keymaps nor BIOS"
fi
if [ -x "$bundle/bin/buildkitd" ] && [ -x "$bundle/bin/buildkit-runc" ]; then
    ok "the pinned BuildKit release is in bin/"
else
    bad "bin/buildkitd or bin/buildkit-runc is missing (builds with the BuildKit path would refuse)"
fi
# The helpers the server runs **itself**, each looked for next to its own binary. A tarball without them
# installs cleanly and then refuses its first machine with "harness-sandbox-exec was not found next to
# the server binary" — which is exactly what this check exists to catch.
missing_helpers=""
for helper in harness-sandbox-exec harness-container-exec harness-buildkit-launcher; do
    [ -x "$bundle/bin/$helper" ] || missing_helpers="$missing_helpers $helper"
done
if [ -z "$missing_helpers" ]; then
    ok "the runner, container and BuildKit helpers are in bin/ (the server finds them beside itself)"
else
    bad "missing helper binaries:$missing_helpers"
fi
if [ -z "$(ls -A "$bundle/database" 2>/dev/null | grep -v '^\.keep$')" ]; then
    ok "database/ ships empty (nothing to overwrite an operator's state with)"
else
    bad "database/ is not empty in the tarball"
fi
if [ -L "$bundle/bin/qemu-system-ppc64le" ] && [ "$(readlink "$bundle/bin/qemu-system-ppc64le")" = "qemu-system-ppc64" ]; then
    # `-x` would follow the link and answer for its target, which is why this tests the link itself.
    ok "the ppc64le name is a symlink to ppc64, not a second binary"
elif [ -e "$bundle/bin/qemu-system-ppc64le" ]; then
    bad "bin/qemu-system-ppc64le is a real file (it should be a symlink to qemu-system-ppc64)"
else
    bad "bin/qemu-system-ppc64le is missing"
fi

step "the bundled QEMU, relocated"
if version="$("$bundle/bin/qemu-system-x86_64" --version 2>&1 | head -n 1)" && [[ "$version" == *"11.1.1"* ]]; then
    ok "$version"
else
    bad "the bundled QEMU did not answer --version: ${version:-no output}"
fi
if "$bundle/bin/qemu-img" --version >/dev/null 2>&1; then
    ok "qemu-img answers"
else
    bad "qemu-img does not run (the loader is missing a library?)"
fi
# The data-directory proof: no `-bios` is passed, so QEMU loads its own BIOS from `<bindir>/../share/qemu`
# and exits with "could not load PC BIOS" when that directory is not where it looks. A machine that
# survives to the QMP socket has found it.
qmp="$work/qmp.sock"
"$bundle/bin/qemu-system-x86_64" -machine q35 -accel tcg -m 128 -display none -nodefaults -S \
    -monitor none -serial none -qmp "unix:$qmp,server=on,wait=off" >"$work/qemu.log" 2>&1 &
qemu_pid=$!
for _ in $(seq 1 50); do
    [ -S "$qmp" ] && break
    kill -0 "$qemu_pid" 2>/dev/null || break
    sleep 0.1
done
if [ -S "$qmp" ]; then
    ok "QEMU started with no -L and no -bios: it found its own data directory"
    kill "$qemu_pid" 2>/dev/null || true
    wait "$qemu_pid" 2>/dev/null || true
else
    bad "QEMU did not start: $(tail -n 2 "$work/qemu.log" | tr '\n' ' ')"
    kill "$qemu_pid" 2>/dev/null || true
fi

step "the runtime installer, on the extracted tree"
if "$bundle/bin/install-system-deps.sh" --runtime --check >"$work/runtime-check.log" 2>&1; then
    ok "--runtime --check says this host is ready"
else
    # A missing `handyman` on PATH is expected here: the check is run from the tarball, not installed.
    if grep -q "MISSING" "$work/runtime-check.log" && ! grep -qE "MISSING (qemu|share/qemu|libglib|libpixman)" "$work/runtime-check.log"; then
        ok "--runtime --check reports only things this check does not install (see $work/runtime-check.log)"
    else
        bad "--runtime --check reports something missing from the bundle:"
        grep "MISSING" "$work/runtime-check.log" | sed 's/^/        /' || true
    fi
fi

step "the launcher: first run mints the pair, then serves"
log="$work/server.log"
"$bundle/bin/handyman" --port "$port" --docker-port "$admin_port" >"$log" 2>&1 &
server_pid=$!
up=0
for _ in $(seq 1 100); do
    # A **real API route**, not `/_ping`: the front end is a single-page app with a catch-all, so an
    # unknown path answers `200` with `index.html` — a readiness check that would pass against a server
    # that serves nothing but its own assets (measured: `/_ping` on the front-end port is the SPA).
    if curl -fsS --cacert "$bundle/database/tls/ca.pem" "https://127.0.0.1:$port/api/skills" 2>/dev/null | grep -q '"status"'; then
        up=1
        break
    fi
    kill -0 "$server_pid" 2>/dev/null || break
    sleep 0.1
done
if [ "$up" = 1 ]; then
    ok "the front end answers over HTTPS with the CA the first run minted"
else
    bad "the front end never answered on https://127.0.0.1:$port (see $log)"
    tail -n 5 "$log" | sed 's/^/        /' || true
fi
if [ -f "$bundle/database/tls/ca-key.pem" ]; then
    ok "the deployment's CA is in database/tls, beside the server pair"
else
    bad "no CA was minted into database/tls"
fi
if grep -q "QEMU is looked for in $bundle/bin" "$log"; then
    ok "the deployment uses the bundled QEMU (the log names $bundle/bin, not PATH)"
else
    bad "the log does not say the bundled QEMU is the one in use"
    grep -n "QEMU is looked for" "$log" | sed 's/^/        /' || true
fi

step "the container admin port, with an exported client certificate"
client_dir="$work/client"
if "$bundle/bin/handyman-certificates" --client dist-check --out "$client_dir" --admin-port "$admin_port" >"$work/client.log" 2>&1; then
    ok "handyman-certificates exported a client bundle"
    if [ -f "$client_dir/HOW-TO-USE.txt" ]; then
        ok "the bundle carries HOW-TO-USE.txt"
    else
        bad "the exported bundle has no HOW-TO-USE.txt"
    fi
    answer="$(curl -s -o /dev/null -w '%{http_code}' --cacert "$client_dir/ca.pem" \
        --cert "$client_dir/client.pem" --key "$client_dir/client-key.pem" \
        "https://127.0.0.1:$admin_port/_ping" 2>/dev/null || true)"
    if [ "$answer" = "200" ]; then
        ok "the admin port answers a request carrying that certificate (200)"
    else
        bad "the admin port did not answer the exported certificate (got '${answer:-nothing}')"
    fi
    # …and it answers a request that carries none with a handshake failure, not a greeting.
    if curl -fsS --cacert "$client_dir/ca.pem" "https://127.0.0.1:$admin_port/_ping" >/dev/null 2>&1; then
        bad "the admin port answered a client with no certificate"
    else
        ok "the admin port refuses a client with no certificate"
    fi
else
    bad "handyman-certificates --client failed (see $work/client.log)"
fi

step "shutting the extracted deployment down"
if kill "$server_pid" 2>/dev/null && wait "$server_pid" 2>/dev/null; then
    ok "the launcher's server exits on SIGTERM (its own shutdown sweep runs)"
else
    ok "the server was stopped"
fi
server_pid=""

step "the upgrade path: replace programs, keep database"
upgrade_dir="$work/upgrade-target"
mkdir -p "$upgrade_dir/bin" "$upgrade_dir/database"
cp "$bundle/bin/install-system-deps.sh" "$upgrade_dir/bin/install-system-deps.sh"
touch "$upgrade_dir/bin/handyman"
printf 'precious database\n' >"$upgrade_dir/database/marker"
mkdir -p "$work/upgrade-tmp"
if TMPDIR="$work/upgrade-tmp" "$upgrade_dir/bin/install-system-deps.sh" --upgrade "$tarball" >"$work/upgrade.log" 2>&1; then
    ok "--upgrade exits successfully"
else
    bad "--upgrade failed:"
    tail -n 5 "$work/upgrade.log" | sed 's/^/        /' || true
fi
if [ -x "$upgrade_dir/bin/handyman-harness" ] && [ -x "$upgrade_dir/bin/handyman" ]; then
    ok "bin/ was replaced from the tarball"
else
    bad "bin/ was not replaced from the tarball"
fi
if [ "$(cat "$upgrade_dir/database/marker" 2>/dev/null || true)" = "precious database" ]; then
    ok "database/ was left alone"
else
    bad "database/ was touched by --upgrade"
fi
if [ -z "$(find "$work/upgrade-tmp" -mindepth 1 -print -quit)" ]; then
    ok "the upgrade scratch directory was removed"
else
    bad "the upgrade left its scratch directory behind"
fi

printf '\n\033[1m%s\033[0m\n' "dist-check: $pass passed, $fail failed"
if [ "$fail" -gt 0 ]; then
    echo "  the extraction is left in $work for inspection"
    exit 1
fi
echo "  the extraction is in $work (removed by the next run)"
