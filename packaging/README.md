# handyman-harness — an installed deployment

This directory **is** the deployment. Unpack it and everything it needs is inside: the server and the
front end, the certificate helper, the QEMU the machines run on, the pinned BuildKit release, and the
QEMU data files the keymaps and BIOS images live in. Nothing here compiles, and nothing here downloads a
program — the one step that reaches the network is your distribution's packages, for the shared
libraries the binaries link and the `/dev/kvm` grant.

## Install

The tarball holds one directory, `handyman-harness`, which is the deployment:

```sh
tar xzf handyman-harness-<version>-<arch>.tar.gz -C ~
~/handyman-harness/bin/install-system-deps.sh   # no sudo to run; it uses sudo itself where it must
handyman                                        # https://127.0.0.1:8385
```

If you unpacked it somewhere else, that is fine — every path is resolved from the programs' own
location, so the directory can be moved or renamed as a unit. Unpack it somewhere **short** if you can:
a machine's console is a unix socket under `database/`, and a unix socket path can be at most 107 bytes,
so a very deep `database/` is refused by name when a machine is created.

`install-system-deps.sh` is safe to re-run at any time, and `--check` (no root, changes nothing) reports
what this host has and what it is missing:

```sh
~/handyman-harness/bin/install-system-deps.sh --runtime --check
```

What it installs, and what it deliberately does not:

| it installs | why it is not in the tarball |
|---|---|
| the shared libraries the binaries link (`libglib2.0-0`, `libpixman-1-0`, `libseccomp2`, …) | they belong to the distribution and must match its C library |
| the `/dev/kvm` grant: the `kvm` group, a udev rule, and a real KVM machine as proof | a device node, a group and a udev rule are root's |
| `uidmap` (`newuidmap`/`newgidmap`) | they must be **setuid root**, so a copy in `$HOME` would be useless |
| `/dev/net/tun` and unprivileged user namespaces | kernel and udev, not files |
| `swtpm`, `xkb-data`, a font family | optional, and the distribution's are the right ones |
| **no QEMU** | the tarball has its own, and the harness uses that one (`bin/qemu-system-*`) |

Finally it puts `handyman` on your `PATH`, as a symlink at `~/.local/bin/handyman` pointing at
`~/handyman-harness/bin/handyman`. A default Ubuntu account already has `~/.local/bin` on `PATH`, so no
shell configuration is edited — and a shell that was already running when the directory was created gets
it with `export PATH="$HOME/.local/bin:$PATH"` until the next login.

## Running it

```sh
handyman                            # 127.0.0.1:8385, container admin port 2376
handyman --port 9000                # any flag the server takes is passed through
HANDYMAN_PORT=9000 handyman         # or from the environment
HANDYMAN_DATABASE_DIR=/data/handyman handyman
```

The launcher takes its own defaults from this directory (`bin/`, `database/`) through its own path, so
the deployment works from any working directory and can be moved or renamed as a unit.

The **first run** mints the deployment's TLS pair into `database/tls`. The server speaks HTTPS and
nothing else, so that pair is not optional. The certificate is valid for `localhost`, `127.0.0.1` and
`::1` — the names a browser on this machine uses. A browser will warn until it is told to trust
`database/tls/ca.pem`:

```sh
sudo cp ~/handyman-harness/database/tls/ca.pem /usr/local/share/ca-certificates/handyman-harness.crt
sudo update-ca-certificates
```

Chromium and Firefox keep their own certificate stores; import the same file there.

### Audio transcription

The composer has a microphone button beside **Send**. Hold it down to record (it turns red); releasing
it sends the recording through the harness to the whisper.cpp server configured in **Settings →
Transcriber** (default `http://127.0.0.1:1929`) and puts the typed text in the message box. The harness
keeps no copy of the audio. The same tab has a switch to disable the control. The whisper.cpp server
must accept the browser's WebM/Opus recording — the upstream server does when started with `--convert`
and ffmpeg available.

## Reaching it from another machine

The certificate is minted for this machine's names. To open the front end from elsewhere, either mint
one that is valid for the name you will type, or forward the port over SSH:

```sh
~/handyman-harness/bin/handyman-certificates --host harness.local   # keeps the CA; restart after
ssh -L 8385:127.0.0.1:8385 you@the-machine                          # or leave the certificate alone
```

`handyman-certificates` with no arguments reports what this deployment has now. It exports the bundle an
operator's `docker` client needs for the container admin port:

```sh
~/handyman-harness/bin/handyman-certificates --client laptop --out ~/harness-client --admin-host 192.168.1.5
```

## Where everything lives

```
~/handyman-harness/
  bin/          the server, handyman-cert, handyman-certificates, the launcher, the installer,
                harness-sandbox-exec + harness-container-exec + harness-buildkit-launcher,
                scripts/ (kvm-access, sandbox-network, fetch-buildkit),
                qemu-system-* + qemu-img, buildkitd + buildctl + buildkit-runc
  share/qemu/   QEMU's own data: keymaps, BIOS and option ROM images
  database/     this deployment's state — TLS pair, sessions, workspaces, container images, VM disks
  VERSION       the version this tarball was built from
  LICENSE       the MIT license for the harness itself
  LICENSES/     third-party license texts; the inventory is README.md inside it
```

`database/` is yours. **Upgrading** replaces the programs and leaves it alone:

```sh
~/handyman-harness/bin/install-system-deps.sh --upgrade ~/Downloads/handyman-harness-<newer>-<arch>.tar.gz
```

It unpacks the new tarball somewhere temporary and replaces `bin/` and `share/`, so the versioned
directory the tarball extracts to does not matter and nothing lands in your home twice.

To remove the install: `~/handyman-harness/bin/install-system-deps.sh --runtime --revert` undoes the
PATH entry and the KVM grant; the directory (and `database/`, with everything in it) is yours to delete.

## Checks and limits

```sh
~/handyman-harness/bin/install-system-deps.sh --runtime --check   # is this host ready?
~/handyman-harness/bin/qemu-system-x86_64 --version               # the bundled QEMU
~/handyman-harness/bin/buildkitd --version                        # the bundled builder
```

- **The bundled QEMU is 11.1.1**, built with seccomp, VNC, virtfs, TPM and device-tree support because
  the harness's own command lines use all five. A machine starts with `-sandbox
  on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny`, which needs the seccomp
  build.
- **KVM is required for speed, not for correctness.** Without an openable `/dev/kvm` the machines run
  under TCG, which is much slower; the capability report says which one this host gives.
- **The binaries are built for Ubuntu 22.04 and 24.04** (glibc 2.35 and 2.39). A QEMU and a server built
  on the older of the two run on both; built on something newer, they may not run on anything older.
- **The host needs `curl`-reachable distribution mirrors once**, for the packages above. Everything the
  harness itself needs travels in the tarball.
