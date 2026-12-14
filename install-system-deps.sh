#!/usr/bin/env bash
# install-system-deps.sh — the host packages this project needs, installed for the distro you are on.
#
# The Rust workspace links **native libraries that are not vendored**, and the harness's two headline
# features (the session's screen and the virtual machines) are system programs. Each group below names
# the crate or the code path that wants it, so a package is never here "just in case":
#
#   base     what `cargo build` and the server need in every case
#              build-essential / gcc    a C compiler: `ring` and `aws-lc-sys` (rustls' provider) build C
#              cmake                    aws-lc-sys is built with CMake
#              pkg-config               how the three `-sys` crates below find their library
#              libfontconfig1-dev       `yeslogic-fontconfig-sys` (harness-display: X core fonts)
#              libfreetype-dev          `freetype-sys` (harness-display: rasterising those glyphs)
#              libxkbcommon-dev         `xkbcommon` (harness-display: the layout a client asks about)
#              nodejs + npm             the front end is built before Rust (harness-httpd embeds it)
#              git, curl, ca-certificates   fetching sources, the toolchain and TLS material
#   display  a usable screen out of the box (`specs/harness-display.md` §11)
#              xkb-data                 the layout database libxkbcommon compiles at runtime
#              fonts-dejavu-core        the scalable families fontconfig answers `sans`/`serif`/`monospace` with
#              xfonts-base, xfonts-75dpi  the bitmap X font path the catalogue reads (`fixed`, `9x15`)
#   vm       the virtual machines (`specs/qemu-vms-specs.md` §3.1)
#              qemu-system-x86_64        the machine every shipped x86_64 recipe runs on
#              qemu-system-aarch64       the Raspberry Pi boards (`raspi3b` and its siblings)
#              qemu-img                  creating and converting the target disks
#              qemu-system-common        QEMU's own data: the keymaps a guest's keyboard layout uses
#              swtpm + swtpm-tools       the TPM 2.0 a machine may ask for
#   containers  the uid range a rootless container maps (`specs/feature-sandboxed-containers.md` §7.2)
#              uidmap (newuidmap/newgidmap)   the setuid helpers that write a range's second id-map
#                                       line. The range is **on by default** (the operator's whole
#                                       /etc/subuid block), which is what lets an image whose apt,
#                                       `USER app` or `chown` drops privileges work as it does under
#                                       rootless Docker; `--container-uid-range 0` maps one uid and
#                                       needs neither the tools nor a subuid block
#   buildkit the real BuildKit builder (`specs/buildkit-support.md` §5): one rootless `buildkitd` per
#            workspace, under RootlessKit with a private slirp4netns network and a local socket
#              rootlesskit, slirp4netns   the user namespace and the private network a daemon runs in
#              buildkitd, buildctl, buildkit-runc   the pinned upstream release (v0.33.0) — no
#                                       distribution packages it, so it is downloaded and its SHA-256
#                                       verified before anything is installed
#   sandbox  the host side of a command's own network (`specs/qemu-vms-specs.md` §4.11) — no package,
#            but two host capabilities `scripts/sandbox-network.sh` sets up and verifies:
#              /dev/net/tun             the tap a command's network namespace is given. The `tun`
#                                       driver is built into many kernels, so nothing ever asks udev
#                                       to create the node: without it the wrapper cannot join the
#                                       machines' network and the tool reports "the command's
#                                       network never arrived". This host is one of those.
#              unprivileged user namespaces   the isolation the wrapper's namespaces are built on;
#                                       `kernel.unprivileged_userns_clone` and Ubuntu 24.04's
#                                       `kernel.apparmor_restrict_unprivileged_userns` can refuse it
#   extras   the test and probe clients — **optional**, and the tests skip cleanly without them
#              x11-utils, x11-xserver-utils, x11-xkb-utils, x11-apps, xterm, xdotool
#                                        the display's differential tests drive real X clients
#              imagemagick              `convert`, for the screenshot comparisons
#              python3-venv, python3-pip  the live browser probes (`temp/*_probe.py`)
#              chromium (or google-chrome)  the probes drive a real browser
#
# Usage:
#   ./install-system-deps.sh                 install base + display + vm + containers + buildkit, and set up the sandbox host
#   ./install-system-deps.sh --minimal       install only the base group (no sandbox host setup)
#   ./install-system-deps.sh --with-extras   also the test clients and the browser probes
#   ./install-system-deps.sh --with-rust     also the Rust toolchain, when cargo is missing
#   ./install-system-deps.sh --check         report what is present and what is missing (changes nothing)
#   ./install-system-deps.sh --dry-run        print the package manager command, install nothing
#   ./install-system-deps.sh --manager <apt|dnf|pacman>
#                                            act as if this were the distro's manager (a test hook:
#                                            it is how the non-Debian paths are exercised on one host)
#   ./install-system-deps.sh --help
#
# **An installed deployment** (the release tarball) runs this same script in its **runtime** mode, as
# `bin/install-system-deps.sh`: `--runtime` installs only what a machine that already has the binaries
# cannot get from the tarball — the shared libraries they link, the `kvm` grant, the uid-map helpers,
# the sandbox host, and the `handyman` launcher on `PATH` — and **never QEMU**, because the bundle
# carries its own (`specs/qemu-vms-specs.md` §3.1). It is invoked *without* sudo and uses sudo itself
# where it needs it, so the PATH entry lands in the operator's own home rather than root's.
#
#   ./bin/install-system-deps.sh --runtime            install what the bundle needs from this host
#   ./bin/install-system-deps.sh --runtime --check    report only; no root, changes nothing
#   ./bin/install-system-deps.sh --runtime --revert   remove the launcher symlink and the KVM grant
#   ./bin/install-system-deps.sh --upgrade <tarball>  replace bin/ and share/ from a newer tarball,
#                                                     leaving database/ alone
#
# `--check` needs no root and probes **capabilities** (a tool on PATH, a library pkg-config can find,
# a data directory), not package names, so it answers honestly on any distro. Installing uses apt,
# dnf or pacman; on anything else it prints the list to install and stops. The sandbox host step is
# `scripts/sandbox-network.sh` (idempotent; it also has --check/--revert), and only its two
# capabilities are checked, never a package.
set -euo pipefail

# Where the sibling scripts are, so the sandbox host-init script is found however this is invoked.
# In the release tarball this file is `<root>/bin/install-system-deps.sh` and the scripts are
# `<root>/bin/scripts/`, which is the same `$SCRIPT_DIR/scripts` either way.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# The deployment's own directory: `<root>` when this script is in its `bin/`, the checkout otherwise.
# `bin/handyman` is what tells the two apart, and it is the one file only a bundle has.
if [ -f "$SCRIPT_DIR/handyman" ]; then
  APP_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
else
  APP_ROOT="$SCRIPT_DIR"
fi

# The account the install is **for**: the one that ran this script, never root. `sudo` resets `$HOME`,
# and the PATH entry and the KVM grant both belong to the operator, so the name is captured once here
# (from `SUDO_USER` when someone did run the script through sudo) and used everywhere below.
LAUNCH_USER="${SUDO_USER:-$(id -un)}"
LAUNCH_HOME="$(getent passwd "$LAUNCH_USER" 2>/dev/null | cut -d: -f6)"
[ -n "$LAUNCH_HOME" ] || LAUNCH_HOME="$HOME"

CHECK=0
DRY_RUN=0
EXTRAS=0
MINIMAL=0
WITH_RUST=0
RUNTIME=0
REVERT=0
UPGRADE_FILE=
UPGRADE_SCRATCH=
MANAGER_OVERRIDE=

usage() {
  # Everything from line 2 down to the first line that is not a comment — so the usage text cannot fall
  # behind the header by growing past a fixed line number.
  sed -n '2,/^[^#]/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  arg="$1"
  shift
  case "$arg" in
    --manager)
      if [ $# -eq 0 ]; then
        echo "install-system-deps.sh: --manager needs a name (apt, dnf or pacman)" >&2
        exit 2
      fi
      MANAGER_OVERRIDE="$1"
      shift
      ;;
    --check) CHECK=1 ;;
    --dry-run) DRY_RUN=1 ;;
    --with-extras) EXTRAS=1 ;;
    --minimal) MINIMAL=1 ;;
    --with-rust) WITH_RUST=1 ;;
    --runtime) RUNTIME=1 ;;
    --revert) REVERT=1 ;;
    --upgrade)
      if [ $# -eq 0 ]; then
        echo "install-system-deps.sh: --upgrade needs the tarball to install from" >&2
        exit 2
      fi
      UPGRADE_FILE="$1"
      shift
      ;;
    -h | --help) usage; exit 0 ;;
    *)
      echo "install-system-deps.sh: unknown option '$arg' (try --help)" >&2
      exit 2
      ;;
  esac
done

# Colour only when a person is reading; a log file gets plain words.
if [ -t 1 ]; then BOLD=$(printf '\033[1m'); GREEN=$(printf '\033[32m'); RED=$(printf '\033[31m'); DIM=$(printf '\033[2m'); OFF=$(printf '\033[0m'); else BOLD=''; GREEN=''; RED=''; DIM=''; OFF=''; fi
missing_required=0

have() { command -v "$1" >/dev/null 2>&1; }

section() { printf '\n%s%s%s\n' "$BOLD" "$1" "$OFF"; }

# A tool on PATH. `required` marks the check as one the project cannot work without.
check_tool() {
  local tool="$1" package="$2" required="${3:-required}"
  if have "$tool"; then
    if [ "$required" = optional ]; then
      printf '  %sok%s      %-22s %s %s(optional)%s\n' "$GREEN" "$OFF" "$tool" "$(command -v "$tool")" "$DIM" "$OFF"
    else
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "$tool" "$(command -v "$tool")"
    fi
  elif [ "$required" = optional ]; then
    printf '  %sopt%s     %-22s %s(not installed: %s)%s\n' "$DIM" "$OFF" "$tool" "$DIM" "$package" "$OFF"
  else
    printf '  %sMISSING%s %-22s install: %s\n' "$RED" "$OFF" "$tool" "$package"
    missing_required=1
  fi
}

# A library pkg-config must find, which is what proves the *development* package is there (the linker
# needs `libfontconfig.so`, not only `libfontconfig.so.1`).
check_pkgconfig() {
  local module="$1" package="$2"
  if pkg-config --exists "$module" 2>/dev/null; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "pkg-config:$module" "$(pkg-config --modversion "$module")"
  else
    printf '  %sMISSING%s %-22s install: %s\n' "$RED" "$OFF" "pkg-config:$module" "$package"
    missing_required=1
  fi
}

# A directory or file the running code reads (a layout database, a font path).
check_path() {
  local path="$1" package="$2" required="${3:-required}"
  if [ -e "$path" ]; then
    printf '  %sok%s      %s\n' "$GREEN" "$OFF" "$path"
  elif [ "$required" = optional ]; then
    printf '  %sopt%s     %-22s %s(not installed: %s)%s\n' "$DIM" "$OFF" "$path" "$DIM" "$package" "$OFF"
  else
    printf '  %sMISSING%s %-22s install: %s\n' "$RED" "$OFF" "$path" "$package"
    missing_required=1
  fi
}

# --- what this distro calls the packages -------------------------------------
detect_manager() {
  if have apt-get; then echo apt
  elif have dnf; then echo dnf
  elif have pacman; then echo pacman
  else echo unknown
  fi
}

MANAGER="${MANAGER_OVERRIDE:-$(detect_manager)}"

# What this distro calls the ALSA runtime library the bundled QEMU links (`libasound.so.2`).
#
# Ubuntu 24.04 and Debian 13 renamed `libasound2` to **`libasound2t64`** for the 64-bit `time_t`
# transition, and the old name is a *virtual* package there: naming it fails the **whole** apt install
# with "Package 'libasound2' has no installation candidate" (measured in a clean `ubuntu:24.04`
# container, which is why the runtime list is built rather than written out). Both names provide the
# same `libasound.so.2`, and the release is the only thing that decides which one this is.
apt_alsa_package() {
  local id="" version=""
  if [ -r /etc/os-release ]; then
    id="$(. /etc/os-release 2>/dev/null; printf '%s' "${ID:-}")"
    version="$(. /etc/os-release 2>/dev/null; printf '%s' "${VERSION_ID:-}")"
  fi
  case "$id:${version%%.*}" in
    ubuntu:24 | ubuntu:25 | ubuntu:26 | debian:13 | debian:14) echo libasound2t64 ;;
    *) echo libasound2 ;;
  esac
}

# The group → package list map. Only the Debian/Ubuntu names are verified on the host this was written
# on; `--check` probes capabilities rather than packages, so it is the answer to trust anywhere.
packages() {
  local group="$1"
  case "$MANAGER:$group" in
    # `uidmap` carries `newuidmap`/`newgidmap`, which a container's **uid range** needs
    # (`--container-uid-range`, §7.2): the kernel lets an unprivileged process write exactly one line of
    # its own id map, and mapping a range so that a program which drops privileges (apt's `_apt`) can
    # exist inside a container is a second line. The range is on by default, so these come with the
    # default install; a deployment that asks for `--container-uid-range 0` does not need them at all.
    apt:base) echo "build-essential pkg-config cmake libfontconfig1-dev libfreetype-dev libxkbcommon-dev git curl ca-certificates nodejs npm" ;;
    apt:containers) echo "uidmap" ;;
    apt:buildkit) echo "rootlesskit slirp4netns" ;;
    apt:display) echo "xkb-data fonts-dejavu-core xfonts-base xfonts-75dpi" ;;
    apt:vm) echo "qemu-system-x86 qemu-system-arm qemu-system-misc qemu-system-common qemu-utils swtpm swtpm-tools" ;;
    apt:extras) echo "x11-utils x11-xserver-utils x11-xkb-utils x11-apps xterm xdotool imagemagick python3-venv python3-pip" ;;
    # **Runtime** — what an *installed* deployment (the tarball) needs from the host, and nothing that
    # the tarball already carries. There is deliberately no QEMU here: the bundle has its own
    # (`specs/qemu-vms-specs.md` §3.1). The long list is the bundled QEMU's own linked libraries: it is
    # built with the audio, X11 and Wayland backends, and the loader needs every one of them present
    # even when a machine runs headless, because they are linked rather than dlopen'd. The `-dev`
    # packages are not needed — nothing is compiled on the target.
    apt:runtime) echo "libglib2.0-0 libpixman-1-0 libseccomp2 libnuma1 libzstd1 libpcre3 libdbus-1-3 libsystemd0 libudev1 libselinux1 libapparmor1 libx11-6 libxcb1 libxcb-randr0 libxau6 libxdmcp6 libwayland-server0 libdrm2 libgbm1 libepoxy0 $(apt_alsa_package) libpulse0 libsndio7.0 libsndfile1 libpng16-16 libjpeg-turbo8 libbz2-1.0 liblz4-1 liblzma5 libgcrypt20 libgpg-error0 libffi8 libcap2 libblkid1 libmount1 libbsd0 libmd0 libexpat1 libncursesw6 libfontconfig1 libfreetype6 libxkbcommon0 libuuid1 libbrotli1 uidmap rootlesskit slirp4netns swtpm xkb-data fonts-dejavu-core" ;;
    dnf:base) echo "gcc gcc-c++ make pkgconf-pkg-config cmake fontconfig-devel freetype-devel libxkbcommon-devel git curl ca-certificates nodejs npm" ;;
    dnf:containers) echo "shadow-utils" ;;
    dnf:buildkit) echo "rootlesskit slirp4netns" ;;
    dnf:display) echo "xkeyboard-config dejavu-sans-mono-fonts xorg-x11-fonts-misc xorg-x11-fonts-75dpi" ;;
    dnf:vm) echo "qemu-system-x86 qemu-system-aarch64 qemu-img qemu-common swtpm swtpm-tools" ;;
    dnf:extras) echo "xorg-x11-utils xorg-x11-server-utils xorg-x11-xkb-utils xterm xdotool ImageMagick python3-pip" ;;
    pacman:base) echo "base-devel pkgconf cmake fontconfig freetype2 libxkbcommon git curl ca-certificates nodejs npm" ;;
    pacman:containers) echo "shadow" ;;
    pacman:buildkit) echo "rootlesskit slirp4netns" ;;
    pacman:display) echo "xkeyboard-config ttf-dejavu xorg-fonts-misc" ;;
    pacman:vm) echo "qemu-system-x86 qemu-system-aarch64 qemu-img swtpm" ;;
    pacman:extras) echo "xorg-xlsfonts xorg-xdpyinfo xorg-xsetroot xorg-xev xorg-setxkbmap xorg-xmodmap xorg-xclock xterm xdotool imagemagick python-pip" ;;
    *) echo "" ;;
  esac
}

# The one package name a check should name when something is missing.
hint() {
  local thing="$1"
  case "$MANAGER" in
    dnf) case "$thing" in
      cc) echo gcc ;; cmake) echo cmake ;; pkg-config) echo pkgconf-pkg-config ;;
      fontconfig) echo fontconfig-devel ;; freetype2) echo freetype-devel ;; xkbcommon) echo libxkbcommon-devel ;;
      /usr/share/X11/xkb) echo xkeyboard-config ;;
      /usr/share/fonts/X11/misc/fonts.dir) echo xorg-x11-fonts-misc ;;
      qemu-system-x86_64 | qemu-system-aarch64 | qemu-img | swtpm) echo "$thing" ;;
      newuidmap | newgidmap) echo shadow-utils ;;
      rootlesskit | slirp4netns) echo "$thing" ;;
      buildkitd | buildctl | buildkit-runc) echo "the pinned BuildKit release (./install-system-deps.sh)" ;;
      browser) echo chromium ;;
      *) echo "$thing" ;;
    esac ;;
    pacman) case "$thing" in
      cc) echo base-devel ;; cmake) echo cmake ;; pkg-config) echo pkgconf ;;
      fontconfig) echo fontconfig ;; freetype2) echo freetype2 ;; xkbcommon) echo libxkbcommon ;;
      /usr/share/X11/xkb) echo xkeyboard-config ;;
      /usr/share/fonts/X11/misc/fonts.dir) echo xorg-fonts-misc ;;
      qemu-system-x86_64 | qemu-system-aarch64 | qemu-img | swtpm) echo "$thing" ;;
      newuidmap | newgidmap) echo shadow ;;
      rootlesskit | slirp4netns) echo "$thing" ;;
      buildkitd | buildctl | buildkit-runc) echo "the pinned BuildKit release (./install-system-deps.sh)" ;;
      browser) echo chromium ;;
      *) echo "$thing" ;;
    esac ;;
    *) case "$thing" in
      cc) echo build-essential ;; cmake) echo cmake ;; pkg-config) echo pkg-config ;;
      fontconfig) echo libfontconfig1-dev ;; freetype2) echo libfreetype-dev ;; xkbcommon) echo libxkbcommon-dev ;;
      /usr/share/X11/xkb) echo xkb-data ;;
      /usr/share/fonts/X11/misc/fonts.dir) echo xfonts-base ;;
      qemu-system-x86_64) echo qemu-system-x86 ;; qemu-system-aarch64) echo qemu-system-arm ;;
      qemu-img) echo qemu-utils ;; swtpm) echo swtpm ;;
      newuidmap | newgidmap) echo uidmap ;;
      rootlesskit | slirp4netns) echo "$thing" ;;
      buildkitd | buildctl | buildkit-runc) echo "the pinned BuildKit release (./install-system-deps.sh)" ;;
      browser) echo chromium ;;
      *) echo "$thing" ;;
    esac ;;
  esac
}

# Named for the report, resolved through the same hint map so the two never drift.
want_tool() { check_tool "$1" "$(hint "$1")" "${2:-required}"; }
want_pkgconfig() { check_pkgconfig "$1" "$(hint "$1")"; }
want_path() { check_path "$1" "$(hint "$1")" "${2:-required}"; }

# --- the report ---------------------------------------------------------------
report() {
  section "base — what the Rust workspace compiles and runs with"
  want_tool cc
  want_tool cmake
  want_tool pkg-config
  # The three `-sys` crates: the *dev* package is what puts a `.so` (not only a `.so.N`) in front of
  # the linker, so a runtime-only library is a build failure, not a silent downgrade.
  want_pkgconfig fontconfig
  want_pkgconfig freetype2
  want_pkgconfig xkbcommon
  want_tool git
  want_tool curl
  want_tool node
  want_tool npm

  if [ "$MINIMAL" = 0 ]; then
    section "display — the session's screen, with fonts and a keymap database"
    want_path /usr/share/X11/xkb
    want_path /usr/share/fonts/X11/misc/fonts.dir
    if have fc-match; then
      local family
      family="$(fc-match -f '%{file}' monospace 2>/dev/null || true)"
      if [ -n "$family" ] && [ -e "$family" ]; then
        printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "fontconfig monospace" "$family"
      else
        printf '  %sMISSING%s %-22s install: fonts-dejavu-core\n' "$RED" "$OFF" "fontconfig monospace"
        missing_required=1
      fi
    else
      want_path /usr/share/fonts/truetype/dejavu fonts-dejavu-core
    fi

    section "vm — the machines QEMU runs (base group plus this)"
    want_tool qemu-system-x86_64
    want_tool qemu-system-aarch64
    # The other architectures the panel can offer boards for: the harness works without them, it just
    # has fewer rows in the architecture list.
    want_tool qemu-system-riscv64 optional
    want_tool qemu-system-s390x optional
    want_tool qemu-system-ppc64 optional
    want_tool swtpm
    if have qemu-img; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "qemu-img" "$(command -v qemu-img)"
      # The harness runs whichever `qemu-img` is first on PATH, and an SDK's copy beside the system's
      # is a real trap on this machine (`specs/qemu-vms-specs.md` §13).
      case "$(command -v qemu-img)" in
        /usr/bin/*) ;;
        *) printf '  %snote%s    qemu-img is not the system one — put /usr/bin first on PATH if a disk is refused\n' "$DIM" "$OFF" ;;
      esac
    else
      check_tool qemu-img "$(hint qemu-img)"
    fi
    if [ -e /dev/kvm ]; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "acceleration" "/dev/kvm — machines run on KVM"
    else
      printf '  %snote%s    %-22s %s(no /dev/kvm: machines run under TCG, which is slower)%s\n' "$DIM" "$OFF" "acceleration" "$DIM" "$OFF"
    fi

    section "containers — the id-map helpers a rootless container's uid range writes"
    # §7.2: the range is on by default (the operator's whole `/etc/subuid` block), and a range is a
    # second id-map line, which only these setuid helpers may write. A deployment that asks for
    # `--container-uid-range 0` maps one uid and needs neither them nor a subuid block.
    want_tool newuidmap
    want_tool newgidmap

    section "buildkit — the real BuildKit builder (optional; the deployment's --buildkit switch serves it)"
    # §5: BuildKit is a real upstream daemon run per workspace under RootlessKit, so a deployment that
    # does not serve it is complete without any of these. One that does needs the pinned release (no
    # distribution packages buildkitd), which the install downloads and checksum-verifies.
    want_tool rootlesskit optional
    want_tool slirp4netns optional
    want_tool buildkitd optional
    want_tool buildctl optional
    if have buildkitd && ! have buildkit-runc; then
      printf '  %snote%s    %-22s %s(buildkitd without buildkit-runc: install the whole pinned release)%s\n' "$DIM" "$OFF" "buildkit-runc" "$DIM" "$OFF"
    fi

    section "sandbox — the tap and user namespace every element's network needs"
    # Every element of a workspace joins its workspace's network (a command, a background job, the
    # persistent shell, a container, a machine), and there is no fallback: a host that cannot make a
    # tap refuses to start. These two are the host side of that feature; `scripts/sandbox-network.sh`
    # sets both up and verifies them.
    if [ -c /dev/net/tun ]; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "/dev/net/tun" "the workspace network's tap can be created"
    else
      printf '  %sMISSING%s %-22s run: sudo scripts/sandbox-network.sh\n' "$RED" "$OFF" "/dev/net/tun"
      missing_required=1
    fi
    if have unshare && unshare -U true >/dev/null 2>&1; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "unprivileged userns" "the wrapper can isolate an element"
    else
      printf '  %sMISSING%s %-22s run: sudo scripts/sandbox-network.sh\n' "$RED" "$OFF" "unprivileged userns"
      missing_required=1
    fi
  fi

  if [ "$EXTRAS" = 1 ]; then
    section "extras — the test clients and the browser probes (all optional)"
    for tool in xlsfonts xsetroot xdpyinfo xev xmodmap setxkbmap xterm xdotool xclock convert python3; do
      want_tool "$tool" optional
    done
    check_path /usr/share/fonts/X11/75dpi "$(hint /usr/share/fonts/X11/misc/fonts.dir)" optional
    if have google-chrome || have chromium || have chromium-browser; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "browser" "$(command -v google-chrome || command -v chromium || command -v chromium-browser)"
    else
      printf '  %sopt%s     %-22s %s(not installed: %s)%s\n' "$DIM" "$OFF" "browser" "$DIM" "$(hint browser)" "$OFF"
    fi
  fi

  section "toolchain"
  if have cargo && have rustc; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "cargo" "$(cargo --version 2>/dev/null)"
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "rustc" "$(rustc --version 2>/dev/null)"
  elif [ "$WITH_RUST" = 1 ]; then
    printf '  %sMISSING%s %-22s --with-rust installs it with rustup\n' "$RED" "$OFF" "cargo"
    missing_required=1
  else
    printf '  %snote%s    %-22s %s(install Rust 1.85+, or re-run with --with-rust)%s\n' "$DIM" "$OFF" "cargo" "$DIM" "$OFF"
  fi
}

# --- installing ---------------------------------------------------------------
run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '  would run: %s\n' "$*"
    return 0
  fi
  "$@"
}

as_root() {
  if [ "$(id -u)" = 0 ]; then
    run "$@"
  elif have sudo; then
    run sudo "$@"
  else
    echo "install-system-deps.sh: need root to install packages, and there is no sudo here" >&2
    exit 1
  fi
}

install_group() {
  local group="$1"
  # The map hands back one line of package names; each is its own argument, so the list is split into
  # an array here rather than left to the shell's word splitting.
  local -a list
  read -r -a list <<<"$(packages "$group")"
  if [ "${#list[@]}" -eq 0 ]; then
    return 0
  fi
  echo "  $group: ${list[*]}"
  case "$MANAGER" in
    apt) as_root apt-get install -y --no-install-recommends "${list[@]}" ;;
    dnf) as_root dnf install -y "${list[@]}" ;;
    pacman) as_root pacman -S --needed --noconfirm "${list[@]}" ;;
  esac
}

# The pinned upstream BuildKit release (`specs/buildkit-support.md` §5.3): no distribution packages
# `buildkitd`, so the three binaries the rootless daemon needs are downloaded and verified by SHA-256
# before anything is installed. The pin — version **and** digest — lives in `scripts/fetch-buildkit.sh`,
# which is also what `make generate-dist` fetches them with: one pin, one place, no drift.
install_buildkit() {
  local script="$SCRIPT_DIR/scripts/fetch-buildkit.sh"
  echo "  buildkit: the pinned release (buildkitd, buildctl, buildkit-runc)"
  if [ ! -x "$script" ]; then
    echo "    $script is not there — skipping"
    return 0
  fi
  local pinned
  pinned="$(sed -n 's/^BUILDKIT_VERSION="\(.*\)"/\1/p' "$script" | head -n 1)"
  if [ -n "$pinned" ] && have buildkitd && buildkitd --version 2>/dev/null | grep -q "v$pinned"; then
    echo "  buildkit: buildkitd v$pinned is already here"
    return 0
  fi
  if [ "$DRY_RUN" = 1 ]; then
    printf '  would run: %s --out <scratch>, then install its bin/ into /usr/local/bin\n' "$script"
    return 0
  fi
  local scratch="$SCRIPT_DIR/temp/buildkit-install.$$"
  mkdir -p "$scratch"
  if ! "$script" --out "$scratch"; then
    echo "  buildkit: the pinned release could not be fetched; nothing was installed"
    rm -rf "$scratch"
    return 0
  fi
  as_root install -m 0755 "$scratch/bin/buildkitd" "$scratch/bin/buildctl" "$scratch/bin/buildkit-runc" /usr/local/bin/
  rm -rf "$scratch"
  echo "  buildkit: buildkitd, buildctl and buildkit-runc are in /usr/local/bin"
}

install_rust() {
  if have cargo; then
    echo "  cargo is already here: $(cargo --version)"
    return 0
  fi
  echo "  installing the Rust toolchain with rustup (minimal profile)"
  if [ "$DRY_RUN" = 1 ]; then
    printf '  would run: curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal\n'
    return 0
  fi
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
}

# The host side of the sandboxed network: `/dev/net/tun` and unprivileged user namespaces, neither of
# which is a package. `scripts/sandbox-network.sh` owns both (idempotent, with `--check`/`--revert`),
# and it verifies against the **invoking** user, so it is run through this script's own `as_root` —
# the operator's account is what must be able to open the tap.
install_sandbox_host() {
  local script="$SCRIPT_DIR/scripts/sandbox-network.sh"
  echo "  sandbox-network: /dev/net/tun and unprivileged user namespaces"
  if [ ! -x "$script" ]; then
    echo "    $script is not there or not executable — skipping"
    return 0
  fi
  if [ "$DRY_RUN" = 1 ]; then
    as_root "$script" --dry-run || true
  else
    # A host that cannot provide either capability cannot run the harness at all (it refuses to
    # start), but the install itself is not what fails here. The script's own output says what is
    # missing.
    as_root "$script" || true
  fi
}

# The tap and the user namespaces every element's workspace network needs (`§4.11`). Shared by both
# reports so the two cannot drift; `scripts/sandbox-network.sh` owns setting them up.
sandbox_report() {
  if [ -c /dev/net/tun ]; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "/dev/net/tun" "a command's tap can be created"
  else
    printf '  %sMISSING%s %-22s run: sudo %s\n' "$RED" "$OFF" "/dev/net/tun" "$SCRIPT_DIR/scripts/sandbox-network.sh"
    missing_required=1
  fi
  if have unshare && unshare -U true >/dev/null 2>&1; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "unprivileged userns" "the wrapper can isolate a command"
  else
    printf '  %sMISSING%s %-22s run: sudo %s\n' "$RED" "$OFF" "unprivileged userns" "$SCRIPT_DIR/scripts/sandbox-network.sh"
    missing_required=1
  fi
}

# --- the runtime mode: the host step of an *installed* deployment ------------------------------
#
# The tarball carries the programs, so nothing here builds or downloads anything, and **no QEMU is
# installed**: what a tarball cannot carry is what belongs to the host — the shared libraries the
# binaries link, the `/dev/kvm` grant (a device node, a group and a udev rule), the uid-map helpers
# (they must be setuid root, so a copy in `$HOME` is useless), the sandbox host, and the launcher's
# place on `PATH`. The script is invoked **without** sudo and uses it here where it needs it.

# The binaries the bundle came with, in the order a failure is worth reporting.
bundled_binaries() {
  printf '%s\n' "$APP_ROOT/bin/qemu-system-x86_64" "$APP_ROOT/bin/qemu-img" "$APP_ROOT/bin/handyman-harness"
}

# The shared libraries the loader cannot find for a binary. This is the honest list, whatever the
# package names are: the bundled QEMU is built with the audio, X11 and Wayland backends, and the loader
# needs each of those libraries present even when a machine runs headless with `-display none`.
missing_libraries() {
  local binary="$1"
  [ -x "$binary" ] || return 0
  ldd "$binary" 2>/dev/null | awk '/not found/ {print $1}' | sort -u
}

# Whether the **operator** can open /dev/kvm — asked as the operator, because this script may be
# running through sudo, where the answer would be root's.
user_can_open_kvm() {
  if [ "$(id -u)" = 0 ] && [ "$LAUNCH_USER" != root ] && have sudo; then
    sudo -n -u "$LAUNCH_USER" test -r /dev/kvm -a -w /dev/kvm 2>/dev/null
  else
    [ -r /dev/kvm ] && [ -w /dev/kvm ]
  fi
}

kvm_report() {
  if [ ! -e /dev/kvm ]; then
    printf '  %snote%s    %-22s %s(no /dev/kvm: machines run under TCG, which is much slower)%s\n' "$DIM" "$OFF" "acceleration" "$DIM" "$OFF"
  elif user_can_open_kvm; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "acceleration" "/dev/kvm is readable and writable by $LAUNCH_USER"
  else
    printf '  %sMISSING%s %-22s run: sudo %s %s\n' "$RED" "$OFF" "acceleration" "$SCRIPT_DIR/scripts/kvm-access.sh" "$LAUNCH_USER"
    missing_required=1
  fi
}

launcher_report() {
  local link="$LAUNCH_HOME/.local/bin/handyman"
  if [ -L "$link" ]; then
    printf '  %sok%s      %-22s %s -> %s\n' "$GREEN" "$OFF" "handyman" "$link" "$(readlink "$link")"
  elif [ -x "$link" ]; then
    printf '  %snote%s    %-22s %sa file of your own; this script will not replace it%s\n' "$DIM" "$OFF" "handyman" "$DIM" "$OFF"
  else
    printf '  %sMISSING%s %-22s run this installer (no --check) to add it\n' "$RED" "$OFF" "handyman on PATH"
    missing_required=1
  fi
}

report_runtime() {
  section "bundle — the programs and data that came in this tarball"
  local binary
  for binary in $(bundled_binaries); do
    if [ -x "$binary" ]; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "$(basename "$binary")" "$binary"
    else
      printf '  %sMISSING%s %-22s %s(the tarball is incomplete — extract it again)%s\n' "$RED" "$OFF" "$(basename "$binary")" "$DIM" "$OFF"
      missing_required=1
    fi
  done
  # QEMU resolves its data directory relative to its own executable (`<root>/bin/../share/qemu`), which
  # is where the keymaps live — and a missing keymap is **silent** (QEMU falls back to its built-in US
  # layout without saying so), so it is checked rather than assumed.
  if [ -d "$APP_ROOT/share/qemu/keymaps" ]; then
    printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "share/qemu/keymaps" "$APP_ROOT/share/qemu/keymaps"
  else
    printf '  %sMISSING%s %-22s %s(the tarball is incomplete — extract it again)%s\n' "$RED" "$OFF" "share/qemu/keymaps" "$DIM" "$OFF"
    missing_required=1
  fi

  section "libraries — what those binaries link, from this distro's packages"
  for binary in $(bundled_binaries); do
    [ -x "$binary" ] || continue
    local missing
    missing="$(missing_libraries "$binary" | tr '\n' ' ')"
    if [ -z "${missing// /}" ]; then
      printf '  %sok%s      %-22s %s\n' "$GREEN" "$OFF" "$(basename "$binary")" "every shared library is present"
    else
      printf '  %sMISSING%s %-22s %s\n' "$RED" "$OFF" "$(basename "$binary")" "$missing"
      missing_required=1
    fi
  done

  section "acceleration — KVM, so a machine is not emulated instruction by instruction"
  kvm_report

  section "containers — the id-map helpers a rootless container's uid range writes"
  want_tool newuidmap
  want_tool newgidmap

  section "buildkit — the rootless daemon's host tools (optional; --buildkit serves it)"
  want_tool rootlesskit optional
  want_tool slirp4netns optional

  section "sandbox — the tap and user namespace a command's own network needs"
  sandbox_report

  section "path — the handyman launcher"
  launcher_report
}

# The user-scoped half of an install: whatever is written into the operator's own home is done as the
# operator, so a script invoked through sudo cannot leave root-owned files behind in their account.
as_user() {
  if [ "$(id -u)" = 0 ] && [ "$LAUNCH_USER" != root ] && have sudo; then
    run sudo -u "$LAUNCH_USER" "$@"
  else
    run "$@"
  fi
}

# `/dev/kvm` access: the `kvm` group, a udev rule that also writes a named ACL, and a real KVM machine
# as proof — `scripts/kvm-access.sh` owns all three (and its `--revert`), and the grant belongs to the
# operator, so the operator's name is what it is given.
install_kvm_access() {
  local script="$SCRIPT_DIR/scripts/kvm-access.sh"
  echo "  kvm: /dev/kvm access for $LAUNCH_USER"
  if [ ! -x "$script" ]; then
    echo "    $script is not there — skipping (machines would run under TCG)"
    return 0
  fi
  if [ "$DRY_RUN" = 1 ]; then
    printf '  would run: sudo %s %s\n' "$script" "$LAUNCH_USER"
    return 0
  fi
  as_root "$script" "$LAUNCH_USER" || true
}

# The one thing this writes into the operator's home: a symlink in `~/.local/bin`, which a default
# Ubuntu account already has on `PATH` — `/etc/skel/.profile` adds it when it exists (measured on
# 22.04 and 24.04) — so there is no shell rc to edit, and `--revert` is a single `rm`.
link_launcher() {
  local dir="$LAUNCH_HOME/.local/bin"
  local target="$APP_ROOT/bin/handyman"
  local link="$dir/handyman"
  echo "  path: $link -> $target"
  if [ ! -x "$target" ]; then
    echo "    $target is not there — skipping"
    return 0
  fi
  if [ -e "$link" ] && [ ! -L "$link" ]; then
    echo "    $link is a file of your own, not a symlink — leaving it alone"
    return 0
  fi
  if [ "$DRY_RUN" = 1 ]; then
    printf '  would run: mkdir -p %s && ln -sfn %s %s\n' "$dir" "$target" "$link"
    return 0
  fi
  as_user mkdir -p "$dir"
  as_user ln -sfn "$target" "$link"
}

revert_runtime() {
  echo "${BOLD}handyman-harness — undoing the host changes${OFF}"
  local link="$LAUNCH_HOME/.local/bin/handyman"
  if [ -L "$link" ]; then
    as_user rm -f "$link"
    echo "  removed $link"
  else
    echo "  $link is not a symlink this install made — left alone"
  fi
  local kvm="$SCRIPT_DIR/scripts/kvm-access.sh"
  if [ -x "$kvm" ]; then
    if [ "$DRY_RUN" = 1 ]; then printf '  would run: sudo %s --revert %s\n' "$kvm" "$LAUNCH_USER"; else as_root "$kvm" --revert "$LAUNCH_USER" || true; fi
  fi
  local sandbox="$SCRIPT_DIR/scripts/sandbox-network.sh"
  if [ -x "$sandbox" ]; then
    if [ "$DRY_RUN" = 1 ]; then printf '  would run: sudo %s --revert\n' "$sandbox"; else as_root "$sandbox" --revert || true; fi
  fi
  echo "  $APP_ROOT itself is untouched — and so is database/, which is yours: remove them by hand"
  echo "  only when you mean to lose the sessions, images and disks in them."
}

install_runtime() {
  install_group runtime
  install_kvm_access
  install_sandbox_host
  link_launcher
  echo
  echo "checking what landed:"
  missing_required=0
  report_runtime
}

# Install a newer tarball over this one, **keeping `database/`**. That directory is the deployment's
# state — TLS keys, container images, VM disks, sessions — and unpacking a tarball over a live
# installation is exactly the operation that would destroy it.
upgrade_from_tarball() {
  local tarball="$1"
  if [ ! -f "$tarball" ]; then
    echo "install-system-deps.sh: no such tarball: $tarball" >&2
    exit 2
  fi
  # The EXIT trap runs after this function has returned, so the scratch path must live at the
  # script's top level: a `local scratch` is out of scope there, and `set -u` turns the cleanup
  # into "scratch: unbound variable" *after* a successful upgrade.
  UPGRADE_SCRATCH="$(mktemp -d)"
  trap 'rm -rf "${UPGRADE_SCRATCH:-}"' EXIT
  if ! tar -xzf "$tarball" -C "$UPGRADE_SCRATCH"; then
    echo "install-system-deps.sh: $tarball did not unpack" >&2
    exit 2
  fi
  local payload
  payload="$(find "$UPGRADE_SCRATCH" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
  if [ -z "$payload" ] || [ ! -d "$payload/bin" ]; then
    echo "install-system-deps.sh: $tarball does not look like a harness tarball (no <dir>/bin)" >&2
    exit 2
  fi
  echo "${BOLD}handyman-harness — upgrading $APP_ROOT from $(basename "$tarball")${OFF}"
  local entry
  for entry in bin share VERSION README LICENSES; do
    [ -e "$payload/$entry" ] || continue
    echo "  replacing $entry"
    rm -rf "${APP_ROOT:?}/$entry"
    cp -a "$payload/$entry" "$APP_ROOT/$entry"
  done
  echo "  database/ was left alone ($(du -sh "$APP_ROOT/database" 2>/dev/null | cut -f1) kept)"
}

# A host whose cargo home is read-only (the container this was written in) needs the redirect the
# project's AGENTS.md documents, or every cargo command fails with EROFS.
cargo_home_note() {
  if [ -d "$HOME/.cargo/registry" ] && [ ! -w "$HOME/.cargo/registry" ]; then
    printf '\n  %snote%s    %s is read-only: run cargo with\n' "$DIM" "$OFF" "$HOME/.cargo/registry"
    echo "          CARGO_HOME=\$PWD/temp/cargo RUSTC=\$HOME/.cargo/bin/rustc cargo …"
    echo "          (the Makefile already does this — see AGENTS.md)"
  fi
}

# `--upgrade` and `--revert` are whole operations of their own and run before anything else: replacing
# a live deployment's programs must not first decide it wants to install packages.
if [ -n "$UPGRADE_FILE" ]; then
  upgrade_from_tarball "$UPGRADE_FILE"
  exit 0
fi

if [ "$REVERT" = 1 ]; then
  revert_runtime
  exit 0
fi

if [ "$CHECK" = 1 ]; then
  if [ "$RUNTIME" = 1 ]; then
    printf '%shandyman-harness — what this installation needs from the host (%s)%s\n' "$BOLD" "$MANAGER" "$OFF"
    report_runtime
  else
    printf '%shandyman-harness — system dependencies (%s)%s\n' "$BOLD" "$MANAGER" "$OFF"
    report
  fi
  section "summary"
  if [ "$missing_required" = 0 ]; then
    printf '  %severything required is present%s\n' "$GREEN" "$OFF"
  else
    if [ "$RUNTIME" = 1 ]; then
      printf '  %ssomething required is missing%s — run %s%s --runtime%s to install it\n' "$RED" "$OFF" "$BOLD" "$0" "$OFF"
    else
      printf '  %ssomething required is missing%s — run %s%s%s to install it\n' "$RED" "$OFF" "$BOLD" "$0" "$OFF"
    fi
  fi
  if [ "$RUNTIME" = 0 ]; then cargo_home_note; fi
  exit "$missing_required"
fi

if [ "$RUNTIME" = 1 ]; then
  echo "${BOLD}handyman-harness — installing what this installation needs from the host${OFF}"
  echo "  package manager: $MANAGER"
  echo "  the deployment is $APP_ROOT, and its programs are already in bin/ — no QEMU is installed here"
  if [ "$MANAGER" != apt ]; then
    cat >&2 <<'EOF'
install-system-deps.sh: --runtime is implemented for Ubuntu 22.04 and 24.04 (apt).

The programs are in this installation's bin/ either way; what a host has to provide is the shared
libraries they link, the /dev/kvm grant, the uidmap helpers and the sandbox host. Run this script with
`--runtime --check` (no root, changes nothing) to see exactly which of those are missing, install them
by hand, and run the check again to confirm.
EOF
    exit 2
  fi
  if [ "$DRY_RUN" = 1 ]; then echo "${DIM}(dry run: nothing will be installed)${OFF}"; fi
  if [ "$DRY_RUN" = 0 ]; then
    echo "  refreshing the package index (apt-get update)"
    as_root apt-get update
  fi
  install_runtime
  printf '\n%s%s%s\n' "$BOLD" "after this" "$OFF"
  cat <<EOF
  handyman                 start the harness (https://127.0.0.1:8385, container admin port 2376); the
                           first run mints the deployment's TLS pair into database/tls
  handyman --help          give it flags of your own — the launcher passes them through
  handyman-certificates    mint the server pair for another name, or export a docker client bundle
  $0 --runtime --check    re-check this host at any time (no root)
EOF
  exit 0
fi

echo "${BOLD}handyman-harness — installing system dependencies${OFF}"
echo "  package manager: $MANAGER"
if [ "$MANAGER" = unknown ]; then
  cat >&2 <<'EOF'
install-system-deps.sh: this distro's package manager is not one I know (apt, dnf, pacman).

Install the equivalents of these by hand, then run `./install-system-deps.sh --check` to confirm:

  base     a C compiler and make, cmake, pkg-config, the development packages of
           fontconfig / freetype2 / libxkbcommon, git, curl, ca-certificates, nodejs, npm
  display  the X keyboard configuration database (xkb-data), DejaVu fonts, and the bitmap
           X font paths (xfonts-base, xfonts-75dpi)
  vm       QEMU for x86_64 and aarch64, qemu-img, QEMU's own data files, swtpm and swtpm-tools
  containers  the `uidmap` package (newuidmap/newgidmap) — the setuid helpers write a rootless
           container's uid range (Debian: uidmap, Fedora: shadow-utils, Arch: shadow)
  buildkit the pinned BuildKit release — `buildkitd`, `buildctl` and `buildkit-runc` v0.33.0 from
           https://github.com/moby/buildkit/releases/tag/v0.33.0 — plus `rootlesskit` and `slirp4netns`
           (the per-workspace rootless daemon and its private network; specs/buildkit-support.md §5)
  extras   xlsfonts, xsetroot, xdpyinfo, xev, xmodmap, setxkbmap, xterm, xdotool, xclock,
           ImageMagick, python3-venv, and a Chromium/Chrome the probes can drive
EOF
  exit 2
fi

if [ "$DRY_RUN" = 1 ]; then echo "${DIM}(dry run: nothing will be installed)${OFF}"; fi
if [ "$MANAGER" = apt ] && [ "$DRY_RUN" = 0 ]; then
  echo "  refreshing the package index (apt-get update)"
  as_root apt-get update
fi
install_group base
if [ "$MINIMAL" = 0 ]; then
  install_group display
  install_group vm
  install_group containers
  install_group buildkit
  install_buildkit
  install_sandbox_host
fi
if [ "$EXTRAS" = 1 ]; then install_group extras; fi
if [ "$WITH_RUST" = 1 ]; then install_rust; fi

printf '\n%s%s%s\n' "$BOLD" "after this" "$OFF"
cat <<'EOF'
  make deps                 the front end's own packages (npm, into a local cache)
  make build-frontend       build frontend/build — harness-httpd embeds it at compile time
  make build                build the Rust workspace
  make test                 the Rust and frontend unit tests
  make system-test          build everything and verify the served app over HTTPS
EOF
if [ "$DRY_RUN" = 0 ]; then
  echo
  echo "checking what landed:"
  CHECK=1
  report || true
  cargo_home_note
fi
