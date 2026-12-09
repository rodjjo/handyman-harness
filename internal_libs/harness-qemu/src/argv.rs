//! The QEMU command line: ours, never the user's (`specs/qemu-vms-specs.md` §3.2).
//!
//! An operator (or an agent) configures **fields**; this module turns them into the argv. Everything
//! the machine gets is named here and nothing else: `-nodefaults -no-user-config -display none` mean
//! no implicit NIC, no VGA, no host USB tablet, and the operator's own `~/.qemu` config cannot change
//! how a machine runs.
//!
//! The two shapes worth reading twice are the boot order (`-boot order=cd` for a machine with an
//! installation medium attached: the target disk first, the medium as the fallback, §1.4) and the
//! firmware (a per-VM copy of the UEFI variable store, §1.5).

use std::path::PathBuf;

use crate::definition::{SHARE_TAG, VmDefinition};
use crate::platform;

/// The screen mode every machine's video device advertises as **preferred**, in pixels (`§6.2`).
///
/// 1280x800 is the smallest mode that fits a modern desktop and the machine dialog's maximized pane
/// without shrinking it; a guest whose own driver picks the mode comes up at this size, and the viewer
/// scales it (up as well as down) to whatever room the pane has.
pub const DESKTOP_WIDTH: u32 = 1280;
pub const DESKTOP_HEIGHT: u32 = 800;

/// Where a machine's firmware came from and which shape it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwarePlan {
    /// A UEFI pair: code read-only, and this machine's own copy of the variable store.
    Uefi {
        /// The code file (read-only).
        code: PathBuf,
        /// The per-VM variable store (read-write).
        vars: PathBuf,
    },
    /// A plain BIOS image, handed to QEMU as `-bios`.
    Bios {
        /// The BIOS file.
        code: PathBuf,
    },
}

/// How the machine reaches the network: always the harness's conduit (`§4.5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPlan {
    /// **Our conduit** (§4.5): the harness's end of a unix `socketpair`, handed to QEMU as an
    /// inherited descriptor, one **datagram per Ethernet frame** (`-netdev dgram`).
    Dgram {
        /// The inherited descriptor.
        fd: i32,
    },
    /// The same conduit over a byte stream, with QEMU's own framing — a 4-byte big-endian length and
    /// then the frame (`-netdev stream`), for a QEMU without `dgram` (§4.0).
    Stream {
        /// The inherited descriptor.
        fd: i32,
    },
    /// The same **stream** conduit through the legacy backend every QEMU has
    /// (`-netdev socket,id=net0,fd=<n>`), for a distribution QEMU too old for `dgram`/`stream` —
    /// Ubuntu 22.04's 6.2, for instance. The wire is identical to [`NetworkPlan::Stream`]; only the
    /// spelling and the netdev's own name differ (`§4.5`).
    Socket {
        /// The inherited descriptor.
        fd: i32,
    },
}

/// A Raspberry Pi machine's own firmware (`§13`), read out of the image's FAT boot partition by the
/// manager and written somewhere QEMU can read it.
///
/// It is not a [`FirmwarePlan`]: that one is *firmware the library holds* (a BIOS or a UEFI pair) and
/// QEMU is told which device to load it into. This one is **the guest's own**: the card's boot process
/// belongs to the Pi's firmware, so QEMU is handed the kernel image and the device tree as files and
/// the guest's own command line as `-append` — which QEMU only accepts *beside* a `-kernel`, and
/// without which a Pi boots silently (its `cmdline.txt` names the mini UART, which QEMU does not wire).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiFirmwarePlan {
    /// The kernel the firmware loads (`kernel8.img`), written into the machine's runtime directory.
    pub kernel: PathBuf,
    /// The board's device tree (`bcm2710-rpi-3-b.dtb`), beside it.
    pub dtb: PathBuf,
    /// The command line to append: the image's own, with its console put where the harness can hear it.
    pub cmdline: String,
}

/// Everything the argv builder needs, resolved by the manager.
#[derive(Debug, Clone)]
pub struct LaunchRequest<'a> {
    /// The machine.
    pub definition: &'a VmDefinition,
    /// The binary that runs this architecture (`qemu-system-x86_64`).
    pub binary: String,
    /// The accelerator: `kvm` or `tcg`.
    pub accel: String,
    /// The `-cpu` model QEMU is handed, when the plan names one. The manager sets `host` for a
    /// **KVM-accelerated** machine — the host's own CPU, virtualization extensions included — and
    /// leaves it `None` for an emulated one, which keeps QEMU's own default model
    /// (`specs/qemu-vms-specs.md` §0.2).
    pub cpu: Option<String>,
    /// The target disk inside the workspace.
    pub disk: PathBuf,
    /// The SD card's format for a Pi board: the disk is handed to `-drive if=sd` with this instead of
    /// the virtio disk's own ([`crate::definition::VmDefinition::disk_format`]). `None` for every other
    /// board, whose disk is virtio-blk.
    pub sd_format: Option<String>,
    /// The installation image and its format, when the machine is installing.
    pub installer: Option<(PathBuf, String)>,
    /// The **shared folder** (`§3.8`), resolved to its absolute path inside the workspace by the
    /// manager (which also creates it). QEMU is handed the absolute path: the definition keeps the
    /// relative one so the workspace can move.
    pub share: Option<PathBuf>,
    /// The firmware, already resolved (and already copied per VM, for UEFI).
    pub firmware: Option<FirmwarePlan>,
    /// A **Pi** board's own kernel, device tree and command line (`§13`), already read out of the
    /// image's boot partition and written where QEMU can open them.
    pub pi_firmware: Option<PiFirmwarePlan>,
    /// The network.
    pub network: NetworkPlan,
    /// `<db>/runtime/vm/<short>/`: where the machine's log and its private `/tmp` live.
    pub runtime_dir: PathBuf,
    /// The path **QEMU** sees for its serial console. It is not the harness's path: inside the
    /// sandbox the only writable place outside the workspace is the machine's own `/tmp`
    /// (`<runtime>/tmp`, bound at `/tmp`), so QEMU creates `/tmp/console.sock` and the harness reaches
    /// the same socket at `<runtime>/tmp/console.sock` (`specs/qemu-vms-specs.md` §3.4).
    pub console_socket: PathBuf,
    /// The path QEMU sees for QMP (same rule as [`LaunchRequest::console_socket`]).
    pub qmp_socket: PathBuf,
    /// The path for the machine's **second** QMP monitor: the one the console's event watcher owns.
    /// QEMU's control chardev serves one client at a time, so the input path keeps the first and a
    /// guest's `RESET` — how a reboot is noticed at all — arrives on this one (`§5.3`).
    pub events_socket: PathBuf,
    /// The path QEMU sees for a graphical machine's VNC server (`/tmp/vnc.sock`), or `None` for a
    /// headless one: a serial-only machine gets no video device, no pointer and no screen socket
    /// (`§6.2`).
    pub vnc_socket: Option<PathBuf>,
    /// The path QEMU sees for an emulated TPM's control socket (`/tmp/swtpm.sock`), or `None` for a
    /// machine without one.
    ///
    /// The emulator itself is **not** QEMU's: the harness runs `swtpm` (`§3.7`) and QEMU reaches it as
    /// an ordinary chardev, which is why the definition's field has to be resolved into a plan before
    /// the argv can be written.
    pub tpm_socket: Option<PathBuf>,
}

/// What the manager hands to the sandbox wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The program to run (`qemu-system-x86_64`).
    pub program: String,
    /// Its arguments, in order.
    pub args: Vec<String>,
    /// The serial console's socket.
    pub console_socket: PathBuf,
    /// The QMP socket (status, graceful shutdown).
    pub qmp_socket: PathBuf,
    /// The QMP socket the event watcher owns (`§5.3`).
    pub events_socket: PathBuf,
}

/// Build the command line.
pub fn build(request: &LaunchRequest<'_>) -> Result<LaunchPlan, String> {
    let vm = request.definition;
    // What this **board** can carry, as opposed to what its architecture usually can (`§1.1`): a
    // Raspberry Pi is the case that made the difference matter — aarch64 has PCI, a Pi board has none.
    let profile = platform::machine_profile(&vm.machine, &vm.arch);
    if vm.cpus == 0 {
        return Err("a machine needs at least one CPU".to_string());
    }
    if vm.cpus < profile.min_cpus {
        return Err(format!(
            "a '{}' machine needs at least {} CPUs and this one asks for {} (QEMU's own minimum for the \
             board, and it refuses the start below it)",
            profile.machine, profile.min_cpus, vm.cpus
        ));
    }
    if vm.memory_mb < 64 {
        return Err(format!("{} MiB is too little memory for a machine (64 MiB minimum)", vm.memory_mb));
    }
    if profile.sd_card && request.installer.is_some() {
        return Err(format!(
            "a '{}' machine has no CD-ROM drive: a Pi image is written to its SD card, not installed from \
             media, so an installation medium cannot be attached to it",
            profile.machine
        ));
    }
    if profile.firmware_from_disk && request.pi_firmware.is_none() {
        return Err(format!(
            "a '{}' machine boots the kernel and device tree inside its own image, and neither was read: \
             the disk is not a Raspberry Pi image, or its boot partition is not readable",
            profile.machine
        ));
    }
    let console_socket = request.console_socket.clone();
    let qmp_socket = request.qmp_socket.clone();
    let events_socket = request.events_socket.clone();

    let mut args: Vec<String> = Vec::with_capacity(32);
    // A tiny local macro keeps the argument list readable: every value is pushed as one argument, in
    // order, so the golden tests can assert the whole command line.
    macro_rules! arg {
        ($value:expr) => {
            args.push($value.to_string())
        };
    }

    // The machine and its resources.
    arg!("-machine");
    arg!(format!("{},accel={}", vm.machine, request.accel));
    arg!("-m");
    arg!(vm.memory_mb);
    arg!("-smp");
    arg!(vm.cpus);
    // The CPU, when the plan names one: `-cpu host` on KVM is what gives the guest the host's own
    // instruction sets (fast, and the AVX-era features a `qemu64` default hides) **and** the
    // virtualization extensions — `vmx`/`svm` — that a guest needs to run machines of its own
    // (`specs/qemu-vms-specs.md` §0.2). A board whose CPU QEMU pins (a Raspberry Pi) is never given it,
    // and an emulated machine keeps QEMU's default: `host` is a KVM-only spelling.
    if let Some(cpu) = &request.cpu {
        arg!("-cpu");
        arg!(cpu.clone());
    }
    arg!("-name");
    arg!(format!("handyman-harness:{}", vm.id));

    // The target disk: the machine's own, created in the workspace (§1.2). On a Pi board it is an **SD
    // card** — the machine has no virtio-blk and no PCI bus to hang one on — and on every other board
    // it is the virtio disk the harness has always attached.
    arg!("-drive");
    arg!(match &request.sd_format {
        Some(format) => format!("file={},if=sd,format={format}", request.disk.display()),
        None => format!("file={},if=virtio,format={}", request.disk.display(), vm.disk_format),
    });
    // The installer, read-only, while the machine is installing (§1.4).
    if let Some((iso, format)) = &request.installer {
        arg!("-drive");
        arg!(format!("file={},media=cdrom,readonly=on,format={format}", iso.display()));
    }
    // The **shared folder** (`§3.8`), when the machine offers one: 9p over virtio, read-write, the
    // guest mounting it by its tag. `-virtfs` is QEMU's own shortcut for `-fsdev` + `-device
    // virtio-9p-pci`; `security_model=none` means the guest's access is the *operator's* access on the
    // host (QEMU runs as them, under the sandbox, with a write grant for this one directory), and
    // `multidevs=remap` keeps devices of a shared tree from colliding in the guest.
    if let Some(share) = &request.share {
        // …where there is a PCI bus for the device (`§3.8`): a Pi board has none, and the manager
        // refuses a share for one before the argv is ever built.
        if profile.pci {
            arg!("-virtfs");
            arg!(format!(
                "local,path={},mount_tag={},security_model=none,multidevs=remap",
                share.display(),
                SHARE_TAG
            ));
        }
    }
    // The boot order, always explicit, and a **fixed policy** (`§1.4`): the target disk first, the
    // installation medium as the fallback when one is attached. An empty disk has nothing to boot and
    // the BIOS falls through to the CD; an installed one boots and the medium is never consulted —
    // which is what makes marking a machine "installed" unnecessary. (`order=d,once=d` was the opposite:
    // it boots the CD, and the order it reverts to is the CD as well, so the same machine installed
    // again and again.) A Pi board has no BIOS to order anything: its firmware — and so the `-kernel`
    // below — is what boots, and no `-boot` is written for it.
    if !profile.firmware_from_disk {
        arg!("-boot");
        arg!(if request.installer.is_some() { "order=cd" } else { "order=c" });
    }

    // The firmware, from the definition and never from a default QEMU picked (§1.5).
    match &request.firmware {
        Some(FirmwarePlan::Uefi { code, vars }) => {
            arg!("-drive");
            arg!(format!("if=pflash,format=raw,readonly=on,file={}", code.display()));
            arg!("-drive");
            arg!(format!("if=pflash,format=raw,file={}", vars.display()));
        }
        Some(FirmwarePlan::Bios { code }) => {
            arg!("-bios");
            arg!(code.display());
        }
        None => {}
    }

    // A **Pi board's own firmware** (`§13`): the kernel and the device tree out of the image's FAT boot
    // partition, and the image's own command line. QEMU loads the kernel itself instead of running a
    // firmware that would find one — which is the only way `-append` is accepted at all — and without
    // the console rewritten in that line the guest boots silently (its `cmdline.txt` names the mini
    // UART, which QEMU does not wire).
    if let Some(pi) = &request.pi_firmware {
        arg!("-kernel");
        arg!(pi.kernel.display());
        arg!("-dtb");
        arg!(pi.dtb.display());
        arg!("-append");
        arg!(pi.cmdline.clone());
    }

    // The network: our tap when there is one, QEMU's user-mode network otherwise.
    match &request.network {
        NetworkPlan::Dgram { fd } => {
            // §4.5: the whole network is one inherited descriptor, and QEMU names no address of its
            // own — one datagram is one Ethernet frame in both directions. The option is **`local`**,
            // not `addr`: QEMU's datagram backend names its two endpoints `local`/`remote`
            // (`NetdevDgramOptions`, and `net/dgram.c` refuses `remote` beside `local.fd` — a
            // connected socketpair needs neither), where the stream backend's single endpoint is
            // `addr`. Spelling it `addr` here made every machine fail on QEMU 7.2+ with
            // *"Parameter 'addr' is unexpected"*, which is the version that first has `dgram`.
            arg!("-netdev");
            arg!(format!("dgram,id=net0,local.type=fd,local.str={fd}"));
        }
        NetworkPlan::Stream { fd } => {
            // The same conduit where `dgram` is unavailable: QEMU's own 4-byte length framing.
            arg!("-netdev");
            arg!(format!("stream,id=net0,addr.type=fd,addr.str={fd}"));
        }
        NetworkPlan::Socket { fd } => {
            // The legacy spelling of the same stream conduit (`-netdev socket`), which is what a QEMU
            // older than 7.2 has: the fd is a connected stream socket and QEMU frames the frames with
            // a 4-byte length, exactly as its `stream` backend does.
            arg!("-netdev");
            arg!(format!("socket,id=net0,fd={fd}"));
        }
    }
    arg!("-device");
    // A Pi board has no PCI bus for `virtio-net-pci`; the NIC that exists on it is its **USB** one
    // (`§13`), attached to the USB controller the board itself provides.
    if profile.usb_network {
        arg!(format!("usb-net,netdev=net0,mac={}", vm.mac()));
    } else {
        arg!(format!("virtio-net-pci,netdev=net0,mac={}", vm.mac()));
    }

    // The screen, when the definition asks for one (§6.2): a video device (our `-nodefaults` means
    // QEMU would otherwise have none at all), an **absolute** pointer so a viewer's clicks land where
    // it points, and QEMU's own VNC server on a unix socket inside this machine's private /tmp —
    // `share=force-shared` so the operator and the agent can watch (and drive) at the same time.
    if let Some(vnc) = &request.vnc_socket {
        // …and only on a board that has a screen of its own: a Pi's video is the firmware's
        // framebuffer, which QEMU's Pi machines do not model, so a VGA device there is a device QEMU
        // refuses (`§13`). The manager hands a Pi machine no VNC socket at all, so this is belt and
        // braces rather than the gate — the profile is the gate.
        if profile.screen {
            arg!("-device");
            // The **preferred mode** the guest's own driver reads out of the EDID, so a guest that lets
            // its display driver choose comes up at 1280x800 instead of the 1024x768 the device would
            // otherwise advertise (`§6.2`). A guest that sets its own mode — an installer's `vga=`, a
            // framebuffer console — still gets exactly what it asked for; this is only the default.
            arg!(format!("VGA,edid=on,xres={},yres={}", DESKTOP_WIDTH, DESKTOP_HEIGHT));
            arg!("-device");
            arg!("virtio-tablet-pci");
            arg!("-vnc");
            arg!(format!("unix:{},share=force-shared", vnc.display()));
        }
    }

    // The TPM, when the definition asks for one (§3.7): the emulator is `swtpm` on the host, which the
    // manager has already started, and QEMU reaches it over a unix socket in this machine's private
    // `/tmp`. The guest sees `tpm-tis` — the interface the x86 machines' bus provides, and the reason
    // this is refused elsewhere.
    if let Some(tpm) = &request.tpm_socket {
        platform::tpm_support_for(&vm.machine, &vm.arch)?;
        arg!("-chardev");
        arg!(format!("socket,id=chrtpm,path={}", tpm.display()));
        arg!("-tpmdev");
        arg!("emulator,id=tpm0,chardev=chrtpm");
        arg!("-device");
        arg!("tpm-tis,tpmdev=tpm0");
    }

    // A **USB keyboard**, beside QEMU's PS/2 one. `-nodefaults` leaves a machine with no USB controller,
    // so one comes with it; where there is no PCI bus to hang it on, neither is added. Two keyboards is
    // not redundancy for its own sake: a guest (and a bootloader) that sees USB input has a second path
    // for keystrokes, which is the practical answer to "the VNC keyboard does nothing here".
    if profile.pci {
        arg!("-device");
        arg!("qemu-xhci");
        arg!("-device");
        arg!("usb-kbd");
    }
    // The keymap QEMU's own keysym path is translated through: the **guest's** layout, named
    // explicitly, because QEMU's default is a guess about the host and a wrong one turns `-` into
    // something else entirely (`§3.2`). The harness's *injected* keystrokes are translated through the
    // same layout by [`harness_vm_display::keys::Layout`] — one declaration, both paths (`§3.6.1`).
    arg!("-k");
    arg!(vm.keyboard_layout());

    // The console and the control channel.
    arg!("-serial");
    arg!(format!("unix:{},server=on,wait=off", console_socket.display()));
    arg!("-qmp");
    arg!(format!("unix:{},server=on,wait=off", qmp_socket.display()));
    // A **second** QMP monitor, for events only (`§5.3`): the console's watcher holds it for the
    // machine's life, while the input path keeps its own connection to the first. QEMU broadcasts its
    // events to every monitor, so this one loses nothing.
    arg!("-qmp");
    arg!(format!("unix:{},server=on,wait=off", events_socket.display()));

    // Nothing the operator did not ask for, and no host resources by implication.
    for flag in ["-display", "none", "-nodefaults", "-no-user-config"] {
        arg!(flag);
    }
    // QEMU's own sandbox, around the driver: cheap defence in depth beside the harness's (§8).
    arg!("-sandbox");
    arg!("on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny");

    Ok(LaunchPlan { program: request.binary.clone(), args, console_socket, qmp_socket, events_socket })
}

/// The disk format QEMU is told for a media item's file: an ISO is `raw` to QEMU, whatever the
/// library calls it.
pub fn drive_format(media_format: &str) -> &str {
    match media_format {
        "iso" | "img" => "raw",
        other => other,
    }
}

/// The drive format of an **installation image named by a path** (`§1.4`), from the file's own name.
///
/// A library item carries its format as a field (`iso`, `raw`, `img`); a file an agent downloaded or
/// generated carries only its name, and what QEMU is handed has to be decided from it. An `.iso`,
/// `.img` or `.raw` is raw media (optical, or a disk image laid out flat); a `.qcow2` is a disk image
/// with a header. **Anything else is a sentence**, because a guessed format fails inside QEMU with a
/// message nobody can act on — and the sentence names the file, so it is the operator's own path that
/// is quoted back.
pub fn installation_format(path: &std::path::Path) -> Result<&'static str, String> {
    let extension = path.extension().and_then(|ext| ext.to_str()).map(|ext| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("iso") | Some("img") | Some("raw") => Ok("raw"),
        Some("qcow2") | Some("qcow") => Ok("qcow2"),
        other => Err(format!(
            "'{}' is not installation media: an installation image is a .iso, .img, .raw or .qcow2 file{}",
            path.display(),
            match other {
                Some(ext) => format!(" (not '.{ext}')"),
                None => String::new(),
            }
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{FirmwareRef, PortMapping, VmDefinition, VmDisplay};

    fn definition() -> VmDefinition {
        VmDefinition {
            id: "debian".to_string(),
            name: "debian".to_string(),
            arch: "x86_64".to_string(),
            machine: "q35".to_string(),
            image: Some("debian-13-amd64".to_string()),
            installer: None,
            installer_path: None,
            firmware: None,
            memory_mb: 2048,
            cpus: 2,
            disk_gb: 20,
            disk_format: "qcow2".to_string(),
            display: VmDisplay::Serial,
            tpm: false,
            keyboard: None,
            share: None,
            ports: vec![],
            autostart: false,
            network: None,
            accel: None,
            ip: None,
            created: "2025-01-01".to_string(),
            notes: None,
        }
    }

    fn launch_request<'a>(vm: &'a VmDefinition) -> LaunchRequest<'a> {
        LaunchRequest {
            definition: vm,
            binary: "qemu-system-x86_64".to_string(),
            accel: "kvm".to_string(),
            cpu: Some("host".to_string()),
            disk: PathBuf::from("/ws/.harness/vms/debian/disk.qcow2"),
            sd_format: None,
            installer: None,
            share: None,
            firmware: None,
            pi_firmware: None,
            network: NetworkPlan::Dgram { fd: 7 },
            runtime_dir: PathBuf::from("/db/runtime/vm/debian"),
            // Inside the sandbox only the machine's own /tmp is writable, so these are the paths QEMU
            // is given (the harness reaches the same sockets through the runtime directory).
            console_socket: PathBuf::from("/tmp/console.sock"),
            qmp_socket: PathBuf::from("/tmp/qmp.sock"),
            events_socket: PathBuf::from("/tmp/qmp-events.sock"),
            vnc_socket: None,
            tpm_socket: None,
        }
    }

    /// A Raspberry Pi board as the panel defines one: aarch64, an SD card, four cores (QEMU's own
    /// minimum for `raspi3b`) and the guest's own kernel staged where QEMU can read it.
    fn pi_definition() -> VmDefinition {
        VmDefinition {
            id: "pi".to_string(),
            name: "pi".to_string(),
            arch: "aarch64".to_string(),
            machine: "raspi3b".to_string(),
            cpus: 4,
            disk_gb: 8,
            display: VmDisplay::Serial,
            ..definition()
        }
    }

    fn pi_request<'a>(vm: &'a VmDefinition) -> LaunchRequest<'a> {
        LaunchRequest {
            pi_firmware: Some(PiFirmwarePlan {
                kernel: PathBuf::from("/db/runtime/vm/pi/kernel8.img"),
                dtb: PathBuf::from("/db/runtime/vm/pi/bcm2710-rpi-3-b-plus.dtb"),
                cmdline: "earlycon=pl011,0x3f201000 console=ttyAMA0,115200 root=/dev/mmcblk0p2 rootwait".to_string(),
            }),
            sd_format: Some("qcow2".to_string()),
            // A Pi board is never given the host CPU, whatever accelerator it gets.
            cpu: None,
            ..launch_request(vm)
        }
    }

    #[test]
    fn a_pi_board_gets_an_sd_card_a_usb_nic_its_own_kernel_and_no_pci_devices() {
        // The board profile (`§1.1`, `§13`): a Raspberry Pi is aarch64 — an architecture whose `virt`
        // machine has PCI, virtio disks, a virtio NIC, a screen and a 9p share — and the board has none
        // of them. Handing it the `virt` shape is QEMU refusing to start with `No 'PCI' bus found for
        // device 'virtio-net-pci'`, which is what this golden command line exists to prevent. The
        // devices that *are* there: the SD card, the USB NIC, and the kernel/DTB/cmdline out of the
        // image's own FAT boot partition.
        let vm = pi_definition();
        let plan = build(&pi_request(&vm)).expect("the argv builds");

        let expected: Vec<String> = vec![
            "-machine", "raspi3b,accel=kvm",
            "-m", "2048",
            "-smp", "4",
            // No `-cpu host`: the board is a Cortex-A53 by definition (`platform::MachineProfile`).
            "-name", "handyman-harness:pi",
            // The disk hangs off the SD/MMC bus, not virtio-blk.
            "-drive", "file=/ws/.harness/vms/debian/disk.qcow2,if=sd,format=qcow2",
            // No `-boot`: a Pi has no BIOS to order anything, and its firmware is the `-kernel` below.
            "-kernel", "/db/runtime/vm/pi/kernel8.img",
            "-dtb", "/db/runtime/vm/pi/bcm2710-rpi-3-b-plus.dtb",
            "-append", "earlycon=pl011,0x3f201000 console=ttyAMA0,115200 root=/dev/mmcblk0p2 rootwait",
            "-netdev", "dgram,id=net0,local.type=fd,local.str=7",
            // The NIC the board actually has.
            "-device", &format!("usb-net,netdev=net0,mac={}", vm.mac()),
            // No VGA, no tablet, no VNC, no xhci, no USB keyboard, no virtfs: every one of them needs
            // the PCI bus a Pi board has not.
            "-k", "en-us",
            "-serial", "unix:/tmp/console.sock,server=on,wait=off",
            "-qmp", "unix:/tmp/qmp.sock,server=on,wait=off",
            "-qmp", "unix:/tmp/qmp-events.sock,server=on,wait=off",
            "-display", "none",
            "-nodefaults",
            "-no-user-config",
            "-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
        ]
        .into_iter()
        .map(|value| value.to_string())
        .collect();
        assert_eq!(plan.args, expected);
        // Read once more as absences: the flags that must never appear for a Pi.
        for forbidden in ["if=virtio", "virtio-net-pci", "VGA", "virtio-tablet-pci", "-vnc", "qemu-xhci", "usb-kbd", "-virtfs", "-boot"] {
            assert!(
                !plan.args.iter().any(|arg| arg.contains(forbidden)),
                "'{forbidden}' has no bus on a Pi board: {:?}",
                plan.args
            );
        }
    }

    #[test]
    fn a_pi_board_refuses_what_its_hardware_cannot_carry_and_says_why() {
        // Three operator mistakes that would otherwise reach QEMU and come back as a sentence about a
        // bus or about SMP, which says nothing about the board being a board.
        let mut vm = pi_definition();
        vm.cpus = 1;
        let refused = build(&pi_request(&vm)).unwrap_err();
        assert!(refused.contains("raspi3b") && refused.contains("at least 4"), "{refused}");

        let mut vm = pi_definition();
        vm.cpus = 4;
        let mut request = pi_request(&vm);
        request.installer = Some((PathBuf::from("/ws/installer.iso"), "raw".to_string()));
        let refused = build(&request).unwrap_err();
        assert!(refused.contains("no CD-ROM drive"), "{refused}");

        // And a Pi whose kernel could not be read is refused before QEMU ever runs.
        let mut request = pi_request(&vm);
        request.pi_firmware = None;
        let refused = build(&request).unwrap_err();
        assert!(refused.contains("inside its own image"), "{refused}");
    }

    #[test]
    fn an_installed_machine_boots_its_disk_with_nothing_else_attached() {
        // The golden argv: every flag the machine gets, and the absence of the ones it must never get
        // (`-nodefaults -no-user-config -display none`).
        let vm = definition();
        let plan = build(&launch_request(&vm)).expect("the argv builds");
        assert_eq!(plan.program, "qemu-system-x86_64");
        assert_eq!(
            plan.args,
            vec![
                "-machine".to_string(),
                "q35,accel=kvm".to_string(),
                "-m".to_string(),
                "2048".to_string(),
                "-smp".to_string(),
                "2".to_string(),
                // The host's own CPU, because this machine is KVM-accelerated (`§0.2`).
                "-cpu".to_string(),
                "host".to_string(),
                "-name".to_string(),
                "handyman-harness:debian".to_string(),
                "-drive".to_string(),
                "file=/ws/.harness/vms/debian/disk.qcow2,if=virtio,format=qcow2".to_string(),
                "-boot".to_string(),
                "order=c".to_string(),
                "-netdev".to_string(),
                "dgram,id=net0,local.type=fd,local.str=7".to_string(),
                "-device".to_string(),
                format!("virtio-net-pci,netdev=net0,mac={}", vm.mac()),
                // A second keyboard, on USB, and the keymap the keysym path is translated through.
                "-device".to_string(),
                "qemu-xhci".to_string(),
                "-device".to_string(),
                "usb-kbd".to_string(),
                "-k".to_string(),
                "en-us".to_string(),
                "-serial".to_string(),
                "unix:/tmp/console.sock,server=on,wait=off".to_string(),
                "-qmp".to_string(),
                "unix:/tmp/qmp.sock,server=on,wait=off".to_string(),
                // The second monitor, for events: a guest's `reboot` is a `RESET` on it (§5.3).
                "-qmp".to_string(),
                "unix:/tmp/qmp-events.sock,server=on,wait=off".to_string(),
                "-display".to_string(),
                "none".to_string(),
                "-nodefaults".to_string(),
                "-no-user-config".to_string(),
                "-sandbox".to_string(),
                "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".to_string(),
            ],
        );
        assert_eq!(plan.console_socket, PathBuf::from("/tmp/console.sock"));
    }

    #[test]
    fn the_host_cpu_model_is_only_what_a_kvm_machine_gets() {
        // `§0.2`: `-cpu host` is what makes a KVM machine fast **and** the only shape in which it can
        // run machines of its own (it is what puts `vmx`/`svm` in the guest's CPUID), so it is what a
        // plan with a KVM accelerator carries…
        let vm = definition();
        let accelerated = build(&launch_request(&vm)).expect("the argv builds");
        assert!(accelerated.args.join(" ").contains("-cpu host"), "{}", accelerated.args.join(" "));

        // …and an emulated machine carries no model at all: `host` is a KVM-only spelling, and a guest
        // that cannot be accelerated should not claim to be the host. (QEMU's own default model is what
        // it gets.)
        let mut request = launch_request(&vm);
        request.accel = "tcg".to_string();
        request.cpu = None;
        let emulated = build(&request).expect("the argv builds");
        assert!(!emulated.args.join(" ").contains("-cpu"), "{}", emulated.args.join(" "));

        // A board whose CPU QEMU pins is never given the host's, even on KVM.
        let pi = pi_definition();
        let board = build(&pi_request(&pi)).expect("the argv builds");
        assert!(!board.args.join(" ").contains("-cpu host"), "{}", board.args.join(" "));
    }

    #[test]
    fn an_installation_image_named_by_a_path_says_what_format_it_is() {
        use std::path::Path;
        // §1.4: an agent that downloaded or generated a medium names a file, so the format QEMU is
        // handed comes from the name — and a name that says nothing is refused here, not in QEMU.
        assert_eq!(installation_format(Path::new("/ws/isos/autoinstall.iso")), Ok("raw"));
        assert_eq!(installation_format(Path::new("/ws/images/base.IMG")), Ok("raw"), "case-insensitively");
        assert_eq!(installation_format(Path::new("/ws/images/base.raw")), Ok("raw"));
        assert_eq!(installation_format(Path::new("/ws/images/disk.qcow2")), Ok("qcow2"));
        let reason = installation_format(Path::new("/ws/images/notes.txt")).unwrap_err();
        assert!(reason.contains("notes.txt") && reason.contains(".iso"), "{reason}");
        let no_extension = installation_format(Path::new("/ws/images/medium")).unwrap_err();
        assert!(no_extension.contains("installation image"), "{no_extension}");
    }

    #[test]
    fn a_machine_boots_its_disk_first_and_the_installer_as_the_fallback() {
        // "the installation image runs and as we have the installation disk along with the target disk
        // the boot itself is able of installing it" (§1.4): both are attached, and the **order** is what
        // lets the machine decide by itself — an empty disk falls through to the CD-ROM, an installed
        // one boots and never consults it. No phase, no `once`, nothing to mark.
        let mut vm = definition();
        vm.installer = Some("debian-netinst".to_string());
        let mut request = launch_request(&vm);
        request.installer = Some((PathBuf::from("/db/vm-images/debian-netinst/install.iso"), "raw".to_string()));
        let plan = build(&request).expect("the argv builds");
        let args = plan.args.join(" ");
        assert!(args.contains("-drive file=/ws/.harness/vms/debian/disk.qcow2,if=virtio,format=qcow2"), "{args}");
        assert!(
            args.contains("-drive file=/db/vm-images/debian-netinst/install.iso,media=cdrom,readonly=on,format=raw"),
            "the installer is read-only optical media: {args}",
        );
        assert!(args.contains("-boot order=cd"), "the disk first, the installer as the fallback: {args}");

        // A machine with no installation medium has nothing to fall back to: the disk, and only the disk.
        let mut request = launch_request(&vm);
        request.installer = None;
        let done = build(&request).expect("the argv builds");
        assert!(!done.args.join(" ").contains("cdrom"), "no installer is attached: {}", done.args.join(" "));
        assert!(done.args.join(" ").contains("-boot order=c"), "and then the disk is the only option");
    }

    #[test]
    fn a_shared_folder_is_one_virtfs_line_and_nothing_otherwise() {
        // §3.8: the host directory the guest may mount, read-write, over 9p. It is QEMU's own shortcut
        // (`-fsdev` + `-device virtio-9p-pci`), the tag is fixed so a guest command written once keeps
        // working, and a machine that was given no folder gets no flag at all — no default share.

        // The definition holds the path **relative to the workspace**; the manager resolves it (and
        // creates the folder) before the argv is built, which is what QEMU is handed.
        let mut vm = definition();
        vm.share = Some("project-x".to_string());
        let mut request = launch_request(&vm);
        request.share = Some(PathBuf::from("/ws/project-x"));
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(
            args.contains("-virtfs local,path=/ws/project-x,mount_tag=hostshare,security_model=none,multidevs=remap"),
            "the share is one line, read-write, with the fixed tag: {args}",
        );
        // A machine with no share gets no flag, whatever the definition holds.
        let plain = build(&launch_request(&vm)).expect("the argv builds");
        assert!(!plain.args.join(" ").contains("-virtfs"), "no request, no share");
    }

    #[test]
    fn a_uefi_machine_gets_its_own_variable_store_and_a_bios_one_gets_bios() {
        let mut vm = definition();
        vm.firmware = Some(FirmwareRef {
            source: "library".to_string(),
            code: "ovmf-x86_64".to_string(),
            vars: None,
        });
        let mut request = launch_request(&vm);
        request.firmware = Some(FirmwarePlan::Uefi {
            code: PathBuf::from("/db/vm-images/ovmf-x86_64/OVMF_CODE.fd"),
            vars: PathBuf::from("/ws/.harness/vms/debian/efivars.fd"),
        });
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("if=pflash,format=raw,readonly=on,file=/db/vm-images/ovmf-x86_64/OVMF_CODE.fd"), "{args}");
        assert!(
            args.contains("if=pflash,format=raw,file=/ws/.harness/vms/debian/efivars.fd"),
            "a per-VM copy, read-write: {args}",
        );

        let mut request = launch_request(&vm);
        request.firmware = Some(FirmwarePlan::Bios { code: PathBuf::from("/db/vm-images/seabios/bios.bin") });
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-bios /db/vm-images/seabios/bios.bin"), "{args}");
        assert!(!args.contains("pflash"), "{args}");
    }

    #[test]
    fn a_graphical_machine_gets_a_screen_and_a_headless_one_does_not() {
        // Opt-in per machine (§6.2): a `vnc` definition gets a video device (our `-nodefaults` means
        // there would be none), an absolute pointer, and QEMU's VNC server on a unix socket inside the
        // machine's private /tmp — shared, so the operator and the agent can both be attached.
        let mut graphical = definition();
        graphical.display = VmDisplay::Vnc;
        let mut request = launch_request(&graphical);
        request.vnc_socket = Some(PathBuf::from("/tmp/vnc.sock"));
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(
            args.contains("-device VGA,edid=on,xres=1280,yres=800"),
            "a screen to look at, at the size the guest should prefer: {args}",
        );
        assert!(args.contains("-device virtio-tablet-pci"), "an absolute pointer: {args}");
        assert!(args.contains("-vnc unix:/tmp/vnc.sock,share=force-shared"), "{args}");
        assert!(!args.contains("tcp:"), "no port is opened: {args}");

        // The default is a serial console: no video device, no pointer, no socket.
        let args = build(&launch_request(&definition())).expect("the argv builds").args.join(" ");
        assert!(!args.contains("VGA"), "a headless machine has no screen: {args}");
        assert!(!args.contains("tablet"), "{args}");
        assert!(!args.contains("-vnc"), "{args}");
    }

    #[test]
    fn the_network_is_our_socket_conduit_when_there_is_one_and_user_mode_otherwise() {
        let vm = definition();
        let mut request = launch_request(&vm);
        // The conduit: one inherited descriptor, no interface and no address of QEMU's own.
        request.network = NetworkPlan::Dgram { fd: 7 };
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-netdev dgram,id=net0,local.type=fd,local.str=7"), "{args}");
        assert!(!args.contains("tap"), "no interface is created: {args}");

        // And the stream form, where this QEMU has no `dgram`.
        request.network = NetworkPlan::Socket { fd: 11 };
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-netdev socket,id=net0,fd=11"), "the legacy backend's own spelling: {args}");

        request.network = NetworkPlan::Stream { fd: 9 };
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-netdev stream,id=net0,addr.type=fd,addr.str=9"), "{args}");
        assert!(args.contains(&format!("mac={}", vm.mac())), "{args}");
    }

    #[test]
    fn a_tpm_is_a_chardev_the_guest_sees_as_tpm_tis() {
        // §3.7: the emulator is a host process (`swtpm`), so QEMU is given a chardev pointing at its
        // socket inside the machine's private /tmp, and the guest is given the device.
        let mut vm = definition();
        vm.tpm = true;
        let mut request = launch_request(&vm);
        request.tpm_socket = Some(PathBuf::from("/tmp/swtpm.sock"));
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-chardev socket,id=chrtpm,path=/tmp/swtpm.sock"), "{args}");
        assert!(args.contains("-tpmdev emulator,id=tpm0,chardev=chrtpm"), "{args}");
        assert!(args.contains("-device tpm-tis,tpmdev=tpm0"), "{args}");

        // A machine that asked for no TPM gets no socket, no emulator and no device.
        let args = build(&launch_request(&definition())).expect("the argv builds").args.join(" ");
        assert!(!args.contains("tpm"), "no TPM was asked for: {args}");
    }

    #[test]
    fn a_tpm_is_refused_for_a_machine_whose_bus_has_no_tpm_tis() {
        // The device is the PC's own; an aarch64 guest would silently get nothing (or QEMU would fail
        // with a bus it does not have), so the refusal is ours and it names the architecture.
        let mut vm = definition();
        vm.arch = "aarch64".to_string();
        vm.tpm = true;
        let mut request = launch_request(&vm);
        request.tpm_socket = Some(PathBuf::from("/tmp/swtpm.sock"));
        let refused = build(&request).unwrap_err();
        assert!(refused.contains("x86") && refused.contains("aarch64"), "{refused}");
        assert!(platform::tpm_support("amd64").is_ok(), "the alias for x86_64 is x86");
        assert!(platform::tpm_support("i386").is_ok(), "the 32-bit x86 machines have the same bus");
        assert!(platform::tpm_support("riscv64").unwrap_err().contains("riscv64"));
    }

    #[test]
    fn an_impossible_machine_is_refused_before_qemu_sees_it() {
        let mut vm = definition();
        vm.cpus = 0;
        assert!(build(&launch_request(&vm)).unwrap_err().contains("at least one CPU"));
        vm.cpus = 2;
        vm.memory_mb = 16;
        assert!(build(&launch_request(&vm)).unwrap_err().contains("too little memory"));
    }

    #[test]
    fn a_port_mapping_is_the_harnesss_own_listener_not_qemus_hostfwd() {
        // Port mappings are the harness's listeners (`§4.3`): nothing about them reaches QEMU's argv,
        // and there is no user-mode network left to hang a `hostfwd` on.
        let mut vm = definition();
        vm.ports = vec![
            PortMapping { host: "2222".to_string(), to: 22, proto: "tcp".to_string() },
            PortMapping { host: "0.0.0.0:8080".to_string(), to: 80, proto: "tcp".to_string() },
        ];
        let request = launch_request(&vm);
        let args = build(&request).expect("the argv builds").args.join(" ");
        assert!(args.contains("-netdev dgram,id=net0,local.type=fd,local.str=7"), "{args}");
        assert!(!args.contains("hostfwd"), "the mapping is ours, not QEMU's: {args}");
        assert!(!args.contains("user,id=net0"), "there is no user-mode fallback: {args}");
    }

    #[test]
    fn an_iso_is_raw_to_qemu() {
        assert_eq!(drive_format("iso"), "raw");
        assert_eq!(drive_format("img"), "raw");
        assert_eq!(drive_format("qcow2"), "qcow2");
    }
}
