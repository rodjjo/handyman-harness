#!/usr/bin/env bash
# Install QEMU + KVM on this host for handyman-harness's per-workspace virtual machines.
#
# `harness-qemu` does not go through libvirt. It finds QEMU by binary name — the arch -> binary
# table in `internal_libs/harness-qemu/src/platform.rs` — opens `/dev/kvm` to choose between
# `-accel kvm` and `-accel tcg`, requires one of the fd-based netdev backends (`dgram`, `stream`, or
# the legacy `socket` every QEMU has), and shells out to `qemu-img` to make disks
# (`specs/qemu-vms-specs.md` §0.2, §3.1, §4.5). That is exactly what this script installs, and
# nothing else: no libvirt, no tap, no privileged helper.
#
# Usage:
#   sudo ./scripts/install-qemu.sh          # host arch + every architecture a recipe may name
#   sudo ./scripts/install-qemu.sh --gui    # also the SDL/GTK display support
#
# Re-running is harmless: it is an `apt-get install` of the same package set. It ends with a
# verification pass that prints, per architecture, which `qemu-system-*` binary answered, the
# accelerator `/dev/kvm` allows, and the netdev backends this QEMU has.
set -euo pipefail

usage() {
	cat <<'EOF'
Install QEMU/KVM for handyman-harness's per-workspace VMs (Ubuntu/Debian).

Usage: sudo scripts/install-qemu.sh [--gui]

  --gui    also install qemu-system-gui, which brings the SDL/GTK display stack.
           The harness runs every machine headless on a serial console, so this
           is only useful for driving QEMU by hand.
  -h       show this help.
EOF
}

GUI=0
for arg in "$@"; do
	case "$arg" in
	--gui) GUI=1 ;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		echo "unknown argument: $arg" >&2
		usage >&2
		exit 2
		;;
	esac
done

SCRIPT="$(readlink -f "$0")"
ROOT="$(cd "$(dirname "$SCRIPT")/.." && pwd)"

# The invoking user and their groups, captured before sudo: /dev/kvm access depends on who asks,
# and `scripts/kvm-access.sh` has to know whether the *running* session already carries the kvm
# group (that is a different question from what /etc/group lists). Forwarded through the re-exec
# for that reason.
KVM_USER="$(id -un)"
KVM_GROUPS="$(id -nG 2>/dev/null || true)"

# apt needs root. Re-exec through sudo so `sudo ./scripts/install-qemu.sh` and a bare
# `./scripts/install-qemu.sh` both work; with no argument the password prompt happens here, in the
# operator's own terminal. `readlink -f` because sudo resolves $0 against its own cwd rules.
if [[ $EUID -ne 0 ]]; then
	echo "==> root is required for apt; re-running through sudo"
	replay=()
	if [[ $GUI -eq 1 ]]; then
		replay=(--gui)
	fi
	exec sudo -- env \
		HARNESS_SESSION_USER="$KVM_USER" \
		HARNESS_SESSION_GROUPS="$KVM_GROUPS" \
		"$SCRIPT" "${replay[@]}"
fi

# As root the invoking user is SUDO_USER; otherwise the name forwarded through the re-exec.
KVM_USER="${SUDO_USER:-${HARNESS_SESSION_USER:-$(id -un)}}"
KVM_GROUPS="${HARNESS_SESSION_GROUPS:-$(id -nG "$KVM_USER" 2>/dev/null || true)}"

# --- what gets installed ------------------------------------------------------------------------
# `qemu-system` is a metapackage: one dependency line pulls in x86, arm, mips, misc, ppc, sparc and
# s390x, which is every binary in `platform.rs` except loongarch64 (see the note at the end).
# The firmware blobs are only *Recommends* of the emulator packages, so they are named explicitly
# rather than left to apt's default.
PACKAGES=(
	qemu-system      # qemu-system-{x86_64,i386,aarch64,arm,riscv32,riscv64,ppc64,ppc64le,s390x,mips64el,...}
	qemu-utils       # qemu-img — the one external tool the disk code calls
	ovmf             # x86_64 UEFI firmware (OVMF_CODE.fd) for the UEFI recipes
	qemu-efi-aarch64 # aarch64 `virt` UEFI firmware (AAVMF_CODE.fd)
	qemu-efi-arm     # 32-bit arm `virt` firmware
	qemu-user-static # foreign-arch ELF binaries on this host, for cross toolchains
	cpu-checker      # `kvm-ok`: a quick yes/no on whether KVM is usable here
)
if [[ $GUI -eq 1 ]]; then
	PACKAGES+=(qemu-system-gui)
fi

export DEBIAN_FRONTEND=noninteractive
apt-get update
# --no-install-recommends keeps the GUI/X stack out unless `--gui` asked for it. Everything the
# harness actually needs is in the list above (seabios and ipxe-qemu are hard dependencies of
# qemu-system-x86, so they come along without being named).
apt-get install -y --no-install-recommends "${PACKAGES[@]}"

# The /dev/kvm grant is not this script's business: `scripts/kvm-access.sh` owns it (group
# membership, the udev rule, and the check that proves it works), and this script calls it below.

# --- verification ------------------------------------------------------------------------------
# arch:binary:machine, straight out of `platform.rs`, so a missing binary is reported against the
# architecture a recipe would ask for rather than as a bare filename.
PLATFORMS=(
	"x86_64:qemu-system-x86_64:q35"
	"i386:qemu-system-i386:pc"
	"aarch64:qemu-system-aarch64:virt"
	"arm:qemu-system-arm:virt"
	"riscv64:qemu-system-riscv64:virt"
	"riscv32:qemu-system-riscv32:virt"
	"ppc64le:qemu-system-ppc64le:pseries"
	"ppc64:qemu-system-ppc64:pseries"
	"s390x:qemu-system-s390x:s390-ccw-virtio"
	"mips64el:qemu-system-mips64el:malta"
	"loongarch64:qemu-system-loongarch64:virt"
)

echo
echo "==> emulators"
missing=0
printf '    %-12s %-26s %s\n' "arch" "binary" "machine / status"
for entry in "${PLATFORMS[@]}"; do
	IFS=: read -r arch binary machine <<<"$entry"
	if command -v "$binary" >/dev/null 2>&1; then
		printf '    %-12s %-26s %s\n' "$arch" "$binary" "$machine"
	else
		# loongarch64 arrived in QEMU 7.1; Ubuntu 22.04 ships 6.2, so its absence is expected
		# here and is not a failure — a VM that asks for it refuses with the binary it wanted
		# (`specs/qemu-vms-specs.md` §0.2).
		if [[ "$arch" == "loongarch64" ]]; then
			printf '    %-12s %-26s %s\n' "$arch" "$binary" "absent (needs QEMU >= 7.1)"
		else
			printf '    %-12s %-26s %s\n' "$arch" "$binary" "MISSING"
			missing=$((missing + 1))
		fi
	fi
done

echo
echo "==> tools"
if command -v qemu-img >/dev/null 2>&1; then
	echo "    qemu-img      $(qemu-img --version | head -1)"
else
	echo "    qemu-img      MISSING (no disk can be created)"
	missing=$((missing + 1))
fi

# The one refusal that has no fallback: without one of the fd-based netdev backends, no machine can
# start at all (`specs/qemu-vms-specs.md` §0.2, §4.5). `dgram` and `stream` are QEMU 7.2+; the legacy
# `socket,fd=` is the same stream wire and is what a distribution build such as Ubuntu 22.04's 6.2
# has, so a host that lists only `socket` is ready too.
echo
echo "==> netdev backends (qemu-system-x86_64)"
backends="$(qemu-system-x86_64 -netdev help 2>&1 | tr ' ' '\n' | grep -x -E 'dgram|stream|socket' | sort -u | tr '\n' ' ')"
if [[ -n "${backends// /}" ]]; then
	echo "    ${backends% } available"
else
	echo "    MISSING: this QEMU has none of dgram, stream or socket — no machine could start"
	missing=$((missing + 1))
fi

# --- /dev/kvm access for the operator ------------------------------------------------------------
# Group membership, the udev rule and a real KVM smoke test live in `scripts/kvm-access.sh` — the
# same grant a bare `sudo scripts/kvm-access.sh` makes, so the two cannot drift apart. It reports
# the accelerator; a failure here fails the run, because packages without /dev/kvm are `tcg`.
if [[ -x "$ROOT/scripts/kvm-access.sh" ]]; then
	echo
	HARNESS_SESSION_USER="$KVM_USER" HARNESS_SESSION_GROUPS="$KVM_GROUPS" \
		"$ROOT/scripts/kvm-access.sh" "$KVM_USER"
else
	echo "==> $ROOT/scripts/kvm-access.sh is missing: run it yourself to grant /dev/kvm access" >&2
fi

echo
if [[ $missing -gt 0 ]]; then
	echo "==> $missing required piece(s) missing" >&2
	exit 1
fi
echo "==> QEMU/KVM ready: a workspace with 'vm: true' will report available: true"
