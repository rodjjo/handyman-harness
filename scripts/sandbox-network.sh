#!/usr/bin/env bash
# Initialize the host for the **sandboxed network** — the tap every element of a workspace joins.
#
# Every `bash` call, every background job, the persistent shell, every container and every machine is
# given a place on its workspace's network: a network namespace, a TAP interface inside it, and the
# harness's relay at the other end (specs/qemu-vms-specs.md §4.11). Two **host** capabilities make that
# possible, and a host can be missing either one:
#
#   1. /dev/net/tun — the node a TAP is created from. `CONFIG_TUN=y` builds the driver into the
#      kernel, so no module load ever asks udev to make the node: /proc/misc lists `200 tun` while
#      /dev/net/tun does not exist. `harness-sandbox-exec` then refuses every command with
#      `cannot open /dev/net/tun …`, which the tool reports to the model as
#      *"the command's network never arrived: the wrapper closed before sending its tap"*.
#   2. unprivileged user namespaces — the wrapper creates a user namespace to obtain the
#      capabilities the mount/PID/network namespaces need. Debian/Ubuntu can refuse that
#      (`kernel.unprivileged_userns_clone=0`), and Ubuntu 24.04+ confines it with AppArmor
#      (`kernel.apparmor_restrict_unprivileged_userns=1`), which an unconfined program cannot pass.
#
# There is no fallback: a host that cannot do this cannot run a single element, so the harness
# **refuses to start** and names the problem (`vmnet::check_workspace_network`, beside the TLS check),
# rather than serving commands on the host's network. This script is how the workspace network is
# turned on: every element then reaches its workspace's peers, containers and machines, and the
# internet through the relay, while the host's own network stays out of reach.
#
# Usage:
#   sudo scripts/sandbox-network.sh [user]           # set the host up (idempotent)
#   sudo scripts/sandbox-network.sh --revert [user]  # undo the files and the node this script made
#   scripts/sandbox-network.sh --check [user]        # report, changes nothing, no root needed
#   scripts/sandbox-network.sh --dry-run [user]      # print what would change, changes nothing
#   scripts/sandbox-network.sh -h
#
#   user   the account that will run the harness (default: the user who invoked sudo). It is used
#          only for the verification — "can *this* account open the tap and create a user
#          namespace?" — which needs root when the account is not the one running the script.
#
# The same script initializes a remote host over SSH; it is plain bash with no prompts, so pipe it:
#   ssh host 'sudo bash -s' < scripts/sandbox-network.sh
#   ssh host 'sudo bash -s -- --check' < scripts/sandbox-network.sh
set -euo pipefail

TMPFILES_FILE=/etc/tmpfiles.d/harness-sandbox-tun.conf
MODULES_FILE=/etc/modules-load.d/harness-sandbox-tun.conf
SYSCTL_FILE=/etc/sysctl.d/90-harness-userns.conf
DEV_DIR=/dev/net
DEV_NODE=/dev/net/tun
TUN_MAJOR=10
TUN_MINOR=200
USERNS_CLONE_SYSCTL=/proc/sys/kernel/unprivileged_userns_clone
APPARMOR_USERNS_SYSCTL=/proc/sys/kernel/apparmor_restrict_unprivileged_userns

usage() {
	sed -n '2,38p' "$0" | sed 's/^# \{0,1\}//'
}

have() { command -v "$1" >/dev/null 2>&1; }

CHECK=0
DRY_RUN=0
REVERT=0
TARGET=""
for arg in "$@"; do
	case "$arg" in
	--check) CHECK=1 ;;
	--dry-run) DRY_RUN=1 ;;
	--revert) REVERT=1 ;;
	-h | --help)
		usage
		exit 0
		;;
	-*)
		echo "unknown argument: $arg" >&2
		usage >&2
		exit 2
		;;
	*)
		if [[ -n "$TARGET" ]]; then
			echo "more than one user given: '$TARGET' and '$arg'" >&2
			exit 2
		fi
		TARGET="$arg"
		;;
	esac
done

# The account this script was invoked from (captured before sudo), and the account the tap is
# verified against.
SESSION_USER="${SUDO_USER:-$(id -un)}"
TARGET="${TARGET:-$SESSION_USER}"
if ! id -u "$TARGET" >/dev/null 2>&1; then
	echo "no such user: $TARGET" >&2
	exit 2
fi

# `--check` and `--dry-run` change nothing and need no root; installing and reverting do.
if [[ $EUID -ne 0 && $CHECK -eq 0 && $DRY_RUN -eq 0 ]]; then
	if [[ -f "$0" ]]; then
		echo "==> root is required; re-running through sudo"
		exec sudo -- "$(readlink -f "$0")" "$@"
	fi
	echo "root is required; over SSH, pipe it through sudo:" >&2
	echo "  ssh host 'sudo bash -s' < scripts/sandbox-network.sh" >&2
	exit 1
fi

run() {
	if [[ $DRY_RUN -eq 1 ]]; then
		printf '    would run: %s\n' "$*"
		return 0
	fi
	"$@"
}

# Run a command as $TARGET: through `runuser` when we are root, directly when we *are* that account,
# and `125` when neither (a `--check` run by someone else without root cannot test their account).
run_as_target() {
	if [[ $EUID -eq 0 ]]; then
		runuser -u "$TARGET" -- "$@"
	elif [[ "$TARGET" == "$(id -un)" ]]; then
		"$@"
	else
		return 125
	fi
}

tun_openable() { run_as_target bash -c 'exec 9<>"$1"' _ "$DEV_NODE" >/dev/null 2>&1; }
userns_ok() { run_as_target unshare -U true >/dev/null 2>&1; }

# --- what the host looks like right now ----------------------------------------------------------

show_state() {
	echo "==> the target account is '$TARGET'"
	echo
	echo "==> state"
	printf '    %-26s ' "/dev/net/tun"
	if [[ ! -e "$DEV_NODE" ]]; then
		printf 'MISSING — a tap cannot be created\n'
	elif [[ ! -c "$DEV_NODE" ]]; then
		printf 'present but NOT a character device\n'
	else
		printf 'character device, mode %s\n' "$(stat -c '%a' "$DEV_NODE")"
	fi
	printf '    %-26s ' "openable by $TARGET"
	local rc=0
	tun_openable || rc=$?
	if [[ $rc -eq 0 ]]; then printf 'YES\n'; elif [[ $rc -eq 125 ]]; then printf 'unknown (needs root to test another account)\n'; else printf 'NO\n'; fi
	printf '    %-26s ' "unprivileged userns"
	rc=0
	userns_ok || rc=$?
	if [[ $rc -eq 0 ]]; then printf 'YES\n'; elif [[ $rc -eq 125 ]]; then printf 'unknown (needs root to test another account)\n'; else printf 'NO\n'; fi
	if [[ -e "$USERNS_CLONE_SYSCTL" ]]; then
		printf '    %-26s %s\n' "unprivileged_userns_clone" "$(cat "$USERNS_CLONE_SYSCTL")"
	fi
	if [[ -e "$APPARMOR_USERNS_SYSCTL" ]]; then
		printf '    %-26s %s\n' "apparmor_restrict_userns" "$(cat "$APPARMOR_USERNS_SYSCTL")"
	fi
	printf '    %-26s ' "persistence"
	if [[ -e "$TMPFILES_FILE" ]]; then printf '%s\n' "$TMPFILES_FILE"; else printf 'no tmpfiles entry\n'; fi
}

if [[ $CHECK -eq 1 ]]; then
	show_state
	echo
	fail=0
	unknown=0
	rc=0
	tun_openable || rc=$?
	if [[ $rc -eq 125 ]]; then
		echo "    (the tap cannot be checked for '$TARGET' without root)" >&2
		unknown=1
	elif [[ $rc -ne 0 ]]; then
		fail=1
	fi
	rc=0
	userns_ok || rc=$?
	if [[ $rc -eq 125 ]]; then
		echo "    (user namespaces cannot be checked for '$TARGET' without root)" >&2
		unknown=1
	elif [[ $rc -ne 0 ]]; then
		fail=1
	fi
	if [[ $fail -ne 0 ]]; then
		echo "==> the sandboxed network is not usable yet; run: sudo scripts/sandbox-network.sh $TARGET" >&2
		exit 1
	elif [[ $unknown -ne 0 ]]; then
		echo "==> could not verify '$TARGET' without root; re-run: sudo scripts/sandbox-network.sh --check $TARGET"
		exit 0
	fi
	echo "==> the sandboxed network has what it needs"
	exit 0
fi

if [[ $REVERT -eq 1 ]]; then
	echo "==> removing what this script added (the harness then refuses to start)"
	for file in "$TMPFILES_FILE" "$MODULES_FILE" "$SYSCTL_FILE"; do
		if [[ -e "$file" ]]; then
			rm -f "$file"
			echo "    removed $file"
		fi
	done
	if [[ -c "$DEV_NODE" ]]; then
		rm -f "$DEV_NODE"
		echo "    removed $DEV_NODE"
	fi
	if rmdir "$DEV_DIR" 2>/dev/null; then echo "    removed the empty $DEV_DIR"; fi
	if have sysctl; then sysctl --system >/dev/null 2>&1 || true; fi
	echo "==> reverted; the stock behaviour is back"
	exit 0
fi

# --- 1. the tap device node ----------------------------------------------------------------------

echo "==> the tap device node ($DEV_NODE)"
if [[ -c "$DEV_NODE" ]]; then
	echo "    already present: mode $(stat -c '%a' "$DEV_NODE")"
else
	run mkdir -p "$DEV_DIR"
	if [[ -e "$DEV_NODE" ]]; then
		echo "    replacing a non-character-device $DEV_NODE"
		run rm -f "$DEV_NODE"
	fi
	run mknod "$DEV_NODE" c "$TUN_MAJOR" "$TUN_MINOR"
	run chmod 0666 "$DEV_NODE"
	echo "    created $DEV_NODE ($TUN_MAJOR:$TUN_MINOR mode 0666)"
fi

# The `tun` driver is built in on many kernels; when it is a module, load it now and at boot. Either
# way the node above is what the wrapper opens, so a `modprobe` with nothing to do is not an error.
echo "==> the 'tun' module"
if have modprobe; then
	run modprobe tun 2>/dev/null || true
fi
if [[ -e "$MODULES_FILE" ]]; then
	echo "    $MODULES_FILE already present"
else
	echo "    writing $MODULES_FILE (load 'tun' at boot)"
	run sh -c "printf '%s\n' tun > '$MODULES_FILE'"
fi

# Persistence: `systemd-tmpfiles` recreates the node on every boot from this entry. This is the shape
# a distro ships as /usr/lib/tmpfiles.d/tun.conf; this host lacks it, which is why the driver was
# present (`200 tun` in /proc/misc) and the node was not.
echo "==> boot persistence ($TMPFILES_FILE)"
if [[ -e "$TMPFILES_FILE" ]]; then
	echo "    already present"
else
	echo "    writing $TMPFILES_FILE"
	run sh -c "cat > '$TMPFILES_FILE' <<'EOF'
# The tap a sandboxed command's network is made from — installed by scripts/sandbox-network.sh,
# removed by sudo scripts/sandbox-network.sh --revert.
d $DEV_DIR 0755 root root -
c $DEV_NODE 0666 root root - $TUN_MAJOR:$TUN_MINOR
EOF
chmod 0644 '$TMPFILES_FILE'"
fi
if have systemd-tmpfiles; then
	run systemd-tmpfiles --create "$TMPFILES_FILE" 2>/dev/null || true
fi

# --- 2. unprivileged user namespaces -------------------------------------------------------------

echo "==> unprivileged user namespaces"
userns_lines=""
if [[ -e "$USERNS_CLONE_SYSCTL" ]]; then
	if [[ "$(cat "$USERNS_CLONE_SYSCTL")" == "1" ]]; then
		echo "    unprivileged_userns_clone is already 1"
	else
		echo "    setting unprivileged_userns_clone=1"
		run sysctl -w kernel.unprivileged_userns_clone=1
		userns_lines="${userns_lines}kernel.unprivileged_userns_clone=1\\n"
	fi
fi
if [[ -e "$APPARMOR_USERNS_SYSCTL" ]]; then
	if [[ "$(cat "$APPARMOR_USERNS_SYSCTL")" == "0" ]]; then
		echo "    AppArmor's userns restriction is already off"
	else
		echo "    setting kernel.apparmor_restrict_unprivileged_userns=0"
		echo "      NOTE: this relaxes Ubuntu 24.04's AppArmor confinement of unprivileged user"
		echo "      namespaces, system-wide. The alternative is an AppArmor profile that grants"
		echo "      'userns,' to the harness binary alone; the sysctl is what the wrapper's own"
		echo "      refusal message names."
		run sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
		userns_lines="${userns_lines}kernel.apparmor_restrict_unprivileged_userns=0\\n"
	fi
fi
if [[ -n "$userns_lines" ]]; then
	echo "    writing $SYSCTL_FILE so it survives a reboot"
	run sh -c "printf '%b' '$userns_lines' > '$SYSCTL_FILE'"
fi
if [[ ! -e "$USERNS_CLONE_SYSCTL" && ! -e "$APPARMOR_USERNS_SYSCTL" ]]; then
	echo "    neither sysctl exists on this kernel: unprivileged user namespaces are unrestricted"
fi

# --- 3. verification -----------------------------------------------------------------------------

if [[ $DRY_RUN -eq 1 ]]; then
	echo
	echo "==> dry run: nothing was changed, and verification is skipped"
	exit 0
fi

echo
echo "==> verification"
fail=0

# (a) the node, opened as the target rather than as root — root could always open it, which would
#     hide exactly the problem this script exists for.
if [[ $EUID -eq 0 || "$TARGET" == "$(id -un)" ]]; then
	if tun_openable; then
		echo "    tap:      $DEV_NODE is openable read-write by '$TARGET'"
	else
		echo "    tap:      $DEV_NODE is NOT openable by '$TARGET'"
		fail=1
	fi
fi

# (b) a real user namespace, as that account: this is the call the wrapper makes first.
if [[ $EUID -eq 0 || "$TARGET" == "$(id -un)" ]]; then
	if userns_ok; then
		echo "    userns:   '$TARGET' created an unprivileged user namespace"
	else
		echo "    userns:   '$TARGET' could NOT create an unprivileged user namespace"
		fail=1
	fi
fi

# (c) the real thing, when the wrapper is built: the harness's own sandbox, isolated, as that
#     account. This is the same failing call the operator reported, so it is the proof that counts.
WRAPPER=""
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
for candidate in "$SCRIPT_DIR/../target/debug/harness-sandbox-exec" "$SCRIPT_DIR/../target/release/harness-sandbox-exec"; do
	if [[ -x "$candidate" ]]; then
		WRAPPER="$candidate"
		break
	fi
done
if [[ -z "$WRAPPER" ]] && have harness-sandbox-exec; then
	WRAPPER="$(command -v harness-sandbox-exec)"
fi
if [[ -n "$WRAPPER" && ( $EUID -eq 0 || "$TARGET" == "$(id -un)" ) ]]; then
	proof_dir="$(run_as_target mktemp -d)"
	rc=0
	out="$(run_as_target "$WRAPPER" --workspace "$proof_dir" --read / --isolate -- bash -c 'echo sandbox-ok' 2>&1)" || rc=$?
	rm -rf "$proof_dir"
	if [[ $rc -eq 0 && "$out" == *sandbox-ok* ]]; then
		echo "    sandbox:  the wrapper ran an isolated command as '$TARGET'"
	else
		echo "    sandbox:  the wrapper could NOT run an isolated command (exit $rc): $out"
		fail=1
	fi
elif [[ -n "$WRAPPER" ]]; then
	echo "    sandbox:  run as '$TARGET' to prove it (the account differs and this is not root)"
else
	echo "    sandbox:  harness-sandbox-exec is not built yet — run 'make build', then --check again"
fi

echo
if [[ $fail -gt 0 ]]; then
	echo "==> the sandboxed network is still not usable; see the lines above" >&2
	exit 1
fi
echo "==> the host is ready for the sandboxed network"
echo "    every element of a workspace — a command, a background job, the persistent shell, a"
echo "    container, a machine — now joins its workspace's network (tap + relay), not the host's."
echo "    confirm at any time with:  scripts/sandbox-network.sh --check"
