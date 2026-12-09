# Feature spec — per-workspace virtual machines (QEMU)

**Status:** proposal. Nothing here is implemented.
**Decision:** a workspace gains a **`vm` switch**, off for new workspaces and off for a file that does
not name it, configured from the same settings dialog as the desktop and GPU switches. With it on, the
workspace's sessions can run **QEMU** machines: KVM when the host offers it, software emulation (TCG)
when it does not, and nothing at all when QEMU is not installed. Two new crates own the work —
`harness-qemu` (the machine manager: images, disks, lifecycle, console) and `harness-vm-network` (the
VMs' network: a socket conduit to QEMU, built-in DHCP, a userspace relay to the host's network, port
mapping, and VM-to-VM traffic). The operator drives VMs from the front end (start/stop, console) and the agent
drives them through **tool calls**, both gated by the workspace switch.
**Platform:** Linux only, matching `specs/new-feature-fs-redirection.md`, `specs/harness-display.md`
and `specs/works-gpu-access-specs.md`.
**Owner surface:** `harness-database` (the switch, the image library, the per-workspace definitions),
`harness-qemu` + `harness-vm-network` (new), `harness-httpd` (the API, the console websocket, the tool
gating), `harness-core` (registration + the switch resolver), `frontend` (the Tool box tab's two new
buttons, the console view).
**Related:** the three switches this one is modelled on (`desktop`, `desktop_geometry`, `gpu`),
`specs/new-feature-fs-redirection.md` (the sandbox and the per-session `/tmp`), the display spec §7.2
(the security posture a long-lived in-process resource is held to).
**Answer to "how difficult":** the **control plane is a normal feature** (a switch, a manager, a
status, a dialog, tools) — a few weeks, and most of it is the same plumbing the desktop and GPU
switches already have. The **network is a project of its own**: a conduit plus our own DHCP, ARP/NDP and a
userspace TCP/UDP relay is a userspace NAT stack (the thing `slirp` is), and it is where the schedule
goes. It needs no privilege, no `/dev/net/tun` and no host interface (§4.0). The staging in §11 exists
to keep the first half useful on its own.

---

## 0. The decision

### 0.1 What we are building

A workspace attribute — the fourth of its kind — that decides whether that workspace's sessions may
run virtual machines:

```yaml
# workspace_<uuid>.yaml
name: kernel-work
path: /home/operator/work/kernel
desktop: true
desktop_geometry: 1920x1080
gpu: false
vm: true             # <- new; absent means false
```

Four things follow from it:

| piece | what it is |
|---|---|
| **`harness-qemu`** | the machine manager: discovers QEMU, validates the **media** an operator put in the database (base disks, installation media, firmware), creates each VM's **target disk in the workspace**, builds the QEMU argv (including the first-boot install order), starts/stops the process under the existing sandbox, and owns the **serial console** |
| **`harness-vm-network`** | the VM's network: one unix-socket conduit per VM (no tap, no privilege), a built-in DHCP server, a userspace relay that gives the VM the internet and inbound port forwards, VM-to-VM traffic, and no effect whatsoever on addresses outside this machine |
| **the console** | every VM runs headless on a **virtual tty** (`-serial`), readable and writable by the agent through tool calls and by the operator through an `xterm.js` view in the front end — the text-only cousin of the desktop viewer, and interactive for the operator once **Controls on** is flipped |
| **the recipes** | the *knowledge* half of the feature: data files describing how to build and install a VM for a given architecture and type (`x86_64` UEFI, `aarch64` `virt`, `riscv64` `virt`, …). A machine is built from a recipe the operator chose, and the manager turns it into a validated machine definition (`§7.1`) |

### 0.2 Off by default, and only "enabled" when it can work

The switch is off for every new workspace and **off for a file that does not name it** — the same
rule as `gpu`, and the opposite of `desktop`'s absent-means-on: nothing is taken away by reading an
old file as off, because no workspace has ever had a VM.

Saving the switch is not the same as the feature working, and the UI must not conflate them. A
workspace with `vm: true` still reports what it actually got:

| condition | effect |
|---|---|
| QEMU is not installed (nothing answers as `qemu-system-<arch>`) | the switch saves; the status says `available: false` with the sentence, and every start refuses with it |
| `/dev/kvm` is not openable by the harness's user | a machine whose architecture **KVM can accelerate** (the host's own, plus 32-bit x86 on x86_64 / 32-bit arm on aarch64) **refuses to start**: `auto` is not allowed to silently emulate the architecture the harness is itself running on, which is tens of times slower and cannot contain a machine of its own. The refusal names the architecture, the host, the reason and `--vm-accel tcg` — the flag that asks for emulation deliberately. A machine of **another** architecture is emulated, because KVM cannot run it at all |
| this QEMU has none of the `dgram`, `stream` or `socket` netdev backends | **no machine can start**: the start refuses with the sentence naming the backends this QEMU has (§4.5). There is no fallback network |
| the image's architecture has no QEMU binary on this host | that VM refuses with the binary it wanted, and the rest of the workspace is unaffected |

`--vm-accel auto|kvm|tcg` (default `auto`) is the deployment's ceiling on the accelerator: `kvm` makes
a host without `/dev/kvm` a startup-level absence, `tcg` never tries KVM at all.

**KVM is used, not just preferred, for the host's own architecture.** A KVM-accelerated machine is given
**`-cpu host`** — the host's own CPU model — which is both the fast path (QEMU's default `qemu64` hides
every instruction set of the last twenty years) and the only shape in which a guest can run machines of
its own: `vmx`/`svm` in the guest's CPUID come from `-cpu host`, and whether they *mean* anything there
is the hosting KVM module's `nested` parameter (`/sys/module/kvm_intel/parameters/nested`,
`kvm_amd`'s). The status reports `nested` and, when it is off, the sentence to fix it. A board whose CPU
QEMU pins (a Raspberry Pi is a Cortex-A53) is never given the host's CPU, and an emulated machine keeps
QEMU's default model — `host` is a KVM-only spelling.

### 0.3 What a VM is *not*

- **Not a session.** A VM belongs to the **workspace**: every session of that workspace sees the same
  machines, the same images and the same console, and the disks live in the workspace's own directory.
  (The alternative — one VM per session — was rejected: a kernel build or a database server is the
  workspace's work, not one conversation's.)
- **Not a sandbox for the agent.** The agent inside the harness reaches a VM's console, which is a
  root shell *inside that VM*. The boundary that matters is the one around QEMU (the harness's
  sandbox, §8), not the one inside the guest.
- **Graphical, when a machine asks for it.** The default is still a serial console, but a definition
  may say `display: vnc` and get a screen (§3.6): a video device, an absolute pointer, QEMU's own VNC
  server on a unix socket inside the machine's private `/tmp`, a **Console / Screen** switch in the
  modal, and the agent's `vm_screenshot`/`vm_pointer`/`vm_mouse`/`vm_keyboard` (§7). The screen is
  **independent of the desktop's display stack**: a VM's framebuffer belongs to QEMU, and nothing in
  this path reads the harness's own X server or its RFB server.
- **Not an image *builder*, but it does run installers.** The operator brings the media (the agent adds
  nothing to the library, though it may install from a medium it fetched into its own workspace —
  `installer_path`, §3.3); the harness validates, stores, lists and clones them, and it *does* run an
  installation image against an empty target disk and drive the install over the console (§1.4, §3.3).
  What it never does is *decide* what a guest is: no unattended-install knowledge beyond a recipe's
  `expect`/`send`, and
  no rewriting of media.

---

## 1. Images, disks and where they live

Four different things are easy to conflate, so they are named apart — and the first one comes in
**three kinds**, because a cloud image, an installer and a BIOS are not the same thing:

| thing | where it lives | who may write it |
|---|---|---|
| **the media** (anything an operator put in the library: a ready-made disk image, an **installation image**, or **firmware**/BIOS) | **inside the harness database**, `<db>/vm-images/<media-id>/` | the operator, through the UI/API — never the agent and never a running VM — and the library is read-only to the guest |
| **the VM's target disk** (the disk the VM owns: an overlay of a base image, or an **empty disk the installer will fill**) | **inside the workspace**, `<workspace>/.harness/vms/<vm>/disk.qcow2` | the operator and the agent create it; QEMU writes it while that VM runs |
| **the VM's definition** (name, media, disk, firmware, resources, network, ports, autostart, install state) | **inside the harness database**, `<db>/workspace_<id>/vms.yml` | the operator (UI/API) and the agent (tools) |
| **the recipe** (how to build and install a VM for an arch/type: machine, firmware, media to attach, disk size, boot order, install steps) | **inside the harness database**, `<db>/vm-recipes/*.yml`, seeded from the ones shipped with the harness | the operator may add or override; the agent reads them |

The workspace holds the **bytes of the machine** and nothing else: the workspace's git history does
not grow, `.harness/` is the same directory `screen_capture` already writes under, and an installer
ISO uploaded once is **not** copied into every workspace that uses it.

```
<db>/vm-images/<media-id>/image.yml           # the specs: kind, arch, machine, format, size, sha256, firmware files
<db>/vm-images/<media-id>/media.<ext>         # the bytes: disk.qcow2 | install.iso | bios.bin / OVMF_CODE.fd + vars
<db>/vm-recipes/<recipe-id>.yml               # what a VM of a given arch/type needs (seeded on first start)
<db>/workspace_<id>/vms.yml                   # the VM definitions of one workspace
<db>/runtime/vm/<short>/                      # console socket, QMP socket, QEMU pid/owner, logs (removed on stop)
<workspace>/.harness/vms/<vm>/disk.qcow2          # the target disk: overlay of a base image, or empty for an install
<workspace>/.harness/vms/<vm>/efivars.fd          # a per-VM copy of the UEFI variable store, when the firmware has one
<workspace>/.harness/vms/<vm>/seed.iso            # a cloud-init NoCloud seed, when the operator asked for one
```

`harness-images` (the existing crate) is about **vision attachments**; VM images are a different
concept in a different directory, and the spec keeps the names apart deliberately:
`harness-qemu::images` and `<db>/vm-images/`.

### 1.0 The three media kinds

| `kind` | what it is | how a VM uses it |
|---|---|---|
| **`base`** | a disk image that is already an installed system (a cloud image, a golden build): `qcow2`, `raw` (a Raspberry Pi `.img`, a converted cloud image), `vmdk`, `vdi`, `vhdx` — **the format is read from the file**, never taken on trust (§1.5) | the target disk is an **overlay with it as the backing file** (§1.2) — one copy in the library, however many VMs |
| **`installer`** | bootable installation media: an ISO (Linux installers, Windows installers, BSD, a rescue image), or a floppy/`.img` for older systems — or, instead of a library item, **a file in the machine's own workspace** (`installer_path`, §1.4) | attached **read-only as an optical drive** (`-drive media=cdrom,readonly=on`) so the VM **boots the installer and installs onto the target disk** (§1.4) |
| **`firmware`** | the machine's BIOS/UEFI: a SeaBIOS/coreboot/`bios.bin` build, or a UEFI pair (`OVMF_CODE.fd` + `OVMF_VARS.fd`), or an architecture's firmware blob | named by a VM's definition (or by a recipe); the code file is attached **read-only**, and the **vars file is copied per VM** so each machine keeps its own boot entries (§1.5) |

Every kind is stored the same way — a directory with `image.yml` beside the bytes, a recorded
`sha256`, and the file **read-only to the guest** (QEMU is told `readonly=on` for firmware and
installers, and a `base` image is only ever a backing file, which QEMU cannot write by construction).

**The agent does not add media.** The library is the operator's: uploading, adopting a host path and
correcting an item's specs go through the API and the *Images* dialog, never a tool call. A session in
a VM-enabled workspace can create a **target disk** (`vm_disk_create`) and create machines from media
and recipes that already exist (`vm_create`) — including installing from a medium it fetched into its
own workspace (`installer_path`) — because "install Debian in this workspace" is a thing an agent
should be able to do end to end. What it may **not** do is fill or edit the library, or modify or
delete media another workspace's VMs are using (§2.2, §6.3).

### 1.1 The image specs (`image.yml`)

"The user can add the image at the harness database inside a folder, and configure the image specs
(platform and other parameter, so we know which qemu binary is able of opening it)" — this file is
that:

```yaml
# <db>/vm-images/debian-13-amd64/image.yml — a ready base disk
id: debian-13-amd64
name: Debian 13 (amd64, cloud)
kind: base              # base | installer | firmware
arch: x86_64            # -> the binary: qemu-system-x86_64
machine: q35            # the -machine the image expects (q35, pc, virt, …)
firmware:               # how a VM from this image boots (§1.1.1) — a reference, checked at start
  source: host          # host | library
  code: /usr/share/OVMF/OVMF_CODE.fd     # the BIOS/UEFI code; `kind: kernel` uses kernel/initrd instead
  vars: /usr/share/OVMF/OVMF_VARS.fd     # copied per VM, so each VM has its own boot entries
format: qcow2           # qcow2 | raw (base) | iso (installer) | raw/bin (firmware)
file: media.qcow2       # the bytes beside this file (the extension follows the kind)
virtual_size: 8G        # what it reports (base only); the target overlay is sparse
sha256: 9f2c…           # of the file as stored: what "the media has not changed" means
defaults:               # what a VM created from it starts with, overridable per VM
  memory_mb: 2048
  cpus: 2
  disk_gb: 20
notes: "cloud-init is expected to set the user; no password login"
```

The `kind` decides which of the fields matter — that is the whole point of naming it (the table in
§1.0), and the extra fields are small:

| `kind` | required beyond `id`/`name`/`arch`/`file`/`sha256` | ignored |
|---|---|---|
| `base` | `format`, `virtual_size`, `machine`, `firmware` | `code`/`vars` |
| `installer` | `format: iso` (or `raw` for a floppy `.img`), `boot: cdrom` | `virtual_size`, `firmware` |
| `firmware` | `firmware.code` (and `firmware.vars` for a UEFI pair), the file(s) as `code`/`vars` | `format`, `virtual_size`, `machine` |

```yaml
# <db>/vm-images/debian-13-amd64-netinst/image.yml — an installation image
id: debian-13-amd64-netinst
name: Debian 13 netinst (amd64)
kind: installer
arch: x86_64
format: iso
file: install.iso
boot: cdrom             # what the media is bootable as: this ISO is a CD-ROM image (§1.4)
sha256: 41ab…

# <db>/vm-images/ovmf-x86_64/image.yml — a UEFI firmware pair
id: ovmf-x86_64
name: OVMF (x86_64, 2024-08)
kind: firmware
arch: x86_64
firmware:
  code: OVMF_CODE.fd    # attached read-only
  vars: OVMF_VARS.fd    # copied into each VM's workspace, attached read-write (§1.5)
sha256: 7d10…           # a firmware item with two files records one checksum per file
```

- **Validation is declared, then checked.** `arch`, `machine` and `virtual_size` come from the operator
  (nothing in a qcow2 header says "Debian"), and the **checksum** is computed from the bytes as they are
  stored.
- **The `format` is read from the file, not believed.** A disk image's first bytes say what it is
  (`QFI\xfb` is qcow2, `KDMV` is vmdk, `conectix` is a VHD, …; a raw image has no signature, which is
  why a wrong guess stays invisible until QEMU refuses to open it). An import records that answer, and a
  declaration that disagrees is corrected with a line in the log naming both — the form's default is not
  knowledge. `MediaItem::detected_format` asks the same question again when a backing file is attached,
  so a library that was imported *before* this (a raw `.img` recorded as `qcow2`) still works: that item
  produced an overlay QEMU refused with *"Image is not in qcow2 format"*, which is the operator's
  report — the argv said `-F qcow2` because the library said so, and the library was wrong.
- **The binary is derived, never configured.** `arch: x86_64` ⇒ `qemu-system-x86_64`; the mapping
  lives in `harness-qemu::platform` (`x86_64`, `aarch64`, `arm`, `riscv64`, `ppc64le`, `s390x`, …),
  and a host with no binary for that architecture says so: *"this image is for aarch64 and this host
  has no `qemu-system-aarch64`"*.
- **A `base` image's firmware is a *reference*, checked when a VM starts** (not when the image is
  added: the operator may add the image before uploading OVMF). A `kind: kernel` image (direct
  `-kernel`/`-initrd` boot) is supported because it is how a lot of kernel work is done.
- **An `installer` is media, not a disk**: no `virtual_size` (an ISO has no qcow2 header to verify),
  and its checksum is the only thing that says it is the file that was uploaded. `boot: cdrom` is what
  the manager reads when it attaches the medium and orders the boot (§1.4).
- **A `firmware` item is one or two files with roles**: `firmware: { code: bios.bin }` for a plain
  BIOS, or `firmware: { code: OVMF_CODE.fd, vars: OVMF_VARS.fd }` for UEFI. Both files live in the
  item's directory and are checksummed (one hash per file, both recorded in `image.yml`); the `vars`
  file is what gets **copied per VM** (§1.5) and the `code` file is what is mounted read-only.

#### What the image's `machine` is for

An image may declare the **machine type it wants** (`machine: q35`, `virt`, `raspi3b`, …). It is the
default for every machine created from that image — a recipe or the caller still wins — and it is how a
**Raspberry Pi image** says what it is. The field is writable wherever an **operator** writes an
image: `POST /api/vm-images` (and the upload's `machine=` descriptor), `PATCH /api/vm-images/{id}` for
a correction, and the *Images* dialog's two forms (*Machine type*, beside the architecture picker).

It is a **declaration, not a promise**: the argv the harness builds is `virt`-shaped (§3.2) — virtio-blk,
virtio-net-pci, and `-device VGA` for a screen — so a Pi machine type reaches QEMU and QEMU refuses it in
its own words (*`-device virtio-net-pci,netdev=net0,…: No 'PCI' bus found for device 'virtio-net-pci'`*)
rather than the harness pretending. Running the Pi image itself needs a **machine profile** (§3.7): the
SD interface instead of virtio-blk, `usb-net` instead of virtio-net-pci, no screen, and the image's own
kernel, DTB and console line — see the host record in §13 for what has been measured.

### 1.1.1 Firmware may come from the host *or* from the library

Both are supported, and the library wins when a VM names it:

```yaml
# in a VM definition (or a recipe): name a library item …
firmware:
  source: library        # library | host
  code: ovmf-x86_64      # a <db>/vm-images/<id> of kind: firmware; its vars file (if any) comes with it
# … or point at the firmware the host already has:
firmware:
  source: host
  code: /usr/share/OVMF/OVMF_CODE.fd
  vars: /usr/share/OVMF/OVMF_VARS.fd
```

The same field shape appears in an `image.yml`'s `defaults` (§1.1) and in a recipe, so a machine's
firmware is decided in exactly one vocabulary wherever it is written.

The point of the library form is a **workspace-portable, checksummed BIOS**: an operator can upload the
SeaBIOS/coreboot build or the OVMF pair a workspace needs, and a machine definition then names it
instead of a path that exists on one host. A *missing* firmware is refused at start with the item and
the file it wanted — never a silent fall back to a host default, because "which firmware did my guest
boot?" must have one answer.

### 1.2 The target disk: an overlay of a base image, or an empty disk for an install

The **target disk** is the machine's own disk, created in the workspace, and there are exactly two
ways it comes into being — both of them "the harness and the user can create/define a target disk":

```sh
# (a) from a base image: the target is an overlay, so the base is never written
qemu-img create -f qcow2 -F qcow2 -b <db>/vm-images/<base>/media.qcow2 \
                <ws>/.harness/vms/<vm>/disk.qcow2 20G

# (b) empty, for an installer to fill (the first-boot flow, §1.4)
qemu-img create -f qcow2 <ws>/.harness/vms/<vm>/disk.qcow2 20G
```

- **the backing file's format is the file's own** (`MediaItem::detected_format`): the overlay is created
  with `-F raw` for a raw image and `-F qcow2` for a qcow2 one, whatever the library's `format` field
  says, so an image imported before the format was detected still boots (`§1.5`);
- **a base image is the shared truth** (one copy per item in the database, however many VMs use it);
- **an empty target disk + an installer is how a guest OS gets there at all** when no ready image
  exists: the operator (or the agent) uploads the installer once, creates a target disk, and starts
  the machine while its medium is attached;
- **checking the image is not free, and never happens on the request path.** "The media has not
  changed" is decided by hashing the file, and a multi-gigabyte cloud image is a minute of reading: the
  answer is therefore cached **per file version** (size and modification time), the library is warmed
  once in the background at startup, and every operation that can take that long runs on the blocking
  pool rather than on a runtime worker. Before this, creating a machine from a base image read the whole
  image *inside the request* — 75 seconds for a 3 GiB image, measured — and the server answered nothing
  else meanwhile: the operator's *"during the vm creation we have no feedback … the interface freezes
  and the connection is lost"*. A changed file is still refused (`§9`), because changed size or
  modification time forces the hash again and different bytes are a sentence, not a start.
- **the VM's disk is disposable** and *replacing* it (`POST /api/vms/{id}/disks`, the dialog's
  *Disks*) is a first-class action with a confirmation that names the size — that is how a machine
  starts over. *Reset* is not that: it is the third state operation beside start and stop, a power
  cycle that touches nothing on the disk (`§1.2`, `§3.5`);
- **snapshots** are the same tool one level down (`qemu-img snapshot -c before-upgrade …`), offered as
  a per-VM list in the UI, because "boot it, break it, roll back" is most of what a throwaway VM is
  for;
- **disk growth is visible**: the workspace's usage is shown per VM (the target's `qemu-img info`
  `actual-size`), so a runaway guest is noticed in the UI rather than at `ENOSPC`.

### 1.3 Who creates the target disk

Both the user and the agent, from the same code path — `harness-qemu::disk::create`, called by
`POST /api/vms/{id}/disks` and by `vm_disk_create` (§7). The request is explicit that this is not
reserved to the UI: *"the agents can create the target disk for the vm inside the work space"*.

| caller | how | what it can choose |
|---|---|---|
| **the user** | Tool box → *VMs* → **New machine** (a dialog) or *Create disk* on a stopped VM | size, base image (or none), name of the disk |
| **the agent** | `vm_disk_create { vm, size_gb, base_image? }` | the same, through the workspace it is in |
| **a recipe** | the fields a recipe fixes (§7.1), so `vm_create` from a recipe makes the machine *and* the disk in one call | whatever the recipe leaves open |

Rules that keep it honest:

- a target disk is created **inside the workspace** (`<ws>/.harness/vms/<vm>/`), never in the database:
  the database holds *media*, the workspace holds *machines*;
- **`base_image` is copied nowhere**: the overlay points at the library file, which is mounted
  read-only into the VM's sandbox;
- **overwriting is refused unless the VM is stopped and `force` is set** (a disk in use is how data
  disappears), and the refusal names the running VM;
- the disk is a **workspace file**: it shows up in the workspace's usage, is deleted with the
  workspace's files, and is never visible outside it;
- `size_gb` is a *virtual* size, the overlay is sparse — a 200 GiB disk that holds 2 GiB costs 2 GiB.

### 1.4 The first boot: the boot order, and nothing to mark

This is the flow the request describes — *"once the user upload an installation image … when the vm
run the first time, the installation image runs and as we have the installation disk along with the
target disk the boot itself is able of installing it"*:

| the definition says | the argv carries | what happens |
|---|---|---|
| an installer item + the target disk | `-drive file=<installer.iso>,media=cdrom,readonly=on` **and** `-drive file=<target>,if=virtio` with **`-boot order=cd`** | the BIOS tries the target disk first; an empty one has nothing to boot, so it falls through to the installer, which sees the target and writes the system onto it |
| an **installation image inside the workspace** | the same, with `<installer.iso>` = the file the machine names (`<workspace>/isos/autoinstall.iso`) | the same flow, from a medium no library item has to exist for |
| the target only (no medium) | the target, `-boot order=c` | an ordinary machine: the disk, and only the disk |

- **The medium may be a file in the machine's own workspace.** A recipe names the media it needs, and
  the machine may name an **installation image inside its workspace** instead — `installer_path`,
  relative to the workspace (`isos/autoinstall.iso`) — which **wins** when it is set:

  ```yaml
  installer: debian-13-amd64-netinst   # the recipe's medium, kept as the fallback
  installer_path: isos/autoinstall.iso # what this machine actually attaches
  ```

  It is how a machine installs from something **no recipe knows**: an agent downloads or generates the
  medium into its workspace — the one place it may write — and names it, and a recipe may carry a base
  image while the machine decides what to install from. Both are recorded on purpose, so clearing the
  path falls back on the recipe's medium rather than leaving the machine with none.
  - The path is validated like a shared folder's (`§3.8`): **relative, inside the workspace, no `..`,
    no symlink out** — an absolute path is refused by name rather than reinterpreted. Its **name**
    also has to say what QEMU is handed (`.iso`, `.img`, `.raw` → raw media; `.qcow2` → a disk image;
    anything else is a sentence naming the file), because a guessed format fails inside QEMU.
  - **It need not exist when the machine is defined; it must exist when the machine starts.** An agent
    creates the machine, then fetches the image — that order has to work — and the start that finds it
    missing refuses by name, naming the path and the two ways out (put it there, or clear the field).
  - The doors are the medium's usual three: the create request (`installer_path`), `PATCH` on a
    **stopped** machine (empty clears it), and `start` (a path named there is written first, so a start
    may pick the medium; empty clears it) — the same present/absent rule the shared folder follows.

- **There is no install phase**, and nothing to mark "installed". The machine decides by itself, every
  start, from what is on its disk: an installed guest boots it, a blank one falls through to the
  medium. The operator used to have to press *Mark installed*, and an installer that kept coming back
  was the classic way to lose an hour — because the old argv was `-boot order=d,once=d`, which boots
  the CD-ROM and then reverts to an order whose *first* device is the CD-ROM as well. `order=cd` has no
  such state: it is the disk, then the medium, every single time.
- **The medium stays attached** for the machine's whole life (the definition names it, so it is there),
  which is what makes it a fallback rather than a phase. Delete the ISO from the library and the
  machine says so at its next start (`§6.3` refuses the deletion while a machine names it, unless the
  operator insists).
- **The two fields the phase needed are gone**: `install:` and `boot:` no longer exist in the schema.
  The feature is new enough that no `vms.yml` predates this, so there is nothing to migrate: a file that
  still carries either key is refused by name (the schema is closed), and the machine is recreated.
- **Starting over is explicit**: *Reset* is a power cycle (`§1.2`), so a machine that should install
  again gets its **disk replaced** (*Disks → Replace disk*) or is deleted and created again.
- **The console is how the install is driven.** An installer that needs choices is a text UI on the
  serial line: the agent reads it with `vm_console_read` and answers with `vm_console_write` (the
  recipes in §7.1 carry the usual answers), and the operator watches the same tty and can take over
  when **Controls on** is enabled (§5).
- **A graphical installer is out of scope** (§0.3): an ISO whose installer has no serial mode is
  listed in the library with a warning after its first boot attempt (`no console output for N
  seconds`), rather than being presented as usable.

### 1.5 Firmware in the VM definition

A definition names its firmware (§1.1.1), by library item or host path. The manager:

- attaches the **code** file read-only (`-drive if=pflash,format=raw,readonly=on,file=<code>`);
- **copies the `vars` file into the workspace** on VM creation (`<ws>/.harness/vms/<vm>/efivars.fd`)
  and attaches *that* read-write, so each machine keeps its own boot entries and no two VMs fight over
  one variable store;
- puts a **plain BIOS** on the machine's firmware path directly (SeaBIOS is QEMU's default: an
  uploaded `bios.bin` is passed as `-bios <file>`, which is how a custom or older BIOS build is
  used);
- refuses a VM whose firmware item is missing, naming the item and the file.

---

## 2. The switch, the API and the settings

### 2.1 The field

`harness-database`, beside `desktop`/`desktop_geometry`/`gpu`:

```rust
/// Whether this workspace's sessions may run virtual machines.
///
/// Absent (a new workspace, or a file written before the field existed) means **off**: like `gpu`,
/// and unlike `desktop`, nothing is lost — no workspace has ever had a VM.
#[serde(default)]
pub vm: bool,
```

`create_workspace` writes `vm: false`; `configure_workspace(…, vm: Option<bool>)` adds it to the same
single write; a rename or a desktop change leaves it alone. Turning it **off** stops the workspace's
running VMs after a graceful shutdown window (§3.5) — the one case where the switch must do more than
change what the next call sees, because a VM is a process that outlives the request that started it.

### 2.2 The API

```
PATCH  /api/workspaces/{id}            { "vm": true }                    # the switch
GET    /api/vms?workspace=<id>         -> [ { id, name, image, state, accel, network, ip, ip6,
                                               ports, tpm, network_detail, … } ]
                                       # the **list** is the same view as one machine's status: it
                                       # observes each process and fills the network facts from the
                                       # network engine (§4.2), because the dialog's rows are drawn
                                       # from it
POST   /api/vms                        { name, image_id? | recipe?, installer_id?, installer_path?, memory_mb?, cpus?, disk_gb?, ports?, tpm?, share?, keyboard?, … }
                                       # `share` is a folder **inside the workspace**, relative to it
                                       # `display` is still accepted and normalized to the screen every
                                       # machine has; a value that is not a display mode is refused (§3.6)
PATCH  /api/vms/{id}                   { name?, memory_mb?, cpus?, ports?, display?, tpm?, share?, keyboard?, installer_path? }   # requires stopped
GET    /api/vms/{id}/screen            -> { available, reason, console: { available, reason } }  # §3.6
DELETE /api/vms/{id}?delete_disk=true  # remove the definition, optionally its disk
POST   /api/vms/{id}/start             { wait_ms?, share?, installer_path? }   # boot; a `share` and a workspace installation image are written first (§1.4, §3.8)
POST   /api/vms/{id}/stop              { timeout_ms? }                 # graceful, then kill
POST   /api/vms/{id}/reset             {}                                # power cycle: stop, then start
GET    /api/vms/{id}/status            -> { state, accel, network, console: {...}, reason? }
GET    /api/vms/{id}/snapshots         / POST …/snapshots / POST …/snapshots/{name}/restore
POST   /api/vms/{id}/disks            { size_gb, base_image_id?, force? }   # the target disk (§1.3)

GET    /api/vm-images                  -> [ { id, name, kind, arch, machine, format, size, sha256,
                                              firmware?, in_use_by } ]    # kind: base|installer|firmware
POST   /api/vm-images                  # upload (chunked, §2.4) or adopt a path on the host
PATCH  /api/vm-images/{id}             # the specs an operator can correct (not the kind)
DELETE /api/vm-images/{id}             # refused while a VM uses it, unless `force`

GET    /api/vm-recipes                 -> [ { id, name, arch, machine, summary, installed_from,
                                               media, memory_mb, cpus, disk_gb, display,
                                               missing_media } ]
                                       # `display` is read for an older file and stored as `vnc`: a
                                       # recipe does not choose a screen (§3.6)
POST   /api/vm-recipes                 { recipe: { name, arch, machine?, media?, memory_mb?,
                                                   cpus?, disk_gb?, summary?, notes? } }
                                       # the id is derived from the name when the form omits it
PATCH  /api/vm-recipes/{id}            { recipe: {…} }   # replaces it; the path's id is the file's name
DELETE /api/vm-recipes/{id}            # the operator's book: a shipped recipe is theirs to remove too
GET    /api/vm-recipes/{id}            -> { recipe, missing_media }        # the whole recipe (§7.1)
GET    /api/vm-architectures           -> [ { arch, binary, machine, present } ]  # what this host runs
GET    /api/vm-machine-types?arch=<a>  -> { arch, machines: [ … ], error }  # `qemu-system-<a> -machine help`,
                                       # cached per architecture: the board picker in the recipe and
                                       # image editors (`VmMachineField`)

GET    /ws/vm?workspace=<id>&vm=<id>   # the console: text frames are the guest's bytes both ways,
                                       # binary frames are the relay's own cursor (§5)
GET    /api/vms/{id}/console?session_id=…&max_bytes=…&cursor=…
                                       # the tty since this reader's last read; with `cursor=`, since
                                       # that position instead — `0` is the whole retained scrollback,
                                       # which is how a terminal that opens again is shown what it
                                       # missed (§5)
```

`GET /api/vm-images` may be filtered by `kind` — the *Images* tab shows one section per kind (base
disks, installers, firmware), because they are used at different moments and an installer in the
"base disk" list is a trap. `kind` is chosen at upload and is **correctable afterwards** (`PATCH`, the
operator's *"I can upload with this set incorrectly, so I need to be able to change this when editing"*):
the new kind is held to the same rules the upload was, so a `qcow2` cannot become installation media,
and an item a machine already names keeps its kind unless the caller forces the correction.

Every VM route is scoped to a workspace and refuses when that workspace's switch is off — with the
same sentence shape as the desktop's `available: false` reason, so the UI shows one wording
everywhere.

### 2.3 The settings dialog

`WorkspaceSettingsModal.jsx` gains a third switch beside Desktop and GPU:

```
[ ] VMs
    With VMs on, this workspace can run QEMU machines: start and stop them from the
    Tool box, and let the agent drive their consoles. Installation images, ready-made
    disks and BIOS/UEFI firmware come from the harness database; a machine's target
    disk is created inside this workspace, and a first boot from an installer installs
    onto it.
```

The dialog is about the *workspace*; the machines themselves are managed from the Tool box (§6) —
creating, starting and stopping VMs in a rename dialog would bury them.

### 2.4 Uploading an image

Browser uploads of multi-gigabyte images are their own problem, and the UI must not pretend otherwise:

- `POST /api/vm-images` is **chunked and resumable**: `{ upload_id, name, offset, sha256? }` with raw
  bytes, answered with what it has and what it wants next; a dropped connection resumes at `offset`.
  This mirrors the existing attachment path (`POST /api/chat` carries image bytes as base64 JSON,
  §"attachments" in `docs/architecture.md`) but without the JSON: VM images are far too large for it.
- **Adopting a file already on the host** is the first-class alternative: the harness *copies or
  **renames*** the image into the library (`POST /api/vm-images`, one `path` — or `code`/`vars` for a
  firmware pair). For a 40 GiB image the difference between "upload it through the browser" and "point
  at the file you already have" is the feature's usability, and the operator's dialog carries the path
  field again (`specs/virtual-machine-front-end.md`, the three doors): it was removed once, and the
  operator asked for it back by name.
- **Downloading from an `http(s)` address** is the third door, and the one that never uses the
  operator's own connection: `POST /api/vm-images/download` takes `{ url, kind, name, arch, machine,
  format, … }` and the **server** fetches it. The answer is `application/x-ndjson` — one
  `{"state":"downloading","received":…,"total":…}` object per line while it runs, then exactly one
  verdict, `{"state":"done","status":"ok","image":{…}}` or
  `{"state":"error","status":"error","error":"…"}` — because a cloud image is minutes of download and
  a bar that appears when it is over is not progress. `total` is the origin's own `Content-Length`, and
  `null` when it sent none, which makes the UI's bar indeterminate rather than a lie. Only `http` and
  `https` are accepted: `file://` and friends would read the harness's own disk. A refusal the caller
  can fix (no url, a bad scheme, a name whose id the library already holds) is an ordinary `400`
  **before** the stream starts; a failure only the network can produce (a 404, a TLS refusal, a full
  disk) has no status left to change once bytes are owed, so it is the stream's last line. The fetch
  belongs to the request: a client that goes away ends the download and removes the partial file, so
  nothing half-arrived is ever in the library. The item's file is named after the **address's own
  extension** (`…-cloudimg-amd64.img` → `media.img`) while the recorded **format** is what the bytes
  say, exactly as an upload's is: the name is how the operator finds it again in
  `<db>/vm-images/<id>/`, the format is what QEMU is told.
- **All three *writing* doors are the operator's** (`§1.5`): the agent has no tool that adds to the
  library or defines a recipe, because both books are the operator's to fill. It **reads** them
  (`vm_image_list`, `vm_recipe_list`, `vm_recipe_show`, §7): `vm_create` names a recipe and a machine
  is built from library media, so a catalog the agent cannot see is an agent that cannot build.
- **The upload form asks for the kind** (`base` / `installer` / `firmware`) and only the fields that
  kind needs: an installer wants an arch and nothing else, a firmware wants its `code`/`vars` file
  names, a base wants format + virtual size. A **firmware pair is two files in one item**, so the
  upload endpoint accepts `files[]` with roles rather than one blob.
- The library shows: name, kind, arch, machine, format, size on disk, checksum state, and **which VMs
  use it** (`in_use_by`) — the third of which the delete confirmation needs (§6.3).

---

## 3. `harness-qemu` — the machine manager

### 3.1 Discovery (what this host can actually do)

At startup and on demand, once, cached with a TTL (the model registry's pattern in
`harness-httpd::provider`):

- **which binaries exist**: for each platform in `platform::ALL`, is `qemu-system-<arch>` on `PATH`
  (or in `--qemu-dir`)? Record its version from `--version`, and the accelerators from
  `-accel help`.
- **which accelerator is usable**: `/dev/kvm` exists *and* the harness's user can open it
  (`O_RDWR`) ⇒ `kvm`, else `tcg`. Reported per VM, not globally, because `--vm-accel` may pin it.
  Whether a **guest** may nest is a second question with its own answer: the hosting KVM module's
  `nested` parameter, reported as `nested`/`nested_reason` beside `kvm`/`kvm_reason` (§0.2).
- **which machine types each binary lists** (`-machine help`) — so `machine: virt` on an x86_64-only
  host is refused with a reason instead of a QEMU parse error.
- **the network** (§4.5): which socket netdev backends this binary was built with
  (`-netdev help` lists them) — `dgram`, `stream` or the legacy `socket` is what every machine's conduit needs, and none
  means no machine can start here (with the sentence saying so).
- **the TPM emulator** (§3.7): whether `swtpm` exists (looked for exactly where QEMU is: `--qemu-dir`, then
  `PATH`) — a machine that asks for a TPM on a host without one is refused at creation with the sentence
  naming what to install.

**The deployment's own QEMU comes first.** The release tarball (`make generate-dist`) carries a QEMU
built for this harness's feature set, and its launcher runs the server with `--qemu-dir
<the bundle>/bin`, so the machine a workspace starts is that QEMU and never one the host happens to
have. `qemu-img` is resolved through the *same* lookup as the binaries (`--qemu-dir`, then `PATH`),
because a `qemu-img` from somewhere else is a different build writing this QEMU's disks — measured on
the author's machine, where `PATH` resolved it to an Android SDK's copy. The bundle lays its data out
the way QEMU itself expects — `<bundle>/bin` beside `<bundle>/share/qemu`, which QEMU finds relative to
its own executable — so a relocated QEMU needs no `-L` and no build prefix that matches the machine it
lands on, and the keymaps the viewer's layouts come from are read from that same directory
(`keymap_dir`). A machine's process gets two read grants for exactly that reason: the directory the
binary is in, and QEMU's data directory beside it — an installed deployment lives under a home, and the
policy closes every home (§4.11).

`GET /api/vms/capabilities` (or the per-VM status) reports all of it, because "why can't I start
anything" is the first question and it should have one answer with three named causes.

### 3.2 The QEMU command line is ours, not the user's

The manager builds the argv; the operator configures fields, never flags:

```
qemu-system-x86_64
  -machine q35,accel=kvm            # or tcg; `accel` from discovery/`--vm-accel`
  -m 2048 -smp 2
  -cpu host                         # on KVM only: the host's own CPU, nested extensions included (§0.2)
  -drive file=<ws>/.harness/vms/<vm>/disk.qcow2,if=virtio,format=qcow2   # the target disk
  -drive file=<db>/vm-images/<installer>/media.iso,media=cdrom,readonly=on,format=raw
                                                    # whenever the definition names an installer (§1.4)
  -boot order=cd                                    # the target disk first, the installer as the fallback
  # firmware, by source (§1.5): a library item or a host path, never an implicit default
  -drive if=pflash,format=raw,readonly=on,file=<firmware.code>       # UEFI code
  -drive if=pflash,format=raw,file=<ws>/.harness/vms/<vm>/efivars.fd # per-VM vars copy
  # -bios <firmware.code>                           # instead, for a plain BIOS build
  -netdev dgram,id=net0,local.type=fd,local.str=<n>   # the conduit: a socketpair end (§4.5)
  -device virtio-net-pci,netdev=net0,mac=<derived>
  -serial unix:/tmp/console.sock,server=on,wait=off # the machine's private /tmp (§3.4)
  -display none -nodefaults -no-user-config
  -name handyman-harness:<vm>
  -qmp unix:/tmp/qmp.sock,server=on,wait=off        # status, graceful shutdown
  -sandbox on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny
```

- **QMP** (the QEMU Machine Protocol) is how the manager knows a VM is really running, how it asks for
  a clean shutdown (`system_powerdown`) and how it gets the guest's own view of its disks — not by
  grepping logs.
- **`-nodefaults -no-user-config -display none`**: nothing the operator did not ask for, and no
  implicit host resources (no default NIC, no VGA, no USB tablet).
- **The MAC is derived from the VM id** (a stable hash), so a DHCP lease sticks to the machine across
  restarts and the DHCP table is readable.
- **The installer is a cdrom the guest can read but not write** (`readonly=on`), and `-boot` is
  explicit and **computed** (§1.4): a definition that names an installer gets `order=cd` — the target
  disk first, the medium as the fallback — and a machine without one gets `order=c`. Nothing stored,
  and no phase, can say otherwise, so a machine cannot get stuck booting the ISO by accident. The
  `once=` form is deliberately **not** used: an order that reverts is what made the same machine
  install again and again (it boots the CD, then reverts to an order whose first device is the CD).
- **Firmware comes from the definition** (§1.5), never from QEMU's default path, so "which BIOS did
  this guest boot?" is answered by the definition and by the copy in the workspace.

### 3.3 Creating a VM: from an image, or from an installer, or from a recipe

`POST /api/vms { name, image_id? | recipe?, installer_id?, installer_path?, memory_mb?, cpus?, disk_gb?, ports?,
firmware?, autostart? }` — the three ways a machine comes into being map to the three media kinds:

| the operator/agent has | they ask for | the new definition |
|---|---|---|
| a ready **base** image | `image_id` + `disk_gb` | target disk = overlay of the base (§1.2a), one disk, no installer |
| an **installer** ISO and nothing else | `installer_id` + `disk_gb` (+ `image_id` omitted) | target disk = **empty**, installer attached for the machine's life, boot order `cd` (§1.4) |
| a **recipe** for the platform | `recipe` (+ overrides) | the recipe's image/installer/firmware/memory/cpus/disk, then exactly the same two cases above |

Steps:

1. the workspace's switch is on, and QEMU has a binary for the image's (or installer's, or recipe's)
   architecture — fail early, with the sentence;
2. the item's specs validate (§1.1) and the firmware files exist (§1.5, by library item or host path);
3. the target disk is created (§1.2/§1.3) — overlay of a base, or empty when an installer is named;
   the UEFI vars file is copied per VM when the firmware asks for one;
4. the definition is written to `<db>/workspace_<id>/vms.yml`: no install phase and no stored boot
   order — what boots is computed from the media the definition names (`§1.4`);
5. the VM is left **stopped**: creating a machine is not starting it (the UI's *Start* is the second
   click, and the agent has `vm_start`).

**The name can be changed later; nothing else about the machine moves with it.** `PATCH /api/vms/{id}
{ name }` renames a **stopped** machine (§3.6's settings dialog is where an operator does it): the name
is trimmed, a blank one is refused with a sentence rather than quietly ignored, and two machines may
share one — the create form defaults to `machine`, so a name was never an identity. The **id** is, and
it is what the disk under `.harness/vms/<id>/`, the console and QMP sockets, the address the network
leased it and the file's own key are all derived from, so a rename touches exactly one field. While the
machine **runs** the rename is refused, for a reason of its own: the workspace's network publishes it as
`vm-<name>` (§4.4), so peers that already resolved it would keep the old name until the next start.

A recipe is not a second implementation: it is a **bag of defaults for this same call** (§7.1), the
shape `harness-config` already uses for a mode. And a definition may name an installer *without* a base
image — that is precisely the "upload the installation image, create a target disk, boot, and the
installer installs it" path the request describes.

**Who uses which door**: the API keeps all three, because `vm_create` is documented as
*"start a machine from an image, an installer or a recipe"* and the two media kinds are how a machine
names media the operator put in the library. The **UI creates from a recipe only** (§6.2): a recipe is
where the architecture, the media and the resources are decided once, by the operator, and the create
pane then asks for a name. The **agent** creates from whichever of the three the operator names —
`recipe`, `image_id` or `installer_id` — or from a medium it fetched into its own workspace
(`installer_path`); it has no tool that fills the library or writes a recipe. Both paths land in this
same call, so there is nothing to keep in step.

### 3.4 Starting, and what "running" means

`start` is the display work's lifetime lessons applied to a process that is not a thread:

- **one process per VM**, spawned through the existing wrapper (`harness-sandbox-exec`) so it is in its
  own user/mount/PID namespaces, under Landlock, with **exactly** the device nodes it needs —
  `/dev/kvm` via the device-bind list the GPU work added — and **exactly** the files it needs, each
  with the mode it needs: the target disk read-write, the installer ISO read-only, the firmware `code`
  read-only, the per-VM `vars` read-write, and the library directory itself **read-only** (the guest
  cannot rewrite the media it booted from, §8);
- **the network is a file descriptor, not an interface**: `harness-vm-network` creates a unix
  `socketpair`, keeps one end and hands the other to QEMU as an inherited fd
  (`-netdev dgram,local.type=fd,local.str=<n>`, §4.5), so **QEMU needs no capability, no `/dev/net/tun`
  and no host interface at all**. The harness's relay is what reads and writes the guest's frames, so no
  address, route or `up` state exists on the host side. (The wrapper's one addition is `--pass-fd <n>`,
  which verifies the fd before `exec`; the machine's QEMU does **not** unshare the network namespace —
  its network is that fd.)
- **the console and the QMP socket live in the machine's own `/tmp`**: the only place outside the
  workspace the sandbox makes writable is the runtime directory's `tmp/` (bound at `/tmp` inside), so
  QEMU creates `/tmp/console.sock` and `/tmp/qmp.sock` there and the harness reaches the same sockets
  at `<db>/runtime/vm/<short>/tmp/…`. Pointing QEMU at the runtime directory itself (the first version
  of this spec) would have made every real machine fail to create them: only the workspace and that
  `tmp/` are writable inside the sandbox. The `<short>` is a **digest of the machine id**, not the id
  itself: a unix socket path is capped by `sun_path` (108 bytes including the terminator), and a uuid
  plus a `/tmp/console.sock` overran that from an ordinary database path — the machine ran while
  nobody could open its console. A start whose sockets still would not fit is **refused**, with a
  sentence naming the path and the limit, rather than started without a console.
- **it may not outlive the harness**: the wrapper's `pidfd` die-with-parent watch (the same mechanism
  a background job gets) is the rule, not a hope;
- **state is observed, never assumed**: `state ∈ {defined, starting, running, stopping, stopped,
  failed}`, and the manager reaps from QMP/the pid (`waitpid`) rather than trusting a flag — the same
  posture as the desktop status before it;
- **`runtime/vm/<short>/` exists exactly while the VM does** (console socket, QMP socket, owner file);
  stopping removes it, and a **boot sweep** clears what a crash left, skipping a directory whose
  `owner` is a live process (the display's `sweep_runtime_dirs` logic, reused);
- **failed starts are honest**: the decoder ring between "QEMU exited 1" and "the disk is locked by
  another VM / `/dev/kvm` is not readable / the image needs a firmware file that is not installed" is
  written down, with the last lines of QEMU's own output in the status.

### 3.5 Stopping

Three ways, in order, because a VM has state a process does not:

1. **graceful** — QMP `system_powerdown` (the guest's own shutdown, for an ACPI-capable guest), wait
   up to `timeout_ms` (default 10 s);
2. **kill** — `SIGTERM` to the wrapper, then the tree (the wrapper's relay), then `SIGKILL`;
3. **the switch going off, a workspace delete, Ctrl-C** — the same sequence, for every VM of that
   workspace, in parallel, bounded by a total window. (Leaving guests running when the harness goes
   away would be the "orphan holding the workspace's disk" problem the display pair's preamble
   describes.)

**The *process tree* is what goes down.** A machine is not one process: the harness spawns the sandbox
wrapper, the wrapper forks its namespace init (PID 1 in the machine's PID namespace), and the init forks
QEMU. Killing only the child the manager holds left the init and QEMU alive — with the target disk
locked, so the next start died with `Failed to get "write" lock` while the stop had answered `stopped`
(found live). Every machine is therefore spawned in its own **process group** and a stop kills the
group; the wrapper's init also asks the kernel for `PR_SET_PDEATHSIG(SIGKILL)`, which is the only thing
that covers a `SIGKILL` of its supervisor (a signal no handler can relay). The harness's own exit does
the same for every machine — on `SIGINT` *and* `SIGTERM`, because a service manager stops a process the
second way and `std::process::exit` skips the manager's `Drop`.

`--vm-shutdown leave` exists for an operator who wants VMs to survive a restart (a long-running guest
that is deliberately independent of the harness). It is **not** the default, and the status says the
VM is detached so nobody thinks the harness is watching it.

### 3.6 The screen: every machine has one, and the guest says whether it is using it

**There is no screen-type choice.** A `display: serial | vnc` field, a picker in the dialog, a picker in
the recipe form and a footer toggle were four ways to end up with a guest nobody could look at, so the
choice is gone from all four: a stored `display: serial` is read as a screen (and an edit normalizes it),
a recipe that carries one is saved as the screen a machine made from it gets, `serial`/`vnc` in a request
are both accepted and mean a screen, and a value that is not a display mode is still refused by name.

What replaces the choice is a **question asked of the guest**:
`GET /api/vms/{id}/screen` → `{ available, reason, console: { available, reason } }`.

- `available` is answered by capturing one frame and asking whether its pixels are all the same
  (`Frame::is_uniform`). A uniform frame is the honest "nothing is using this display" — a system that
  boots to its serial console, one that has not reached its bootloader, one that never set a mode.
- `console.available` is answered by whether anything has arrived on `ttyS0` at all
  (`ConsoleHub::held`, after draining the machine's console socket — nothing else reads a tty until
  someone asks, so the check pumps it first or it would answer "not in use" for the one guest that is
  using it). A system that boots to its display, or one whose own kernel command line never asks for
  `console=ttyS0`, writes nothing there.

Both are gates:

- the modal offers the **Screen** tab only when `available` and the **Console** tab only when
  `console.available`, and opens on whichever exists (screen first). Neither means neither tab: a
  sentence says the guest is not drawing to a screen and not writing to its serial console yet. This is
  rarely the whole answer — a guest can start drawing, or start logging, minutes after the machine does,
  which is why the dialog asks again every 4 s;
- `vm_screenshot`, `vm_pointer` and `vm_mouse` refuse with *"'x' is running but nothing is using its
  screen: the guest is not drawing to its display…"* instead of handing back a black rectangle —
  `vm_keyboard` does **not**: the keys travel on the machine's own keyboard channel (`§3.6.1`), so they
  are typed at a boot menu, into a serial-only guest, or wherever nothing is drawn yet;
- and for a machine that is not running the sentence says that instead (*"a machine's screen exists only
  while it does"*).

`vm_console_read`/`vm_console_write` stay available whatever the answer: reading the tty is how a caller
finds out that a guest is (or is not) writing to it, and the empty answer with its hint is the honest
report. The frames themselves are unchanged from what follows.

#### The screen is QEMU's own

A machine's screen is always a VNC one — QEMU's own, not ours:

```yaml
- id: 8f2c…            # every machine's argv carries, from §3.2:
  display: vnc         #   -device VGA,edid=on,xres=1280,yres=800  (with -nodefaults there is no video device at all)
                       #   -device virtio-tablet-pci   (an absolute pointer, so a click lands where it points)
                       #   -vnc unix:/tmp/vnc.sock,share=force-shared
```

- **No TCP port, no VNC password.** The socket lives in the machine's private `/tmp` beside the console
  and QMP sockets (§3.4), so nothing on the host can reach it; the harness connects at
  `<runtime>/tmp/vnc.sock`. `share=force-shared` lets the operator's viewer and the agent's tools be
  attached at the same time — which is the point, since the agent works while the operator watches.
- **The device advertises 1280x800 as its preferred mode** (`xres`/`yres` in the EDID): a guest whose own
  display driver picks the mode comes up at 1280x800 rather than the 1024x768 the device would otherwise
  default to, and the viewer scales that framebuffer — **up** as well as down — to whatever room the pane
  has (a height that follows the window, §6.2), so expanding the window enlarges the picture instead of
  leaving a small screen in a large box. A
  guest that sets its own mode (an installer's `vga=788`, a framebuffer console, a desktop that
  re-negotiates) still gets exactly what it asked for: this is only the default the EDID suggests.
- **`harness-vm-display`** is our side of it, and it depends on **neither** `harness-display` nor its X
  server:
  - an **RFB client** (3.8 handshake, a pinned 32bpp true-colour format, Raw framebuffer updates, a
    guest-chosen resize, absolute pointer events, X11 keysyms and the clipboard) — one whole screen as
    RGB, and the input events the tools send;
  - a **relay** for the browser: QEMU's bytes on one side, a WebSocket on the other, with the
    **view-only gate enforced here**, not in the viewer. The relay parses enough of the client's RFB to
    know each message's length, drops `KeyEvent`/`PointerEvent`/`ClientCutText` until the viewer asks
    for control (a text frame, `{"control":true}`), and **rewrites QEMU's extended key event into RFB's
    own `KeyEvent`**. The extended form is what a browser actually types: QEMU advertises the
    pseudo-encoding for it (client type `255`: sub-type, `down`, keysym, scancode) and **noVNC prefers
    it**, so a relay that only knew the plain form met a type it could not length on the operator's
    first keypress and went blind by design — and a relay that knows the type but forwards it verbatim
    is no better, because **QEMU's own server accepted all 82 of them on this host without the guest's
    console ever changing** while the same viewer's plain `KeyEvent`s worked. The keysym is what QEMU's
    keyboard path uses, so the twelve bytes leave as the eight-byte `KeyEvent` they mean. **Open**: with
    all of that in place the browser's keystrokes are forwarded as well-formed plain `KeyEvent`s and the
    guest here still does not react, while the same viewer *without* the three messages a browser sends
    first (`SetPixelFormat`, a framebuffer request, a cut text) types into the same guest at once — so
    the prologue, or the relay's handling of the messages it drops while view-only, is where the
    remaining difference lives (`temp/vm-guests/vnc-viewer-prologue.py` is the bisection) — so a modified client, an extension or a
    hand-written socket cannot type into a guest the operator is only watching. **Every connection
    starts view-only** (the relay's control channel is born `false`, per socket, because a new viewer is
    a new client), so a viewer that is *already* in control has to say so as soon as its handshake
    completes: a pane that only told the relay when the toggle was flipped would show a live screen and
    have every keystroke dropped — which is exactly the bug the browser half of
    `temp/vm-vnc-input-live.sh` pins.
- **The viewer is noVNC**, the same browser client the desktop modal uses, handed the machine's socket
  so that the *Controls on* toggle is also the relay's control message; the modal's *Screenshot* action
  opens the PNG route.
- **The agent sees the screen through tools** (§7): `vm_screenshot` writes a PNG into the workspace and
  returns the image attachment, and `vm_pointer`/`vm_mouse` drive the guest at a point on the framebuffer.
  `vm_keyboard` rides the machine's own keyboard channel instead, so typing needs no screen at all. They
  are registered only when the workspace's VM switch is on, like every other VM tool.
- **A machine without a screen says so**: a `serial` machine's screenshot, viewer or pointer call is
  refused with the sentence that names the choice, rather than served an empty picture.

### 3.6.1 The keyboard: an independent channel, off the RFB stream

A VNC client's keystrokes can go missing in translation — a keysym has to be turned back into a key by
QEMU's keymap, and the relays in between have to frame the messages exactly right (the libvirt keymap
fix and the Arch wiki's QEMU keyboard notes are both about that; TigerVNC and virt-viewer work where
plain clients do because they send **raw keycodes**). So the harness stopped relying on it:

- **the keys are taken off the RFB stream.** A viewer's `KeyEvent` (and QEMU's extended form, which
  carries the *scancode*) is intercepted by the relay and **not** forwarded to QEMU's VNC server: the
  picture keeps flowing over RFB, and the keystrokes travel on a channel that cannot lose them —
  **QMP `input-send-event`**, QEMU's own input API, on the machine's existing control socket
  (`<runtime>/tmp/qmp.sock`, the one graceful stop already uses). That is "a serial keyboard attached to
  the VM independently from VNC": the same emulated keyboard a bootloader reads, reached from the host
  side. The view-only gate still decides: no control, no keystroke, nothing injected.
- **a USB keyboard is attached as well**: `-device qemu-xhci -device usb-kbd` (where the platform has a
  PCI bus) beside QEMU's PS/2 one, so a guest — and a bootloader — with USB input has a second device to
  read.
- **the keymap is named**: `-k en-us`, explicitly, because QEMU's default is a guess about the host and
  a wrong one turns `-` into something else. It is *QEMU's* keymap — the one its own VNC path and
  `sendkey` would use — and it is **not** what decides an injected keystroke, which is the point below.
- **the *character* is translated through the guest's layout, not through the viewer's keyboard.** A
  qcode names a *position* after the US key that sits there, so a keysym placed by the US table lands
  where the **US** layout keeps that character — and a guest that is not on US types something else. The
  operator's two reports, in order: an **ABNT2** keyboard typing `;` reached the guest as **`ç`**, and
  then `/` arrived as `;`. They are one mistake, and the second showed why the tempting shortcut is
  wrong: QEMU's extended key event carries the *physical* scancode, which would place the key correctly
  **only while the operator's own layout matches the guest's** — and the operator switches theirs between
  ABNT2 and English at will (with the host in English, the `;` key *is* at the US position). So the
  machine declares **the layout its guest runs** (`keyboard: en-us` by default, `pt-br`, … — a QEMU
  keymap name, checked against the keymaps this host has when it is set), QEMU is started with
  `-k <layout>`, and the harness's own injection translates each keysym through
  [`harness_vm_display::keys::Layout`], loaded from QEMU's keymap data
  (`/usr/share/qemu/keymaps/<layout>`, or a keymap directory beside the operator's QEMU). Character in,
  character out: `;` on an ABNT2 guest is position `0x35` (QEMU's `slash`) whatever the operator's
  keyboard is doing, and the same keysym on a US guest keeps its US position. The static table stays as
  the fallback for what a layout file does not name (arrows, function keys, modifiers — positions that
  are identical everywhere), and a character neither the layout nor the static table can reach is
  **reported** as untypeable rather than typed as some other key.
- **a machine on the default is told when the viewer's keyboard is not US**, once per viewer session.
  The declaration above is the whole fix for a wrong character, but nothing on the host can see what a
  guest's OS is running: a machine left on `en-us` whose guest is on ABNT2 types `;` as `ç` again, and
  the operator has no way to know which of the two ends is wrong. The extended key event carries both
  halves of the evidence — the **keysym** and the key's **physical scancode** — so the injector compares
  them (`keys::viewer_is_not_us`: the keysym's own US position against the key the viewer pressed) and,
  for a machine that declares no layout, says so once:
  *"the viewer's keyboard layout is not US, and this machine declares none (so `en-us` is used): set its
  `keyboard` layout to the one its **guest** runs"*. It is a **hint, not a correction**: an ABNT2 viewer
  driving a US guest is a legitimate pairing, so nothing is re-translated and the machine's own
  declaration stays the only thing that decides a character.
- **the keypad is injected by *position*, so the guest's NumLock decides.** It is the one place where
  the physical key is the right answer: keypad-7 is a `7` or a `Home` depending on NumLock, and the one
  that should decide is the guest's, not the viewer's. The keypad is also the same on every layout, so
  the position carries no layout assumption. Two more gaps came out of the same report — *"numlock does
  not work … some keys does nothing like ç ~ '"*: the lock key itself and **every keypad key** had no
  qcode at all (the layout files list them under `numlock`, which the loader skips, and the static table
  never had them), and the **dead keys** (`dead_tilde`, `dead_acute`, `dead_circumflex`) are absent from
  the static table by design — they are what an ABNT2 `~`/`'`/`^` reach, and only a layout file says
  where. What a *browser* actually sends for one is the subject of the next bullet.
- **a dead key is a *position*, and that is the second place where the physical key is the whole
  message.** `~`, `^` and `´` are dead keys on an ABNT2 keyboard, and a browser has no keysym for one:
  `evt.key` is the four-letter string `"Dead"`, noVNC's `getKeysym` answers `null`, and `rfb.sendKey`
  then sends QEMU's extended key event with `keysym = keysym || 0` **and the scancode** beside it — the
  browser half of the report, measured against the vendored noVNC 1.7 rather than assumed (`Quote` →
  scancode `0x28`, `Semicolon` → `0x27`). So what reaches the harness is a keystroke with a position and
  no character, and that is all it needs to be: a dead key is a *key*, the **guest's** own layout gives
  it its meaning (`dead_tilde` on ABNT2), and the guest composes it with the vowel that follows. The
  position is injected on press and release, and a keysym-less stroke with no position at all
  (`Unidentified`) is still reported by value instead of guessed at. This is also what makes the
  operator's *"`~` does not work"* work whatever layout the machine declares: there is no character to
  translate.
- **the characters behind AltGr are reachable, because the viewer's browser sends the modifier with
  them.** A keymap row says how a character is *reached* as well as where it lives (`pt-br: asciitilde
  0x28 altgr`, `braceleft 0x1b shift`), and the caller is the one who holds the modifier: a browser sends
  Shift itself, and AltGr as `ISO_Level3_Shift` (a real AltGr) or `Mode_switch` — both of which the
  injector gives the guest as QEMU's **right-alt**, the one qcode a level-3 shift has. So every row is
  kept for its **position**, ranked plain → shifted → AltGr-only, and the lowest rank wins: the
  operator's `{` is `shift`+`[` *and* `altgr`+`8` on ABNT2, and the position has to be the one their hand
  is on. Before this an `altgr` row was dropped outright and the character fell through to the **US**
  table, so a machine that *had* declared `pt-br` still sent `~` as `"`.
- **the table is QEMU's own, and reviewed as a whole**: `keys::SCANCODE_QCODES` is generated from
  keycodemapdb's `data/keymaps.csv` (the file QEMU's `qcode ↔ scancode` maps are generated from) by
  joining `AT set1 keycode` to `QEMU QKeyCode`, and vendored into a test so any edit has to face it. That
  review — asked for after the second report — found four defects in what had been written by hand: the
  keysym table named the `` ` ``/`~` key `grave_acment` (QEMU's qcode is `grave_accent`, so that key was
  never injectable), `bracketleft`/`bracketright` instead of QEMU's `bracket_left`/`bracket_right`, the
  keypad's `*` under the wrong name, and **fifteen missing positions** — among them the Brazilian extra
  key (`0x73`, QEMU's `ro`) whose absence was the `/` report, plus `dot`, `F1`–`F12` and the 102nd key.
- **the agent's `vm_keyboard` takes the same channel**: the keys are injected with QMP as well, so a
  tool call types at a boot menu or into a guest whose display nothing has drawn on yet — the *pointer*
  is the only display tool that needs a screen (a click is a position on a framebuffer).
- **the translation is a table, and testable**: `harness-vm-display::keys::qcode` maps keysyms to the
  qcodes QMP wants (`ret`, `up`, `a`, …), `qcodes` reports the keysyms QEMU has no qcode for instead of
  dropping them, and `harness-qemu`'s injector speaks the protocol. The HTTP test asserts both halves:
  a keystroke with control does **not** appear on the machine's VNC stream, and **does** arrive as an
  `input-send-event` with a qcode.
- **and the relay has to keep reading the viewer's stream.** Intercepting is only half of it: the relay
  also *frames* the client's messages to know where each one ends, so a length it reads wrongly stops it
  parsing — and every keystroke after that is swallowed while the picture keeps flowing. That is what
  real browsers did: QEMU announces its extended clipboard, noVNC answers with a `ClientCutText` whose
  length is **negative** (`-8`, the sign is the extension's), and the relay — reading it as an unsigned
  four gigabytes — waited for bytes that were never coming. `message_length` is signed-aware now, a
  declared length beyond any real clipboard goes blind **loudly** instead of stalling, and
  `harness-vm-display`'s `the_extended_clipboard_does_not_swallow_the_keystrokes_after_it` pins it (the
  keystroke right behind the clipboard message reaches the injector, and the picture never stops).

### 3.7 The TPM: an emulator on the host, a device on the guest's bus

A **TPM 2.0** is **opt-in per definition** (`tpm: false`, the default, or `tpm: true`) and, like the
screen, it is a device on the machine's bus — so it is part of the argv, part of what a "stopped
machine" means, and refused while a machine runs.

The emulator is **not QEMU's**: QEMU can only *attach* a TPM, and the thing that implements one is
`swtpm` (IBM's software TPM, the same program `libvirt` runs). So the manager owns a second process:

```yaml
- id: 8f2c…          # tpm: true adds, to the argv of §3.2:
  tpm: true          #   -chardev socket,id=chrtpm,path=/tmp/swtpm.sock
                     #   -tpmdev emulator,id=tpm0,chardev=chrtpm
                     #   -device tpm-tis,tpmdev=tpm0
```

and starts, before QEMU:

```
swtpm socket --tpm2 --tpmstate dir=<ws>/.harness/vms/<vm>/tpm \
             --ctrl type=unixio,path=<runtime>/tmp/swtpm.sock --terminate --log file=<runtime>/swtpm.log,level=1
```

- **The guest's device is `tpm-tis`**, the TIS interface the **x86** machines' bus carries. That is why
  the field is offered for `x86_64` and `i386` and refused by name everywhere else
  (`platform::tpm_support`): an aarch64 or riscv guest would need a different device
  (`tpm-tis-device`, `tpm-crb`) and handing QEMU a device its machine has no bus for is a machine that
  fails to start with an error nobody can act on. The refusal is at **creation** *and* in the argv
  builder, so a definition edited by hand cannot get past it either.
- **The state is the machine's own**, beside its disk (`<ws>/.harness/vms/<vm>/tpm`): the emulator's
  `tpm2-00.permall` is what a guest seals secrets, PCRs and NVRAM indexes into, and a machine that is
  stopped and started must come back with **the same TPM** — a state directory in `<db>/runtime/vm/<vm>`
  would be wiped by the next start (`§3.4`), which would silently unseal everything a guest had sealed.
  A **reset** (§1.2) wipes it with the disk: a reset machine starts over, TPM and all.
- **The emulator's lifetime is the machine's.** `--terminate` makes `swtpm` exit the moment QEMU's
  connection goes away, so a QEMU that dies on its own cannot leave an emulator behind; and the manager
  kills it explicitly on `stop`, on a machine that died, and on the harness's own shutdown (its own
  process group, like QEMU, `§3.5`) — the belt to that brace.
- **Discovery says whether this host can do it** (`§3.1`): `swtpm` is looked for exactly where QEMU is
  (`--qemu-dir` first, then `PATH`), reported as `tpm`/`swtpm` in the capabilities, and a machine that
  asks for one on a host that has none is refused *at creation* with the sentence naming what to
  install — never created and then started without the device it asked for.
- **It is a wire, not a promise**: the state directory, the argv, the refusal and the emulator's death
  are each pinned by a test, and the live run (`temp/vm-tpm-live.sh`) puts a real `swtpm` behind a real
  guest, which reads a PCR and an NVRAM index through QEMU, and reads the same index back after the
  machine has been stopped and started.
- **`tpm-tis` is attached for the machine's whole life**: a guest that asks for a TPM and does not find
  one (Windows 11's installer, `systemd-cryptenroll`, a measured boot) fails in its own words, so the
  field is a promise about the hardware the guest sees, not a hint.
- **TPM 1.2 is not offered.** `swtpm` supports it, and QEMU would take the same device, but nothing
  current asks for it and a second mode would double what the dialog, the schema and the tests have to
  say; the day a guest needs one it is one more value on a field, not a new feature.

---

### 3.8 The shared folder: a folder in the workspace, over 9p, read-write

A machine may offer its guest **one folder of its own workspace**, read-write, mounted over **9p**
(`-virtfs`) at the fixed tag `hostshare`. It is how an agent hands files to a guest and takes them back
— build output, sources, a licence file — without a network protocol in between.

- **There is no parameter, and nothing to configure.** The folder is named **relative to the machine's
  workspace** (`share`, `shared/data`) and the workspace *is* the boundary: a path that is absolute, that
  climbs out with `..`, or that leads out through a symlink inside the workspace is refused by name. The
  guest therefore gets write access to a folder the agent's own workspace already held — no reach it did
  not have, and nothing outside the workspace is ever shareable.
- **An empty name is no share.** `share` is absent (`None`) unless somebody typed one; clearing the field
  clears the share, and a machine with none gets no flag in its argv at all.
- **The folder is created when the machine starts**, not when the share is defined: a share set on a
  stopped machine is not a promise the operator has to keep by hand, and defining one on a folder that
  does not exist yet is not an error. If it cannot be created, the start fails with the reason.
- **It is an argv fact**, so it belongs to a stopped machine: the dialog offers it there, `PATCH` refuses
  it while running, and the agent may set it at creation or at start (`vm_create`/`vm_start` take
  `share`). The definition stores the **relative** path (so the workspace can move) and the manager
  resolves it to an absolute path for QEMU, which is also what the sandbox's write grant names.
- Read-write with `security_model=none`, so the guest's access is the operator's, under QEMU's own
  sandbox. The guest mounts it with
  `mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host` (9p is in every mainstream Linux
  kernel; Alpine, Debian and Ubuntu virt kernels carry it).
- **Why 9p and not virtiofs.** virtiofs needs a `virtiofsd` beside QEMU: the C helper shipped with QEMU
  6.2 is **root-only** (it calls `setgroups(2)` at startup, which an unprivileged process cannot), and
  the unprivileged Rust one speaks a vhost-user protocol this QEMU rejects (`vhost_set_vring_call
  failed`). 9p is part of QEMU itself: **no extra process, no privilege, no device to install** — which
  is what a deployment with `--isolate` and no root can actually use. Measured, on `-machine virt`
  (aarch64) and x86 alike: mount, read and write all work unprivileged.
- **Where it cannot go.** `-virtfs` attaches `virtio-9p-pci`, so a machine with **no PCI bus** cannot
  carry one: `s390x`, `arm`, `riscv32`, and QEMU's Raspberry Pi models (which have neither PCI nor a
  virtio-mmio bus for it — `No 'PCI' bus found for device 'virtio-9p-pci'`). `platform::share_support`
  answers that while the operator is still looking at the form, rather than leaving QEMU to fail.

## 4. `harness-vm-network` — the socket, the DHCP and the relay

### 4.0 Why a socket, and not a TAP

The first version of this spec built the machine's network on a **TAP**: a kernel interface, which meant
either `sudo ip tuntap add dev … mode tap user <uid>` per machine, or a `setcap cap_net_admin+ep` helper
(`harness-vmnetd`) to create taps and pass back their fds, or falling back to QEMU's user-mode stack —
which this design no longer offers at all (§4.6).
None of that is necessary: QEMU's **socket netdev backends** put the same Ethernet frames on an ordinary
unix socket, and the harness can own both ends of it.

| | a TAP | the socket conduit |
|---|---|---|
| creates a host interface | yes (`hv-vm1`) | **no** |
| needs `/dev/net/tun` | yes | **no** |
| needs `CAP_NET_ADMIN`, or per-machine operator setup | yes, unless the tap was pre-created | **no** |
| what the harness sees | Ethernet frames on an fd | Ethernet frames on an fd |
| who else on the host can read the guest's traffic | anything that reads that interface | only the harness's own socket |
| testable without QEMU, without root | no | **yes** — a `socketpair` *is* the interface (§4.9) |

Three backends speak this wire, and the harness uses the first the host's QEMU actually has —
**detected, never assumed** (`qemu-system-<arch> -netdev help` lists the backends a binary was built
with), in this order:

- **`-netdev dgram`** — one **datagram per Ethernet frame**, with no framing of its own: QEMU does one
  `recv()` per frame and one `send()` per frame (`net/dgram.c`). With `local.type=fd` it uses an
  inherited, already-connected datagram socket and names no address of its own. This is the design's
  conduit, on QEMU 7.2 and later. **The option names are QEMU's and are not shared with `stream`**:
  `dgram` names its two endpoints `local`/`remote` (`NetdevDgramOptions`, and `net/dgram.c` refuses
  `remote` beside `local.fd` — a connected socketpair needs neither), while `stream`'s single endpoint
  is `addr`. Writing `addr.type=fd` for `dgram` is refused by every QEMU 7.2+ with *"Parameter 'addr'
  is unexpected"*, before the guest runs; the two spellings are pinned by the golden argv tests and by
  the build script's harness-argv smoke test, which starts a machine with the real argv.
- **`-netdev stream`** — a byte stream carrying QEMU's own framing: **a 4-byte big-endian length, then
  the frame**, in both directions (`net/stream_data.c`). Used when `dgram` is missing.
- **`-netdev socket,id=net0,fd=<n>`** — the **legacy** spelling of the same stream wire, and the reason
  the design works on a stock LTS host: Ubuntu 22.04 ships QEMU 6.2, whose `-netdev help` lists
  `socket hubport tap user l2tp3` — neither `dgram` nor `stream`. QEMU's `net_socket_receive` prepends
  `htonl(size)` and its reader consumes the same header (`net/socket.c`), so it is the *identical*
  framing; only the argv and the socket type differ. The harness prefers the two newer spellings and
  falls back to this one, which also works on a modern QEMU.

What the socket costs, and it is worth saying plainly: the guest's frames go **only** to us. There is no
kernel network stack on the far side doing anything for free — every ARP reply, every DHCP lease, every
TCP handshake to the outside world is this module's business, which is what §4.1–§4.4 already designed.
What it buys is exactness: no bridge, no promiscuous mode, no host address, no route, and **nothing a
guest can do that touches an address outside this machine** beyond the host sockets we open for it.

### 4.1 The shape

```
guest ──virtio-net──► QEMU  -netdev dgram,local.type=fd  ──►  harness-vm-network
                                            (or stream)  ▲   one recv/send = one Ethernet frame
                                                         │
                          our DHCP / ARP / NDP ──────────┤
                          our userspace relay ───────────┴──► host sockets ──► the network
                                                          └─► another VM's conduit (VM-to-VM)
```

One **conduit per VM**, owned by `harness-vm-network` inside the harness process: the module reads and
writes raw Ethernet frames on the socket, and on the other side it is a small L2/L3 relay:

- **DHCP**: our own server answers `DHCPDISCOVER`/`REQUEST` on the conduit, handing the VM an address
  from the harness's internal range, with the lease keyed by the VM's MAC. This is the "built-in dhcp
  that assigns an ip to the vm" the request asks for, and it is also what makes IP conflicts impossible
  (§4.2).
- **ARP / NDP**: answered by us (we *are* the gateway), so a guest's first `ping` gets a reply and the
  guest never broadcasts onto anything but its own conduit. **IPv6** has its own stack on the same
  conduit — Router Advertisements, Neighbor Discovery, DHCPv6 — and is §4.10 (stage V5).
- **TCP/UDP relay**: a flow opened by the guest becomes a **host socket** opened by the harness
  (`connect()` on the host's network), with bytes relayed both ways. That is what makes the VM's traffic
  look like the harness's own to the outside world — no kernel NAT, no bridge, no capability — and
  **nothing** that can touch an address outside this machine.
- **ICMP echo**: answered locally from a socket we open (a ping from a guest gets a real reply, not a
  black hole).

### 4.2 Addressing and conflicts

- One internal subnet for the whole harness, `10.177.0.0/16` by default (`--vm-subnet`), which is
  **private space that never exists on any interface**: it lives only inside our relay, so it cannot
  collide with the LAN, the operator's VPN, or a docker bridge. With the socket conduit this is not a
  promise but a property: there is no interface to put it on.
- Addresses are assigned per VM by **our DHCP**, from a single allocator, and persisted beside the VM
  definition: one VM, one lease. Two VMs cannot be given the same address, and a restart keeps the
  lease (the MAC is derived from the VM, §3.2). The leased address is what `GET /api/vms` and the
  `vm_status` tool report as `ip` — and it is the **network engine's** lease that is reported, in the
  list as well as in one machine's status: a list built from the definitions alone said *"no address ·
  no IPv6"* for a machine that had both, because a definition only carries what a start once wrote down
  and nothing writes a lease into it. A machine's IPv6 address (its link-local, then its DHCPv6 lease)
  and its mappings' states come from the engine for the same reason.
- **VM-to-VM traffic goes through the relay** by default (a frame from VM A addressed to VM B's IP is
  delivered to B's conduit by us), which is what lets us enforce per-VM isolation when the operator
  wants it (`--vm-isolation none|per-workspace|all`: `none` = every VM in the harness can reach every
  other, `per-workspace` = only VMs of the same workspace, `all` = none of them).
- **Nothing is bridged**: no guest is ever on the host's LAN, so a guest cannot ARP-spoof the operator's
  router and the LAN cannot see the guests at all. Inbound reachability is by explicit port mapping
  (§4.3), which is also the only thing the LAN can connect *to*.
- **The host's own network is not the machines' to reach.** A machine's frames leave as ordinary host
  sockets, so without a rule a guest could dial the host's loopback (the harness's own API among it),
  the operator's LAN, a printer, a neighbour's NAS — everything this process can reach. It gets the
  **internet** and its **peers**, and nothing else here: `harness_vm_network::host::HostGuard`
  discovers this host's addresses *and the subnets they are attached to* (`getifaddrs`, once per
  harness) and refuses `0/8`, loopback, link-local, multicast, broadcast, every own address and every
  attached subnet — for a TCP SYN (a RST, so `connect()` says so), for a UDP flow (silence, and the
  association is never opened) and for an ICMP echo (never pinged on a guest's behalf). The refusals
  are counted as `dropped_host` in the machine's network status. A public destination is none of
  those, so the internet is untouched; the deployment's own LAN is not.
- **A command can be a peer** (`§4.11`): a session's shell joins the machines' network of **its own
  workspace** — an address from the same allocator, its own `Relay`, a place in the address book — and
  its frames arrive over a **tap inside the command's network namespace**, which the sandbox wrapper
  creates. `ping`, `ssh` and anything else that speaks IP then reach the machines by address, and the
  isolation rules apply to the command exactly as they apply to a machine. Nothing on the host gets an
  interface, and no privilege is needed: the namespace is the wrapper's own.
- **A name resolves only inside its workspace**: `vm-<name>` answers for a machine the isolation rules
  let the asker reach (`Directory::address_of_name_for`). Two workspaces are apart, and a guest that
  could still resolve the other's name would have learned its address and its existence. The machine's
  display name is slugified (lower-case, `-` between words), and the **bare slug answers too**
  (`debian-box` beside `vm-debian-box`) — an exact name wins, so a machine really called `vm-debian`
  keeps its own name. That is the whole of **discovery**: a guest finds its peers **by name over DNS on
  the gateway**, or by an address it already knows. There is deliberately **no link-layer discovery** —
  no broadcast and no multicast — because a machine's "link" is a point-to-point conduit to the relay
  and not a shared segment (`§4.1`): an mDNS query, an SSDP search, a NetBIOS name claim or a
  `255.255.255.255` probe is dropped (a counter, not a peer), and a guest that wants to find a service
  asks DNS for the machine's name and then talks to it directly.

### 4.3 "Incoming traffic"

The VM is not addressable from the network by default, and that is a design decision, not an oversight:
it is the only way "the network is designed to not affect ip outside the local machine network" can be
true. A VM becomes reachable exactly where the operator says:

```yaml
ports:
  - host: 127.0.0.1:2222      # bind loopback unless the operator writes an address
    to: 22                    # the guest's port
    proto: tcp                # tcp | udp
```

- `host` is `[addr:]port`; **bare `2222` means `127.0.0.1:2222`** (loopback), so exposing a guest's SSH
  to the LAN is a deliberate `0.0.0.0:2222` or a literal address.
- The relay listens on the host address/port and forwards into the machine over its conduit; a conflict
  (the port is taken) is a per-mapping error in the status, not a failed start.
- **Both transports are carried.** A TCP mapping becomes a connection the relay opens into the guest
  (the guest sees the sender's connection and answers it); a **UDP** mapping becomes a NAT association
  (§4.7), so the datagram reaches the guest from the real sender's address and port, and the guest's
  answer leaves through the mapped host port. Both are per-machine: a mapping names one machine, and
  two machines cannot be given the same host port.
- A mapping is **our** listener: nothing about it reaches QEMU's argv, because there is no QEMU network
  stack in the path at all (§4.6).

An operator writes a mapping in either spelling. The object above is what `vms.yml` and the status
carry; the **list spelling** is what a person types, one mapping per line in the dialog's **Ports**
field and one per element in the API's `ports` array:

```yaml
ports: ["2222:22", "0.0.0.0:8080:80", "5353:53/udp"]   # [addr:]port:guestport[/proto]
```

- **The last colon is the guest's port** and everything before it is the host side, so an address with
  colons of its own still reads as it was written (`[::1]:2222:22`); the transport is `/tcp` unless it
  says `/udp`, and the host half is validated by the same parser the object spelling uses, so both
  refuse the same mistakes with the same sentence. A list that cannot serve anything — no guest port, a
  port that is not a port, a transport that is not `tcp`/`udp` — is refused when it is *set*, not when
  the machine starts.
- **A mapping is a fact of how the machine starts**, like its memory: it may be given when the machine
  is created and replaced (whole, not merged) on a **stopped** one, and a change asked of a running
  machine is refused by name (§9). The mapping is bound when the machine starts and released when it
  stops; an empty list means the guest is not reachable at all.

### 4.4 DHCP is ours, and why

The request asks for a built-in DHCP, and it earns its place: it is the allocator that guarantees no two
VMs collide (§4.2), it hands out the relay's address as the gateway, it advertises the built-in time
server (§4.12), and it can push a **workspace-scoped DNS** (the host's resolver, proxied — or a name for
the other VMs: `vm-<name>` resolves to the peer's lease, which is what makes two machines in one
workspace usable together). The DHCP lease also carries the machine's own name as its hostname
(option 12), so a guest's prompt and its `hostname` already say which machine it is.

### 4.5 The conduit: how the socket is made and handed over

The harness creates it, so QEMU needs no permission for anything:

```rust
// one socketpair per machine; the harness keeps `relay`, QEMU gets `guest`. The pair's kind follows
// the backend: SOCK_DGRAM for `dgram`, SOCK_STREAM for `stream` and the legacy `socket`.
let (relay, guest) = UnixDatagram::pair()?;   // or UnixStream::pair()
clear_cloexec(&guest)?;                        // inherited across exec, deliberately
// the machine's argv names the fd number, not a path:
//   -netdev dgram,id=net0,local.type=fd,local.str=<n>      (or `stream`, …)
//   -netdev socket,id=net0,fd=<n>                        (the legacy backend)
```

- **No path is used for the conduit.** The alternative — QEMU `bind()`ing a unix socket path — would
  need the sandbox to make that directory writable, and the point of the conduit is that QEMU writes
  nothing to have a network.
- **The wrapper gains one flag, `--pass-fd <n>`**: it verifies the fd is open before `exec`ing QEMU, so a
  wrong hand-off is a refused start with a sentence instead of a QEMU error three seconds later. Passing
  the fd is what `exec` already does; the flag is the declaration that makes a mistake loud.
- **`stream` or `socket` instead of `dgram`**: the same fd-based hand-off over a **stream** socketpair,
  with the 4-byte length framing of §4.0 in front of every frame (`crate::conduit` owns the framing, and
  one lock, because the relay writes from several flow threads). Chosen automatically when `dgram` is
  not in `-netdev help`.
- **The machine's QEMU does not unshare the network namespace**, and does not need to: it has no
  interface and no route, and the only sockets it can reach are the ones it inherits (the conduit) and
  the unix sockets in its own `/tmp` (console, QMP, §3.4).
- **Detection and refusal**: a binary with none of the three backends cannot carry a machine at all, so
  the start refuses with the sentence naming what is missing (*"this QEMU (qemu-system-x86_64) has no
  `dgram`, `stream` or `socket` netdev backend: it cannot take the socket conduit the machines' network
  is built on"*). It is a refusal, never a quieter network than the status claims.

### 4.6 There is no fallback

An earlier version offered QEMU's own user-mode network (`-netdev user`) when a host could not have a
conduit. It is **gone**, deliberately: a machine whose traffic the harness does not route is a machine
whose address, NAT table, leases, DNS names, port mappings and isolation nobody can report — the status
would have to describe a network the API cannot see, and "my machines cannot see each other" would be a
mystery with a one-line excuse. So there is exactly one network: the socket conduit. A QEMU that cannot
take it is refused, by name, at start (§4.5), and the fix is a QEMU whose `-netdev help` lists `dgram`
or `stream` — never a quieter mode that half works.

### 4.7 The built-in NAT table

The harness process is the **router** between two worlds: the machines' subnet, which exists on no
interface, and the host's sockets. Every association that crosses is an entry in one table
(`harness_vm_network::nat`), whichever direction it started:

| who started it | the entry | what it carries |
|---|---|---|
| a guest (`connect()`, `sendto`) | `outbound`, with the host socket we opened for it | the replies back to the guest, from the address it asked for — ordinary source NAT |
| the operator's port mapping, TCP or UDP | `inbound`, with the **listening socket** and the host port it bound | the guest's answer leaves through **the same host port** the sender wrote to — a datagram to a UDP mapping and a connection to a TCP one both need this, or the sender sees a reply from a port it never used |
| one machine to another | *no entry* | the frame is forwarded to the peer's conduit: guest↔guest never leaves the harness |

So the answer to "do we need a NAT table?" is yes, and this is it — not because the harness hides
addresses (it hands each machine its own lease and lets guests reach each other directly), but because
**an association is state a reply depends on**:

- an entry is keyed by `(transport, guest port, remote address:port)`, holds the socket that carries it,
  and counts its packets and bytes;
- an entry is bounded: the table refuses new associations past the machine's flow ceiling, with a
  counter rather than unbounded growth;
- an entry **expires**: UDP after two idle minutes, TCP after ten (or as soon as its flow ends), so a DNS
  lookup's socket or a half-open connection does not live forever;
- an entry's life is its **flow's** life, and that is a promise the code has to keep: the flow tables
  (`outbound`/`inbound`) have no expiry of their own, so a flow whose host closed normally must take its
  entry out when its thread ends. The **outbound** spawn did not, and the *inbound* one did: every
  finished connection left `state.outbound` one entry bigger, so after `max_flows` (256) of them the
  machine's ceiling was reached and `open_outbound` answered **every** new connection with a RST — from
  inside the guest, `connection refused` for every host, while the host reached the same address fine.
  An installer fetching packages is thousands of connections, and 256 of them are one install; the
  operator's report was "it worked nicely for a few hundred megabytes, then every host was refused".
  The entry and its NAT association are now owned by a guard (`FlowCleanup`) that releases them however
  the flow's thread ends — the host's FIN, a reset, a failed connect, a panic, or the ten-minute idle
  bound a peer that vanished without a FIN gets (`FLOW_IDLE`, the same ten minutes the table uses).
  `a_finished_flow_gives_its_place_back` opens 40 sequential connections against a ceiling of 32 and
  refuses to let any of them be reset; against the leaking code it fails on **connection 32**;
- the table is what the status reports (`nat: { total, tcp, udp, outbound, inbound, packets, bytes,
  expired, refused }`), which makes "what is this machine talking to?" a question with an answer.

### 4.8 What the relay never does

- It never opens a **listening** socket on the host except for an operator's port mapping (§4.3).
- It never puts the guest's subnet on an interface, a route table or a bridge — there is nothing to put
  it on.
- It never lets a guest name a host *path*: the only host resources it opens are TCP/UDP sockets to
  addresses the guest asked for (and to the resolver it was handed).
- It never forwards frames between a guest and anything but another guest's conduit or a host socket it
  opened — no promiscuous mode, no multicast, no broadcast beyond its own conduit. A guest's own
  multicast (mDNS and the like) is dropped and counted, never carried to the host (IPv6) or broadcast
  to a peer (IPv4).
- It drops, with a counter, what it does not implement: non-IP ethertypes, a transport it does not
  speak, an IPv6 frame it refuses (`dropped_ipv6`: malformed or truncated, a fragment or jumbogram —
  there is no reassembly — an NDP message it must not answer, or a ULA no machine holds). A
  dropped-frame counter per machine is what keeps "the network is up but the guest is silent"
  diagnosable.

### 4.8.1 The flow loop: both directions, every pass

One thread per TCP flow carries the host socket on one side and the conduit on the other, and **neither
direction may wait on the other**. It used to: the loop read the host socket with a 200 ms timeout and
then waited up to 20 ms on the guest's channel, taking **one** queued payload per pass. Measured on this
host, a guest downloading a 63 MB file moved 1.72 MB in 25 s (**69 kB/s**) — the same file went at
40 MB/s on the host — and an upload was worse still, one segment per 200 ms, which is the *"it feels like
a 58 kbps modem"* the operator reported (their link is 600 Mbps). Both directions are drained every pass
now, the host read waits a millisecond rather than two hundred, and the wait is only taken when *neither*
side moved, with a backoff so an idle flow is not a busy loop. The same 250 MB file then arrived in
**8 s (≈252 Mbps**, against 324 Mbps from the host directly**)** and 400 MB uploaded in under 20 s
(**>168 Mbps**). Two tests pin it — 8 MB inside five seconds, which the serialized loop could not do in a
minute: `a_bulk_download_is_not_throttled_by_the_flow_loop` and
`a_bulk_upload_is_not_throttled_by_the_flow_loop`.

Speed also turned the relay's missing **flow control** from latent into a real bug, so the host→guest
direction now honours it: `FlowSeq` keeps the guest's acknowledgement and its advertised window, and a
sender reads no more than `their_window - in_flight` bytes per pass. The guest discards what does not fit
and **nothing on this side retransmits**, so overrunning the window is not a slow transfer but a stopped
one. Window scaling is not negotiated — the window is what a stack without it advertises, which the
measurements above show this host's links do not need yet.

### 4.9 Why this is testable here

A `socketpair` **is** the interface QEMU uses with `local.type=fd`, so the whole module — the frame
codec, DHCP, ARP, the TCP/UDP relay, the port mappings, the isolation rules — is exercised in this
container by a **scripted guest** that writes the same frames QEMU's `dgram` backend writes. No QEMU, no
`/dev/net/tun`, no root. What that cannot prove is the guest's own stack (a real installer's DHCP
client, a real kernel's TCP): that half needs a host with QEMU, and it is the §10 live checklist.

### 4.10 IPv6: the same conduit, a second stack (stage V5)

IPv6 is not a switch on the v4 design: **NDP replaces ARP** and RA/DHCPv6 replace DHCPv4, so it is a
second protocol stack over the same conduit. What it is built on and what it owes:

- **Addressing.** The machines get a **unique-local prefix that exists on no interface**
  (`--vm-subnet6`, `fd10:177::/64` by default), plus the link-local address every guest forms for itself
  (`fe80::` + the modified EUI-64 of its MAC, §4.2's derived MAC). The gateway answers on **two**
  addresses: its link-local (the EUI-64 of the harness's end, `fe80::5054:ff:fe00:1`), which is what the
  Router Advertisement is sourced from, and its ULA (`fd10:177::1`, the first host of the prefix, which
  the DHCPv6 range deliberately starts after), which a guest can also use for the gateway, for echo and
  for the resolver address DHCPv6 hands out. A machine's v6 lease (DHCPv6) is reported beside its v4
  one, in the machine's status and in the network detail.
- **Neighbour Discovery** (`harness_vm_network::ndp`, RFC 4861). The relay is the router, so it:
  - answers every **Router Solicitation** with a **Router Advertisement**, carrying the **Source
    Link-Layer Address**, the **MTU (1500** — the conduit's frame size, which is what keeps a guest's
    packet inside it) and the **Prefix Information** option with the ULA prefix **on-link but not
    autonomous** (addresses come from DHCPv6; a SLAAC address would be one the relay has no lease for),
    and the **M and O flags** set so a guest asks DHCPv6 for its address and its resolver. It does not
    run a periodic advertiser: every Linux guest solicits on link-up, which is the one moment the
    advertisement matters, and answering that is what the whole path is tested against;
  - answers **Neighbor Solicitation** for its own addresses with a unicast **Neighbor Advertisement**
    (with the Target Link-Layer Address option), and **proxy-advertises a reachable peer's address** —
    the v6 form of the proxy ARP that keeps guest↔guest a real L2 path (§4.2);
  - **leaves Duplicate Address Detection alone**: a guest probing its own tentative address from `::`
    must not be answered, or it would consider the address taken. The allocator already guarantees
    uniqueness, so silence is both correct and safe;
  - accepts the multicast MACs a guest sends to (`33:33:…`), and **never forwards multicast or
    broadcast** to a peer or to the host.
- **DHCPv6** (`harness_vm_network::dhcp6`, RFC 8415): SOLICIT→ADVERTISE, REQUEST→REPLY,
  RENEW/REBIND→REPLY, RELEASE, INFORMATION-REQUEST, with `IA_NA`/`IAADDR`, the DUID pair, the **DNS
  Recursive Name Server** option and the domain search list. UDP 546/547, replies unicast to the
  address the request came from.
- **The relay** carries v6 the way it carries v4: a guest's TCP/UDP flow to a global address becomes a
  host socket (`connect`/`bind` on the matching family), and the same **built-in NAT table** (§4.7)
  records it — its keys are `SocketAddr`, so they were family-agnostic from the start. **ICMPv6 echo**
  to an external host goes out on an unprivileged `IPPROTO_ICMPV6` socket where the host allows one
  (the same `net.ipv4.ping_group_range` gate as v4, and the same counter when it does not);
  **IPv6 fragments are refused** with a counter (no reassembly), and a packet larger than the conduit's
  1500-byte MTU is answered with **ICMPv6 Packet Too Big** (quoting the offending packet) so the guest's
  own PMTUD shrinks the next one.
- **DNS**: `vm-<name>` answers **AAAA** beside A, and everything else is proxied to the host's resolver
  as before.
- **Port mappings** work for v6 too: a mapping whose host address is IPv6 listens there and is carried
  into the guest's **v6** address (a v4 listener targets the guest's v4 address), so the operator
  chooses the family by writing the address they want to listen on.
- **What it does not do**: **NAT64/DNS64**. A guest has both families (dual-stack), which is what
  avoids address synthesis entirely; a v6-only guest on a v4-only host is a separate project, and this
  spec does not pretend to it.

The costs and the traps are the ones a hand-rolled v6 stack always has: ICMPv6's checksum **covers the
pseudo-header** (a wrong one makes a guest's kernel drop an NA or an RA **silently**), RA timing matters
(a guest that boots before the first RA sees "no router"), a guest with forwarding enabled needs
`accept_ra=2` to keep listening for RAs, and no guest packet may be allowed to reach a link-local or
multicast destination on the host side.

---

### 4.11 A command on the machines' network (the shell as a peer)

The operator's request: *"I want the bash to have access to all the VMs in the workspace, so commands
like ping, ssh and others can work."* No proxy can carry ICMP, so a command that pings has to be **on
the wire**: it gets a network namespace, a tap inside it, and the relay at the other end of that tap —
as an ordinary peer of the machines, not as a special case beside them.

- **Two steps, because the address comes first.** The harness **reserves** an address from the same
  allocator a machine uses (`NetworkHub::reserve_local_peer`), hands it to the sandbox wrapper, and the
  wrapper creates the tap **inside the command's own network namespace**, configures it (MAC, address,
  default route, all with `ioctls` in its own process — no `ip`, no capability it does not have), and
  sends the descriptor **back** to the harness over `SCM_RIGHTS`. `attach_local_peer` then gives it the
  same treatment a machine gets: an entry in the address book, a `Relay`, a reader thread. The lease is
  keyed `cmd-<name>-<pid>-<n>` and the command answers to the **name the tool reserved** — `cmd-<8 hex>`,
  unique per command, so two shells of one workspace are tellable apart by name (a machine keeps
  `vm-<name>`) — and `detach_local_peer` gives the address back when the command ends, including when it
  is killed or the call is aborted.
- **Nothing on the host gains an interface.** The tap lives in a namespace that dies with the command,
  so the host's routing table is untouched, and no privilege is needed: `harness-sandbox-exec` already
  creates a user and network namespace for `--isolate`, and `/dev/net/tun` is world-writable on a normal
  host. A host that **cannot make a tap** — no unprivileged user namespaces, or the node is missing
  (with `CONFIG_TUN=y` the driver is built into the kernel, so no module load ever asks udev to create
  `/dev/net/tun`, and a host can simply not have it) — **cannot run an element at all**: since the
  workspace network is the only mode, the deployment *refuses to start*, the probe running once beside
  the TLS check so the log says what the host lacks and names `scripts/sandbox-network.sh`. Running an
  element on the host's network instead is not offered: it would put a piece of the workspace outside
  it — able to reach the operator's machine and unable to reach its own peers. The wrapper's own
  sentence is still what a caller sees when a tap fails *after* a reservation (a namespace that cannot
  be created, a node that disappeared between the boot probe and the spawn).
- **It is a peer of its workspace, and of nothing else.** The isolation rules apply to a command exactly
  as they apply to a machine (`per-workspace` by default): it reaches the machines of its own workspace,
  they reach it, and another workspace is as far away as it is from any machine. The DNS it is given is
  scoped the same way (§4.2), and the host's own network is refused to it as it is to a guest — it gets
  the internet through the relay's NAT, which is the whole point of joining.
- **One mode: the workspace's network, always.** There is no flag, no environment variable and no
  `config.yml` key that changes it — a command, a background job and the persistent shell each join
  their workspace's network, and a host that cannot provide one refuses to start
  (`vmnet::check_workspace_network`). So **every** element runs on the machines' network: the internet
  through the relay, its workspace's peers, and no route to this host or its LAN. The workspace's `vm`
  switch decides whether the agent may *run* machines, **not** whether a shell gets a network — a
  workspace with no machines still gets one. The session's X server is the one process that asks for a
  bare namespace (`--unshare-net`, loopback only): it is a display, not a peer.
- **The internet is part of the sandbox**, because a workspace that cannot fetch its dependencies is not
  a workspace. DNS is the relay's own resolver, bound over `/etc/resolv.conf` in the command's namespace
  (so `vm-<name>` and the internet both resolve); TCP and UDP are the relay's NAT. Measured through the
  tap: a **15.7 MB** HTTPS download from a real registry in 893 ms (≈140 Mbps), and a real `npm install`
  completing inside the sandbox.
- **Package caches are the workspace's own.** A command may write in the workspace and almost nowhere
  else, and every package manager defaults to `$HOME`: `npm install` in a sandboxed command died with
  `EACCES` on `/home/<operator>/.npm` — reported by npm as `sudo chown -R 0:0 ~/.npm`, advice nobody can
  take inside a user namespace. The managed environment points `npm_config_cache`, `CARGO_HOME`,
  `PIP_CACHE_DIR`, `YARN_CACHE_FOLDER`, `XDG_CACHE_HOME`/`XDG_DATA_HOME`, `GOCACHE` and `GOMODCACHE` at
  `<workspace>/.cache` — writable, visible, deleted with the workspace, counted in its usage — and
  leaves `HOME` alone so `git` still reads the operator's config.
- **Who joins: everything.** A one-shot `bash`, **every background job** and the **persistent shell**
  (`bash_session`). The job path and the PTY each used not to: their spawn paths had no tap, so they
  kept the host's network and a service either started was reachable from no other call in its
  workspace at all — while a foreground call sat on `10.177.0.0/16`, the two could not see each other.
  Both now carry the same report socket (the caller clears `CLOEXEC`, which is what descriptor
  inheritance means on Unix, and the registry spawns the very same wrapped argv), the peer is held
  until the **job** settles (or, for the shell, until the shell dies or is reset) rather than until the
  call returns, and the answer names the address and the name so another call, container or machine can
  dial it. The persistent shell is told once per shell, not once per command. A reservation that fails,
  or a runtime with no network wired at all, **refuses** the command — there is no host-network path
  left to fall back to.

Proven live (`harness-bash-tools/tests/vm_network.rs` and runtime tests in the crate): a real namespace
and tap, a real descriptor hand-off, `ping` answering from the relay, a machine's conduit receiving the
command's echo **with the command's own source address**, a TCP connection to a public address through
the relay's NAT, `getent hosts example.com` through the bound resolver, a **15.7 MB HTTPS download**, a
real **`npm install`** with its cache in the workspace, the internet from a background job and from the
persistent shell, and a refusal — not a run — when the reservation cannot be made.

### 4.12 The clock: a built-in NTP server

A machine's clock is otherwise whatever its virtual RTC said at boot: QEMU seeds it from the host once,
and the guest drifts from there (and a machine that boots from a snapshot resumes with a stale one). The
relay already answers the resolver **itself** (§4.4), so the time is the same kind of service:
`relay::handle_ntp`, on the gateway's own address and port 123, from the host's `SystemTime`, with no
host socket and no flow — one frame back, like the DNS answer.

Two facts make it work with **no configuration in the guest at all**:

- **Both DHCP servers advertise it.** Option 42 (RFC 2132, the NTP servers) in the DHCPv4 answer and
  option 56 (RFC 5908, the NTP server, as suboption 1) in the DHCPv6 one, each naming the gateway.
  systemd-networkd hands that lease to systemd-timesyncd, chrony's `sourcedir /run/chrony-dhcp` reads
  it, and a guest configured by hand can simply say `server 10.177.0.1`.
- **The protocol is NTPv4** (RFC 5905 §7.3), which is also SNTP: the 48-byte header, a mode-3 request
  answered with mode 4, `LI=0`, stratum 2, the client's own transmit timestamp handed back as
  `originate`, and `LOCL` as the reference id — *an uncalibrated local clock*, which is exactly what the
  host's clock is to the harness. No extension fields, no MAC, and **none of the control or private
  modes** (6/7), which is where NTP's amplification reputation comes from: a request and its answer are
  both 48 bytes, and every peer is a machine the harness started. `ntpsec`, `chrony`, `ntpd`,
  systemd-timesyncd and busybox `ntpd` all speak to it.

What it promises, and what it cannot: it is a **secondary** reference, so a guest is as right as the
host is — the harness has no atomic clock and no upstream of its own, and saying otherwise would be a
lie in the packet. Receive and transmit are the same instant, taken in the relay's own thread, so a
client's error is the path's asymmetry (measured at ~1 ms through a real guest) rather than a lab time
chain's microseconds; for a virtual machine's clock that is the problem solved. It is **unicast only**:
a datagram to the gateway's 123 is answered, and anything else — too short, a reply rather than a
request, a control mode — is a drop with a counter, so a stray broadcast or a scanner costs nothing.

Live (`temp/vm-ntp-live.sh`, a real Alpine virt guest on the harness's own network): the guest's own
DHCP client reports `DHCP-NTP=10.177.0.1`, `ip -4 addr show eth0` shows the lease `10.177.0.16/16`, the
clock is deliberately set to 2020, and busybox `ntpd -q -p 10.177.0.1` answers
`offset:+212277597.47 delay:0.001279 status:0x24 strat:2 refid:0x4c434f4c rootdelay:0.000000 reach:0x01`
and sets the clock back to now.

## 5. The console — a virtual tty, for the agent and the operator

Every VM runs with its serial line on a unix socket in its runtime directory
(`-serial unix:…/console.sock,server=on,wait=off`). That socket is the VM's tty:

- **The agent** reads and writes it through tool calls (§7). The console is parsed into a **terminal
  window** as well as kept as a stream (`specs/vm-console-specs.md`, landed): `vm_console_read` answers
  `mode: auto` by default, which is the **window** of a full-screen program and the **last 50 rendered
  lines** of anything else — bounded by construction, so a 30 kB `dmesg` is a tail and not 7 400 tokens
  — and `mode: raw` is the byte stream with a cursor, like `job_output`, for callers that want it.
  `until`/`wait_ms` wait for the answer instead of polling, `vm_console_send` writes a line and reads
  the answer in **one** call, and `enter: cr` is what makes a typed command run (`newline: true` used
  to append LF, which a tty echoes and never submits). `keys` sends named keys (`ctrl+c`, `up`, `f12`)
  as the bytes a terminal sends. This is the "all VMs run on a virtual tty that is accessible to the
  agent via tool calls" the request asks for, and it is deliberately *not* a shell protocol: we do not
  know whether the guest runs `getty`, a kernel console or an installer, and we do not pretend to.
- **The operator** gets a terminal, and it is *one surface*: the pane is `xterm.js` (`@xterm/xterm` +
  `@xterm/addon-fit`, lazily imported exactly like noVNC in `DesktopModal.jsx`, `VmConsole.jsx`), bound
  to `GET /ws/vm?session_id=…&vm=…`, which relays the same socket. The guest's output and the
  operator's keystrokes are the same element — there is no line box under the output and no *Send*
  button, because that is what a terminal is not. Keys leave as the guest's own bytes: `Ctrl+C` is
  `0x03` and interrupts, Enter is `\r`, arrows are `ESC [ A`, and a program's colours are its own.
  Typing is the guest's from the moment the operator flips the same **view-only → Controls on** toggle
  the desktop viewer has (the terminal is built with its input disabled, so a stray keystroke cannot
  disturb a guest the agent is working in); until then the pane's state strip says so, because a
  terminal that answers nothing looks broken rather than view-only.
- **On the wire**: text frames are the guest's bytes, in both directions, and nothing else. The one
  exception is the relay's **own** position, which rides back on a **binary** frame — the cursor, eight
  bytes little-endian — so a viewer that has to fall back to `GET /api/vms/{id}/console` asks for what
  comes next instead of the whole scrollback twice. A client that ignores binary frames (the old
  `<pre>` pane did) simply never learns the number and replays. The relay also sends the **session**
  notice as a text frame — `ESC c` (xterm's full reset, scrollback included) plus *"[console cleared:
  this machine started a new session]"* when the machine's console generation changes — so an open pane
  is cleared rather than shown two boots in a row (`specs/vm-console-specs.md` §5.4).
- **Coming back to a terminal**: the relay keeps a bounded scrollback per machine (the last 256 KiB,
  `ConsoleHub`) and a viewer that connects starts at the **beginning** of it, not at "now". The pane
  uses that in full: its first read is `cursor: 0`, whether over the websocket or over
  `GET /api/vms/{id}/console?cursor=0`, so closing the dialog, reloading the page, or switching to the
  Screen tab and back shows what the guest printed in the meantime. The terminal keeps its own buffer
  as well (xterm's scrollback, 5 000 lines) and follows the cursor it was answered with, so nothing is
  drawn twice and nothing is dropped while it stays open.
- **Multiple readers are fine**: the agent's cursor and each viewer's are independent. The agent's tool
  keeps the session's stored cursor (it reads "since my last read"); the operator's terminal positions
  itself with an explicit `cursor`, which is what makes a *fresh* pane mean "show me everything you
  still hold" rather than "show me nothing, my session has read this before".
- **The console is a tty, not a console *file***: if a guest never writes to its serial line (no
  `console=ttyS0`), the console is legitimately empty, and the UI says so instead of looking broken
  ("this guest is not writing to its serial console — enable `console=ttyS0`").
- **A console session is one boot**: `start` clears the console, so does `stop`, so does a machine that
  exits, and so does a **guest `reboot`** — QEMU resets the guest and keeps running, so the harness
  watches the `RESET` event on a **second** QMP monitor (`-qmp …/qmp-events.sock`, one watcher thread
  per machine) to see it. Every clear bumps a **generation**; a reader whose cursor is from an older one
  is answered from the new session's beginning with `reset: true` rather than being clamped silently
  into a stream whose start it never saw, and the operator's pane is cleared and told (`§5.4` of that
  spec). A guest's own `poweroff`, likewise seen on that monitor, is a **stopped** machine and not the
  exit-0 failure it used to read as.

The agent's half — the window, the wait and the lifecycle — is `specs/vm-console-specs.md`, now
**implemented**: the measurements that motivated it (a boot log at ~11 700 tokens, `dmesg` at ~7 400, a
`ls -R` that saturates the ring), what the grid keeps, the read modes and the clear on a reboot are all
in that document, and §12 there lists the places the implementation chose differently. What is **not**
implemented is recorded as open there too: the previous-session slot (`§5.5(2)`) and telling the guest
its own winsize (`§7.1`).

---

## 6. The front end

### 6.1 The Tool box tab

`Notebook.jsx`'s **Tool box** tab currently holds one button (the desktop's) beside the viewer. It
gains three, in the same visual language (a button, a sentence under it, disabled with the backend's
reason when the workspace has the feature off):

```
Tool box
┌───────────────────────────────────────────────────────────────────────┐
│ [ Start the desktop ]   :0 is not running for this session …          │
│ [ Running VMs (2)   ]   2 of 3 machines are up: debian (running), …   │
│ [ Images (5)        ]   5 images in the harness library, 1 in use     │
│ [ Recipes           ]   Write one here: a machine is created from …   │
└───────────────────────────────────────────────────────────────────────┘
```

- **Running VMs** opens the machine manager (§6.2). Its front is the two things it does — *Run an
  existing machine* or *Create a new machine* — with *Recipes…* beside them.
- **Images** opens the library, **in three sections by kind** — *Base disks*, *Installers*, *Firmware*
  — because they are used at different moments: a base disk is a machine you clone, an installer is a
  machine you install, a firmware is what a machine boots into. Each row shows its specs and
  `in_use_by`; the actions are **Upload** (chunked, with progress and resume), **Add from a path on
  the host**, **Edit specs** (never the kind), and **Remove** — the last with a confirmation that
  names what will break (the VMs using it, and how many bytes are freed). A firmware row shows its
  `code`/`vars` pair; an installer row shows the arch it installs for. **The architecture is a picker,
  not a text field**: both ways in (the upload and *add from a path*) offer `GET /api/vm-architectures`,
  and the **board** beside it is chosen the same way — `GET /api/vm-machine-types` for the architecture
  the form is on, offered as a select in the recipe editor and the image editor alike (`VmMachineField`),
  with the platform's own default as the empty option and a definition's own board kept selectable when
  this host's QEMU does not list it. A board belongs to an architecture, so moving that picker clears it
  — the architectures this host's QEMU can run (§6.4) — with the ones it cannot shown *as missing* and the
  binary that would provide them named, so a spec cannot be given an architecture nobody can run. The
  list is the same one the recipe form uses, and the API keeps accepting any *known* architecture (an
  operator storing media for a platform they will install later is not something the dialog has to
  allow).
- **Recipes** opens the recipe book (§6.4), the dialog where the templates a machine is defined from
  are written, edited and removed.
- All of them are **disabled with a reason** when the workspace's switch is off or QEMU is not
  available — the state the desktop button already models, so the operator learns the cause from the
  control itself.

### 6.2 The VM modal

One modal, three regions (the desktop viewer's layout, borrowed): a header with the VM's name, state
and the state chip (*running*, *stopped*, *failed*), the **console** filling the body, and a footer
with the state-changing actions
(Start/Stop, Reset, Snapshots, **Disks**) so the operator never has to leave the terminal to reboot a
machine. Maximize behaves exactly as the desktop viewer's does.

- **The front of the dialog is the two things it does**: *Run an existing machine* (the list and the
  console) or *Create a new machine* (the form), with *Recipes…* opening the recipe book (§6.4). The
  mode is a switch, not a hidden state: the empty list says *Create one* and switches there.
- **Creating a machine means choosing a recipe.** The create pane is a name, a **required** recipe,
  and the disk/memory/CPUs the recipe names — prefilled when the recipe is picked and still editable,
  because an override is a deliberate act and the recipe is the default. The pane shows what the
  recipe carries (architecture, machine, media) and a `missing_media` note when the media it
  names is not in the library yet; with no recipes at all it says so and offers *Write a recipe*
  rather than a form that cannot be submitted. A recipe is the only door from the UI: the API keeps
  the image/installer door for the agent's `vm_create` (§3.3, §7).
- **The console is interactive once Controls on is flipped**, exactly like the desktop viewer: before
  that it is view-only (the agent may be mid-command), after it the operator types into the guest's
  serial line. The toggle's state is per viewer, not per VM.
- **The tabs are the guest's answer, not a choice** (§3.6). *Screen* is offered only while
  `GET /api/vms/{id}/screen` says `available` — the guest is drawing to its display — and *Console* only
  while that answer's `console.available` says the guest is writing to `ttyS0`; a machine that has
  reached neither shows the sentence instead of two panes that would both be blank. The dialog opens on
  the screen when there is one and on the console otherwise, and asks again every 4 s because a
  bootloader or a desktop starts drawing minutes after the machine does (switching panes closes the
  screen's connection and switching back opens a fresh one). *Screen* is noVNC on `/ws/vm-vnc`, and the
  same **Controls on** toggle governs it: off, the viewer watches and the relay drops its input; on, the
  pointer and keyboard reach the guest. Taking control also **hands noVNC the keyboard** — by focusing
  *its canvas*, which is where its key listeners live and which noVNC makes focusable itself; noVNC has
  no `focus()` of its own, so the button must do it or the operator has to click the screen before
  typing — and it is **re-asserted on every new connection**: the relay starts each websocket view-only, so a pane opened while the controls are
  already on must say so on connect or its input is dropped (`§3.6`). *Screenshot* opens
  `GET /api/vms/{id}/screenshot` for the selected machine — one click away, and offered only while the
  screen is in use, so it never captures a blank rectangle. **The pane, not the canvas, sets the size**:
  noVNC is told to fit its viewport, so the guest's framebuffer scales down *and* up to the room the pane
  has, and the pane's height **follows the window** (`max(22rem, min(58vh, 46rem))`, with *Maximize*
  handing it the whole window) — expanding the browser enlarges the picture instead of leaving a small
  screen floating in a large black box. The guest's *own* mode is untouched by that: a guest that asks
  for 800x600 keeps it, and the EDID's preferred 1280x800 is only what a driver that gets to choose will
  pick (QEMU's `VGA` ignores RFB `SetDesktopSize`, measured on 6.2, so the pane cannot command a
  resolution — it scales the picture the guest produces).
- **And it offers a TPM where one would work** (§3.7): one checkbox, *TPM 2.0*, off by default, enabled
  only when the host has `swtpm` **and** the chosen recipe's guest is an x86 one — otherwise it is inert
  with the manager's own sentence ("no `swtpm` on this host: …") under it, because a field that can only
  fail is worse than no field. It is never a recipe's, deliberately: a TPM is a property of the machine
  being made, not of the platform the recipe describes.
- **There is no screen to choose, in the dialog or in a recipe**: every machine gets a VNC screen
  (§3.6), a recipe that still carries a `display` is saved as the screen a machine made from it gets,
  and the footer has no *Screen* toggle to be the way back to a guest nobody can look at. The old field
  survives only as an accepted synonym: `PATCH /api/vms/{id} { display }` still parses it, still refuses
  a typo by name, and stores a screen.
- **The TPM footer** (*TPM: 2.0* / *TPM: none*, beside *Disks*) is the same kind of fact as the screen
  once was — a device on the machine's bus, part of the argv — so it changes only while the machine is
  not running, and it is inert with a reason when the guest's bus could not carry one.
- **The Disks footer** lists the target disk (virtual and actual size, backing image if any) and the
  attachments (installer, firmware), with *Create disk*/*Replace disk* on a stopped VM — the same
  `POST /api/vms/{id}/disks` the agent's `vm_disk_create` calls (§1.3).
- **Nothing has to be marked installed** (§1.4): there is no phase badge and no *Mark installed*
  button, because what boots is decided by the boot order — the disk first, the medium as the fallback.
  A machine that keeps showing its installer is a machine whose disk does not boot, and the console (and
  the failure note) say so.
- **Reset is a power cycle** (*Start*, *Stop*, *Reset* are the three state operations): it stops the
- **The machine's own attributes are editable while it is stopped** (`§3.5`): the footer's *Edit* panel
  holds **memory**, **CPUs** and the **shared folder** (`§3.8`), prefilled with what the machine has, and
  saves them in one `PATCH`. All three are *argv facts* — part of how QEMU is launched — so a running
  machine shows the reason instead of the fields ("Stop the machine before changing its memory, CPUs or
  shared folder"), and the API refuses the same edit with one sentence. A machine never has to be deleted
  and recreated to get more memory, and a shared folder is added or taken away the same way (an empty
  field is "no share").
  machine and starts it again, and the confirmation says exactly that — *"the machine stops and starts
  again; its disk, and anything installed on it, is untouched"*. A machine that should install again
  gets its disk replaced from *Disks*, or is deleted and created again.

### 6.3 Removing an image

`DELETE /api/vm-images/{id}` refuses while a VM uses it (the confirmation offers to delete those VMs
instead, naming them — never silently). The dialog is a two-step: what is used by what, then the
bytes. An installer still referenced by a running VM is a special case worth its own
sentence — *"debian still names this ISO; deleting it makes the next start refuse"* —
and firmware is *never* deleted while any definition names it, including a stopped one, because the
failure would only appear at the next boot.

### 6.4 The recipe book

The recipes are the operator's, and §6.1's *Recipes* button (or *Recipes…* in the manager) opens
their own dialog — separate from the manager, because running a machine and deciding what a machine
*is* are different jobs, and because a recipe outlives every machine made from it.

```
VM recipes                                      2 recipes     [ New recipe ]
┌───────────────────────────────────────────────────────────────────────────────┐
│ Debian 13 netinst  x86_64  q35  installer: debian…  2048 MB · 2 CPUs · 20 GB  │
│                    a serial netinst        debian… is not in the library yet  │
│                                                                    [Edit] [×] │
│ RISC-V 64 (virt)   riscv64  virt  installer: riscv64-virt-iso  2048 MB · …    │
└───────────────────────────────────────────────────────────────────────────────┘
[ Name          ] [ Architecture v ]   Runnable here: x86_64, aarch64
[ Machine type  ] [ Memory (MB)   ] [ CPUs ] [ Disk (GB) ]
[ Screen v ] [ Media v ] [ Installer v ]                    [ Create recipe ]
```

- **The architecture is a list of what this host's QEMU can run.** It comes from
  `GET /api/vm-architectures`, which is `platform::choices` over the `qemu-system-*` binaries the
  discovery found (§3.1): the ones that exist are offered, the ones that do not are shown **disabled
  with the binary's name** (`riscv64 — not installed (qemu-system-riscv64)`), and the note under the
  field names the runnable set. An architecture outside the known list cannot be typed in at all.
  A recipe that already names a platform this host cannot run keeps its value (the shipped RISC-V
  recipe is the case): editing it must not silently rewrite it to something the host happens to have,
  and starting such a machine is refused by §3.1's sentence, not by the editor.
- **The media is the installation disk**: one of the library's *installers*, one of its *base* disks,
  or *a blank disk*. An id the library does not have yet stays selectable, marked *not in the
  library yet*, because a recipe is knowledge and may be written before its ISO is uploaded (§7.1) —
  the machine refuses it at creation time, with the library's own sentence.
- **Resources and screen** are the recipe's defaults: memory, CPUs, the target disk's size, and
  `serial`/`vnc` (§3.6) so a graphical installer's recipe carries that. The create pane prefills from
  them and may override them for one machine.
- **Editing keeps what the form does not show.** The form's fields are the ones an operator chooses;
  a recipe's `install` steps, `cpu` and `firmware` are not among them, so the dialog loads the whole
  recipe and merges the form into it rather than replacing it — clearing the media drops the install
  steps with it, because steps with nothing to run them are the contradiction §7.1 refuses.
- **Removing is one confirmation**, not the image dialog's two: a machine keeps its own definition
  (§3.3), so nothing breaks — only the template goes. A **shipped** recipe can be removed just as
  well, and it stays removed: the shipped set is seeded **once** (when the directory is created), so
  the store never resurrects a recipe the operator deleted.

---

## 7. The agent's tool calls

Registered per session like the display tools, and **filtered out of the model's list when the
workspace's switch is off** (`VM_TOOL_NAMES` beside `SCREEN_TOOL_NAMES`, the same filtering points in
`harness-core`: at engine construction *and* on every turn's request — the lesson the live probe
taught when only the meter's copy was filtered).

| tool | arguments | returns |
|---|---|---|
| `vm_image_list` | `{ kind? }` | the media library, read-only: `id`, `name`, `kind`, `arch`, `format`, `size`, `virtual_size`, `sha256`, `firmware` and the machines using each item. Its only filter is `kind`; the library is filled in the API (`§2.2`) |
| `vm_recipe_list` | `{ arch? }` | the recipe book, read-only: `id`, `name`, `arch`, `machine`, `summary` and what each one installs from. An `arch` that matches nothing is an empty list, not an error; the book is edited in the API (`§2.4`) |
| `vm_recipe_show` | `{ recipe }` | one recipe in full — its media, firmware, resources and the console answers it expects — which is how the agent sees whether the media are already in the library or it needs an `installer_path` of its own. An unknown id is a sentence naming it |
| `vm_list` | — | every VM of the caller's workspace, each in the **compact shape below**, plus the workspace's own `available`/`reason` |
| `vm_status` | `{ vm }` | one VM in the compact shape, `error` naming the reason when it cannot run |
| `vm_start` | `{ vm, wait_ms?, share?, installer_path? }` | the machine in the compact shape once running (or the failure's sentence); a `share` or a workspace installation image named here is written to the stopped definition first (§1.4, §3.8), and an empty value clears it |
| `vm_stop` | `{ vm, timeout_ms? }` | the machine in the compact shape once stopped |
| `vm_console_read` | `{ vm, mode?, lines?, max_bytes?, ansi?, collapse?, wait_ms?, until? }` | the console in the mode asked for: `auto` (default) is the window of a full-screen program and the last `lines` rendered lines otherwise, `screen` the window, `history` the tail, `raw` the byte stream with a per-session `cursor`; plus `generation`/`reset`, `dropped`/`more` and `truncated` |
| `vm_console_write` | `{ vm, text, enter?, keys?, newline? }` | what was written (the byte count), the ending used, and the keys sent. `enter` is `cr` (what a shell submits on), `lf` or `none` (default); `newline: true` means **CR** |
| `vm_console_send` | `{ vm, text?, enter?, keys?, wait_ms?, until?, mode?, lines? }` | the write **and** the answer, in one call: the same envelope as `vm_console_read`, plus `written`, `matched` and `timed_out` |
| `vm_create` | `{ name, image_id? \| recipe?, installer_id?, installer_path?, disk_gb?, memory_mb?, cpus?, firmware?, ports?, tpm?, share?, keyboard? }` | the new definition in the compact shape, stopped (§3.3); `installer_path` is an installation image **inside the machine's workspace**, which wins over the recipe's medium (§1.4); `tpm` is refused where the host has no `swtpm` or the guest's bus has no `tpm-tis` (§3.7) |
| `vm_disk_create` | `{ vm, size_gb, base_image_id?, force? }` | the machine in the compact shape, carrying the disk it now has; refused while the VM runs unless `force` (§1.3) |
| `vm_screenshot` | `{ vm, file_path, region?, scale? }` | a PNG of a graphical machine's screen, written into the workspace, returned as the same image attachment `screen_capture` returns (§3.6) |
| `vm_pointer` | `{ vm, action: get \| move, x?, y?, relative?, clamp? }` | where the pointer was last put, or moving it (absolute by default, clamped to the screen) |
| `vm_mouse` | `{ vm, action: click \| down \| up \| scroll, button?, count?, at?, direction?, amount?, hold_ms? }` | clicks, holds and wheel notches, with the RFB button mask |
| `vm_keyboard` | `{ vm, action: key \| type, keys?, text?, delay_ms?, clear_modifiers? }` | a key or combination (`ctrl+alt+Delete`), or typed text with the shifted level, injected as QMP `input-send-event` on the machine's control socket (`§3.6.1`, so no screen has to be drawn on), with an honest report of the keysyms QEMU has no qcode for |

**There is no `vm_image_*` or `vm_recipe_*` tool, and there must not be one.** The agent creates and
drives **machines**; the media library and the recipe book are the operator's, reached through the API
and the dialogs (§2.2, §2.4, §6.4). An agent that could adopt an arbitrary path into the library, or
write the recipe every later machine is built from, would hold authority the operator never handed it —
and the two lists that decide what the model is offered (`VM_TOOL_NAMES` here, `harness-core`'s
filtering at both points) are asserted against each other so a tool cannot be offered without being
registered. What the agent *may* name is what already exists: `vm_create` takes `recipe`/`image_id`/
`installer_id`, and a medium it fetched into its own workspace goes in through `installer_path`.

**What a tool reports about a machine** — the *compact shape*: `{id, name, state, tpm, share, ip,
memory_mb, disk_gb, disk_bytes}`, plus `error` naming the reason when the machine has one. The API's
machine object is the operator's panel view of a machine, and it is the right shape **there**: the
accelerator, the machine type, the guest's keyboard layout, both address families, the media it was
overlaid from, and the network's own detail — a relay's frame and `dropped_*` counters with an object
of NAT totals beside a `ports` list carrying each mapping's state again. An agent that has to read all
of that to answer *"is this machine running, where is it, and what is it made of?"* does not get a
richer answer, it gets one it can misread; those fields are for diagnosing a network, not for someone
who wants a shell in a guest. The tools are therefore the one place the projection lives, and
`GET /api/vms` is untouched. `error` is the exception to the list because `state: "failed"` without the
reason is exactly the answer that sends an agent guessing — the machine's own last words are that
reason, and the key is absent (not null) on a machine that has not failed. The operator's own words:
*"when an agent list a vm or get the status, some information is making the agent confuse … the agent
only need to know: share, state, tpm, id, ip (without ports, only the ip), name, memory, disk_gb,
disk_bytes."*

- `vm_console_read`'s `raw` mode is a *cursor*, not a tail, so an agent can read a boot log
  incrementally without missing lines or re-reading them — the shape `job_output` already uses. The
  **default** is not that stream: `auto` answers a bounded window (the last 50 rendered lines, or the
  screen of a full-screen program), which is what stops a flood from being paid for in tokens
  (`specs/vm-console-specs.md` §1.1).
- `vm_console_send` is **one** tool and not two: "type a command, read its answer" is one interaction,
  and the alternative was a `vm_console_wait` for something `wait_ms`/`until` already say (§6.4 of that
  spec, which is also why there is no `vm_console_screen`).
- **The agent creates machines and disks, not just drives them** (§1.3): `vm_create` +
  `vm_disk_create` are what make "give me an aarch64 box with Debian on it" a self-service action
  inside the workspace, and both are scoped to the caller's workspace — an agent cannot name another
  workspace's VM or disk.
- **The library and the recipe book are operator-only**, which is why neither has a tool here: the
  agent names what exists (`recipe`/`image_id`/`installer_id` in `vm_create`, `base_image_id` in
  `vm_disk_create`) and installs from a medium it fetched into its own workspace (`installer_path`),
  and everything that *writes* either store — an upload, an adoption from a host path, a spec
  correction, a recipe save — goes through the API and the dialogs (§2.2, §2.4, §6.4). See the note
  under the tool table.
- **A VM with a graphical console** gets the four display tools above (§3.6). They share one RFB
  connection per machine, kept while it works: a drag is `mouse down`, `pointer move`, `mouse up`, and a
  button held on a connection that closed between calls would be a lie. `vm_screenshot` writes the PNG
  where the caller says (`file_path`, required, inside the workspace) exactly as `screen_capture` does,
  and reports whether the screen was blank.

### 7.1 Recipes: the platform knowledge an agent should not have to rediscover

A recipe is an **inspectable YAML the operator owns** that says how to stand up a machine of a given
kind — the "recipes for diverse types of vm x86_64, arms and others" the request asks for. It lives in
`<db>/vm-recipes/<recipe-id>.yml`, and it is pure data: no code, no shell, no host command.

- **The file's name is the recipe's id.** A create form asks for a name and the id is derived from it
  (`My Alpine` → `my-alpine`, like an image's); an edit takes the id from the path, so it changes what
  the recipe says and never which file it is; and a hand-edited file whose body disagrees with its name
  is refused with that sentence rather than silently believed.
- **The store writes them** (`RecipeStore::create` / `save` / `delete`, behind §2.2's routes), all of
  it operator-only: **the agent has no recipe tool at all** — it cannot list, read or define one, and
  names a recipe only when the operator tells it which to build from (§7.2). Validation
  is the closed schema *plus* the bounds a typo would break — an architecture outside §3.1's list, a
  `display` that is not `serial`/`vnc`, a media id that is not an id, memory outside 64 MiB…1 TiB,
  CPUs outside 1…255, a disk outside 1…65536 GB — and a refused recipe **writes nothing**. A save is a
  temporary file renamed into place, so a crash leaves the previous recipe rather than half a document.
- **The shipped set is seeded once**, when the `vm-recipes/` directory is created. After that the
  directory is the operator's: a recipe they add, edit or delete stays that way, including a shipped
  one (§6.4). A deployment that never turns VMs on never gets the directory at all.
- **A recipe's architecture is chosen from what this host can run** (§6.4): `platform::choices` reports
  every platform we know with whether its `qemu-system-*` exists. The store accepts any architecture we
  know — a recipe is knowledge, and the shipped RISC-V one is written for a host that has the binary —
  and the *machine* refuses at creation time when the binary is missing (§3.1).
- **A recipe may name media the library does not have yet**, and the listing says which
  (`missing_media`): the alternative would be refusing a recipe written before its ISO is uploaded.
  Creating a machine from it is where the library's own sentence appears.

```yaml
# <db>/vm-recipes/debian-13-aarch64-netinst.yml
id: debian-13-aarch64-netinst
name: Debian 13 netinst (aarch64)
arch: aarch64
machine: virt                 # the machine type for this arch (virt for arm64/riscv, q35 for x86_64)
cpu: cortex-a72               # where the platform needs one
firmware:                     # the library item it expects, or a host path
  source: library
  code: ovmf-aarch64
media:
  installer: debian-13-arm64-netinst   # a library item of kind: installer (by id)
  # base: debian-13-arm64-base         # or, when the workspace has a ready image
memory_mb: 2048
cpus: 2
disk_gb: 20
install:
  # the answers an unattended-ish install needs, typed onto the serial console in order:
  expect: "Boot menu"          # a pattern to wait for before sending the next line
  send: ["c", "install console=ttyAMA0"]
  # advice for whoever drives it: the console pattern that means the install finished
  done_when: { console_matches: "login:", after_boot: target }
```

- **`expect`/`send` is a tiny script, not a terminal emulator**: each step waits for a pattern with a
  timeout, then writes a line. That covers the boot menus of the netinst images that actually work on
  a serial console, and it fails loudly (the step, the bytes seen) instead of typing into the void.
- **`done_when` is optional**, and only *advice*: nothing runs these steps for you. There is no phase to
  flip any more (§1.4) — a machine boots its disk and falls back to the medium on its own — so the
  pattern tells whoever is driving the install (the agent, the operator) when the guest has finished,
  and the recipe is platform knowledge rather than a runner.
- **A shipped set, as a starting point rather than a closed list** — the harness seeds recipes for the
  platforms the request names and the ones with well-known serial installers, and the *Recipes* dialog
  (§6.4) is where they are written, edited and removed:

  | recipe | arch | machine | media |
  |---|---|---|---|
  | `debian-13-amd64-netinst` | x86_64 | `q35` | Debian netinst ISO |
  | `debian-13-arm64-netinst` | aarch64 | `virt` | Debian arm64 netinst ISO |
  | `alpine-3-amd64` | x86_64 | `q35` | Alpine virt ISO (serial-ready, the fastest smoke test) |
  | `alpine-3-aarch64` | aarch64 | `virt` | Alpine arm64 virt ISO |
  | `riscv64-virt` | riscv64 | `virt` | a distribution ISO for `qemu-system-riscv64`, when installed |
  | `bare-metal-bios` | the host's own arch | the host's machine | no media: boot the uploaded BIOS and a blank disk |

  Each row is refused with a sentence when the host has no binary for its arch (§3.1) — the recipe is
  knowledge, not a promise that this host can run it.
- **How the agent uses them**: the operator puts the media and the recipe in place (the dialog, the
  API), tells the agent which recipe to build from, and the agent's sequence is `vm_create { recipe,
  name }` → `vm_start` → drive the console with read/write until `done_when` → the machine is an
  ordinary VM from then on. With no recipe named it creates from explicit fields (`arch`, `disk_gb`,
  `memory_mb`, `cpus`, …) and from a medium it fetched into its own workspace (`installer_path`). It
  has no tool that lists or reads a recipe, and none that adds media: what the operator set up is what
  it may name. That sequence is a couple of tool calls plus the console loop, which is the point: *"so
  it can create a vm on the workspace and work with it using the tty through tool calls."*
- **A recipe never carries a path that escapes the workspace or the library**, and it never names a
  host device: the schema has no field for one (§8).

---

## 8. Security

A VM runs an untrusted operating system, and QEMU is the largest parser in the building. The rules:

- **QEMU runs under the existing sandbox**: `harness-sandbox-exec` gives it its own user/mount/PID
- **The command's `/run` is its own, and holds nothing but the resolver's own files.** The host's
  runtime state is where every service keeps its control socket, and two of them are the whole system
  (`/run/dbus/system_bus_socket`, mode `0666`; `/run/docker.sock`, since the `docker` group is root by
  another name). Measured from inside the sandbox, both were reachable — and **no Landlock rule can
  prevent it**, because `connect(2)` on a unix socket is not one of the operations Landlock mediates. So
  the wrapper mounts a fresh tmpfs over `/run` and binds in only the name-resolution paths: the resolver
  daemon's socket (`/run/systemd/resolve/io.systemd.Resolve`, or nscd's and Avahi's), and — the detail
  that decides whether a systemd-resolved host resolves at all — the file `/etc/resolv.conf` is a
  **symlink to** (`/run/systemd/resolve/stub-resolv.conf`; without it the symlink dangles and every
  lookup answers `Temporary failure in name resolution`). The tmpfs is the command's own and writable,
  so a lock or pid file still works and dies with the namespace; the host's `/run` is untouched, and
  Docker, the system bus and every other service socket simply do not exist for the command.
  **This is the mount namespace's doing, and it is why every element runs with `--isolate`**: there is no
  setting that turns it off, because the same namespaces are what carry the element's place on its
  workspace's network. Writes are refused there as everywhere outside the workspace, and nothing else
  is: a host that cannot create user namespaces cannot have this half of the sandbox at all, which the
  deployment says at start-up rather than assuming.
  namespaces and Landlock, and the device bind list (the GPU work's mechanism) hands it **exactly**
  `/dev/kvm` and nothing else — no host block devices, no GPU, no operator display. Its network is an
  **inherited socket fd** (§4.5), not an interface and not a device node.
- **No host passthrough, ever, in v1**: no PCI/USB/GPU passthrough, no `-drive` onto a host device, no
  `-netdev bridge`. A VM's view of the host is its disk, its console, its network and — when the operator
  asks for one — **one shared folder** (§3.8), which is a folder **inside the machine's own
  workspace**, mounted read-write over 9p, and the only exception to this paragraph.
- **QEMU's own sandboxing is on** (`-sandbox on,obsolete=deny,elevateprivileges=deny,spawn=deny,
  resourcecontrol=deny`), which is cheap defence in depth around the driver.
- **The guest cannot reach the harness**: the relay is the only path, and it only opens host *sockets*
  for flows the guest initiates; there is no route from a guest to the harness's own listener (which
  is loopback HTTPS), and there is no interface or bridge to reach it through.
- **Port forwards are loopback by default** (§4.3) so a mapping does not silently expose a guest to
  the LAN; exposing it is an explicit address.
- **The console is a root shell inside the guest.** That is the feature. What it is *not* is a way
  into the host, and the pages say so.
- **The harness has no authentication today** (PAM was dropped by decision): the VM console, the
  image library and the port forwards are reachable by anyone who can reach the HTTPS listener. The
  default bind is `127.0.0.1`, and `docs/running.md` says plainly that exposing the harness beyond
  loopback means exposing the VMs and their consoles with it.
- **Images are data, but they are also someone's disk**: they are stored under the database (never the
  workspace), validated by checksum, and never executed on the host — only booted inside QEMU.
- **Uploaded media is untrusted input in the strongest sense**: an installer ISO, a disk image and a
  firmware blob are all attacker-shaped binary formats parsed by the largest parser in the building.
  Three consequences: they are **stored read-only** under `<db>/vm-images/<id>/` (the files `0444`;
  the directory stays `0755`, because a read-only directory makes `rm -rf`, a backup and a restore
  fail in ways that look like corruption while the mode that matters — the bytes cannot change under a
  running machine — is the file's) so a guest cannot rewrite the library it booted from; they are
  **checksummed on upload and re-checked on start**, so a changed file is refused rather than booted;
  and they are attached to QEMU only as `readonly=on` drives (installer, firmware code) — the one
  writable attachment is the per-VM copy inside the workspace (the target disk, the UEFI vars).
- **The library is immutable from the guest's side and from the agent's side**: `PATCH`/`DELETE` are
  operator actions, `kind` is not editable, an in-use item is refused (unless `force`, naming the
  VMs), and firmware named by *any* definition is refused for deletion even when stopped (§6.3). An
  agent creates machines and their disks; it can neither add media nor remove or rewrite what a
  machine depends on.
- **A BIOS is code the host trusts QEMU to execute as the guest's first instruction.** That is exactly
  why the library form exists and is checksummed: an uploaded `bios.bin`/OVMF pair is a *named,
  verified* artifact rather than whatever path happened to be on `PATH` that day, and the definition
  records which one it booted. It is still only ever executed inside QEMU under the sandbox, never on
  the host.
- **Recipes are data, and the schema is closed**: no field takes a shell command, an arbitrary host
  path, a device node, or a QEMU flag. An unknown key is a validation error (the `Config` posture), so
  a recipe cannot smuggle an option past §3.2's "the argv is ours, not the user's".

---

## 9. Failure and honesty

| situation | what the operator/agent sees |
|---|---|
| no `qemu-system-*` on this host | `available: false`, *"this host has no QEMU (qemu-system-x86_64): install qemu-system-x86 or start the harness with --qemu-dir"*; the switch still saves |
| no `/dev/kvm`, machine of the host's own architecture | the start refuses: *"this machine is for x86_64, the architecture this x86_64 host's KVM accelerates, so it must run on KVM — /dev/kvm does not exist on this host; make KVM usable …, or start the harness with --vm-accel tcg to emulate it deliberately (far slower, and the guest cannot run machines of its own)"*. The machine of another architecture still starts, emulated |
| nested virtualization off on the host | nothing refuses — the machine runs on KVM, but a guest cannot run machines of its own. `GET /api/vms` says `nested: false` with the sentence, and the Virtual machines panel shows it |
| this QEMU has none of `dgram`, `stream` or `socket` | the start refuses: *"this QEMU (qemu-system-x86_64) has no dgram, stream or socket netdev backend: it cannot take the socket conduit the machines' network is built on (install a QEMU whose `-netdev help` lists one of them)"* — there is no fallback network |
| the image's arch has no binary | the start refuses: *"this image is for aarch64 and this host has no qemu-system-aarch64"* |
| the image's firmware files are missing at start | the start refuses, naming the item and the file (`ovmf-aarch64: OVMF_CODE.fd is missing`) |
| the database root is **relative** (the default `--database-dir temp/harness-db`) | every path QEMU is handed is absolute: the library, the recipes and the per-machine runtime directory are resolved against the database root when the manager is built, because QEMU runs sandboxed with the *workspace* as its working directory — a relative `-drive file=` named one place to the harness and nowhere to the machine (see §13) |
| a media file's checksum no longer matches its `image.yml` | the start refuses: *"the library item X changed on disk (expected 9f2c…, found 41ab…); re-upload it or restore the file"* |
| an installer the definition names was deleted | the start refuses and names the item; the definition is **not** silently turned into a disk-only boot |
| a machine with an empty target disk and no installer attached | the start refuses: *"this VM has no bootable media: attach an installer (edit the definition) or create the disk from a base image"* |
| a machine with an installation medium keeps showing its installer | its disk does not boot: the console shows what the guest said, and the disk is empty or not bootable — the boot order tried the disk first and fell through to the medium (`§1.4`). Replacing the disk or re-running the install is the answer; there is no phase to flip |
| a graphical-only installer writes nothing to the serial line | the console says so with a warning on the item (§1.4): *"this installer printed nothing on the serial console"* |
| the disk is locked (another QEMU has it) | the start refuses with that sentence and names the VM holding it (the owner file says) |
| the guest never writes to its serial line | the console says so, with the `console=ttyS0` hint — and names **Screen: VNC** as the other answer, because an installer that only draws on a screen (Ubuntu's mini ISO) looks identical from here |
| a machine's process died (QEMU refused an argument, a file is gone, the guest triple-faulted) | the state is `failed` **and** the dialog shows why: the row carries the reason, and the pane carries it with the machine's own last words (`the machine exited with exit status: 1` plus QEMU's stderr), which is the same note `vm_status`/`vm_list` hand the agent (`$` `§9`) |
| a port mapping's host port is taken | the mapping is listed as failed with the reason; the VM runs |
| the host grants no unprivileged ICMP socket (`net.ipv4.ping_group_range`) | an external `ping` from a guest is dropped with a counter; the gateway, its peers and DNS are unaffected |
| a guest sends an IPv6 **fragment** | counted (`dropped_ipv6`) and dropped: there is no reassembly, and a real guest fragments only for large UDP |
| a screenshot or a viewer is asked for on a `display: serial` machine | refused with the sentence naming the choice (*"… has no screen: its display is serial"*); the modal shows no Screen switch for it |
| a TPM is asked for on a host with no `swtpm` (§3.7) | refused **at creation** (and on an edit) with *"no `swtpm` on this host: a machine's TPM is emulated by it (install swtpm, or put it in --qemu-dir beside the QEMU binaries)"*; the dialog's checkbox is inert with that sentence under it |
| a TPM is asked for on a guest whose bus has no `tpm-tis` (aarch64, riscv, …) | refused with *"a TPM is offered on the x86 machines only (the guest would see QEMU's `tpm-tis`, which the PC's bus provides): this machine is aarch64"* — at creation, on an edit, and in the argv builder, so an edited definition cannot get past it |
| `swtpm` never creates its socket (a broken build, a full disk) | the start refuses with the emulator's own last words: *"the TPM emulator '…' did not create its socket in time; the last output was: …"* |
| the machine's TPM state directory cannot be created | the start refuses, naming the directory (*"cannot create the machine's TPM state directory '…': …"*) rather than starting a guest that would find no TPM |
| a machine with a TPM dies or is stopped | the emulator goes with it: `--terminate` on the connection, an explicit kill on `stop`, on an observed exit and on the harness's own shutdown — never an `swtpm` holding the state of a machine that is not running |
| the guest's VNC server is not listening (the machine is stopping) | the viewer is closed with *"the machine's screen is not running"*, and the screenshot route answers `409`/`503` with the same shape as the console's |
| a guest sends an IPv6 packet larger than the conduit's MTU | an **ICMPv6 Packet Too Big** (MTU 1500, quoting the packet) goes back, and the counter `ptb_sent` records it, so the guest's own PMTUD shrinks the next one |
| the guest's v6 flow has no route on the host (a v4-only host) | the start of the flow fails the way a v4 flow to a black hole does: the guest's `connect()` is reset, and the counter records it |
| a workspace has **no recipes** and the operator opens *Create a new machine* | the pane says so, disables *Create machine* and offers *Write a recipe* — never a form that cannot be submitted |
| a recipe is saved with an unknown architecture, a display that is not `serial`/`vnc`, a media id that is not an id, or a resource outside its bounds | `400` with the sentence, and **nothing is written** (the previous recipe, if any, is untouched) |
| a recipe's name already exists (create) | `400` *"a recipe 'x' is already here: edit it instead, or pick another name"* — a replace is `PATCH`, an explicit act |
| an edit's body carries another id | the path's id wins: the file — and therefore the recipe machines were made from — is not renamed |
| a recipe names media the library does not have yet | listed with `missing_media` and marked *(not in the library yet)* in the editor; creating a machine from it is refused by the library's own sentence |
| a recipe names a platform this host cannot run | the editor keeps the value and marks it *not installed (…)`; `/api/vm-architectures` says `present: false`; starting the machine is refused by §3.1's sentence |
| a recipe file is hand-edited so its body id disagrees with its name | the store refuses it: *"'…/x.yml' says its id is 'y': the file's name is the recipe's id"* |

---

## 10. Verification

**Unit / crate level**

| what | where |
|---|---|
| the switch's absent-means-off default, the API, the dialog | `harness-database`, `harness-httpd`, `frontend/tests/WorkspaceSettingsModal.test.jsx` — the same tests the GPU switch has, extended |
| image specs validate (arch/format/size/checksum), and a mismatch refuses | `harness-qemu::images` — a fixture image built with `qemu-img` (or a checked-in tiny qcow2), a declared `virtual_size` that disagrees, a truncated file |
| arch ⇒ binary mapping, and the refusal when absent | `harness-qemu::platform` |
| the overlay is created from the image and the image is never written | `harness-qemu` — create a VM, write to the overlay, assert the image's checksum is unchanged |
| the argv the manager builds | a golden test on the QEMU command line for a small matrix (bios/uefi, kvm/tcg, **socket/user**, **install/installed**, and the `stream` framing when `dgram` is absent) |
| the media kinds validate, and a wrong kind is refused where it is used (`kind` not editable; an installer is never a base; a firmware pair is two files) | `harness-qemu::images` |
| the target disk is created empty for an installer and as an overlay for a base; the base's checksum is unchanged and the disk lives under the workspace | `harness-qemu::disk` |
| the first-boot flow: `-boot order=cd` for a definition with an installation medium and `order=c` without one, the medium attached whenever the definition names it, and an older `vms.yml` carrying `install:`/`boot:` still parsing while the next write drops both | `harness-qemu` — the argv golden (`a_machine_boots_its_disk_first_and_the_installer_as_the_fallback`), the definition tests, and the store's normalization test |
| *Reset* is a power cycle: the machine ends **running** with its disk byte-for-byte the same and its TPM state intact, from a running machine and from a stopped one | `harness-qemu` `a_reset_power_cycles_the_machine_and_keeps_its_disk` |
| a firmware item is validated on upload (code, and vars when UEFI), the vars are **copied per VM**, and a missing item refuses the start by name | `harness-qemu::firmware` |
| the library is read-only on disk (files `0444`, and writing one fails) and a changed file fails its re-check | `harness-qemu::images` over a fixture directory |
| a recipe parses, its unknown keys are refused, and `vm_create { recipe }` produces the same definition as the equivalent explicit fields | `harness-qemu::recipes` — the schema test, and a definition-equality test |
| the agent's machine tools are workspace-scoped (`vm_disk_create` cannot name another workspace's VM or path), and **no library or recipe tool exists at all** | `harness-qemu-tools` `the_agent_has_no_recipe_or_library_tools` (the four names are absent from both the registered set and `VM_TOOL_NAMES`), beside `harness-httpd`/`harness-core`'s tool-filtering test |
| the state machine | `defined → starting → running → stopped/failed`, a QEMU that exits immediately, one that never answers QMP (timeout), one that dies while running |
| the console cursor | two readers, one writer; `max_bytes` truncation; a reconnect gets the scrollback |
| DHCP: one lease per VM, no collisions, the lease survives a restart | `harness-vm-network` — the allocator as a unit, a real DHCP exchange against a scripted client (a UDP packet fixture, no QEMU needed) |
| port mapping binds loopback by default | a test that a bare `2222` listens on `127.0.0.1` and not on `0.0.0.0` |
| the sandbox: a VM's QEMU gets only its devices | `harness-bash-tools/tests/sandbox_exec.rs`, beside the GPU test: the device list for a VM contains `/dev/kvm` and no `card`, no block device, no `/dev/net/tun` |
| the tools are hidden when the switch is off | `harness-core`, the `SCREEN_TOOL_NAMES` test's twin (`VM_TOOL_NAMES`) |
| the frame codec: every builder's checksum verifies, and a truncated or hostile frame is refused rather than panicking | `harness-vm-network::frame` (15 tests) |
| DHCP: DISCOVER→OFFER, REQUEST→ACK/NAK, RELEASE, DECLINE, one address per machine, a garbage frame answered with nothing | `harness-vm-network::dhcp` (15 tests) |
| the relay, driven by a **scripted guest over a `socketpair`** (the interface QEMU itself uses): ARP and proxy ARP, echo replies, a UDP flow to a real host socket, TCP handshake/bytes/close and duplicate suppression, frame forwarding to a peer with the peer's MAC, isolation refusal, `vm-<name>` DNS (and the **broadcast it deliberately does not carry**: an all-ones probe refused by the host guard, the subnet broadcast naming no machine, an mDNS group dropped, while the unicast to the peer arrives), the built-in **time server** (a real NTPv4 request answered from the host's clock, and everything that is not a client request counted rather than answered), and counters for what is dropped | `harness-vm-network::relay` (30 tests) |
| the built-in **NTP server**: the packet's arithmetic (mode-3 request answered with mode 4, the client's version echoed, stratum 2, `LOCL`, `originate` handed back, receive and transmit one instant), the NTP epoch and its 2⁻³² fraction, and every packet that is not a client request refused — short, a reply, a broadcast, a control or private mode, an authenticated request whose tail is ignored | `harness-vm-network::ntp` (4 tests) |
| both DHCP servers **advertise the time server** — option 42 equal to the gateway, and DHCPv6 option 56 as suboption 1 with our link-local — which is what lets a stock guest sync with nothing configured | `harness-vm-network::dhcp` and `::dhcp6` (the option assertions) |
| one machine's conduit: the lease is handed over and sticky, the receipt of a DISCOVER is answered over the conduit, two machines reach each other through their conduits, a port mapping's SYN reaches the guest, detaching closes the conduit, an exhausted subnet is a sentence | `harness-vm-network::engine` (14 tests) |
| the manager picks the conduit, passes the fd, reports `network: "socket"` and the leased `ip`, keeps the lease across a restart, and refuses to start when this QEMU has no backend | `harness-qemu` (`the_socket_conduit_is_chosen_and_carried_by_an_inherited_descriptor`, `the_legacy_socket_backend_carries_the_conduit_on_an_old_qemu`, `a_socket_conduit_is_refused_when_this_qemu_has_no_backend`) |
| the conduit's **wire**: one datagram per frame, or QEMU's 4-byte length framing over a stream (both directions, a frame delivered in pieces, a length that is not a frame refused, a closed conduit and a shutdown) | `harness-vm-network::conduit` (5 tests) |
| a machine whose console socket path would overrun `sun_path` is refused by name instead of started without a console | `harness-qemu` (the runtime directory is a digest of the id; the refusal names the path and the limit) |
| the wrapper verifies a passed descriptor before `exec` | `harness-bash-tools` `a_passed_descriptor_reaches_the_wrapper_as_a_number` |
| the **IPv6 codec**: header and extension-header walk (hop-by-hop, routing, destination options), the mandatory UDP/ICMPv6 checksums over the v6 pseudo-header, fragments and jumbograms refused, the multicast/EUI-64 helpers | `harness-vm-network::frame` (the v6 tests) |
| **NDP**: an RA's prefix/MTU/source-link options round-trip with a verifying checksum, NS/NA round-trip with the target address and the target-link option, DAD probes are recognized and left alone, the option walk stops at a malformed option | `harness-vm-network::ndp` |
| **DHCPv6**: SOLICIT→ADVERTISE, REQUEST→REPLY, RENEW, RELEASE, INFORMATION-REQUEST (DNS, no address), two clients never share an address, exhaustion is `NoAddrsAvail`, garbage answers nothing | `harness-vm-network::dhcp6` |
| the relay carries a guest's **v6** UDP/TCP flow to a real `::1` host server, answers an echo to the gateway, proxy-advertises a peer and forwards the frame, and records the association in the NAT table | `harness-vm-network::relay` (the v6 tests) |
| the relay's **IPv6 paths**: an RS gets an RA (prefix, MTU, source link-layer, M+O, no A flag), NS for us and for a peer gets an advertisement (proxy for the peer), a DAD probe gets silence, echo is answered for our link-local and our ULA, an external echo is never fabricated, a v6 UDP/TCP flow reaches a real host server, a peer's ULA is forwarded, a ULA nobody holds is dropped, an oversized packet gets a Packet Too Big, a guest's multicast is never carried, `vm-<name>` answers AAAA, and the **time server answers over IPv6 at both gateway addresses** | `harness-vm-network::relay` (the v6 tests) |
| a machine gets its v6 lease from DHCPv6 over the conduit, the directory learns the ULA, the status reports both addresses, and a v6 port mapping reaches the guest's ULA | `harness-vm-network::engine` (the v6 tests) |
| the **RFB client**: the handshake asks for our pixel format and Raw only, a capture decodes the whole screen, input events reach the wire as the right messages, a non-RFB banner and a server that only offers password auth are sentences | `harness-vm-display::rfb` (5 tests, against a scripted server that also asserts the wire format) |
| the **screen relay**: the handshake passes through **one step at a time** (a viewer waits for `SecurityResult`), requests pass, input is dropped while view-only and delivered after control, control can be taken away again, a split message is held whole, an unknown message stops the filter loudly rather than desyncing | `harness-vm-display::relay` (7 tests) |
| the capture: RGB pixels survive a PNG round trip, a clip never reads outside the frame, a resample never loses a row or a column, and a uniform frame is reported blank | `harness-vm-display::frame` (5 tests) |
| the display definition: `VmDisplay` parses and round-trips (an older file without the key reads as `serial`), the status carries it, and every machine's argv gains `-device VGA,edid=on,xres=1280,yres=800`, an absolute pointer and `-vnc unix:…` | `harness-qemu` (the argv and definition tests) |
| a machine can be **created** with a screen through the API and the agent's `vm_create`, and changing the display under a running machine is refused with the memory/CPU sentence | `harness-httpd` (the VM API test) and `harness-qemu-tools` |
| the routes: a PNG from `/api/vms/{id}/screenshot` (whole and clipped), both halves of `GET /api/vms/{id}/screen` (a drawn-on screen is in use while its console is not; a stopped machine's is not either and says why), `/ws/vm-vnc` telling a viewer of a stopped machine why there is nothing to watch, and a viewer whose keystroke is dropped until it asks for control | `harness-httpd` (`a_graphical_machines_screen_is_served_and_only_driven_when_asked`, over a scripted screen) |
| the agent's display tools: create a `display: vnc` machine, capture it whole and clipped, refuse a path outside the workspace, move the pointer, right-click with the right mask, type `Hi` with the shifted level, press `ctrl+alt+Delete`, and refuse a key nobody knows | `harness-qemu-tools` (the display test) |
| the UI: the Screen tab only exists for a graphical machine and is handed the machine's socket, taking control flips `viewOnly` and sends the relay its message, the screenshot opens the machine's route, and selecting a serial machine tears the viewer down | `frontend/tests/VmModal.test.jsx` |
| the recipe book: a recipe is created with its id derived from the name, saved, replaced and deleted, a refused one leaves no file, a seeded one stays deleted, and the whole recipe round-trips through the API (gated off, listed with its resources and `missing_media`, refused when the name is taken or the architecture unknown, edited with the path's id, `404` on the second removal) | `harness-qemu::recipes` and `harness-httpd` (`the_recipe_api_is_the_operators_own_recipe_book`) |
| the architecture picker: every platform we know with `present` decided by the `qemu-system-*` binaries discovery found, and the row naming the binary a missing one would need | `harness-qemu::platform` (`the_picker_is_what_this_host_can_run_and_says_what_it_cannot`) and the API route |
| the recipes dialog: the form ⇄ recipe round trip, the rows' specs, the architecture select offering the host's platforms and disabling the missing ones, writing a recipe with its media and resources, an edit keeping the fields the form does not show (install steps, `cpu`) and dropping them with the media, media the library lacks staying selectable, a refusal's sentence, removal with its confirmation, Escape | `frontend/tests/VmRecipesModal.test.jsx` |
| the machine manager's front: the two modes, the recipe requirement (and the empty book's *Write a recipe*), the resources prefilled from the chosen recipe and still overridable, and the recipe dialog opening from either place | `frontend/tests/VmModal.test.jsx` |
| the TPM definition: the field defaults off and an older file reads as off, the state directory is the machine's own beside its disk, and the status carries both it and the architecture a guest is offered one against | `harness-qemu` (`a_machine_has_no_tpm_unless_it_says_so_and_the_state_is_its_own`) |
| the TPM argv: `-chardev socket,id=chrtpm,…`, `-tpmdev emulator,id=tpm0,chardev=chrtpm` and `-device tpm-tis,tpmdev=tpm0` for a machine that asked for one, nothing at all for one that did not, and the refusal naming the architecture for a guest whose bus has no `tpm-tis` | `harness-qemu` (the argv tests, and `platform::tpm_support`) |
| the TPM lifecycle: the emulator is started (before QEMU, with the machine's state directory, `--tpm2` and `--terminate`), QEMU is pointed at its socket, the same state directory is used on a restart, and the emulator is dead once the machine has stopped | `harness-qemu` (`a_tpm_machine_starts_its_emulator_and_qemu_connects_to_it`) |
| the TPM refusals: a host with no `swtpm` refuses the machine at creation (and nothing is written), and a foreign architecture is refused even where the emulator exists | `harness-qemu` (`a_tpm_is_refused_when_the_host_has_no_emulator`, `a_tpm_is_refused_for_a_machine_whose_bus_cannot_carry_one`) |
| the TPM over the API and through the agent's tool: the status and the capability report carry `tpm`/`tpm_reason`, `POST`/`PATCH` with `tpm: true` answer the manager's sentence on a host without `swtpm`, taking one away is always allowed, and `vm_create { tpm }` is the same field | `harness-httpd` (the VM API test) and `harness-qemu-tools` |
| the TPM in the dialog: the create pane's checkbox is offered for an x86 recipe on a host with the emulator and carried on the request, inert with the manager's sentence where there is none, inert for a guest whose bus has no `tpm-tis`, and the footer toggles a stopped machine's TPM but not a running one's | `frontend/tests/VmModal.test.jsx` |
| the boot sweep clears a stale runtime dir and keeps a live owner's | reuse the display sweep's test shape |

**Live** (a host with QEMU; `temp/vm-real-live.sh` is what this container runs — §13)

- a real `qemu-system-x86_64` VM from a small cloud image: boots under TCG (or KVM), the console shows
  the guest's boot log, the agent types `uname -a` through the tools and reads the answer. **Done here**
  with QEMU 6.2 and Alpine's virt ISO: the guest's own kernel booted to a login prompt, its `udhcpc`
  took `10.177.0.16` from our DHCP server, `ping` answered through the relay's ICMP, `wget` fetched a
  file from a host server through the relay's mini-TCP, and `ping6` reached our link-local — all over
  the **legacy `socket,fd=`** conduit, because 6.2 has no `dgram`/`stream`;
- **the install flow end to end, which is the request's core scenario**: upload an installer ISO, create
  an empty target disk, start the machine, watch the installer run on the console, drive its menu with
  `vm_console_write`, let it write the target, then boot from the target with the ISO detached — and a
  second start that boots the installed system without the installer ever appearing;
- **an uploaded BIOS/OVMF pair**: a machine that names the library firmware boots it (the definition's
  item is what QEMU was given, visible in the argv log), the per-VM vars survive a reboot with a
  changed boot entry, and deleting the item while a stopped VM names it is refused;
- the network: the guest gets a DHCP lease from us, `ping` answers, `curl` reaches the internet through
  the relay, a port forward reaches the guest's SSH, and two VMs of one workspace reach each other —
  while `tcpdump` on the host's LAN interface shows **nothing** of the guests;
- **the IPv6 half of the same run**: the guest's kernel accepts our Router Advertisement (`ip -6 addr`
  shows the ULA it leased over DHCPv6 and `ip -6 route` shows us as its default router), `ping6` reaches
  the gateway's link-local and ULA and a peer, and a v6 `curl`/`ping6` to the internet works where the
  host has a route (on this container it does not, and the counter says so rather than the guest hanging).
  `temp/vm-socket-live.sh` already proves the exchange itself — RA, DHCPv6 lease, NDP and a v6 UDP flow —
  against the real harness and a fake guest; what is left for a host with QEMU is the guest's own stack;
- the operator's path, in Chromium: the Tool box's two buttons, Start/Stop, the xterm.js console
  (view-only, then typing into a guest after **Controls on**), an image upload with a resume — one per
  kind — and the removal confirmation naming the VM that uses the item;
- **a recipe path**: the operator has the recipe in place (it was created in the dialog), the agent's
  `vm_create { recipe }` builds the machine, and (where the media exist) an install reaches `done`
  through `done_when`. The agent has no tool to list or read the recipe, which is the point.

---

## 11. Stages

| stage | what | exit criteria |
|---|---|---|
| **V1 — control plane and media** | `Workspace.vm`, the API, the dialog, `harness-qemu`'s media library **with the three kinds**, target-disk creation (overlay *and* empty), uploaded firmware, the QEMU argv, start/stop under the sandbox, and the status | a VM boots (console via `-serial`, network via QEMU's `-netdev user`), a machine created from an **installer ISO + empty target disk runs the installer on its first boot** and boots the installed system afterwards (the boot order, §1.4), a machine with a **library BIOS/UEFI item** boots it, the operator starts/stops from the Tool box, and the status reports the accelerator, the addresses and the media specs |
| **V2 — the console and the recipes** | `/ws/vm`, the xterm.js modal (view-only → **Controls on**), the agent's console tools (read/write), the scrollback, `vm_create`/`vm_disk_create`, and the **recipe schema + the shipped set** (operator-owned; the agent has no recipe or library tool) | the agent runs a command in a guest through tool calls; the operator watches and types in the same tty; the agent stands a machine up **from a recipe the operator set up**, including an install driven over the console to `done` |
| **V3 — our network** | `harness-vm-network`: the socket conduit (§4.5), our DHCP/ARP, the userspace relay, port mapping, VM-to-VM, the isolation modes, and the wrapper's `--pass-fd` | the live network checklist in §10 passes; the unit/integration half runs anywhere (a socketpair is the interface, §4.9); a QEMU without the backends cannot start a machine at all, and the refusal names what is missing |
| **V4 — the operator's conveniences** | snapshots in the UI, image upload with resume, "add from a path", disk-usage reporting, autostart | an operator can install, break and roll back a guest without a terminal on the host |
| **V5 — IPv6** | `frame`'s IPv6 codec, `ndp` (RA/NS/NA, proxy-NA, DAD silence), `dhcp6` (leases, DNS, domain), the relay's v6 TCP/UDP/ICMPv6 paths and PTB, AAAA, v6 port mappings, both addresses in the status | a scripted v6 guest gets an RA, a DHCPv6 lease and answers NDP over the conduit; a v6 UDP/TCP flow reaches a real host server; the live fake guest proves it end to end |
| **V6 — graphical machines** | every machine's argv carrying the video device + absolute pointer + screens, `harness-vm-display` (the RFB client, the capture and the relay), the screenshot route, `/api/vms/{id}/screen` and its two guest-answered gates, `/ws/vm-vnc` with the server-side view-only gate, the four agent display tools, and the modal's Screen and Console panes | a real QEMU's screen is captured by the harness's own RFB client, and a viewer drives a real guest (the guest's own filesystem proves the keystrokes arrived) while a view-only viewer's input is dropped — `temp/vm-vnc-live.sh`, which passes on this host |
| **V7 — the operator's recipe book** | `RecipeStore` writes (`create`/`save`/`delete`) behind the API, the id as the file's name, seeding once, `platform::choices` for the architecture picker, and the two dialogs: the recipe book (§6.4) and the manager's run-or-create front with a **recipe-required** create | an operator defines a recipe of their own (architecture from this host's `qemu-system-*`, media from the library, RAM/CPUs/disk — no screen: every machine has one), edits and removes it — including a shipped one — and creates a machine from it; the asset is `the_recipe_api_is_the_operators_own_recipe_book` plus the two frontend suites |
| **V8 — a TPM** | `VmDefinition.tpm`, the emulator's discovery and its refusal, `swtpm` as a process the manager owns (started before QEMU, killed with the machine, state beside the disk), the argv's `-chardev`/`-tpmdev`/`-device tpm-tis`, the create pane's checkbox and the footer's toggle | a real guest finds a TPM 2.0 through QEMU, a TPM command crosses the wire and comes back, and the same TPM is there after a stop and start — `temp/vm-tpm-live.sh` |

V5's status detail is the same `network_detail` object the v4 work added, extended: `ip6`, the relay's
v6 counters (`ra_sent`, `ns_answered`, `na_sent`, `icmp6_replies`, `ptb_sent`, `dropped_ipv6`,
`v6_frames`) and the NAT summary, whose keys were family-agnostic from the start. The operator's
machine view shows them as one line under the console.

V1+V2 is a useful feature on its own (a headless VM the agent can drive), which is why the network
comes third even though it is the part the request describes in the most detail.

### 11.1 What is implemented today (branch `vm-support`)

V1 and V2 are in the tree, with these deliberate differences from the plan above:

| the plan | what is there | why |
|---|---|---|
| V3's socket network, our DHCP and the relay (`§4`), and **V5's IPv6** (`§4.10`) | **implemented**: `harness-vm-network` owns the conduit (a `socketpair` the harness creates, its fd handed to QEMU and verified by the wrapper's `--pass-fd`), the address book and DHCP server (one lease per machine, sticky by id), the relay (ARP + proxy ARP, echo, UDP flows, DNS with `vm-<name>` **and the bare slug** for a machine of the asker's workspace — the whole of discovery, since a broadcast has no shared segment to cross — the built-in **NTP server** on the gateway's port 123 advertised by both DHCP servers, a mini-TCP, frame forwarding to a peer), the **IPv6 stack** on the same conduit (RA with the ULA prefix, NS/NA with proxy advertisement and DAD silence, DHCPv6 leases with DNS, v6 TCP/UDP/ICMPv6 through the same relay, ICMPv6 Packet Too Big, AAAA for `vm-<name>`, v6 port mappings), the **built-in NAT table** with both directions of the operator's port mappings (a TCP connection into the guest, and a UDP association whose reply leaves through the mapped host port), external ICMP echo where the host grants a ping socket, and the isolation modes. The conduit speaks whichever wire this QEMU has — `dgram`, `stream`, or the legacy `socket,id=net0,fd=<n>` (stream framing) that Ubuntu 22.04's QEMU 6.2 has — and a QEMU with none of the three cannot start a machine at all, with the refusal naming what is missing. **A real guest ran on it** (`temp/vm-real-live.sh`): Alpine's own kernel took `10.177.0.16` from our DHCP, pinged the gateway, fetched a file from a host server through the relay's TCP, and pinged our IPv6 link-local | the unit and integration half runs anywhere: the relay's tests play the guest over a `socketpair`, which *is* the interface QEMU uses (`§4.9`). The guest's own stack ran too: `temp/vm-real-live.sh` boots Alpine under the host's QEMU 6.2 on the legacy conduit and drives its kernel — a DHCP lease, ICMP, a host TCP fetch, ICMPv6 and NDP — through the console API (`§13`) |
| the console drawn with `xterm.js` (`§5`) | the **socket, the cursors, the scrollback, `/ws/vm` and the view-only → Controls on gate** are all there; the renderer is a scrollback pane until `@xterm/xterm` is added to `frontend/package.json` | no new dependency was added without the operator asking for one; the renderer is one file |
| image upload with resume (`§2.4`) | the upload itself is real — the file's bytes are the request body, streamed to disk, with a determinate progress bar — but a **dropped connection restarts** rather than resuming at an offset | resume needs a chunked protocol; a plain raw body is what made the first version honest and useful |
| "add from a path" with the workspace picker (`§2.4`) | the API takes a path and the UI has a field for it; the **picker** is not wired | the picker is the V4 convenience |
| **graphical machines** (`§3.6`, V6) | **implemented**: a screen on **every** machine — `-device VGA,edid=on,xres=1280,yres=800` + `-device virtio-tablet-pci` + `-vnc unix:/tmp/vnc.sock,share=force-shared` — `harness-vm-display` (an RFB client for captures and input, a relay whose view-only gate is server-side), `GET /api/vms/{id}/screenshot`, `GET /api/vms/{id}/screen` (the guest's answer for both panes), `GET /ws/vm-vnc`, the four display tools under the VM switch gated on that answer, and the modal's tabs derived from it. Verified live (`temp/vm-vnc-live.sh`): a real QEMU 6.2's screen captured as PNG, and a viewer typing into a real Alpine guest — the guest's own `/tmp/vnc-marker` exists while the `/tmp/leak-marker` typed while view-only does not | V6 |
| the recipes as a **read-only shipped set** (`§7.1`) | **implemented further** (V7): the operator's recipe book — `POST`/`PATCH`/`DELETE /api/vm-recipes`, the id as the file's name, seeding once so a removal sticks, `GET /api/vm-architectures` for the picker, and the manager's create pane requiring a recipe | the request was explicit: *"Recipes should be a different modal dialog, and they are supposed to be defined by the user"* and *"when the user creates a new vm he needs to select a recipe"* |
| **a TPM** (`§3.7`) | **implemented** (V8): `tpm: false \| true` per definition, `swtpm` discovered where QEMU is and reported as a capability, `-chardev socket,id=chrtpm…` + `-tpmdev emulator…` + `-device tpm-tis,tpmdev=tpm0`, the emulator run as a process the manager owns with its state beside the machine's disk, the refusals (no `swtpm`, a guest whose bus has no `tpm-tis`), and the dialog's checkbox + footer toggle. Verified live (`temp/vm-tpm-live.sh`) | the request: *"Add tpm emulator support for x86_64 devices"* |
| snapshots in the UI (`§1.2`, V4) | not implemented; the API has no snapshot route | V4 |

Everything else in V1 and V2 is implemented as written: the three media kinds with their checksums and
their read-only storage, the target disk (overlay or empty), the boot order and its policy
(`-boot order=cd` with a medium, `order=c` without), uploaded firmware with a per-VM variable store, the recipes (closed schema, the
shipped set seeded once, and written by the operator since V7), the thirteen `vm_*` tools (the
console's three, `specs/vm-console-specs.md` §6), the tool
filtering at both points, and the media library's "in use by".

---

## 12. Open questions

1. **Whose VMs are they?** The spec says the workspace's. A session-scoped VM (each conversation its
   own machine) is the other coherent answer, and it is cheaper to isolate. *Lean: workspace, because
   a machine's state is shared work; `owner: workspace|session` could be a later field, not a v1 one.*
2. **`dgram`, `stream` or `socket`?** All three are fd-based unix sockets; `dgram` needs no framing and
   `stream` and the legacy `socket` are length-prefixed byte streams (and the latter is what every
   QEMU, including Ubuntu 22.04's 6.2, actually has). *Lean: `dgram` when `-netdev help` lists it,
   `stream` next, the legacy `socket,fd=` otherwise — and a binary with none of the three cannot start
   a machine, because there is no fallback (§4.6).*
3. **IPv6 in the guest.** Designed and implemented as stage V5 (§4.10): ULA + link-local addressing,
   RA/NDP, DHCPv6, AAAA, v6 flows through the same NAT table. What stays out is **NAT64/DNS64** — a
   v6-only guest on a v4-only host — because dual-stack avoids it. *Lean: keep NAT64 out until a
   deployment actually needs a v6-only machine.*
4. **UDP beyond DNS.** TCP relaying is straightforward; UDP flows (QUIC, mDNS, a game) need a
   per-flow timeouts and a NAT-ish identity. *Lean: UDP in V3 for DNS/NTP and explicit port forwards;
   the rest documented as unsupported until someone needs it.*
5. **Disk quotas.** A guest can fill the workspace's filesystem (the overlay grows). Do we enforce a
   cap (a qcow2 `size` is virtual, not physical), refuse to start past a percentage, or only warn?
   *Lean: warn in the UI at 80 % of the filesystem, and offer the disk's own `actual-size`.*
6. **Snapshot semantics vs running VMs.** `qemu-img snapshot` wants the disk quiet; a running VM's
   snapshot needs QMP (`savevm`/`blockdev-snapshot`). *Lean: snapshots of a stopped VM in V4, via QMP
   while running only if it proves reliable.*
7. **Images with their own kernel/initrd** (direct boot) versus firmware. Both are in the spec; the UI
   for `kind: kernel` needs two more file pickers. Acceptable, but the dialog grows.
8. **How far do recipes go?** The `expect`/`send` mini-script covers boot menus; a real answer file
   (Debian preseed, Alpine `answerfile`, cloud-init) is more robust but is per-distribution knowledge
   that ages. *Lean: ship `expect`/`send` with the answers we can verify, and prefer a distribution
   whose installer is genuinely unattended.*
9. **Where does the installer ISO live for a workspace that installs often?** One copy per item in the
   library is right; whether the *installed* system should then be promoted to a base image
   ("snapshot this VM into the library") is a natural next step the spec does not take — *Lean: out of
   scope for v1; the disk stays in the workspace, and promotion is a later `POST /api/vm-images` from
   a disk.*

---

## 13. What we measured on this host (for the record)

- **A real QEMU arrived mid-work**: QEMU **6.2** (Ubuntu 22.04's package) at `/usr/bin/qemu-system-x86_64`,
  with the Android SDK's `qemu-img`. Its `-netdev help` lists `socket hubport tap user l2tpv3` — **no
  `dgram` and no `stream`** — which is exactly the case §4.0's legacy `socket,fd=` row exists for, and
  it is why the conduit now has three backends. An **Alpine virt ISO** and a Raspberry Pi OS image are
  in `temp/os-images/` (uncommitted).
- **No `/dev/kvm`** — the `kvm`/`kvm_amd` modules are loaded, but the container has no device node,
  and the harness's user is not in any `kvm` group. KVM is therefore unavailable *here* even with
  QEMU installed; TCG is the path this container could exercise.
- **This host has IPv6 but only link-local**: `::1` on `lo` and `fe80::/64` on the physical and virtual
  interfaces, with **no global address and no default v6 route**. So the v6 stack can be exercised here
  against `::1` and against the relay itself (a fake guest, `temp/vm-socket-live.sh`), but a guest
  reaching an IPv6 website needs a host with global v6. `ping_group_range` is `65534 65534`, which
  excludes the harness's user's group, so an external `ping` (v4 and v6 alike) is counted as
  unavailable on this machine — the counter the UI shows.
- **No `/dev/net/tun`** — which the socket conduit does not need: it was the TAP design that made this
  container unable to run a VM network at all. With an fd-based netdev the conduit is a `socketpair`, so
  the relay's own half (codec, DHCP, ARP, the TCP/UDP relay, port mapping, isolation) is exercised here
  by a scripted guest (§4.9) **and live** by a fake guest (`temp/vm-guests/fake-qemu.py`).
- **KVM works, and getting there found a real bug in the sandbox's writable tier.** `kvm_amd`+`kvm` are
  loaded and `/dev/kvm` is `crw-rw----+ root kvm` with a uaccess `user:operator:rw-` ACL, so the harness
  detects it (`kvm: true`). It first looked like the sandbox could not open a bound device node at all
  (*"Could not access KVM kernel module: Permission denied"*, and even `/dev/full` failing): the
  wrapper covers `/dev` with a tmpfs from a **user namespace** and binds the device into it. That
  diagnosis was wrong — it was taken from inside *another* sandbox (the session's own), where the
  nested namespaces really do break a second bind. The actual cause was one predicate in
  `landlock::restrict_all`: the writable tier was filtered with `is_dir() || is_file()`, and a
  character device is neither, so **every bound device node was dropped from the ruleset** — the node
  was at the right path and denied on open. The filter is now "does it exist" (`writable_node`), the
  fixture that hid it (regular files standing in for device nodes) is joined by a test against the
  host's real `/dev/kvm` (`a_real_device_node_is_granted_not_just_a_regular_file`), and the same bug
  was why a GPU render node would have been bound and unusable. With it fixed a real guest runs on
  `-accel kvm` with the whole network stack (`temp/vm-real-live.sh`, `accel kvm` in the status), and
  the graphical probe runs on KVM too (`temp/vm-vnc-live.sh`).
- **A machine created with the default `--database-dir` could not start** (reported by the operator: an
  Ubuntu 24.04 mini machine went `failed` with no explanation). Two findings, one behind the other:
  the *reason* was in the status all along (`the machine exited with exit status: 1; the last output
  was: …`) and the modal showed only the `failed` chip — the dialog now shows the note, the row and the
  pane, and the browser probe `temp/vm-failure-ui-live.sh` pins it; and the *cause* was that
  `QemuSettings::new` kept the root as given, so with the default relative `temp/harness-db` QEMU was
  handed `-drive file=temp/harness-db/vm-images/…` and — running sandboxed with the **workspace** as its
  working directory — answered `Could not open '…': No such file or directory`. Every path the manager
  derives is now absolute (`harness-qemu` `a_relative_database_root_still_names_absolute_paths`), and
  `temp/vm-relpath-live.sh` starts a machine from the operator's own ISO under a relative root and
  checks the running QEMU's argv from `/proc` — every `-drive` absolute. Worth recording separately:
  **the Ubuntu mini ISO draws on the *graphical* console** (`temp/vm-noble-live.sh` captures GNU GRUB's
  "Choose an Ubuntu version to install" at 720x400 with `display: vnc` while the serial console stays
  empty), so a serial recipe for that media looks like a broken machine; `Screen: VNC` in the dialog is
  one click on a stopped machine.
- **A Raspberry Pi image: the harness supports it now, with a machine profile of its own.** The Pi is the
  case where an architecture's shape and a board's shape differ: `raspi3b` is **aarch64**, whose `virt`
  machine has PCI, virtio disks, a virtio NIC, a screen and a 9p share — and the board has none of them.
  So `platform::machine_profile(machine, arch)` answers per **board**: a Pi takes an **SD card**
  (`-drive if=sd`), a **USB NIC** (`-device usb-net`), **no screen** (its status says `serial`, and no VNC
  socket is opened), no TPM and no share (`share_support_for`/`tpm_support_for` refuse both by name,
  because `virtio-9p-pci` and `tpm-tis` hang off the PCI bus it has not), a target disk rounded up to a
  **power-of-two GiB** (`platform::sd_card_size_gb`), and its **own firmware**: `pifirmware::extract`
  reads `kernel8.img`, the board's `.dtb` and `cmdline.txt` out of the image's FAT boot partition (MBR +
  FAT16/32, long file names included — the device trees are stored under long names, so the 8.3 aliases
  like `BCM271~3.DTB` are useless) and the manager writes the first two into the machine's runtime
  directory for `-kernel`/`-dtb`, with `-append` set to the image's own command line with its console
  moved from the Pi's mini UART (`console=serial0`, which QEMU does not wire) to the PL011 it does
  (`pi_cmdline`). Everything else keeps the shape it had: `q35`/`virt`/`pseries` and the rest are still
  PCI, virtio-blk, virtio-net-pci, VGA and a share.
  - **Measured, and the measures corrected two assumptions.** (1) The plain-B device tree
    (`bcm2710-rpi-3-b.dtb`) **hangs** a 6.18 trixie kernel under QEMU 6.2 — banner, then nothing until the
    board's watchdog resets it, a boot loop of six lines a pass — where the **B+** tree
    (`bcm2710-rpi-3-b-plus.dtb`) is what boots, so the candidates for `raspi3b` try the B+ first.
    (2) The card's size matters more than "a power of two": a **2 GiB** card gives
    `mmc1: Timeout waiting for hardware interrupt` and never reaches the rootfs, where **8 GiB** boots —
    so a Pi machine's disk is the next power of two GiB **above** the image's needs (the operator's
    `disk_gb` is a floor; 8 GB for a ~2 GiB image).
  - **The image matters too.** `2026-09-15-raspios-trixie-arm64.img` (kernel 6.18) boots to the banner and
    then **panics** under QEMU 6.2's `raspi3b` (`Kernel panic - not syncing: Oops: Fatal exception in
    interrupt`). `2023-05-03-raspios-bullseye-arm64-lite.img` (kernel 6.1, the era of QEMU 6.2) boots:
    after the usual QEMU-raspi warnings (`raspberrypi-exp-gpio … Failed to get GPIO`, `bcm2835-power …
    ASB register ID returned 0x00000000`) the guest mounts its rootfs, runs
    `Resizing root filesystem...` and `Generating SSH keys...`, and comes up. **A Pi is emulated** on a
    host without `/dev/kvm` for aarch64, so its first boot is minutes of wall clock, not seconds.
- **KVM was chosen for foreign architectures, and QEMU refused the whole machine.** Testing the Pi image
  on this x86_64 host surfaced it: an **aarch64** machine was started with `-accel kvm` and QEMU answered
  `qemu-system-aarch64: invalid accelerator kvm` — so every non-native recipe (`alpine-3-aarch64`,
  `debian-13-arm64-netinst`, `riscv64-virt`) failed on any host where `/dev/kvm` opens. KVM virtualizes
  the **host's** CPU: `kvm_can_run` now allows only the host's own architecture (plus 32-bit x86 on
  x86_64, and 32-bit ARM on aarch64); everything else is emulated, and a deployment that pinned
  `--vm-accel kvm` is refused with a sentence naming the host and `--vm-accel auto` instead of QEMU's
  terse line.
- **A guest was installed onto its own disk, booted from it, and shown on both panes**
  (`temp/vm-install-live.sh` + `temp/vm-install-show.sh` + `temp/vm_install_ui_probe.py`, real QEMU 6.2
  under KVM, the default *relative* database dir): the Alpine virt ISO booted as an installer, the
  install was driven **over the console API** (login on `ttyS0`, a marker written into `/etc`, the
  release mirror added — the live ISO's only repository is the CD-ROM, so `setup-disk` stops with
  `unable to select packages: syslinux` until the mirror is added — then `setup-disk -m sys /dev/vda`,
  ~10 minutes for 91 MiB), the machine was stopped, and it booted its disk with the medium still
  attached (`order=cd`)
  with **no CD-ROM**: the running system read its marker back (`installed-on-disk`, `Linux
  6.12.110-0-virt`, `3.21.8`) and took `10.177.0.16` from our DHCP **by itself** once its
  `/etc/network/interfaces` was written and `networking` put in the boot runlevel. In Chromium, the
  machine manager showed it running with the **Screen** tab live (noVNC on a 1024x768 framebuffer
  showing the guest's own VGA console) and the **Console** tab answering a typed
  `cat /etc/vm-installed-marker` (`temp/vm-install-live/{pane-screen,pane-console}.png`).
- **A real guest kernel ran end to end** (`temp/vm-real-live.sh`): the harness started a machine with
  the host's QEMU 6.2 and the Alpine virt ISO on the **legacy `-netdev socket,id=net0,fd=<n>`** conduit
  (a `SOCK_STREAM` socketpair, QEMU's 4-byte length framing), and drove the guest over the serial
  console through the harness's own console API. Observed on the guest's console, printed by the guest
  itself: `udhcpc: lease of 10.177.0.16 obtained from 10.177.0.1, lease time 86400`; `inet
  10.177.0.16/16 scope global eth0`; `ping -c 2 10.177.0.1` → `2 packets transmitted, 2 received, 0%
  packet loss` (our relay's ICMP); `wget -qO- http://<host>:<port>/hello.txt` → `hello-through-the-relay`
  (our relay's mini-TCP carrying a real kernel's HTTP); `inet6 fe80::…/64 scope link`; `ping6 -c 2
  fe80::5054:ff:fe00:1%eth0` → `2 received` (our ICMPv6 echo). The machine's status reported
  `network: socket`, `ip 10.177.0.16`, `ip6 fe80::…`, `ra_sent: 1`, `icmp_replies: 2`,
  `icmp6_replies: 2`, `tcp_flows: 1`. A legacy QEMU with a real guest, no `/dev/net/tun`, no
  `CAP_NET_ADMIN`, no root.
- **The framing was also checked against QEMU alone** (`temp/qemu62-check/probe2.py`): with the same
  `socket,fd=` argv, QEMU wrote length-prefixed frames to the harness's end — a DHCP DISCOVER
  (`length=342 … ethertype=IPv4 proto=17`), a Router Solicitation (`dst=33:33:00:00:00:02`), a Neighbor
  Solicitation (`dst=33:33:ff:…`) and MLD frames — which is §4.0's legacy row, confirmed byte for byte.
- `slirp4netns` and `socat` exist, which is useful for *comparing* our relay's behaviour with slirp's
  (a `slirp4netns`-style harness), though the relay's own tests need neither: the conduit is a
  `socketpair` and a scripted guest is the peer (§4.9).
- **The conduit was accepted live, end to end, with no QEMU at all** (`temp/vm-socket-live.sh`): the
  real server ran with the socket conduit and a **fake guest** — a Python stand-in for
  `qemu-system-<arch>` that answers `-netdev help` with `dgram`, parses
  `-netdev dgram,id=net0,local.type=fd,local.str=12` out of its own argv, opens the inherited descriptor
  and speaks Ethernet. Observed: the machine started on `network: socket` with `ip 10.177.0.16`; its
  **ARP request was answered** by the relay (`our-mac=52:54:00:00:00:01 sender-ip=10.177.0.1`); its
  **DHCP DISCOVER was offered** the leased address (`server=10.177.0.1 yiaddr=10.177.0.16`); and a
  **UDP exchange with a real host echo server** crossed the conduit both ways
  (`payload=echo:ping-from-the-guest`). The **IPv6 half ran in the same live session**: a Router
  Solicitation was answered with an RA (`flags=0xc0`, `mtu=1500`, `prefix=fd10:177::`), DHCPv6
  advertised and then replied with `fd10:177::1000` (which the status reported as `ip6`), a Neighbor
  Solicitation for the gateway's ULA (`fd10:177::1`) was answered with an advertisement from that
  address, and a **UDPv6 exchange with a real host server on `::1`** crossed the conduit both ways
  (`payload=echo:ping6-from-the-guest`) — with both associations in the same NAT table
  (`nat: {total: 3, udp: 3, outbound: 2, inbound: 1}`) and the counters `ra_sent: 1, ns_answered: 1,
  na_sent: 1`. No QEMU, no `/dev/net/tun`, no `CAP_NET_ADMIN`, no root — and the descriptor was
  inherited **through the sandbox wrapper**, whose `--pass-fd` verified it.
- **The earlier stub-based acceptance also ran** (`temp/vm-live.sh`, then
  `temp/vm-stub-live.sh` with stub `qemu-system-x86_64`/`qemu-img` binaries): the VMs switch in the
  shipped bundle's settings dialog, the Tool box's two buttons (disabled with the backend's no-QEMU
  sentence on an empty `--qemu-dir`, alive with the stubs), a base disk adopted from a host path, the
  target disk created inside the workspace by the real `qemu-img` argv, a machine started as a
  sandboxed process whose own argv was the golden command line, Stop/Start driven from the manager's
  row, the console view-only until the toggle, the library's three sections and its `used by`, and the
  machine's process **refused a write outside the workspace** — the sandbox in force. What is left for
  a host with QEMU is the *guest* half: a real installer writing a real target disk.
- **The pieces the request adds are all host-independent and testable here**: the media library (three
  kinds, read-only storage, checksums), the target disk as a `qemu-img` artifact, the boot order and
  its argv goldens, the firmware pair with a per-VM vars copy, and the recipe schema
  — none of them needs QEMU to be *exercised*, which is why V1's media work can land and be tested in
  this container even though its end-to-end acceptance cannot.
- The pieces the feature reuses are all in place: the sandbox wrapper with the device-bind list and
  its `pidfd` die-with-parent watch (`harness-sandbox-exec`), the runtime-dir lifetime and boot sweep
  (`display_backend::sweep_runtime_dirs`), the per-workspace switch plumbing
  (`Workspace.desktop`/`desktop_geometry`/`gpu`), the lazy viewer import
  (`DesktopModal.jsx`) and the websocket relay pattern (`/ws`, `/ws/vnc`).
- **A TPM came out of a host with no `swtpm` installed, and found a real guest bug of its own.** The
  packages `swtpm` 0.6.3, `swtpm-tools` and `libtpms0` (jammy) were fetched with `apt-get download` and
  **extracted into `temp/swtpm-pkgs/root`** (no root on this host), reached the manager through
  `--qemu-dir` beside a symlink to the host's QEMU, and run by a small wrapper that sets
  `LD_LIBRARY_PATH` — the extracted `swtpm` needs `libswtpm_libtpms.so.0` from
  `…/usr/lib/x86_64-linux-gnu/swtpm`, which an extraction into a non-system prefix does not find by
  itself. Measured, with `temp/vm-tpm-live.sh`:
  - `swtpm socket --tpm2 --tpmstate dir=<dir> --ctrl type=unixio,path=<sock> --terminate` starts happily
    with an **empty** state directory and creates `tpm2-00.permall` (1315 bytes) on first use — no
    `swtpm_setup` step is needed — and `--terminate` really does end it: after QEMU was killed the
    emulator was gone, and its pidfile with it;
  - QEMU 6.2 accepts `-chardev socket,id=chrtpm,path=… -tpmdev emulator,id=tpm0,chardev=chrtpm
    -device tpm-tis,tpmdev=tpm0` on `q35` and builds the guest's `TPM2` ACPI table;
  - **the guest has to have a driver, and the obvious live ISO does not**: `alpine-virt` (kernel
    `6.12.1-3-virt`) has **no TPM support at all** — `/lib/modules/…/kernel/drivers/char/tpm/` does not
    exist and `modprobe tpm_tis` answers *"module tpm_tis not found in modules.dep"* — so the guest sees
    QEMU's ACPI table and nothing else. Alpine's **standard** ISO (`6.12.1-3-lts`) has them:
    `tpm_tis MSFT0101:00: 2.0 TPM (device-id 0x1, rev-id 1)`, `/sys/class/tpm/tpm0` with
    `tpm_version_major` = 2. (Alpine's `tpm2-tools` also needs the `tpm2-tss-tcti-device` subpackage for
    `-T device:/dev/tpm0`, since a live ISO has no resource-manager daemon to talk to.)
  - through that guest, a real TPM command crosses the whole path: `tpm2_pcrread -T device:/dev/tpm0
    sha256:0` → `0 : 0xE21B703E…`, and an NVRAM index the guest defines and writes (`harness!`) reads
    back with the same eight bytes **after the machine is stopped and started** — the state file grew
    1315 → 1362 bytes on the way out, which is the disk-resident state `§3.7` says a machine keeps.
- **The Ubuntu "26.04 mini ISO" is bionic, and the netboot image needs three things to install
  unattended** (the operator's `temp/os-images/ubuntu.26.04-mini.iso`): its `.disk/info` says
  `Ubuntu 18.04 "bionic" - amd64 (20101020ubuntu543.19)`, its initrd's `/etc/lsb-release` says
  `DISTRIB_RELEASE=18.04`, its kernel is `4.15.0-156-generic`, and it is byte-for-byte the file at
  `archive.ubuntu.com/ubuntu/dists/bionic-updates/main/installer-amd64/current/images/netboot/mini.iso`
  (80,740,352 bytes) — while **26.04 ("resolute") publishes no `mini.iso` at all**, only
  `ubuntu-26.04-live-server-amd64.iso` (2.9 GB; `dists/26.04/Release` is a 404, `dists/resolute/Release`
  is not). `temp/ubuntu-auto-iso.sh` rebuilds it with genisoimage into a preseeded copy
  (`ubuntu-bionic-mini-auto.iso`, same El Torito layout, same root-level isolinux chain) with two
  changes: `/preseed.cfg` **appended to the initrd**, and a real timeout in `isolinux.cfg`. What the
  image itself taught us:
  - **its boot menu never times out**: `isolinux.cfg` ends with `prompt 0` + `timeout 0`, and in
    syslinux `TIMEOUT 0` means "never", not "at once" — a screenshot of the stock ISO at 90 s is
    byte-identical to one at 30 s, so an operator who boots it and walks away gets an installer that
    waits forever (and the harness's VNC relay is view-only, so nothing can press ENTER for it);
  - **`/preseed.cfg` inside the initrd is the mechanism this image has** (d-i's
    `S30initrd-preseed`: `if [ -e /preseed.cfg ]; then preseed_location file:///preseed.cfg`): it needs
    no kernel-cmdline edit at all, and unlike `preseed/file`/`preseed/url` it cannot fail to be fetched;
    the cmdline only gained `auto=true priority=critical console=tty0 console=ttyS0,115200n8` so the
    installer is unattended and talks on the tty the Console pane reads;
  - **the mirror matters**: `azure.archive.ubuntu.com` answers this host 24× faster than
    `archive.ubuntu.com` (12.6 MB/s vs 0.5 MB/s) but **404s the `debian-installer` udeb trees**, so the
    install stops at *"[!!] Download installer components — the installer failed to download a file from
    the mirror"*; `de.archive.ubuntu.com` carries them and the install proceeds;
  - **bionic's d-i refuses a short password with a *critical* question**: `passwd/root-password` of six
    characters ("ubuntu") raises *"You entered a password that consists of less than eight characters…
    Use weak password? <Go Back> <Yes> <No>"*, which stops an otherwise unattended install until someone
    answers — and on a serial console newt wants **CR** (`\r`): a `\n` sent through the console API is
    accepted by the API and ignored by the dialog. Answering it (LEFT to `<Yes>`, then CR) sent the run
    on through the udebs, the network, the partitioning and into the base system's package validation,
    with the target disk growing past 230 MiB — the shape to expect from an *18.04* netboot install, and
    the reason the preseed's password should be longer than eight characters.
- **The VNC pane's keyboard was dead, and the reason was a message the relay did not know.** A browser
  does not type in RFB's plain `KeyEvent`: QEMU advertises the pseudo-encoding for its **extended key
  event** and noVNC prefers it, so every keystroke arrived as client message type **255** — and the relay
  knew only types 4/5/6, so its first look at a real keypress hit a length it could not compute. By design
  that makes the gate go *blind* (it forwards the rest verbatim rather than desyncing) and the operator's
  typing was lost. Measured in the browser, with the frames the page put on the wire counted by type:
  `{82: 1, 1: 2, 0: 1, 2: 1, 3: 5, 6: 1, 5: 3, 255: 78}` — the 78 twelve-byte `255`s are the keys,
  byte-for-byte `ff 00 00 01 00 00 00 72 00 00 00 13` for `r` — and the relay now parses them, gates
  them like any input, and **rewrites them into the plain eight-byte `KeyEvent`** (`4, down, 0, 0,
  keysym`). That last step was measured, not assumed: with the relay forwarding the extended form
  verbatim, the harness's own debug log said `0 dropped` for all 82 of them and the guest's console
  stayed empty, while the *same* viewer typing plain `KeyEvent`s left its marker on the guest's
  filesystem — QEMU 6.2's server took the extended events and the guest never saw a keystroke.
  A second, quieter fault sat behind it: the gate is **per connection** (its control watcher is born
  `false` for every websocket, because a new viewer is a new client), and the viewer only sent
  `{"control":true}` when the operator *flipped* the toggle — so a pane opened while the controls were
  already on (taking control on the **Console** tab, which is one toggle for both panes, then switching to
  *Screen*) was view-only on the harness's side however drivable it looked. The viewer now asserts its
  current state on connect, focuses noVNC's surface when control is taken, and is focusable. `temp/vm-vnc-input-live.sh` + `temp/vm_vnc_input_probe.py` reproduce the operator's path in
  real Chromium (take control on the Console tab → open the Screen → click the surface → type), and the
  proof is the guest's **own** framebuffer: after the guest had reached its login prompt (waited for on
  the serial console, so nothing else is drawing), the browser logs in as `root` and types
  `echo VNC-KEYBOARD-OK > /dev/tty1`, and the marker appears on the guest's screen
  (`temp/vm-vnc-input/guest-after-typing.png`) — keystrokes, ENTER, the shell and its redirection all
  crossed noVNC, the relay and QEMU. The fix is three lines of intent: the viewer asserts its current
  control state **on connect** (and still on every toggle), it focuses noVNC's surface when control is
  taken (noVNC sends a key only while its canvas has focus), and the surface is focusable.
