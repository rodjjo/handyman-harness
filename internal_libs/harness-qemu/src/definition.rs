//! A machine's definition: what it is, what it boots, and where its disk lives.
//!
//! One workspace's machines live in `<db>/workspace_<id>/vms.yml`, beside the sessions — the
//! **definition** is in the database (it is small, and it is the workspace's, not a session's), while
//! the disk is in the workspace itself (`specs/qemu-vms-specs.md` §1, §3.3).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortMapping {
    /// `[addr:]port` on the host; `2222` means `127.0.0.1:2222`.
    pub host: String,
    /// The guest's port.
    pub to: u16,
    /// `tcp` (v1) or `udp`.
    pub proto: String,
}

fn default_proto() -> String {
    "tcp".to_string()
}

/// **Two spellings, one mapping.** What is *written* is the object
/// (`{ host: 2222, to: 22, proto: tcp }`) — that is what `vms.yml` and the API's status carry — but what
/// an operator *types* in a list is the shorthand, which the API's error message has promised since the
/// feature was written and never accepted: `["2222:22", "0.0.0.0:8080:80", "5353:53/udp"]`. The grammar
/// lives with the parser that validates a host spec
/// ([`harness_vm_network::ports::PortMapping::parse_spec`]), so a typo is refused in the same words
/// whichever spelling it was written in, and a hand-edited `vms.yml` may use either.
impl<'de> Deserialize<'de> for PortMapping {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// The object spelling, strict about its fields: a typo is named, not silently defaulted.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full {
            host: String,
            to: u16,
            #[serde(default = "default_proto")]
            proto: String,
        }

        struct PortMappingVisitor;

        impl<'de> serde::de::Visitor<'de> for PortMappingVisitor {
            type Value = PortMapping;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a port mapping: \"2222:22\", \"0.0.0.0:8080:80\", \"5353:53/udp\" or { host, to, proto }")
            }

            fn visit_str<E>(self, text: &str) -> Result<PortMapping, E>
            where
                E: serde::de::Error,
            {
                let (host, to, proto) = harness_vm_network::ports::PortMapping::parse_spec(text).map_err(E::custom)?;
                Ok(PortMapping { host, to, proto })
            }

            fn visit_map<A>(self, map: A) -> Result<PortMapping, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let full = Full::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(PortMapping { host: full.host, to: full.to, proto: full.proto })
            }
        }

        deserializer.deserialize_any(PortMappingVisitor)
    }
}

impl PortMapping {
    /// The host address, `127.0.0.1` when the operator named none.
    pub fn host_addr(&self) -> &str {
        match self.host.rsplit_once(':') {
            Some((addr, _)) => addr,
            None => "127.0.0.1",
        }
    }

    /// The host port.
    pub fn host_port(&self) -> Result<u16, String> {
        let port = self.host.rsplit_once(':').map(|(_, port)| port).unwrap_or(self.host.as_str());
        port.parse::<u16>().map_err(|_| format!("'{}' is not a port", self.host))
    }

}

/// Which firmware a machine boots, and where it comes from (`§1.1.1`, `§1.5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirmwareRef {
    /// `library` (a `<db>/vm-images/<id>` of kind `firmware`) or `host` (a path on this host).
    pub source: String,
    /// The library item id, or the host path.
    pub code: String,
    /// The host variables file, for `source: host` with UEFI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars: Option<String>,
}

impl FirmwareRef {
    /// Whether this names a library item.
    pub fn is_library(&self) -> bool {
        self.source.trim().eq_ignore_ascii_case("library")
    }

    /// Whether this names a host path.
    pub fn is_host(&self) -> bool {
        self.source.trim().eq_ignore_ascii_case("host")
    }
}

/// How a machine's **screen** is presented (`specs/qemu-vms-specs.md` §6.2).
///
/// The default is a serial console and nothing else: a headless machine has no video device, no
/// pointer and no VNC socket, which is what every recipe and every existing definition already means.
/// `vnc` is the graphical machine — a video device, an absolute pointer, and QEMU's own RFB server on
/// a unix socket inside the machine's private `/tmp` — and it is **opt-in per machine**, so the cost
/// (a device, a socket, a viewer) is paid only where the operator asked for a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VmDisplay {
    /// A serial console only.
    Serial,
    /// A graphical screen, served over VNC.
    Vnc,
}

impl Default for VmDisplay {
    fn default() -> Self {
        VmDisplay::Serial
    }
}

impl VmDisplay {
    /// Parse the operator's word for it.
    pub fn parse(value: &str) -> Result<VmDisplay, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "serial" | "console" | "headless" | "" => Ok(VmDisplay::Serial),
            "vnc" | "graphical" | "gui" => Ok(VmDisplay::Vnc),
            other => Err(format!("'{other}' is not a display mode (serial, vnc)")),
        }
    }

    /// The word for a status or a definition.
    pub fn as_str(self) -> &'static str {
        match self {
            VmDisplay::Serial => "serial",
            VmDisplay::Vnc => "vnc",
        }
    }

    /// Whether this machine has a screen to look at (and therefore a VNC socket).
    pub fn is_graphical(self) -> bool {
        matches!(self, VmDisplay::Vnc)
    }
}

/// The 9p mount tag a machine's shared folder is given (`§3.8`).
///
/// Fixed rather than derived from the directory's name: the guest mounts it by tag, and a command
/// written once (`mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host`) should keep
/// working when the operator points the share somewhere else.
pub const SHARE_TAG: &str = "hostshare";

/// One virtual machine, as persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmDefinition {
    /// The machine id (`<db>/runtime/vm/<id>/`, and the workspace's `<id>/` directory).
    pub id: String,
    /// The display name.
    pub name: String,
    /// The architecture (normalized): which `qemu-system-*` binary runs it.
    pub arch: String,
    /// The `-machine` type.
    pub machine: String,
    /// The base image this machine's disk was overlaid from, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The installation image attached while the machine is installing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    /// An **installation image inside the machine's own workspace** (`§1.4`), as a path relative to it
    /// (`isos/autoinstall.iso`), which **wins** over [`installer`](Self::installer) when it is set.
    ///
    /// It is how a machine installs from a medium no recipe knows: an agent downloads or generates one
    /// into its workspace — the one place it may write — and names it here, while the medium the recipe
    /// (or the library) names stays the default, so clearing this falls back to it. The path is
    /// validated on the way in (relative, inside the workspace, no `..`, no symlink out) and the file
    /// must **exist when the machine starts** — deliberately not when it is defined, because fetching
    /// the image after defining the machine is the order that takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_path: Option<String>,
    /// The firmware it boots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<FirmwareRef>,
    /// Memory in MiB.
    pub memory_mb: u32,
    /// Virtual CPUs.
    pub cpus: u16,
    /// The target disk's virtual size in GiB.
    pub disk_gb: u32,
    /// The target disk's format (`qcow2`).
    #[serde(default = "default_disk_format")]
    pub disk_format: String,
    /// How its screen is presented (`serial` by default, `vnc` for a graphical machine, §6.2).
    #[serde(default)]
    pub display: VmDisplay,
    /// Whether the machine has a **TPM 2.0**, emulated by `swtpm` on the host (`§3.7`).
    ///
    /// Off by default — a machine without one is what every definition written before this meant, and
    /// what every recipe still means. The guest sees `tpm-tis`, a device the **x86** machines have, so
    /// the field is offered for `x86_64` and `i386` and refused by name anywhere else.
    #[serde(default)]
    pub tpm: bool,
    /// The **keyboard layout the guest runs** (`§3.6.1`), as a QEMU keymap name (`en-us`, `pt-br`).
    ///
    /// It is the guest's, not the operator's: the operator may switch their own keyboard between
    /// layouts at will, and the character they type is the invariant — the harness has to place that
    /// character where *the guest* keeps it. `None` means `en-us`, which is also what the static table
    /// is, so a machine that never says otherwise behaves exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<String>,
    /// The **shared folder** this machine offers its guest (`§3.8`): a path **inside this machine's
    /// workspace**, relative to it (`share`, `shared/data`), mounted in the guest over 9p and
    /// read-write. The folder is created when the machine starts if it is not there yet.
    ///
    /// Relative on purpose: the workspace is the boundary — nothing outside it can ever be shared —
    /// and the definition stays valid if the workspace moves. `None`, the default, means the guest has
    /// no view of the host's files at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// Host-to-guest port mappings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortMapping>,
    /// Whether the machine is started with the harness.
    #[serde(default)]
    pub autostart: bool,
    /// The network mode chosen at start (`tap`, `user`), recorded for the status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The accelerator chosen at start (`kvm`, `tcg`), recorded for the status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel: Option<String>,
    /// The address the relay (or QEMU's DHCP) gave the guest, once it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    /// Creation date (`YYYY-MM-DD`).
    #[serde(default)]
    pub created: String,
    /// A note for the operator, when a start failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

fn default_disk_format() -> String {
    "qcow2".to_string()
}

impl VmDefinition {
    /// The keyboard layout this machine's guest runs (`§3.6.1`): `en-us` unless it says otherwise.
    ///
    /// It is the **guest's** layout, and the harness translates a keystroke's *character* through it —
    /// the operator may switch their own keyboard between ABNT2 and English at will, so a physical key
    /// means different things at the two ends and only the character is invariant.
    pub fn keyboard_layout(&self) -> &str {
        self.keyboard.as_deref().map(str::trim).filter(|value| !value.is_empty()).unwrap_or("en-us")
    }

    /// The target disk's path inside the workspace.
    pub fn disk_path(&self, workspace: &Path) -> PathBuf {
        vm_dir(workspace, &self.id).join(match self.disk_format.as_str() {
            "raw" => "disk.raw",
            _ => "disk.qcow2",
        })
    }

    /// The per-VM copy of a UEFI variable store.
    pub fn vars_path(&self, workspace: &Path) -> PathBuf {
        vm_dir(workspace, &self.id).join("efivars.fd")
    }

    /// The directory the machine's **TPM state** lives in, inside the workspace (`§3.7`).
    ///
    /// Not in the runtime directory, which a start wipes: the state the emulator writes
    /// (`tpm2-00.permall`) is the machine's, like its disk and its UEFI variables, and a machine that
    /// restarts must find the same TPM — otherwise a guest that sealed a secret to its TPM would find
    /// the secret unsealed after an ordinary stop and start.
    pub fn tpm_state_path(&self, workspace: &Path) -> PathBuf {
        vm_dir(workspace, &self.id).join("tpm")
    }

    /// The MAC as bytes, for the network engine (which speaks in `[u8; 6]`).
    pub fn mac_bytes(&self) -> [u8; 6] {
        let text = self.mac();
        let mut bytes = [0u8; 6];
        for (index, part) in text.split(':').enumerate() {
            if index >= 6 {
                break;
            }
            bytes[index] = u8::from_str_radix(part, 16).unwrap_or(0);
        }
        bytes
    }

    /// The MAC address derived from the machine id, so a lease sticks across restarts (`§3.2`).
    pub fn mac(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.id.as_bytes());
        let digest = hasher.finalize();
        // The locally-administered prefix QEMU uses for its own default NIC (`52:54:00`), then three
        // bytes of the hash: stable for the machine, different between machines.
        format!("52:54:00:{:02x}:{:02x}:{:02x}", digest[0], digest[1], digest[2])
    }

    /// Whether the installation medium is attached: whenever the definition names one.
    ///
    /// It stays attached for the machine's life, which is what makes the boot order a *fallback*: an
    /// installed guest boots its disk, and a blank one falls through to the medium. Nothing has to be
    /// marked "installed" for either to happen (`§1.4`).
    pub fn attaches_installer(&self) -> bool {
        // Either spelling attaches a medium: the workspace file wins over the library item, and a
        // machine with neither boots only its own disk (`§1.4`).
        self.installer.is_some() || self.installer_path.is_some()
    }
}

/// The directory one machine's files live in, inside the workspace.
pub fn vm_dir(workspace: &Path, vm: &str) -> PathBuf {
    workspace.join(".harness").join("vms").join(vm)
}

/// The store behind `<db>/workspace_<id>/vms.yml`: a list of definitions, read and written whole.
#[derive(Debug, Clone)]
pub struct VmStore {
    file: PathBuf,
}

impl VmStore {
    /// The store for one workspace's file.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        VmStore { file: file.into() }
    }

    /// The file this store reads and writes.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Every machine of the workspace, in the order they were created.
    pub fn list(&self) -> Result<Vec<VmDefinition>, String> {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.file.display())),
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_yaml::from_str(&text).map_err(|err| format!("'{}' is not a valid vms.yml: {err}", self.file.display()))
    }

    /// One machine by id.
    pub fn get(&self, id: &str) -> Result<VmDefinition, String> {
        self.list()?
            .into_iter()
            .find(|vm| vm.id == id)
            .ok_or_else(|| format!("no machine '{id}' is defined in this workspace"))
    }

    /// Write a machine's definition (replacing it when it exists).
    pub fn put(&self, definition: &VmDefinition) -> Result<(), String> {
        let mut all = self.list()?;
        match all.iter_mut().find(|vm| vm.id == definition.id) {
            Some(existing) => *existing = definition.clone(),
            None => all.push(definition.clone()),
        }
        self.write(&all)
    }

    /// Remove a machine's definition.
    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut all = self.list()?;
        let before = all.len();
        all.retain(|vm| vm.id != id);
        if all.len() == before {
            return Err(format!("no machine '{id}' is defined in this workspace"));
        }
        self.write(&all)
    }

    /// Write the whole list.
    fn write(&self, all: &[VmDefinition]) -> Result<(), String> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
        }
        let text = serde_yaml::to_string(all).map_err(|err| format!("cannot serialize the machines: {err}"))?;
        std::fs::write(&self.file, text).map_err(|err| format!("cannot write '{}': {err}", self.file.display()))
    }
}

/// A machine's status: its definition plus what the manager knows right now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VmStatus {
    /// The machine id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// `running`, `stopped` or `failed`.
    pub state: String,
    /// The architecture it runs (`x86_64`): what decides which `qemu-system-*` binary opens it, and
    /// what a TPM or a screen is offered against (`§3.7`).
    pub arch: String,
    /// The `-machine` type it runs (`q35`), as the definition carries it.
    pub machine: String,
    /// When it was defined (`YYYY-MM-DD`).
    pub created: String,
    /// The base image the disk was overlaid from, when it was.
    pub image: Option<String>,
    /// The installation image attached while installing.
    pub installer: Option<String>,
    /// The installation image this machine takes from its **own workspace**, when it names one (`§1.4`).
    pub installer_path: Option<String>,
    /// Memory in MiB.
    pub memory_mb: u32,
    /// Virtual CPUs.
    pub cpus: u16,
    /// The target disk's virtual size in GiB.
    pub disk_gb: u32,
    /// The accelerator the machine runs (or ran) with.
    pub accel: Option<String>,
    /// The network mode (`tap`, `user`).
    pub network: Option<String>,
    /// How the machine's screen is presented (`serial`, `vnc`; §6.2).
    pub display: String,
    /// Whether the machine has a TPM 2.0 emulator (`§3.7`).
    pub tpm: bool,
    /// The host directory shared with the guest, when there is one (`§3.8`).
    pub share: Option<String>,
    /// The keyboard layout the guest runs (`§3.6.1`), which is what a keystroke is translated through.
    pub keyboard: String,
    /// The guest's address, once it has one.
    pub ip: Option<String>,
    /// The guest's IPv6 address (`§4.10`): the link-local it forms for itself, and the ULA DHCPv6
    /// leases it once the guest asks.
    pub ip6: Option<String>,
    /// The port mappings.
    pub ports: Vec<PortStatus>,
    /// The target disk's actual size on the host, in bytes.
    pub disk_bytes: u64,
    /// Why the machine is not running, when that is the case.
    pub error: Option<String>,
    /// The network's own detail, while the machine has one: the mode, the address, the MAC, the
    /// isolation policy, the relay's counters and each port mapping's state (`§4.7` — "the network is
    /// up but the guest is silent" must be diagnosable). Absent for a machine that is not running, and
    /// for one on QEMU's user-mode fallback, which has no relay of ours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_detail: Option<harness_vm_network::engine::NetworkSnapshot>,
}

/// One port mapping's status (`§4.3`): the mapping, and whether it is bound.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PortStatus {
    /// The host side (`127.0.0.1:2222`).
    pub host: String,
    /// The guest's port.
    pub to: u16,
    /// `tcp` or `udp`.
    pub proto: String,
    /// `mapped` in the fallback network, `failed` when the host port is taken, `pending` before the
    /// machine runs.
    pub state: String,
}

impl VmStatus {
    /// A status from a definition and the runtime facts around it.
    pub fn new(
        definition: &VmDefinition,
        state: &str,
        disk_bytes: u64,
        error: Option<String>,
    ) -> VmStatus {
        VmStatus {
            id: definition.id.clone(),
            name: definition.name.clone(),
            state: state.to_string(),
            arch: definition.arch.clone(),
            image: definition.image.clone(),
            share: definition.share.clone(),
            keyboard: definition.keyboard_layout().to_string(),
            installer: definition.installer.clone(),
            installer_path: definition.installer_path.clone(),
            memory_mb: definition.memory_mb,
            cpus: definition.cpus,
            disk_gb: definition.disk_gb,
            machine: definition.machine.clone(),
            created: definition.created.clone(),
            accel: definition.accel.clone(),
            network: definition.network.clone(),
            // How the machine's screen is presented. This used to be hardcoded to `vnc` while every
            // machine had one ("the stored field is read for old files"), and that stopped being true
            // with the Raspberry Pi: the board has no screen QEMU can show. The status is what the panel
            // reads to decide whether to offer a Screen pane, so it reports the **definition's** own
            // answer (`§1.1`, `§13`).
            display: definition.display.as_str().to_string(),
            tpm: definition.tpm,
            ip: definition.ip.clone(),
            ip6: None,
            ports: definition
                .ports
                .iter()
                .map(|port| PortStatus {
                    host: format!("{}:{}", port.host_addr(), port.host_port().unwrap_or(0)),
                    to: port.to,
                    proto: port.proto.clone(),
                    state: if state == "running" { "mapped".to_string() } else { "pending".to_string() },
                })
                .collect(),
            disk_bytes,
            error,
            network_detail: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Just the field under test, for a YAML file that names nothing else.
    #[derive(serde::Deserialize, serde::Serialize)]
    struct DefinitionPorts {
        #[serde(default)]
        ports: Vec<PortMapping>,
    }

    fn definition(id: &str) -> VmDefinition {
        VmDefinition {
            id: id.to_string(),
            name: id.to_string(),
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
            ports: Vec::new(),
            autostart: false,
            network: None,
            accel: None,
            ip: None,
            created: "2025-01-01".to_string(),
            notes: None,
        }
    }

    #[test]
    fn a_display_mode_parses_round_trips_and_refuses_a_typo() {
        assert_eq!(VmDisplay::parse("vnc").unwrap(), VmDisplay::Vnc);
        assert_eq!(VmDisplay::parse("Graphical").unwrap(), VmDisplay::Vnc);
        assert_eq!(VmDisplay::parse(" headless ").unwrap(), VmDisplay::Serial);
        assert_eq!(VmDisplay::parse("").unwrap(), VmDisplay::Serial, "an empty value is the default");
        assert!(VmDisplay::parse("spice").unwrap_err().contains("serial, vnc"));
        assert_eq!(VmDisplay::default(), VmDisplay::Serial, "a machine is headless unless it says so");
        assert!(VmDisplay::Vnc.is_graphical() && !VmDisplay::Serial.is_graphical());

        // The definition and its status carry it, and an older file without the key reads as serial.
        let mut vm = definition("vm-1");
        assert_eq!(vm.display, VmDisplay::Serial, "the default for an existing definition");
        vm.display = VmDisplay::Vnc;
        let yaml = serde_yaml::to_string(&vm).expect("it serializes");
        assert!(yaml.contains("display: vnc"), "{yaml}");
        let back: VmDefinition = serde_yaml::from_str(&yaml).expect("it parses");
        assert_eq!(back.display, VmDisplay::Vnc);
        let without = yaml.replace("display: vnc\n", "");
        let older: VmDefinition = serde_yaml::from_str(&without).expect("an older file parses");
        assert_eq!(older.display, VmDisplay::Serial, "a file written before this existed is headless");
        let status = VmStatus::new(&vm, "stopped", 0, None);
        assert_eq!(status.display, "vnc");
    }

    #[test]
    fn a_port_mapping_reads_both_ways_and_still_refuses_a_typo() {
        // The API's own error message has always said `ports must be ["2222:22"] or [{host, to,
        // proto}]` — and only the second spelling was ever accepted. Both are now, in the one grammar
        // the dialog's Ports field takes, and the object spelling stays strict about its fields.
        let shorthand: Vec<PortMapping> =
            serde_json::from_str(r#"["2222:22", "0.0.0.0:8080:80", "5353:53/udp"]"#).expect("the list spelling");
        assert_eq!(shorthand[0], PortMapping { host: "2222".into(), to: 22, proto: "tcp".into() });
        assert_eq!(shorthand[1], PortMapping { host: "0.0.0.0:8080".into(), to: 80, proto: "tcp".into() });
        assert_eq!(shorthand[2], PortMapping { host: "5353".into(), to: 53, proto: "udp".into() });

        let objects: Vec<PortMapping> = serde_json::from_str(r#"[{"host": "127.0.0.1:2222", "to": 22}]"#)
            .expect("the object spelling, with the transport defaulted");
        assert_eq!(objects[0], PortMapping { host: "127.0.0.1:2222".into(), to: 22, proto: "tcp".into() });

        // A `vms.yml` may use either spelling, and what is written back is always the object.
        let yaml = "ports:\n  - 2222:22\n  - host: 0.0.0.0:8080\n    to: 80\n    proto: udp\n";
        let parsed: DefinitionPorts = serde_yaml::from_str(yaml).expect("a hand-edited file");
        assert_eq!(parsed.ports.len(), 2);
        assert_eq!(parsed.ports[1].proto, "udp");
        let written = serde_yaml::to_string(&parsed).expect("it serializes");
        assert!(written.contains("host: '2222'"), "the canonical spelling is the object: {written}");
        assert!(!written.contains("- 2222:22"), "{written}");

        // A typo is a sentence naming the piece that is wrong, in either spelling.
        let bad: Result<Vec<PortMapping>, _> = serde_json::from_str(r#"["2222"]"#);
        assert!(bad.unwrap_err().to_string().contains("has no guest port"), "the shorthand is validated");
        let unknown: Result<Vec<PortMapping>, _> = serde_json::from_str(r#"[{"host": "2222", "to": 22, "protoo": "tcp"}]"#);
        assert!(unknown.unwrap_err().to_string().contains("unknown field"), "the object stays strict");
    }

    #[test]
    fn a_workspace_installation_image_wins_over_the_library_one() {
        // §1.4: a recipe (or a library item) names the medium, and the machine may name a file in its
        // own workspace instead — the agent that generated an autoinstall ISO, or downloaded one no
        // recipe has. Either one attaches a medium; neither leaves the machine with nothing.
        let mut vm = definition("vm-1");
        assert!(!vm.attaches_installer(), "a machine with no medium has nothing to fall back to");
        vm.installer = Some("debian-netinst".to_string());
        assert!(vm.attaches_installer(), "a library item is a medium");
        assert_eq!(vm.installer_path, None);
        let status = VmStatus::new(&vm, "stopped", 0, None);
        assert_eq!(status.installer.as_deref(), Some("debian-netinst"));
        assert_eq!(status.installer_path, None);

        // Both may be recorded — that is what makes clearing the path fall back on the recipe's medium.
        vm.installer_path = Some("isos/autoinstall.iso".to_string());
        assert!(vm.attaches_installer());
        let status = VmStatus::new(&vm, "stopped", 0, None);
        assert_eq!(status.installer_path.as_deref(), Some("isos/autoinstall.iso"), "{status:?}");
        let yaml = serde_yaml::to_string(&vm).expect("it serializes");
        assert!(yaml.contains("installer_path: isos/autoinstall.iso"), "{yaml}");
        let back: VmDefinition = serde_yaml::from_str(&yaml).expect("it parses");
        assert_eq!(back.installer_path.as_deref(), Some("isos/autoinstall.iso"));
        // A file written before this existed parses as a machine with no workspace medium.
        let older: VmDefinition =
            serde_yaml::from_str(&yaml.replace("installer_path: isos/autoinstall.iso\n", "")).expect("an older file");
        assert_eq!(older.installer_path, None);

        // …and a workspace file on its own is a medium too.
        let mut only_path = definition("vm-2");
        only_path.installer_path = Some("isos/generated.iso".to_string());
        assert!(only_path.attaches_installer(), "the file is the medium when the library has none");
    }

    #[test]
    fn a_machine_has_no_tpm_unless_it_says_so_and_the_state_is_its_own() {
        // §3.7: the field is off by default and an older file reads as off; the emulator's state is
        // the machine's own -- beside its disk, never in the runtime directory a start wipes.
        let mut vm = definition("vm-1");
        assert!(!vm.tpm, "the default for an existing definition");
        vm.tpm = true;
        let yaml = serde_yaml::to_string(&vm).expect("it serializes");
        assert!(yaml.contains("tpm: true"), "{yaml}");
        let back: VmDefinition = serde_yaml::from_str(&yaml).expect("it parses");
        assert!(back.tpm);
        let older: VmDefinition =
            serde_yaml::from_str(&yaml.replace("tpm: true\n", "")).expect("an older file parses");
        assert!(!older.tpm, "a file written before this existed has no TPM");
        assert_eq!(vm.tpm_state_path(Path::new("/ws")), PathBuf::from("/ws/.harness/vms/vm-1/tpm"));
        let status = VmStatus::new(&vm, "stopped", 0, None);
        assert!(status.tpm);
        assert_eq!(status.arch, "x86_64", "the status says what the machine runs on");
        assert_eq!(status.machine, "q35", "and the machine type it was defined with");
        assert_eq!(status.created, "2025-01-01", "and when it was defined");
    }

    #[test]
    fn a_mac_is_stable_for_a_machine_and_different_between_machines() {
        // A DHCP lease has to stick to a machine across restarts, and two machines must not collide.
        let one = definition("a4f0");
        let two = definition("b7c1");
        assert_eq!(one.mac(), definition("a4f0").mac(), "the same machine, the same MAC");
        assert_ne!(one.mac(), two.mac());
        assert!(one.mac().starts_with("52:54:00:"), "the locally administered prefix: {}", one.mac());
        assert_eq!(one.mac().split(':').count(), 6);
        // The network engine takes the same address as bytes, and it must be the same address.
        let bytes = one.mac_bytes();
        assert_eq!(
            format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]),
            one.mac(),
        );
    }

    #[test]
    fn the_store_round_trips_and_refuses_an_unknown_machine() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp/qemu-store-test");
        let _ = std::fs::remove_dir_all(&root);
        let store = VmStore::new(root.join("workspace_1/vms.yml"));
        assert!(store.list().unwrap().is_empty(), "no file, no machines");

        store.put(&definition("debian")).unwrap();
        store.put(&definition("alpine")).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(store.get("alpine").unwrap().id, "alpine");

        // An update replaces in place, keeping the order.
        let mut updated = store.get("debian").unwrap();
        updated.memory_mb = 4096;
        store.put(&updated).unwrap();
        let all = store.list().unwrap();
        assert_eq!(all[0].id, "debian");
        assert_eq!(all[0].memory_mb, 4096);
        assert_eq!(all.len(), 2);

        store.remove("alpine").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(store.get("alpine").is_err());

        // The file is YAML a person can read, and an unknown key in it is an error rather than a
        // silently ignored field.
        let text = std::fs::read_to_string(store.file()).unwrap();
        assert!(text.contains("memory_mb: 4096"), "{text}");
        std::fs::write(store.file(), format!("{text}\n- id: broken\n  nope: true\n")).unwrap();
        assert!(store.list().unwrap_err().contains("vms.yml"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_port_mapping_defaults_to_loopback() {
        // Exposing a guest to the LAN is an explicit address, never the default (spec §4.3).
        let bare = PortMapping { host: "2222".to_string(), to: 22, proto: "tcp".to_string() };
        assert_eq!(bare.host_addr(), "127.0.0.1");
        assert_eq!(bare.host_port().unwrap(), 2222);
        assert_eq!(format!("{}:{}:{}", bare.proto, bare.host_addr(), bare.to), "tcp:127.0.0.1:22");

        let explicit = PortMapping { host: "0.0.0.0:8080".to_string(), to: 80, proto: "tcp".to_string() };
        assert_eq!(explicit.host_addr(), "0.0.0.0");
    }

    #[test]
    fn a_definition_that_still_carries_the_removed_fields_is_refused_by_name() {
        // There is no install phase and no stored boot order any more, and no migration path: the schema
        // is closed, so a file carrying either says which key it does not know instead of quietly
        // booting something the operator did not ask for.
        for key in ["install: pending", "boot:\n  order: d"] {
            let text = format!("id: 8f2c\nname: netinst\narch: x86_64\nmachine: q35\n{key}\nmemory_mb: 1024\ncpus: 1\ndisk_gb: 8\n");
            let err = serde_yaml::from_str::<VmDefinition>(&text).unwrap_err().to_string();
            let word = key.split(':').next().unwrap();
            assert!(err.contains(word), "the refusal names {word}: {err}");
        }
    }

    #[test]
    fn the_installation_medium_is_attached_whenever_the_definition_names_one() {
        // What makes the boot order a policy rather than a phase: the medium is there for as long as the
        // definition names one, so a blank disk installs and an installed one boots its disk and never
        // consults it.
        let mut vm = definition("netinst");
        assert!(!vm.attaches_installer(), "a machine with no medium has nothing to fall back to");
        vm.installer = Some("debian-netinst".to_string());
        assert!(vm.attaches_installer(), "a definition with an installer attaches it");
    }
}
