#!/usr/bin/env bash
# Let a user run KVM — QEMU's `-accel kvm` — without sudo.
#
# Why this needs a script at all: /dev/kvm is `root:kvm` mode 0660 (Ubuntu's
# /usr/lib/udev/rules.d/50-udev-default.rules), and 70-uaccess.rules additionally tags it
# `uaccess`. The tag makes systemd-logind hand an ACL to whoever owns the *active local* session
# — so KVM works from a desktop terminal and silently stops working over SSH, from cron or from a
# systemd unit, which is exactly where a harness runs. `harness-qemu` then finds /dev/kvm
# unopenable, drops to `-accel tcg` and says so in its status (specs/qemu-vms-specs.md §0.2).
# Two changes close that gap for good:
#
#   1. group membership (`usermod -aG kvm <user>`) — the durable, session-independent grant, and
#      the one an SSH session or a service actually consults;
#   2. a udev rule that also writes a *named* ACL for <user> — so the grant lands on the next
#      udev event instead of at the next login.
#
# Usage:
#   sudo scripts/kvm-access.sh [user]           # default: the user who invoked sudo
#   sudo scripts/kvm-access.sh --revert [user]  # back to the stock rules
#   scripts/kvm-access.sh --help                # no root needed
set -euo pipefail

RULE_FILE=/etc/udev/rules.d/90-harness-kvm.rules

usage() {
	cat <<'EOF'
Give a user KVM access (/dev/kvm) without sudo.

Usage: sudo scripts/kvm-access.sh [--revert] [user]
       scripts/kvm-access.sh --check [user]      # no root, changes nothing

  user       the account to grant. Defaults to the user who invoked sudo.
  --revert   remove the udev rule and the group membership this script added,
             going back to the stock behaviour (active local sessions only).
  --check    report whether that user can open /dev/kvm right now, and what is
             missing when they cannot. Needs no root and changes nothing.
  -h         show this help.

The grant is two things: membership of the 'kvm' group (durable; needs a new
login to reach the session that is already running) and a named ACL written by a
udev rule (so it takes effect immediately, and for SSH sessions and services).
The script ends by starting a real KVM machine as that user to prove it works.
EOF
}

# Captured *before* sudo, because whether the running session carries the kvm group is a different
# question from whether /etc/group lists it — and only the first one decides what a fresh SSH
# session sees today. Forwarded through the re-exec so the report can say "log out and back in".
SESSION_USER="$(id -un)"
SESSION_GROUPS="$(id -nG 2>/dev/null || true)"

REVERT=0
CHECK=0
TARGET=""
for arg in "$@"; do
	case "$arg" in
	--revert) REVERT=1 ;;
	--check) CHECK=1 ;;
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

# --- the check: what this host gives that user right now -----------------------------------------
# Before the root re-exec, because this half must need no root. The question is whether the **user**
# can open /dev/kvm, which is not the same as whether it exists: the node is `root:kvm` mode 0660, and
# a session only carries the `kvm` group if it started after the grant (or udev wrote the rule's ACL).
if [[ $CHECK -eq 1 ]]; then
	CHECK_USER="${TARGET:-$SESSION_USER}"
	if ! id -u "$CHECK_USER" >/dev/null 2>&1; then
		echo "no such user: $CHECK_USER" >&2
		exit 2
	fi
	echo "==> KVM for '$CHECK_USER'"
	if [[ ! -e /dev/kvm ]]; then
		echo "    /dev/kvm is not there: this host has no KVM at all (no VT-x/AMD-V, a container"
		echo "    without the device, or the module is not loaded). QEMU falls back to TCG, which"
		echo "    is much slower; nothing this script does can change that."
		exit 1
	fi
	echo "    /dev/kvm        $(stat -c '%A %U:%G' /dev/kvm)"
	openable=1
	if [[ $EUID -eq 0 ]]; then
		# Running as root: the answer that matters is the target user's, so ask as them when we can.
		if [[ "$CHECK_USER" != root ]] && command -v sudo >/dev/null 2>&1; then
			sudo -n -u "$CHECK_USER" test -r /dev/kvm -a -w /dev/kvm 2>/dev/null || openable=0
		fi
	else
		[[ -r /dev/kvm && -w /dev/kvm ]] || openable=0
	fi
	if id -nG "$CHECK_USER" 2>/dev/null | tr ' ' '\n' | grep -qx kvm; then
		echo "    kvm group       yes"
	else
		echo "    kvm group       no"
	fi
	session_has_it=no
	tr ' ' '\n' <<<"$SESSION_GROUPS" | grep -qx kvm && session_has_it=yes
	echo "    this session    $session_has_it (the group only reaches sessions started after it was added)"
	echo "    udev rule       $([[ -e $RULE_FILE ]] && echo 'present' || echo 'not present') ($RULE_FILE)"
	echo
	if [[ $openable -eq 1 ]]; then
		echo "==> '$CHECK_USER' can open /dev/kvm: machines run on KVM."
		exit 0
	fi
	echo "==> '$CHECK_USER' cannot open /dev/kvm right now: machines would run under TCG (slow)."
	if [[ "$CHECK_USER" == "$SESSION_USER" ]]; then
		echo "    Fix it with: sudo scripts/kvm-access.sh"
	else
		echo "    Fix it with: sudo scripts/kvm-access.sh $CHECK_USER"
	fi
	exit 1
fi

# Everything below wants root: usermod, /etc/udev, /dev/kvm.
if [[ $EUID -ne 0 ]]; then
	echo "==> root is required; re-running through sudo"
	exec sudo -- env \
		HARNESS_SESSION_USER="$SESSION_USER" \
		HARNESS_SESSION_GROUPS="$SESSION_GROUPS" \
		"$(readlink -f "$0")" "$@"
fi

SESSION_USER="${HARNESS_SESSION_USER:-$SESSION_USER}"
SESSION_GROUPS="${HARNESS_SESSION_GROUPS:-$SESSION_GROUPS}"
TARGET="${TARGET:-$SESSION_USER}"

if ! id -u "$TARGET" >/dev/null 2>&1; then
	echo "no such user: $TARGET" >&2
	exit 2
fi

# --- revert: undo exactly what this script added -------------------------------------------------
if [[ $REVERT -eq 1 ]]; then
	if [[ -e "$RULE_FILE" ]]; then
		rm -f "$RULE_FILE"
		echo "==> removed $RULE_FILE"
	else
		echo "==> $RULE_FILE is not present"
	fi
	if id -nG "$TARGET" | tr ' ' '\n' | grep -qx kvm; then
		gpasswd -d "$TARGET" kvm
		echo "==> removed '$TARGET' from the 'kvm' group"
	fi
	udevadm control --reload-rules
	udevadm trigger --subsystem-match=misc --sysname-match=kvm
	echo
	echo "==> back to the stock rules: KVM works in an active local session (logind's 'uaccess'"
	echo "    ACL) and nowhere else. The ACL already written onto the device node is left alone —"
	echo "    removing it would also remove logind's own entry for the same user, which would"
	echo "    break KVM in this desktop session until the next udev event. It is gone at reboot."
	echo "    The old grant stays in this session's credentials until you log out."
	exit 0
fi

# --- 1. the durable grant ------------------------------------------------------------------------
if ! getent group kvm >/dev/null; then
	groupadd -r kvm
	echo "==> created the 'kvm' group"
fi
if id -nG "$TARGET" | tr ' ' '\n' | grep -qx kvm; then
	echo "==> '$TARGET' is already in the 'kvm' group"
else
	usermod -aG kvm "$TARGET"
	echo "==> added '$TARGET' to the 'kvm' group"
fi

# --- 2. the udev rule: group-rw, plus a named ACL for the user ------------------------------------
# The stock rule already sets GROUP/MODE; restating it makes this file self-sufficient (99- sorts
# after 50- and 70-, so it wins). The RUN lines are the part that removes the "log in first" wait
# and that covers SSH sessions and services: they are not logind sessions, so `uaccess` grants
# them nothing at all.
echo "==> writing $RULE_FILE"
# Written under a name udev ignores (it only reads *.rules) and then moved into place, so udev can
# never read a half-written rule.
cat >"$RULE_FILE.tmp" <<EOF
# KVM access without sudo for '$TARGET' — installed by scripts/kvm-access.sh,
# removed by \`sudo scripts/kvm-access.sh --revert $TARGET\`.
KERNEL=="kvm", SUBSYSTEM=="misc", GROUP="kvm", MODE="0660", OPTIONS+="static_node=kvm"
KERNEL=="kvm", SUBSYSTEM=="misc", RUN+="/usr/bin/setfacl -m u:$TARGET:rw- /dev/kvm"
# Same stack, same root:kvm 0660 mode: a tap/vhost guest opens this one.
KERNEL=="vhost-net", SUBSYSTEM=="misc", RUN+="/usr/bin/setfacl -m u:$TARGET:rw- /dev/vhost-net"
EOF
chmod 0644 "$RULE_FILE.tmp"
mv -f "$RULE_FILE.tmp" "$RULE_FILE"

# --- 3. make it effective now, not at the next boot or login -------------------------------------
udevadm control --reload-rules
# Re-publish the device so the new rule runs against the /dev/kvm node that already exists
# (udevadm trigger's default action is `change`).
udevadm trigger --subsystem-match=misc --sysname-match=kvm
if [[ -e /dev/kvm ]]; then
	# Belt and braces for the case where nothing re-matched; the rule keeps doing it from now on.
	setfacl -m "u:$TARGET:rw-" /dev/kvm
else
	echo "==> /dev/kvm does not exist yet (is the kvm module loaded?); the rule covers it when it appears"
fi

# --- verification -------------------------------------------------------------------------------
echo
echo "==> verification"
fail=0

# (a) the group, in the file.
if getent group kvm | cut -d: -f4 | tr ',' '\n' | grep -qx "$TARGET"; then
	echo "    group:    '$TARGET' is a member of 'kvm' in /etc/group"
else
	echo "    group:    '$TARGET' is NOT a member of 'kvm'"
	fail=1
fi

# (b) the group, in the session that ran this script. Only meaningful for that same user.
if [[ "$TARGET" == "$SESSION_USER" ]]; then
	if tr ' ' '\n' <<<"$SESSION_GROUPS" | grep -qx kvm; then
		echo "    session:  the running session already carries the 'kvm' group"
	else
		echo "    session:  the running session predates the grant — log out and back in (or"
		echo "              'newgrp kvm') for anything that is not a logind session (SSH,"
		echo "              systemd units) to see it. The ACL above already covers this one."
	fi
fi

# (c) the node itself, opened as that user rather than as root — root could always open it, which
#     would hide exactly the problem this script exists to fix.
if [[ -e /dev/kvm ]]; then
	if runuser -u "$TARGET" -- bash -c 'exec 9<>/dev/kvm' 2>/dev/null; then
		echo "    /dev/kvm: openable read-write by '$TARGET'"
	else
		echo "    /dev/kvm: NOT openable by '$TARGET'"
		fail=1
	fi
else
	echo "    /dev/kvm: absent — no KVM available on this host at all"
	fail=1
fi

# (d) the real thing: an actual VM on the KVM accelerator, as that user. `-S` keeps it paused, so a
#     machine that starts stays up until the timeout kills it — exit 124 means "it ran".
if command -v qemu-system-x86_64 >/dev/null 2>&1; then
	rc=0
	out="$(runuser -u "$TARGET" -- timeout 3 qemu-system-x86_64 \
		-accel kvm -machine q35 -m 128 -nodefaults -display none -S 2>&1)" || rc=$?
	if [[ $rc -eq 124 || $rc -eq 0 ]]; then
		echo "    qemu:     '$TARGET' started a machine with -accel kvm and it ran"
	else
		echo "    qemu:     '$TARGET' could NOT start -accel kvm (exit $rc): $out"
		fail=1
	fi
else
	echo "    qemu:     qemu-system-x86_64 is not installed — run scripts/install-qemu.sh first"
fi

echo
if [[ $fail -gt 0 ]]; then
	echo "==> KVM is not usable without sudo yet; see the lines above" >&2
	exit 1
fi
echo "==> '$TARGET' can run KVM without sudo"
echo "    check it by hand:  qemu-system-x86_64 -accel kvm -m 512 -display none -S   # Ctrl-C to quit"
