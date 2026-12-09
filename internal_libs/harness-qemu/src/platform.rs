//! The platforms QEMU can emulate, and the binary that does it.
//!
//! An image's `arch` is what decides which `qemu-system-*` binary opens it (`specs/qemu-vms-specs.md`
//! §1.1): the mapping is derived here and never configured, so a host with no binary for an
//! architecture says so in one sentence rather than failing somewhere inside QEMU.
//!
//! An **alias** is normalized first (`amd64` is `x86_64`, `arm64` is `aarch64`), because the same
//! architecture is written three ways across the distributions an operator's images come from.

use std::path::Path;

/// One architecture QEMU can run: the name we store, the binary that runs it, and the machine type
/// that name takes unless the operator's image (or recipe) names another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    /// The normalized architecture name (`x86_64`).
    pub arch: &'static str,
    /// The QEMU binary's file name (`qemu-system-x86_64`).
    pub binary: &'static str,
    /// The `-machine` this architecture takes by default (`q35`, `virt`, …).
    pub machine: &'static str,
}

/// Every platform the manager knows, in the order a picker should show them.
pub const ALL: &[Platform] = &[
    Platform { arch: "x86_64", binary: "qemu-system-x86_64", machine: "q35" },
    Platform { arch: "i386", binary: "qemu-system-i386", machine: "pc" },
    Platform { arch: "aarch64", binary: "qemu-system-aarch64", machine: "virt" },
    Platform { arch: "arm", binary: "qemu-system-arm", machine: "virt" },
    Platform { arch: "riscv64", binary: "qemu-system-riscv64", machine: "virt" },
    Platform { arch: "riscv32", binary: "qemu-system-riscv32", machine: "virt" },
    Platform { arch: "ppc64le", binary: "qemu-system-ppc64le", machine: "pseries" },
    Platform { arch: "ppc64", binary: "qemu-system-ppc64", machine: "pseries" },
    Platform { arch: "s390x", binary: "qemu-system-s390x", machine: "s390-ccw-virtio" },
    Platform { arch: "mips64el", binary: "qemu-system-mips64el", machine: "malta" },
    Platform { arch: "loongarch64", binary: "qemu-system-loongarch64", machine: "virt" },
];

/// The spellings an operator may write for an architecture we know.
const ALIASES: &[(&str, &str)] = &[
    ("amd64", "x86_64"),
    ("x86-64", "x86_64"),
    ("x64", "x86_64"),
    ("x86", "i386"),
    ("i686", "i386"),
    ("ia32", "i386"),
    ("arm64", "aarch64"),
    ("armv8", "aarch64"),
    ("armv7", "arm"),
    ("armhf", "arm"),
    ("riscv", "riscv64"),
    ("ppc64el", "ppc64le"),
    ("powerpc64le", "ppc64le"),
    ("s390", "s390x"),
];

/// Normalize an architecture name: lower-case, alias-expanded.
pub fn normalize_arch(arch: &str) -> String {
    let lowered = arch.trim().to_ascii_lowercase();
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == lowered)
        .map(|(_, canonical)| (*canonical).to_string())
        .unwrap_or(lowered)
}

/// The platform for an architecture, or the sentence that says this harness does not know it.
pub fn platform_for(arch: &str) -> Result<&'static Platform, String> {
    let normalized = normalize_arch(arch);
    ALL.iter().find(|platform| platform.arch == normalized).ok_or_else(|| {
        format!("'{arch}' is not an architecture this harness knows ({}…)", known_archs().join(", "))
    })
}

/// The binary that runs an architecture, or the sentence naming the one that is missing.
///
/// `present` is what the host actually has (see [`crate::manager`]'s discovery); the refusal names
/// the binary and the package that would provide it, because "why can't I start this image" should
/// have one answer.
pub fn binary_for(arch: &str, present: &[String]) -> Result<String, String> {
    let platform = platform_for(arch)?;
    if present.iter().any(|binary| binary == platform.binary) {
        return Ok(platform.binary.to_string());
    }
    Err(format!(
        "this image is for {} and this host has no {}",
        platform.arch, platform.binary
    ))
}

/// The machine type an architecture takes when nothing names one.
pub fn default_machine(arch: &str) -> Result<&'static str, String> {
    Ok(platform_for(arch)?.machine)
}

/// The machine types a QEMU binary offers: `-machine help`, parsed.
///
/// The format is QEMU's own and stable across versions: a header line, then one line per machine — the
/// name, padded to a column, and a prose description (`Standard PC (Q35 + ICH9, 2009) (alias of
/// pc-q35-6.2)`). Only the name is taken: it is the word QEMU is handed (`-machine q35`), and the
/// description is about the board rather than about the machine being defined.
///
/// The names come back **sorted and deduped**, because the caller is a picker: QEMU lists its versioned
/// boards first and the aliases a person actually writes (`pc`, `q35`, `virt`) somewhere in the middle,
/// and nothing in that order means anything to an operator choosing one.
pub fn machine_types(binary: &Path) -> Result<Vec<String>, String> {
    let output = std::process::Command::new(binary)
        .arg("-machine")
        .arg("help")
        .output()
        .map_err(|err| format!("cannot ask '{}' for its machine types: {err}", binary.display()))?;
    if !output.status.success() {
        return Err(format!(
            "'{} -machine help' failed with {}: {}",
            binary.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut names: Vec<String> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("Supported machines"))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| !name.is_empty() && !name.starts_with('-'))
        .map(|name| name.to_string())
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        return Err(format!("'{} -machine help' listed no machine types", binary.display()));
    }
    Ok(names)
}

/// Whether this architecture's machines have a **PCI** bus.
///
/// It decides whether a USB controller (and so a USB keyboard) can be attached at all: `-device
/// qemu-xhci` on a machine with no PCI bus is a QEMU that refuses to start, so the answer is derived
/// from the platform rather than hoped for.
///
/// It is the *architecture's* answer, and it is not the whole story: a board on an architecture that
/// has PCI may still have none of its own — every Raspberry Pi model — which is what
/// [`machine_profile`] is for. This function stays for the callers that know only an architecture.
pub fn has_pci(arch: &str) -> bool {
    !matches!(normalize_arch(arch).as_str(), "s390x" | "arm" | "riscv32")
}

/// What a **board** can carry, as opposed to what its architecture usually can (`§1.1`).
///
/// The architecture decides which binary runs a machine; the board decides what can be hung on it.
/// They are not the same question, and the Raspberry Pi is where the difference bites: `raspi3b` is
/// **aarch64**, an architecture whose `virt` machine has a PCI bus, virtio disks, a virtio NIC, a
/// virtio-gpu screen and a 9p share — and the Pi board has **none of them**. Its disk is an SD card,
/// its network is a USB NIC, it has no screen QEMU can show, and its firmware is the guest's own
/// `kernel8.img`/DTB read out of the image's FAT boot partition because the card's boot process is the
/// Pi's, not QEMU's. Handing a Pi board the `virt` set is a QEMU that refuses to start with a sentence
/// about a bus (`No 'PCI' bus found for device 'virtio-net-pci'`), which is what this table exists to
/// stop (`specs/qemu-vms-specs.md` §13, measured on QEMU 6.2's `raspi0`…`raspi3b`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineProfile {
    /// The `-machine` this is about, as the definition spells it.
    pub machine: String,
    /// A PCI bus exists: virtio disks, `virtio-net-pci`, a VGA screen, `qemu-xhci` and `tpm-tis` need
    /// one (`false` for every Pi board).
    pub pci: bool,
    /// The board can drive a screen QEMU can show over VNC (`false` for a Pi: its video is the
    /// firmware's framebuffer, which QEMU's Pi machines do not model).
    pub screen: bool,
    /// The target disk hangs off the machine's **SD/MMC** bus (`-drive if=sd`) rather than virtio-blk.
    pub sd_card: bool,
    /// The NIC is a **USB** one (`-device usb-net`), because there is no PCI bus for `virtio-net-pci`.
    pub usb_network: bool,
    /// The kernel, the device tree and the command line come from the **disk's own FAT boot
    /// partition** (`-kernel`/`-dtb`/`-append`): the card's boot process is the Pi's firmware, and
    /// QEMU's `-append` needs a `-kernel` to append to (`§13`).
    pub firmware_from_disk: bool,
    /// The device trees to look for in that partition, in order (`bcm2710-rpi-3-b.dtb`, …). Empty for
    /// a board whose firmware comes from QEMU.
    pub dtb_candidates: &'static [&'static str],
    /// The fewest CPUs this board can be started with. QEMU's own minimum — a `raspi3b` wants four —
    /// and it is checked before the argv is built so the operator gets a sentence instead of
    /// `Invalid SMP CPUs 1`.
    pub min_cpus: u16,
    /// Whether a **KVM-accelerated** machine of this board may be given the host's own CPU model
    /// (`-cpu host`), which is what makes it fast and what puts the virtualization extensions
    /// (`vmx`/`svm`) in the guest's CPUID (`specs/qemu-vms-specs.md` §0.2).
    ///
    /// False for a board whose CPU QEMU pins: a Raspberry Pi's machine is a Cortex-A53 by definition,
    /// and `-cpu host` there would be a CPU the board never had.
    pub host_cpu: bool,
}

/// The device trees Raspberry Pi OS puts in the boot partition of an image for each board, in the
/// order to try them.
///
/// The names are the images' own (`bcm2710-rpi-3-b.dtb` for a Pi 3B, `bcm2711-rpi-4-b.dtb` for a 4B,
/// `bcm2712-rpi-5-b.dtb` for a 5), measured in `2026-09-15-raspios-trixie-arm64.img`, which carries all
/// of them. A board this table does not know is not guessed at from its 8.3 alias — the boot partition
/// stores the device trees under **long** names, and `BCM271~3.DTB` says nothing about which board it
/// is — so it is refused by name, with the list of what we do know.
fn dtb_candidates_for(machine: &str) -> &'static [&'static str] {
    match machine {
        "raspi0" | "raspi1ap" => &["bcm2708-rpi-zero.dtb", "bcm2708-rpi-b-plus.dtb", "bcm2708-rpi-b.dtb"],
        "raspi2b" => &["bcm2709-rpi-2-b.dtb", "bcm2710-rpi-2-b.dtb"],
        "raspi3ap" => &["bcm2710-rpi-3-a-plus.dtb", "bcm2710-rpi-3-b.dtb"],
        // **Measured twice on this host**, and the order matters: with the plain-B device tree the trixie
        // image's kernel (6.18) prints its banner and then hangs until the board's watchdog resets it —
        // a boot loop with six lines of output per pass — where the **B+** tree boots the same kernel
        // through to `systemd` (`§13`, `temp/pi_boot_probe.sh`). The B+ is what QEMU's `raspi3b` was
        // measured working with, so it is tried first and the plain B is the fallback.
        "raspi3b" => &["bcm2710-rpi-3-b-plus.dtb", "bcm2710-rpi-3-b.dtb"],
        "raspi4b" => &["bcm2711-rpi-4-b.dtb", "bcm2711-rpi-400.dtb"],
        "raspi400" => &["bcm2711-rpi-400.dtb", "bcm2711-rpi-4-b.dtb"],
        "raspi5b" => &["bcm2712-rpi-5-b.dtb", "bcm2712-d-rpi-5-b.dtb"],
        _ => &[],
    }
}

/// The profile of one board (`§1.1`): what it can carry, and therefore what the argv may attach.
///
/// Every board QEMU calls `raspi*` shares the Pi shape — SD card, USB network, no PCI, no screen, the
/// guest's own kernel and DTB — and every other board takes the architecture's `virt`/`q35`-style
/// shape, which is what the harness has always built. A `raspi*` board whose device trees this harness
/// does not know still gets the Pi shape (and its candidates are empty, so the start refuses by name
/// rather than booting a kernel for the wrong board).
pub fn machine_profile(machine: &str, arch: &str) -> MachineProfile {
    let machine = machine.trim().to_string();
    if machine.starts_with("raspi") {
        // QEMU 6.2's Pi boards all want at least four cores (`raspi3b`: "The min CPUs supported by
        // machine 'raspi3b' is 4"), and a start below that is refused by QEMU with a sentence about
        // SMP that says nothing about the board's being a board.
        let candidates = dtb_candidates_for(machine.as_str());
        return MachineProfile {
            machine,
            pci: false,
            screen: false,
            sd_card: true,
            usb_network: true,
            firmware_from_disk: true,
            dtb_candidates: candidates,
            min_cpus: 4,
            host_cpu: false,
        };
    }
    MachineProfile {
        machine,
        pci: has_pci(arch),
        screen: true,
        sd_card: false,
        usb_network: false,
        firmware_from_disk: false,
        dtb_candidates: &[],
        min_cpus: 1,
        host_cpu: true,
    }
}

/// Whether a machine of this architecture can carry a **shared folder**, or the sentence refusing it.
///
/// The transport is `9p`, and the device QEMU's `-virtfs` shortcut attaches is `virtio-9p-pci` — a
/// **PCI** device, on the bus every QEMU machine we use has except the CCW and MMIO ones (`s390x`,
/// `arm`, `riscv32`, and the Raspberry Pi models, which have neither PCI nor a virtio-mmio bus for
/// 9p). Measured, not assumed: on `-machine raspi3b`, `-virtfs` answers `No 'PCI' bus found for device
/// 'virtio-9p-pci'`, and the MMIO device answers `No 'virtio-bus' bus found`. Offering the field and
/// then handing QEMU a device its machine has no bus for is a machine that fails to start with an
/// error nobody can act on, so the answer is one sentence, here (`specs/qemu-vms-specs.md` §3.8).
pub fn share_support(arch: &str) -> Result<(), String> {
    if has_pci(arch) {
        return Ok(());
    }
    Err(format!(
        "a shared folder needs a PCI bus, which a '{}' machine has not: the 9p device QEMU attaches \
         (`virtio-9p-pci`) exists on the x86, aarch64, riscv64 and ppc machines only",
        normalize_arch(arch)
    ))
}

/// The same answer for a named **board**: a machine with no PCI bus of its own cannot carry a 9p
/// share, whatever its architecture's `virt` machine can do ([`machine_profile`]).
pub fn share_support_for(machine: &str, arch: &str) -> Result<(), String> {
    let profile = machine_profile(machine, arch);
    if profile.pci {
        return Ok(());
    }
    Err(format!(
        "a shared folder needs a PCI bus, and '{}' has none: the 9p device QEMU attaches \
         (`virtio-9p-pci`) hangs off PCI, so a Pi board cannot carry one — put the files in the guest \
         another way (a workspace installation image, §1.4, or the machine's own disk)",
        profile.machine
    ))
}

/// Whether a TPM can be attached to a machine of this architecture, or the sentence refusing it.
///
/// The device the guest sees is QEMU's `tpm-tis` — the TIS interface on the PC's ISA/LPC bus — which
/// exists on the **x86** machines only. An aarch64, riscv or s390x guest would need a different
/// device (`tpm-tis-device` on `virt`, `tpm-crb`), and the two are not interchangeable: offering the
/// field and then handing QEMU a device its machine has no bus for is a machine that fails to start,
/// with a QEMU error nobody can act on. So the answer is one sentence, here, for both the operator and
/// the argv builder (`specs/qemu-vms-specs.md` §3.7).
pub fn tpm_support(arch: &str) -> Result<(), String> {
    let arch = normalize_arch(arch);
    if matches!(arch.as_str(), "x86_64" | "i386") {
        return Ok(());
    }
    Err(format!(
        "a TPM is offered on the x86 machines only (the guest would see QEMU's `tpm-tis`, which the \
         PC's bus provides): this machine is {arch}"
    ))
}

/// The same answer for a named **board**: `tpm-tis` needs PCI, so a board without one cannot carry it
/// however x86-like its architecture is not.
pub fn tpm_support_for(machine: &str, arch: &str) -> Result<(), String> {
    let profile = machine_profile(machine, arch);
    if !profile.pci {
        return Err(format!(
            "a TPM is offered on machines with a PCI bus (the guest would see QEMU's `tpm-tis`, which \
             hangs off PCI), and '{}' has none",
            profile.machine
        ));
    }
    tpm_support(arch)
}

/// A disk size a **Pi** board can present as its SD card.
///
/// Measured in `§13`: the card's size has to be a power of two — a 6.26 GiB image is refused where the
/// same image at 8 GiB boots — so a target disk for a Pi board is rounded **up** to the next power of
/// two GiB. The operator's `disk_gb` is a floor, not an exact size, and the rounding is reported by the
/// caller rather than silent.
pub fn sd_card_size_gb(disk_gb: u32) -> u32 {
    let mut size = 1;
    while size < disk_gb {
        size *= 2;
    }
    size
}

/// Every architecture name we know, for a picker or an error message.
pub fn known_archs() -> Vec<&'static str> {
    ALL.iter().map(|platform| platform.arch).collect()
}

/// One row of an architecture picker: a platform we know, and whether **this host's QEMU** has the
/// binary that runs it.
///
/// The list is derived, never configured (§1.1): the operator picks from what `qemu-system-*` on this
/// host can actually do, and a platform whose binary is missing is shown *as missing* — with the
/// binary's name, so "why can't I pick aarch64" has the answer in the row rather than in a log.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArchChoice {
    /// The normalized architecture name (`x86_64`).
    pub arch: &'static str,
    /// The binary that runs it (`qemu-system-x86_64`).
    pub binary: &'static str,
    /// The machine type it takes by default.
    pub machine: &'static str,
    /// Whether this host has that binary.
    pub present: bool,
}

/// Every architecture we know, in picker order, each with whether this host can run it.
///
/// `present` is what the discovery found ([`crate::manager::Capabilities::present_binaries`]);
/// `present: false` rows are for the picker to disable and explain, never to offer.
pub fn choices(present: &[String]) -> Vec<ArchChoice> {
    ALL.iter()
        .map(|platform| ArchChoice {
            arch: platform.arch,
            binary: platform.binary,
            machine: platform.machine,
            present: present.iter().any(|binary| binary == platform.binary),
        })
        .collect()
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_shared_folder_needs_a_pci_bus_and_says_so_where_there_is_none() {
        // The transport is 9p, and `-virtfs` attaches `virtio-9p-pci`: measured on this host,
        // `-machine raspi3b` answers `No 'PCI' bus found for device 'virtio-9p-pci'`. The architectures
        // the harness knows are answered here, so a share is refused while the operator is still
        // looking at the form rather than by QEMU after the click.
        for arch in ["x86_64", "amd64", "i386", "aarch64", "arm64", "riscv64", "ppc64le"] {
            assert!(share_support(arch).is_ok(), "{arch} has a PCI bus");
        }
        for arch in ["s390x", "arm", "riscv32"] {
            let refused = share_support(arch).unwrap_err();
            assert!(refused.contains("PCI"), "{refused}");
            assert!(refused.contains(&normalize_arch(arch)), "the sentence names the arch: {refused}");
        }
    }

    use super::*;

    #[test]
    fn a_board_says_what_it_can_carry_and_the_pi_is_not_its_architecture() {
        // The difference this table exists for: `raspi3b` is **aarch64**, whose `virt` machine has PCI,
        // virtio disks, a virtio NIC, a screen and a 9p share — and the Pi board has none of them. Its
        // disk is an SD card, its network is a USB NIC, QEMU has no screen for it, and its firmware is
        // the kernel inside its own image (`§13`, measured on this host's QEMU 6.2).
        let pi = machine_profile("raspi3b", "aarch64");
        assert!(!pi.pci, "a Pi board has no PCI bus");
        assert!(!pi.screen, "and no screen QEMU can show");
        assert!(pi.sd_card, "its disk is the SD card");
        assert!(pi.usb_network, "its NIC is the USB one");
        assert!(pi.firmware_from_disk, "its kernel and DTB come from its own image");
        assert_eq!(pi.dtb_candidates.first().copied(), Some("bcm2710-rpi-3-b-plus.dtb"));
        assert_eq!(pi.min_cpus, 4, "QEMU's own minimum for the board");

        // Every Pi board QEMU 6.2 knows takes the same shape, and each names its own device trees.
        for (board, dtb) in [
            ("raspi0", "bcm2708-rpi-zero.dtb"),
            ("raspi1ap", "bcm2708-rpi-zero.dtb"),
            ("raspi2b", "bcm2709-rpi-2-b.dtb"),
            ("raspi3ap", "bcm2710-rpi-3-a-plus.dtb"),
            ("raspi3b", "bcm2710-rpi-3-b-plus.dtb"),
        ] {
            let profile = machine_profile(board, "aarch64");
            assert!(profile.sd_card && !profile.pci, "{board}");
            assert_eq!(profile.dtb_candidates.first().copied(), Some(dtb), "{board}");
        }
        // A board from a newer QEMU than this table knows still gets the Pi shape, and no candidates:
        // the start refuses by name rather than booting the wrong board's kernel.
        let future = machine_profile("raspi9", "aarch64");
        assert!(future.sd_card && future.dtb_candidates.is_empty());

        // Every other board is what the harness has always built, whatever the architecture.
        for (board, arch) in [("q35", "x86_64"), ("virt", "aarch64"), ("pseries", "ppc64le")] {
            let profile = machine_profile(board, arch);
            assert!(profile.pci && profile.screen && !profile.sd_card && !profile.firmware_from_disk, "{board}");
            assert_eq!(profile.min_cpus, 1, "{board}");
        }
        // …and the architectures with no PCI bus of their own keep their arch-derived answer.
        assert!(!machine_profile("s390-ccw-virtio", "s390x").pci);
        assert!(!machine_profile("virt", "arm").pci);
    }

    #[test]
    fn a_pi_refuses_a_share_and_a_tpm_with_its_own_reason() {
        // The two fields that hang off PCI. The architecture-level answers are the ones the form has
        // always used; these are the **board**-level ones, and the Pi is where they differ: aarch64
        // passes the architecture test and the board cannot carry either device.
        assert!(share_support("aarch64").is_ok(), "the architecture has PCI");
        let refused = share_support_for("raspi3b", "aarch64").unwrap_err();
        assert!(refused.contains("raspi3b") && refused.contains("PCI"), "{refused}");
        assert!(share_support_for("virt", "aarch64").is_ok());

        assert!(tpm_support_for("q35", "x86_64").is_ok());
        let refused = tpm_support_for("raspi3b", "aarch64").unwrap_err();
        assert!(refused.contains("raspi3b") && refused.contains("PCI"), "{refused}");
        // A board with PCI on an architecture without `tpm-tis` is refused for the architecture's own
        // reason, not the board's.
        let refused = tpm_support_for("virt", "aarch64").unwrap_err();
        assert!(refused.contains("x86"), "{refused}");
    }

    #[test]
    fn an_sd_card_is_a_power_of_two_gib() {
        // Measured in `§13`: the same image is refused at 6.26 GiB and boots at 8, so an operator's
        // `disk_gb` is a floor on a Pi board and the next power of two is what the card gets.
        assert_eq!(sd_card_size_gb(1), 1);
        assert_eq!(sd_card_size_gb(4), 4);
        assert_eq!(sd_card_size_gb(5), 8);
        assert_eq!(sd_card_size_gb(6), 8);
        assert_eq!(sd_card_size_gb(8), 8);
        assert_eq!(sd_card_size_gb(9), 16);
        assert_eq!(sd_card_size_gb(20), 32);
    }

    #[test]
    fn an_architecture_maps_to_the_binary_that_opens_it() {
        // The derivation the spec insists on: the operator declares the architecture, the binary
        // follows, and the host answers whether it has it.
        assert_eq!(platform_for("x86_64").unwrap().binary, "qemu-system-x86_64");
        assert_eq!(platform_for("aarch64").unwrap().machine, "virt");
        assert_eq!(platform_for("x86_64").unwrap().machine, "q35");

        // The aliases an operator's images actually use.
        assert_eq!(normalize_arch("AMD64"), "x86_64");
        assert_eq!(normalize_arch("arm64"), "aarch64");
        assert_eq!(normalize_arch(" ppc64el "), "ppc64le");

        // The binary is looked up in what the host has, and a missing one is a sentence, not a
        // QEMU parse error later.
        let present = vec!["qemu-system-x86_64".to_string()];
        assert_eq!(binary_for("amd64", &present).unwrap(), "qemu-system-x86_64");
        let refused = binary_for("aarch64", &present).unwrap_err();
        assert!(refused.contains("aarch64") && refused.contains("qemu-system-aarch64"), "{refused}");
    }

    #[test]
    fn an_architecture_we_do_not_know_is_refused_with_the_ones_we_do() {
        let refused = platform_for("sparc64").unwrap_err();
        assert!(refused.contains("sparc64"), "{refused}");
        assert!(refused.contains("x86_64") && refused.contains("riscv64"), "the list is named: {refused}");
    }

    #[test]
    fn the_picker_is_what_this_host_can_run_and_says_what_it_cannot() {
        // The list a recipe form offers: every platform we know, `present` decided by the binaries
        // discovery found — never by configuration.
        let present = vec!["qemu-system-x86_64".to_string(), "qemu-system-aarch64".to_string()];
        let rows = choices(&present);
        assert_eq!(rows.len(), ALL.len(), "nothing is hidden: a missing one is shown as missing");
        let x86 = rows.iter().find(|choice| choice.arch == "x86_64").unwrap();
        assert!(x86.present && x86.machine == "q35");
        let arm = rows.iter().find(|choice| choice.arch == "aarch64").unwrap();
        assert!(arm.present && arm.binary == "qemu-system-aarch64");
        let riscv = rows.iter().find(|choice| choice.arch == "riscv64").unwrap();
        assert!(!riscv.present, "no binary on this host, so the picker must disable it");
        assert_eq!(riscv.binary, "qemu-system-riscv64", "and name what would provide it");
        assert!(choices(&[]).iter().all(|choice| !choice.present));
        // The order is the picker's (x86 first), not the host's discovery order.
        assert_eq!(choices(&present)[0].arch, "x86_64");
    }
}
