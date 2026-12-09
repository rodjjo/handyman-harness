#!/usr/bin/env python3
"""Download, build, and install the QEMU version `harness-qemu` expects.

This script reproduces, on any Linux machine, the exact QEMU 11.1.1 that the
harness needs: every architecture `internal_libs/harness-qemu/src/platform.rs`
can name, KVM acceleration, and every feature its argv depends on. The harness
launches every machine with

    -sandbox on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny

and a graphical machine with `-vnc`, a shared folder with `-virtfs`, a TPM with
`-tpmdev emulator`, and a Raspberry Pi board with `-kernel`/`-dtb` (FDT) — so a
QEMU built without seccomp (or without VNC, virtfs, TPM or FDT) refuses a machine
at its first start. That is why this script goes out of its way to obtain
libseccomp without touching the system, and why it enables those features
explicitly instead of leaving them on `auto`.

What it does, in order:

  1. Checks the build prerequisites (a C compiler, pkg-config, glib/pixman/zlib).
  2. Creates a scratch directory and a Python venv with meson + ninja.
  3. Resolves libseccomp: system dev package if present, otherwise it downloads
     the distribution's `libseccomp-dev` package, extracts only the headers, and
     writes a pkg-config file that links against the already-installed runtime.
  4. Downloads the official QEMU tarball, verifies its SHA-256, and extracts it.
  5. Configures **out of tree** (`<workdir>/build`, so a re-run reconfigures in
     place instead of rebuilding from scratch) with the harness's feature set,
     then checks that `config-host.h` really defines each of them.
  6. Builds, stage-installs into the scratch directory, and smoke-tests the
     result: version, accelerators, the conduit netdev backends, a `-sandbox`
     QMP quit, and a real machine started with the harness's own argv (a
     datagram socketpair + disk + VGA/VNC + sandbox) reaching `running`.
  7. Installs into the prefix (default /usr/local) and creates the
     `qemu-system-ppc64le -> qemu-system-ppc64` symlink, using sudo when needed.
     With `--out DIR` the staged tree is instead copied into DIR (bin/ + share/qemu/) and no
     root is used at all — that is what the release tarball's `make build-qemu` runs, and it
     is the layout QEMU itself reads its data directory from (relative to its executable).

Usage:

    python3 download-build-install-qemu.py                # build + install
    python3 download-build-install-qemu.py --no-install   # build + verify only
    python3 download-build-install-qemu.py --workdir DIR  # scratch in DIR
    python3 download-build-install-qemu.py --prefix /usr  # install elsewhere
    python3 download-build-install-qemu.py --out target/qemu  # no-root install into a bundle
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path

QEMU_VERSION = "11.1.1"
QEMU_TARBALL = f"qemu-{QEMU_VERSION}.tar.xz"
QEMU_URL = f"https://download.qemu.org/{QEMU_TARBALL}"
# SHA-256 of the official qemu-11.1.1.tar.xz (download.qemu.org), cross-checked against
# FreeBSD's emulators/qemu distinfo (same digest and byte size).
QEMU_SHA256 = "079ffbff8a7111bbc89022107cbabf3bbfd614d5fc9d7cc675991196aca12482"

# Every `qemu-system-*` binary the harness's platform table can name.
# (loongarch64 needs QEMU >= 7.1, hence this build rather than jammy's 6.2.)
HARNESS_TARGETS = [
    "x86_64-softmmu",
    "i386-softmmu",
    "aarch64-softmmu",
    "arm-softmmu",
    "riscv64-softmmu",
    "riscv32-softmmu",
    "ppc64-softmmu",
    "ppc-softmmu",
    "s390x-softmmu",
    "mips64el-softmmu",
    "loongarch64-softmmu",
]

# The exact `-sandbox` flags the harness passes (harness-qemu/src/argv.rs).
HARNESS_SANDBOX = "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny"

# The QEMU features the harness's argv depends on, as configure flags. Every one is a code path in
# `harness-qemu/src/argv.rs`, and a QEMU built without it refuses the machine that needs it:
#
#   seccomp   `-sandbox on,obsolete=deny,…` — passed on **every** machine, so without it nothing starts
#   vnc       `-vnc unix:…` for a graphical machine (`display: vnc`, §6.2)
#   virtfs    `-virtfs local,path=…,mount_tag=hostshare` for a shared folder (§3.8)
#   tpm       `-tpmdev emulator` + `-device tpm-tis` for `tpm: true` (§3.7)
#   fdt       `-kernel`/`-dtb`/`-append`, which a Raspberry Pi board boots from (§13) — `internal`
#             builds QEMU's bundled dtc, so no system libfdt is required
#
# `dgram`/`stream`/`socket` need no flag: QEMU always builds those three netdev backends (`slirp`'s
# `user` backend is the only one that is optional, and the harness never uses it — its network is a
# socketpair, §4.5).
QEMU_FEATURES = {
    "seccomp": "--enable-seccomp",
    "vnc": "--enable-vnc",
    "virtfs": "--enable-virtfs",
    "tpm": "--enable-tpm",
    "fdt": "--enable-fdt=internal",
}

# The `#define`s those flags must leave in the build's `config-host.h`; verified after configure, so a
# missing feature is a build-time error rather than a machine that fails at its first start.
QEMU_FEATURE_DEFINES = {
    "seccomp": "CONFIG_SECCOMP",
    "vnc": "CONFIG_VNC",
    "virtfs": "CONFIG_VIRTFS",
    "tpm": "CONFIG_TPM",
    "fdt": "CONFIG_FDT",
}


def log(msg: str) -> None:
    print(f"==> {msg}", flush=True)


def warn(msg: str) -> None:
    print(f"    warning: {msg}", flush=True)


def die(msg: str) -> "SystemExit":
    print(f"error: {msg}", file=sys.stderr, flush=True)
    raise SystemExit(1)


def have(tool: str) -> bool:
    return shutil.which(tool) is not None


def sh(cmd, *, env=None, cwd=None, stdin=None, check=True):
    """Run a command, print it, and return its CompletedProcess."""
    print("+ " + " ".join(shlex.quote(str(c)) for c in cmd), flush=True)
    proc = subprocess.run(
        [str(c) for c in cmd],
        env=env,
        cwd=str(cwd) if cwd else None,
        input=stdin,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if proc.stdout:
        sys.stdout.write(proc.stdout)
    if check and proc.returncode != 0:
        die(f"command failed ({proc.returncode}): {cmd[0]}")
    return proc


def download(url: str, dest: Path) -> None:
    """Download `url` into `dest`, retrying a few times."""
    if dest.exists() and dest.stat().st_size > 0:
        log(f"{dest.name} already present; reusing it")
        return
    log(f"downloading {url}")
    last_err: Exception | None = None
    for attempt in range(3):
        try:
            with urllib.request.urlopen(url, timeout=120) as resp, open(dest, "wb") as out:
                shutil.copyfileobj(resp, out, length=1024 * 1024)
            log(f"  -> {dest} ({dest.stat().st_size} bytes)")
            return
        except Exception as err:  # noqa: BLE001 - retried below
            last_err = err
            dest.unlink(missing_ok=True)
            print(f"    attempt {attempt + 1} failed: {err}", flush=True)
    die(f"could not download {url}: {last_err}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def pkgconfig_flags(module: str, env: dict | None = None) -> str | None:
    """The Cflags a pkg-config module contributes, or None if absent."""
    proc = subprocess.run(
        ["pkg-config", "--cflags", module],
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    return proc.stdout.strip() if proc.returncode == 0 else None


def header_has_sysrawrc(cflags: str | None) -> bool:
    """Whether <seccomp.h> exposes SCMP_FLTATR_API_SYSRAWRC (libseccomp >= 2.4)."""
    if not cflags:
        return False
    src = "#include <seccomp.h>\nint main(void){(void)SCMP_FLTATR_API_SYSRAWRC;return 0;}\n"
    proc = subprocess.run(
        ["cc"] + shlex.split(cflags) + ["-x", "c", "-", "-o", os.devnull],
        input=src,
        text=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return proc.returncode == 0


def system_runtime_lib(soname: str) -> Path | None:
    """Locate a shared library by soname via ldconfig."""
    if not have("ldconfig"):
        return None
    proc = subprocess.run(
        ["ldconfig", "-p"], text=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    )
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 4 and parts[0] == soname and "=>" in parts:
            return Path(parts[-1])
    return None


def resolve_seccomp(workdir: Path) -> str | None:
    """Return a PKG_CONFIG_PATH dir for libseccomp, or None to use the system.

    The goal is a libseccomp >= 2.4 dev setup without requiring root. Three
    strategies, in order: the system dev package, an `apt-get download` of the
    dev package, and finally a clear error.
    """
    flags = pkgconfig_flags("libseccomp")
    if flags is not None:
        if header_has_sysrawrc(flags):
            log("libseccomp: using the system dev package")
            return None
        warn("system libseccomp headers found but too old for SCMP_FLTATR_API_SYSRAWRC")

    if have("apt-get") and have("dpkg-deb"):
        log("libseccomp: obtaining headers from the libseccomp-dev package")
        stage = workdir / "libseccomp"
        inc = stage / "include"
        lib = stage / "lib"
        pc = stage / "pkgconfig"
        inc.mkdir(parents=True, exist_ok=True)
        lib.mkdir(parents=True, exist_ok=True)
        pc.mkdir(parents=True, exist_ok=True)

        deb_dir = workdir / "deb"
        deb_dir.mkdir(parents=True, exist_ok=True)
        proc = subprocess.run(
            ["apt-get", "download", "libseccomp-dev"],
            cwd=str(deb_dir), text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        deb: Path | None = None
        if proc.returncode == 0:
            cands = sorted(deb_dir.glob("libseccomp-dev_*.deb"))
            if cands:
                deb = cands[-1]
        if deb is None:
            warn("apt-get download failed; falling back to a pinned .deb URL")
            deb = deb_dir / "libseccomp-dev.deb"
            download(
                "http://archive.ubuntu.com/ubuntu/pool/main/libs/libseccomp/"
                "libseccomp-dev_2.5.3-2ubuntu3~22.04.1_amd64.deb",
                deb,
            )

        extract = workdir / "libseccomp-dev-extracted"
        if extract.exists():
            shutil.rmtree(extract)
        extract.mkdir(parents=True)
        sh(["dpkg-deb", "-x", str(deb), str(extract)])

        header = extract / "usr" / "include" / "seccomp.h"
        syscalls = extract / "usr" / "include" / "seccomp-syscalls.h"
        if not header.exists() or not syscalls.exists():
            die("the libseccomp-dev package has no seccomp.h / seccomp-syscalls.h")
        shutil.copy2(header, inc / "seccomp.h")
        shutil.copy2(syscalls, inc / "seccomp-syscalls.h")

        runtime = system_runtime_lib("libseccomp.so.2")
        if runtime is None:
            die("libseccomp.so.2 is not installed on this host (install libseccomp2)")
        # `-lseccomp` needs libseccomp.so; point it at the real runtime soname.
        (lib / "libseccomp.so").unlink(missing_ok=True)
        (lib / "libseccomp.so.2").unlink(missing_ok=True)
        (lib / "libseccomp.so.2").symlink_to(runtime)
        (lib / "libseccomp.so").symlink_to("libseccomp.so.2")

        (pc / "libseccomp.pc").write_text(
            f"prefix={stage}\n"
            f"exec_prefix=${{prefix}}\n"
            f"libdir=${{prefix}}/lib\n"
            f"includedir=${{prefix}}/include\n\n"
            "Name: libseccomp\n"
            "Description: The enhanced seccomp library\n"
            "URL: https://github.com/seccomp/libseccomp\n"
            "Version: 2.5.3\n"
            "Cflags: -I${includedir}\n"
            "Libs: -L${libdir} -lseccomp\n"
        )
        # Confirm it actually resolves before configuring QEMU with it.
        probe = subprocess.run(
            ["pkg-config", "--modversion", "libseccomp"],
            env={**os.environ, "PKG_CONFIG_PATH": str(pc)},
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        if probe.returncode != 0:
            die(f"staged libseccomp pkg-config failed: {probe.stdout}")
        staged_env = {**os.environ, "PKG_CONFIG_PATH": str(pc)}
        staged_flags = pkgconfig_flags("libseccomp", env=staged_env)
        if not header_has_sysrawrc(staged_flags):
            die("the staged libseccomp headers lack SCMP_FLTATR_API_SYSRAWRC")
        log(f"libseccomp: staged headers + .pc ({probe.stdout.strip()})")
        return str(pc)

    die(
        "libseccomp dev headers are required and this host has no apt-get; "
        "install the dev package (e.g. `sudo dnf install libseccomp-devel` or "
        "`sudo pacman -S libseccomp`) and re-run, or pass --no-seccomp for a QEMU "
        "the harness will refuse."
    )


def check_build_deps() -> None:
    log("checking build prerequisites")
    for tool in ("cc", "pkg-config", "python3"):
        if not have(tool):
            die(f"`{tool}` is required (install a C compiler / pkg-config / python3)")
    needed = {
        "glib-2.0": "libglib2.0-dev (Debian) / glib2-devel (Fedora) / glib2 (Arch)",
        "pixman-1": "libpixman-1-dev (Debian) / pixman-devel (Fedora) / pixman (Arch)",
        "zlib": "zlib1g-dev (Debian) / zlib-devel (Fedora) / zlib (Arch)",
    }
    missing = [m for m in needed if pkgconfig_flags(m) is None]
    if missing:
        for m in missing:
            print(f"    missing pkg-config module `{m}` -> install {needed[m]}", file=sys.stderr)
        die("install the development packages listed above and re-run")


def venv_tool(venv_bin: Path, name: str) -> Path:
    """The venv's own `name`, or the one on PATH, or a clear refusal."""
    candidate = venv_bin / name
    if candidate.exists():
        return candidate
    found = shutil.which(name)
    if found:
        return Path(found)
    die(f"`{name}` is neither in {venv_bin} nor on PATH")


def setup_toolchain(workdir: Path) -> tuple[Path, Path]:
    """Create a venv with meson + ninja; return (venv_bin, meson)."""
    log("setting up a Python venv with meson + ninja")
    venv = workdir / "venv"
    venv_bin = venv / "bin"
    if not (venv_bin / "python").exists():
        sh(["python3", "-m", "venv", str(venv)])
    # Either tool can be missing from a venv that predates this script (a partial install, or one made
    # before ninja was added): check both, not only meson, and let pip's install be the idempotent fix.
    # `distlib` is needed by QEMU's own `mkvenv` bootstrap.
    if not (venv_bin / "meson").exists() or not (venv_bin / "ninja").exists():
        sh([str(venv_bin / "pip"), "install", "--quiet", "--upgrade", "pip", "meson", "ninja", "distlib"])
    else:
        log("venv already present")
    return venv_bin, venv_tool(venv_bin, "meson")


def configure_qemu(src: Path, build: Path, venv_bin: Path, opts, pkgconfig_path: str | None) -> None:
    log("configuring QEMU (out of tree, so a re-run reconfigures in place)")
    # **Out of tree** matters: QEMU's `configure`, run from the source directory, creates `./build`,
    # re-execs itself there, and `rm -rf`s that directory on the next run — so an in-source build is
    # never incremental. Invoking it from an empty build directory is the supported out-of-tree path,
    # and meson then reconfigures the existing build instead of starting over.
    build.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["PATH"] = f"{venv_bin}:{env.get('PATH', '')}"
    if pkgconfig_path:
        env["PKG_CONFIG_PATH"] = (
            f"{pkgconfig_path}:{env['PKG_CONFIG_PATH']}"
            if env.get("PKG_CONFIG_PATH")
            else pkgconfig_path
        )

    cmd = [
        str(src / "configure"),
        f"--prefix={opts.prefix}",
        # `opts.targets` is already a comma-separated list (argparse's default is `",".join(...)`):
        # joining it again would iterate its characters and ask for targets named `x`, `8`, `6`, …
        f"--target-list={opts.targets}",
    ]
    if not opts.no_kvm:
        cmd.append("--enable-kvm")
    for feature, flag in QEMU_FEATURES.items():
        if feature == "seccomp" and opts.no_seccomp:
            continue
        cmd.append(flag)
    if opts.no_seccomp:
        cmd.append("--disable-seccomp")
    # `--disable-werror`: a warning from a newer compiler must not fail a build whose QEMU the harness
    # only needs to run. `-tools` builds `qemu-img`, which creates every target disk.
    cmd += ["--enable-tools", "--disable-werror", "--disable-gtk", "--disable-sdl", "--disable-docs"]

    sh(cmd, env=env, cwd=build)


def verify_features(build: Path, no_seccomp: bool) -> None:
    """Require the features the harness needs, from the build's own `config-host.h`.

    A runtime smoke test can only catch a feature the smoke happens to exercise; this reads what
    configure actually enabled, so `--enable-vnc` that silently stayed off is a refusal here.
    """
    header = build / "config-host.h"
    if not header.exists():
        die(f"{header} is missing: configure did not produce a build")
    text = header.read_text()
    missing = [
        f"{define} ({feature})"
        for feature, define in QEMU_FEATURE_DEFINES.items()
        if not (feature == "seccomp" and no_seccomp) and f"#define {define}" not in text
    ]
    if missing:
        die("the configured QEMU is missing features the harness needs: " + ", ".join(missing))
    enabled = [f for f in QEMU_FEATURE_DEFINES if not (f == "seccomp" and no_seccomp)]
    log("features enabled: " + " ".join(enabled))


def build_qemu(build: Path, jobs: int, ninja: Path) -> None:
    log(f"building QEMU with {jobs} jobs (incremental on re-runs)")
    sh([str(ninja), "-j", str(jobs)], cwd=build)


def stage_install(meson: Path, build: Path, stage: Path, prefix: str) -> Path:
    """Install into stage/ (DESTDIR), so the result is verifiable without root."""
    log("staging install for verification")
    if stage.exists():
        shutil.rmtree(stage)
    sh([str(meson), "install", "--no-rebuild", "--destdir", str(stage), "-C", str(build)])
    # A --destdir install lands under <stage>/<prefix-without-leading-slash>.
    return stage / prefix.lstrip("/") / "bin"


def qmp_query(qmp_socket: Path, commands: list[str], timeout: float = 5.0) -> list[str]:
    """Talk to a machine's QMP socket and return one reply per command."""
    deadline = time.time() + timeout
    replies: list[str] = []
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        while True:
            try:
                sock.connect(str(qmp_socket))
                break
            except OSError:
                if time.time() > deadline:
                    raise
                time.sleep(0.05)
        greeting = sock.recv(4096)  # QEMU's `QMP` banner
        _ = greeting
        for command in commands:
            sock.sendall((command + "\n").encode())
            replies.append(sock.recv(65536).decode(errors="replace"))
    return replies


def harness_launch_smoke(bindir: Path, sandbox_flags: str | None) -> None:
    """Start a machine with the argv `harness-qemu` builds, and require it to reach `running`.

    This is the check the build script was missing: `-sandbox` alone does not prove the machine can
    start. The harness hands QEMU one end of a **datagram socketpair** as an inherited descriptor and
    names it `-netdev dgram,…,local.type=fd,local.str=<n>`; that option spelling is QEMU's, not the
    harness's to guess, and a wrong one (`addr` instead of `local`, the bug this caught) is refused
    before the guest ever runs. QEMU is given the real argv shape here — disk, conduit, VGA + tablet,
    VNC, USB keyboard, serial, QMP — so seccomp, dgram, VNC and the disk are proven together.
    """
    qemu = bindir / "qemu-system-x86_64"
    qimg = bindir / "qemu-img"
    if not qimg.exists():
        warn("qemu-img is not in this build; skipping the harness-argv smoke test")
        return

    with tempfile.TemporaryDirectory(prefix="qemu-harness-smoke-") as tmp:
        tmp_path = Path(tmp)
        disk = tmp_path / "disk.qcow2"
        created = sh([str(qimg), "create", "-f", "qcow2", str(disk), "64M"], check=False)
        if created.returncode != 0 or not disk.exists():
            die(f"qemu-img could not create a disk:\n{created.stdout}")

        # `dgram` takes a **connected datagram** socket, so one end of the socketpair is inherited by
        # QEMU and the harness keeps the other (here nobody reads it: the machine only has to start).
        _ours, guest = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        fd = guest.fileno()
        os.set_inheritable(fd, True)
        # The shared folder (`-virtfs`, §3.8) needs a real directory; `multidevs=remap` and
        # `security_model=none` are the argv's own options, so this also pins their spelling.
        share = tmp_path / "share"
        share.mkdir()
        argv = [
            str(qemu),
            "-machine", "q35,accel=tcg",
            "-m", "256", "-smp", "1",
            "-name", "handyman-harness:smoke",
            "-drive", f"file={disk},if=virtio,format=qcow2",
            "-boot", "order=c",
            "-netdev", f"dgram,id=net0,local.type=fd,local.str={fd}",
            "-device", "virtio-net-pci,netdev=net0,mac=52:54:00:00:00:01",
            "-virtfs", f"local,path={share},mount_tag=hostshare,security_model=none,multidevs=remap",
            "-device", "VGA,edid=on,xres=1280,yres=800",
            "-device", "virtio-tablet-pci",
            "-vnc", f"unix:{tmp_path}/vnc.sock,share=force-shared",
            "-device", "qemu-xhci",
            "-device", "usb-kbd",
            "-k", "en-us",
            "-serial", f"unix:{tmp_path}/console.sock,server=on,wait=off",
            "-qmp", f"unix:{tmp_path}/qmp.sock,server=on,wait=off",
            "-display", "none", "-nodefaults", "-no-user-config",
        ]
        if sandbox_flags:
            argv += ["-sandbox", sandbox_flags]

        proc = subprocess.Popen(
            argv, pass_fds=[fd], stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        try:
            # A refused option makes QEMU exit at once, with its own sentence on stderr.
            deadline = time.time() + 5
            while proc.poll() is None and time.time() < deadline:
                time.sleep(0.1)
            if proc.poll() is not None:
                _out, err = proc.communicate()
                die(
                    "this QEMU refused the harness's own argv — the machine could not start:\n"
                    + err.decode(errors="replace").strip()
                )
            replies = qmp_query(
                tmp_path / "qmp.sock",
                ['{"execute":"qmp_capabilities"}', '{"execute":"query-status"}'],
            )
            if not replies or '"running": true' not in replies[-1]:
                die(f"the machine did not report running over QMP: {replies}")
            log("harness-argv smoke OK (dgram + disk + VGA/VNC + virtfs + sandbox, machine running)")
        finally:
            proc.kill()
            proc.wait()


def smoke_test(bindir: Path, sandbox_flags: str | None) -> None:
    qemu = bindir / "qemu-system-x86_64"
    if not qemu.exists():
        die(f"{qemu} missing after install")

    version_out = sh([str(qemu), "--version"], check=False).stdout
    version = version_out.splitlines()[0] if version_out.strip() else "(no version output)"
    log(f"installed: {version}")

    accel = sh([str(qemu), "-accel", "help"], check=False).stdout
    accel = " ".join(accel.split())
    log(f"accelerators: {accel}")

    netdev = subprocess.run(
        [str(qemu), "-netdev", "help"], text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
    ).stdout
    backends = sorted(
        {w for w in netdev.split() if w in ("dgram", "stream", "socket", "tap", "user")}
    )
    log(f"netdev backends: {' '.join(backends) if backends else 'none found'}")
    # The harness gives a machine its network over one of these; it prefers `dgram`, then `stream`,
    # then the legacy `socket`. A build with none of them cannot start a machine at all (`manager.rs`
    # refuses with a sentence naming this list), so the build that lacks them is a broken build.
    conduit = [name for name in ("dgram", "stream", "socket") if name in backends]
    if not conduit:
        die(f"this QEMU has none of dgram/stream/socket: {netdev.strip()}")
    log(f"conduit backends: {' '.join(conduit)} (the harness uses {conduit[0]})")

    accel_flag = "kvm" if os.path.exists("/dev/kvm") else "tcg"
    cmd = [
        str(qemu),
        "-machine", "q35",
        "-accel", accel_flag,
        "-display", "none",
        "-nodefaults",
        "-S",
    ]
    if sandbox_flags:
        cmd += ["-sandbox", sandbox_flags]
    cmd += ["-qmp", "stdio"]
    proc = sh(cmd, stdin='{"execute":"qmp_capabilities"}\n{"execute":"quit"}\n', check=False)
    if proc.returncode != 0 or '"return": {}' not in proc.stdout:
        die(f"QMP smoke test failed (accel={accel_flag}):\n{proc.stdout}")
    log(f"smoke test OK (accel={accel_flag}{', sandbox' if sandbox_flags else ''})")

    harness_launch_smoke(bindir, sandbox_flags)


def install_to_dir(staged_prefix: Path, out: Path) -> Path:
    """Copy a staged prefix into `out` — the no-root install a **bundle** needs.

    `meson install --destdir` already produced the whole tree (`bin/`, `share/qemu/`); the only thing
    missing is putting it where the deployment wants it, and that is a copy, not a package manager.
    The tree is copied with its symlinks intact (`qemu-system-ppc64le` is one) and over whatever is
    already there, so a rebuild replaces it in place.
    """
    log(f"installing the staged tree into {out}")
    if not staged_prefix.is_dir():
        die(f"{staged_prefix} is missing: nothing was staged to install")
    out.mkdir(parents=True, exist_ok=True)
    for entry in sorted(staged_prefix.iterdir()):
        target = out / entry.name
        # Replace each top-level entry **wholesale**: a re-run must not trip over what the last one
        # left, and a symlink (`qemu-system-ppc64le`) is exactly what `copytree` refuses to overwrite
        # when the destination file is already there.
        if target.is_symlink() or target.is_file():
            target.unlink()
        elif target.is_dir():
            shutil.rmtree(target)
        if entry.is_dir() and not entry.is_symlink():
            shutil.copytree(entry, target, symlinks=True)
        else:
            shutil.copy2(entry, target, follow_symlinks=False)
    return out / "bin"


def install_to_prefix(meson: Path, build: Path, prefix: Path, opts) -> bool:
    """Install into the configured prefix; return True if it was done here."""
    log(f"installing into {prefix}")
    link = prefix / "bin" / "qemu-system-ppc64le"

    def install_commands() -> list[list[str]]:
        return [
            [str(meson), "install", "--no-rebuild", "-C", str(build)],
            ["ln", "-sf", "qemu-system-ppc64", str(link)],
        ]

    if os.geteuid() == 0:
        for cmd in install_commands():
            sh(cmd)
        return True

    # Passwordless sudo? Use it. Otherwise leave the commands for the operator.
    if have("sudo") and subprocess.run(["sudo", "-n", "true"], stdout=subprocess.DEVNULL,
                                       stderr=subprocess.DEVNULL).returncode == 0:
        for cmd in install_commands():
            sh(["sudo", "-n", *cmd])
        return True

    print("")
    print("    The build is done, but installing into %s needs root," % prefix)
    print("    and sudo requires a password here. Run these as yourself:")
    print("")
    for cmd in install_commands():
        print("        sudo " + " ".join(shlex.quote(str(c)) for c in cmd))
    print("")
    return False


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Download, build and install the QEMU the harness needs.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    ap.add_argument("--qemu-version", default=QEMU_VERSION,
                    help="QEMU version (only %(default)s is verified)")
    ap.add_argument("--workdir", default=None,
                    help="scratch dir (default: ~/.cache/qemu-harness-build/<version>)")
    ap.add_argument("--prefix", default="/usr/local", help="install prefix")
    ap.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 1)),
                    help="parallel build jobs")
    ap.add_argument("--targets", default=",".join(HARNESS_TARGETS),
                    help="comma-separated softmmu targets")
    ap.add_argument("--no-kvm", action="store_true", help="do not pass --enable-kvm")
    ap.add_argument("--no-seccomp", action="store_true",
                    help="build WITHOUT seccomp (the harness will refuse this QEMU)")
    ap.add_argument("--no-install", action="store_true",
                    help="build + verify only; do not install into the prefix")
    ap.add_argument("--out", default=None,
                    help="copy the staged tree (bin/ + share/qemu/) into this directory and stop; "
                         "needs no root, which is what the tarball's build-qemu uses")
    ap.add_argument("--no-verify", action="store_true",
                    help="skip SHA-256 verification of the tarball")
    opts = ap.parse_args()

    if opts.qemu_version != QEMU_VERSION:
        warn(f"only {QEMU_VERSION} has a pinned SHA-256 here; verification will be skipped")
        opts.no_verify = True

    workdir = Path(
        opts.workdir or os.path.expanduser(f"~/.cache/qemu-harness-build/{opts.qemu_version}")
    ).expanduser().resolve()
    workdir.mkdir(parents=True, exist_ok=True)
    log(f"workdir: {workdir}")

    check_build_deps()

    # --- toolchain (meson + ninja in a venv) ---
    venv_bin, meson = setup_toolchain(workdir)

    # --- libseccomp ---
    pkgconfig_path = None if opts.no_seccomp else resolve_seccomp(workdir)

    # --- source ---
    src = workdir / f"qemu-{opts.qemu_version}"
    build = workdir / "build"
    tarball = workdir / QEMU_TARBALL
    download(QEMU_URL, tarball)
    if not opts.no_verify:
        log("verifying tarball SHA-256")
        actual = sha256_file(tarball)
        if actual != QEMU_SHA256:
            die(f"SHA-256 mismatch for {tarball.name}:\n  got      {actual}\n  expected {QEMU_SHA256}")
        log("SHA-256 OK")
    if not src.exists():
        log("extracting source")
        with tarfile.open(tarball) as tf:
            tf.extractall(workdir)

    # --- configure + build ---
    configure_qemu(src, build, venv_bin, opts, pkgconfig_path)
    verify_features(build, opts.no_seccomp)
    build_qemu(build, opts.jobs, venv_tool(venv_bin, "ninja"))

    # --- stage + verify (no root) ---
    staged_prefix = workdir / "stage" / opts.prefix.lstrip("/")
    staged_bindir = stage_install(meson, build, workdir / "stage", opts.prefix)
    # Mirror the ppc64le symlink the distro ships.
    (staged_bindir / "qemu-system-ppc64le").unlink(missing_ok=True)
    (staged_bindir / "qemu-system-ppc64le").symlink_to("qemu-system-ppc64")
    smoke_test(staged_bindir, None if opts.no_seccomp else HARNESS_SANDBOX)

    # --- the no-root install a bundle wants ---
    if opts.out:
        out_bindir = install_to_dir(staged_prefix, Path(opts.out).expanduser().resolve())
        smoke_test(out_bindir, None if opts.no_seccomp else HARNESS_SANDBOX)
        log("done: QEMU %s is in %s/bin" % (opts.qemu_version, out_bindir.parent))
        return 0

    # --- install ---
    if opts.no_install:
        log("--no-install: leaving the result in the stage directory")
        return 0
    installed = install_to_prefix(meson, build, Path(opts.prefix), opts)
    if installed:
        smoke_test(Path(opts.prefix) / "bin", None if opts.no_seccomp else HARNESS_SANDBOX)
        log("done: QEMU %s is in %s/bin" % (opts.qemu_version, opts.prefix))
    else:
        log("build and verification complete; install pending (commands above)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
