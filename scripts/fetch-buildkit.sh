#!/usr/bin/env bash
# fetch-buildkit.sh — download and verify the pinned BuildKit release, without installing it.
#
# The rootless `buildkitd` a workspace's builder runs is an upstream release, not a distribution
# package, so the three binaries come from GitHub Releases and are checked against a SHA-256 that is
# pinned **here, once** — `install-system-deps.sh` (the developer install) and `make generate-dist`
# (the tarball that carries them) both used to keep their own copy of the version, which is exactly the
# kind of pin that drifts apart.
#
# Usage:
#   scripts/fetch-buildkit.sh --out DIR            # DIR/{bin/buildkitd,bin/buildctl,bin/buildkit-runc}
#   scripts/fetch-buildkit.sh --out DIR --force    # download again even if it is already there
#
# Only the architecture whose checksum is pinned is installed; any other is refused with the URL rather
# than trusted, because an unverified daemon is a daemon.
set -euo pipefail

BUILDKIT_VERSION="0.33.0"
BUILDKIT_SHA256_AMD64="b6242896d343100808dcbe37565caf381e0a444a6a83d7255926bb1519248ead"

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

out=""
force=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            [ "$#" -ge 2 ] || { echo "fetch-buildkit.sh: --out needs a directory" >&2; exit 2; }
            out="$2"
            shift 2
            ;;
        --force) force=1; shift ;;
        -h | --help) usage; exit 0 ;;
        *)
            echo "fetch-buildkit.sh: unknown option '$1' (try --help)" >&2
            exit 2
            ;;
    esac
done

if [ -z "$out" ]; then
    echo "fetch-buildkit.sh: --out DIR is required" >&2
    exit 2
fi

case "$(uname -m)" in
    x86_64 | amd64) arch=amd64 ; expected="$BUILDKIT_SHA256_AMD64" ;;
    *)
        echo "fetch-buildkit.sh: no checksum is pinned for '$(uname -m)'." >&2
        echo "  Fetch buildkit-v$BUILDKIT_VERSION.linux-<arch>.tar.gz from" >&2
        echo "  https://github.com/moby/buildkit/releases/tag/v$BUILDKIT_VERSION, verify it yourself," >&2
        echo "  and put buildkitd, buildctl and buildkit-runc in $out/bin" >&2
        echo "  (specs/buildkit-support.md §5.3)." >&2
        exit 1
        ;;
esac

if [ "$force" = 0 ] && [ -x "$out/bin/buildkitd" ] && [ -x "$out/bin/buildctl" ] && [ -x "$out/bin/buildkit-runc" ]; then
    echo "fetch-buildkit.sh: buildkit v$BUILDKIT_VERSION is already in $out/bin"
    exit 0
fi

url="https://github.com/moby/buildkit/releases/download/v$BUILDKIT_VERSION/buildkit-v$BUILDKIT_VERSION.linux-$arch.tar.gz"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

echo "fetch-buildkit.sh: downloading v$BUILDKIT_VERSION ($arch)"
if ! curl -fL --retry 2 -o "$scratch/buildkit.tar.gz" "$url"; then
    echo "fetch-buildkit.sh: the download failed: $url" >&2
    exit 1
fi

actual="$(sha256sum "$scratch/buildkit.tar.gz" | awk '{print $1}')"
if [ "$actual" != "$expected" ]; then
    echo "fetch-buildkit.sh: checksum mismatch for $url" >&2
    echo "  expected $expected" >&2
    echo "  got      $actual" >&2
    exit 1
fi
echo "fetch-buildkit.sh: SHA-256 OK"

tar -xzf "$scratch/buildkit.tar.gz" -C "$scratch"
mkdir -p "$out/bin"
for binary in buildkitd buildctl buildkit-runc; do
    install -m 0755 "$scratch/bin/$binary" "$out/bin/$binary"
done
echo "fetch-buildkit.sh: buildkitd, buildctl and buildkit-runc v$BUILDKIT_VERSION are in $out/bin"
