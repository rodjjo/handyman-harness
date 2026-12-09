//! A command's place on the machines' network (`specs/qemu-vms-specs.md` §4.11).
//!
//! The operator's request was plain: *"I want the bash to have access to all the VMs in the workspace,
//! so commands like ping, ssh and others can work."* No proxy can carry ICMP, so a command that pings
//! has to be **on the wire** — which means a network namespace of its own, a tap inside it, and the
//! harness's relay at the other end of that tap. The command then holds an address on the machines'
//! subnet, and the isolation rules apply to it exactly as they apply to a machine: it reaches the
//! machines of **its workspace**, and nothing else.
//!
//! Three pieces live here, and one lives in the wrapper (`--vm-tap`):
//!
//! 1. [`check_workspace_network`] — the deployment's answer to "can this host give an element its
//!    workspace's network?", asked **once at start-up** (there is no other mode to fall back to).
//! 2. [`VmNetwork`] — the harness's half, implemented where both the sessions and the machines' network
//!    are visible (`harness-core`), so this crate never learns what a virtual machine is.
//! 3. [`send_fd`] / [`recv_fd`] — the hand-off: the wrapper makes the tap, the harness receives its
//!    descriptor and becomes the relay. `--pass-fd` is the same mechanism in the other direction.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::RawFd;

/// The device node a command's tap is made from.
pub const TAP_DEVICE: &str = "/dev/net/tun";

/// Whether a tap can be made on this host: [`TAP_DEVICE`] has to exist and be openable.
///
/// The wrapper makes the tap inside the command's namespace, and it refuses when the open fails.
/// Since every command joins the machines' network, that refusal would fail **every**
/// shell in the deployment — which is exactly what an operator reported as *"the command's network
/// never arrived: the wrapper closed before sending its tap"*.
///
/// The driver being available is not the same as the node being there: `CONFIG_TUN=y` builds it
/// into the kernel, so no module load ever asks udev to create `/dev/net/tun`, and a host can be
/// missing it (this one was). There is no fallback — a command is refused rather than run outside
/// its workspace's network — so the deployment checks this at startup ([`check_workspace_network`])
/// instead of failing every shell. See `specs/qemu-vms-specs.md` §4.11.
pub fn tap_available() -> bool {
    tap_available_at(std::path::Path::new(TAP_DEVICE))
}

/// Whether this host can give every command the workspace network, asked **once at startup**.
///
/// The workspace network is the only mode: an element of a workspace reaches its peers and the
/// internet, a command is refused rather than run outside it, and there is no host-network fallback
/// to fall back to. A host that cannot provide the device the tap is made from, or the namespaces
/// the tap lives in, therefore cannot run a single command — so the harness says so at boot (next
/// to `check_tls`, before a session is loaded) rather than letting every `bash` call fail with the
/// wrapper's refusal.
pub fn check_workspace_network() -> Result<(), String> {
    if !tap_available() {
        return Err(format!(
            "{TAP_DEVICE} cannot be opened: every command, container and machine joins the \
             workspace network, whose device (a tap) is made from it. Load the `tun` module and \
             create the node (`sudo modprobe tun`, or `install-system-deps.sh`)"
        ));
    }
    harness_sandbox::exec::probe_workspace_network()
}

/// [`tap_available`] against a named node, so the rule can be tested without this host's `/dev`.
fn tap_available_at(path: &std::path::Path) -> bool {
    // The wrapper opens the node for reading and writing (it configures the interface through it),
    // so a node that cannot be written is no tap: probing with the same access is the honest test.
    std::fs::OpenOptions::new().read(true).write(true).open(path).is_ok()
}

/// A reserved place on the machines' network, as the harness hands it to the wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedPeer {
    /// The id the lease and the address-book entry are keyed by.
    pub id: String,
    /// The address the command will hold.
    pub ip: Ipv4Addr,
    /// Its IPv6 address (the link-local the tap forms for itself).
    pub ip6: Ipv6Addr,
    /// Its MAC: the wrapper configures the tap with it, and the relay addresses frames to it.
    pub mac: [u8; 6],
    /// The machines' subnet prefix, for the tap's address.
    pub prefix: u8,
    /// The gateway the tap routes through: the relay's own address on that subnet.
    pub gateway: Ipv4Addr,
    /// The **workspace** whose machines this command may reach (`§4.11`): resolved when the address is
    /// reserved, and carried here because attaching and detaching need it and take no session id.
    pub workspace: String,
    /// The name this peer answers to (`vm-<name>` from a machine's side), for the log line.
    pub name: String,
}

impl ReservedPeer {
    /// The tap's configuration, as the wrapper is told it.
    pub fn tap(&self, report_fd: RawFd, resolv: Option<std::path::PathBuf>) -> harness_sandbox::exec::VmTap {
        harness_sandbox::exec::VmTap {
            cidr: format!("{}/{}", self.ip, self.prefix),
            gateway: self.gateway.to_string(),
            mac: self.mac.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(":"),
            report_fd,
            resolv,
        }
    }
}

/// The harness's half of the feature: who hands out the address, and who takes the tap.
///
/// Implemented in `harness-core`, where the session's workspace and the deployment's network are both
/// visible. A runtime built without one cannot run a command at all: the workspace network is the only
/// mode, and a command outside it is the thing the mode exists to prevent.
pub trait VmNetwork: Send + Sync {
    /// Reserve an address for a command of `session_id`, on **its** workspace's network.
    ///
    /// The address comes first because the wrapper has to configure the tap with it; `attach` gives it
    /// the wire. There is no "does not join": **every** element of a workspace is on that workspace's
    /// network, so a reservation that cannot be made is an `Err` and the command does **not** run —
    /// running it on the host's network would put an element of the workspace silently outside it,
    /// able to reach the operator's machine and unable to reach its own peers.
    fn reserve(&self, session_id: &str) -> Result<ReservedPeer, String>;

    /// Take the command's tap: from here the harness reads and writes its frames.
    fn attach(&self, peer: &ReservedPeer, tap: std::fs::File) -> Result<(), String>;

    /// The command is gone: give the address back and forget it.
    fn detach(&self, peer: &ReservedPeer);
}

/// Let `fd` survive an `exec` into the wrapper: Rust creates socketpairs close-on-exec, and the
/// wrapper can only send back a tap if it is first able to inherit the descriptor to send it on.
pub fn clear_cloexec(fd: RawFd) -> Result<(), String> {
    // SAFETY: `fcntl` with `F_GETFD`/`F_SETFD` on a descriptor the caller owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!("descriptor {fd} is not open ({})", io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(format!("descriptor {fd} cannot be inherited ({})", io::Error::last_os_error()));
    }
    Ok(())
}

/// Hand `fd` to the process at the other end of `socket` (`SCM_RIGHTS`), with one byte of payload, and
/// receive one back.
///
/// Both live in `harness-vm-network::tap` now: the wrapper is not the only thing that joins the
/// machines' network any more — a container's helper does too — and the descriptor passing is the same
/// code for both. These re-exports keep the wrapper's call sites exactly as they were.
pub use harness_vm_network::tap::{recv_fd, send_fd};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_descriptor_survives_the_round_trip() {
        // The hand-off the feature rests on: the wrapper's tap arrives in the harness, still open.
        use std::os::unix::net::UnixStream;
        let (writer, reader) = UnixStream::pair().expect("a socketpair");
        let file = std::fs::File::open("/dev/null").expect("/dev/null");
        use std::os::fd::AsRawFd as _;
        send_fd(writer.as_raw_fd(), file.as_raw_fd()).expect("the hand-off");
        let (fd, byte) = recv_fd(&reader).expect("the tap");
        assert_eq!(byte, 1, "the payload byte marks a report");
        // The received descriptor is a real one: reading it works, and it is not the sender's number.
        let mut received = std::fs::File::from(fd);
        let mut buffer = [0u8; 1];
        use std::io::Read as _;
        assert_eq!(received.read(&mut buffer).expect("a readable descriptor"), 0, "/dev/null reads empty");
    }

    #[test]
    fn a_tap_needs_a_node_that_can_be_opened_for_writing() {
        // The probe is the same access the wrapper uses, so a missing node and a node that cannot be
        // written both read as "no tap" — which is what fails the startup check, and what refuses a
        // command on a deployment that somehow got past it.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/vmnet-tap-probe");
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let missing = dir.join("no-such-tun");
        let _ = std::fs::remove_file(&missing);
        assert!(!tap_available_at(&missing), "a node that is not there is no tap");

        let readable = dir.join("read-only");
        // A previous run leaves this file mode 0444, which `write` cannot truncate: remove first.
        let _ = std::fs::remove_file(&readable);
        std::fs::write(&readable, b"").expect("a file");
        let mut permissions = std::fs::metadata(&readable).expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&readable, permissions).expect("read-only");
        assert!(!tap_available_at(&readable), "a node that cannot be written is no tap");

        let writable = dir.join("writable");
        let _ = std::fs::remove_file(&writable);
        std::fs::write(&writable, b"").expect("a file");
        let mut permissions = std::fs::metadata(&writable).expect("metadata").permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&writable, permissions).expect("writable");
        assert!(tap_available_at(&writable), "a readable, writable node is a tap");
    }
}
