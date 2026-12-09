//! One machine's network: the conduit, the peers, the counters, and the isolation rules.
//!
//! This is the layer `harness-qemu` talks to (`specs/qemu-vms-specs.md` §4). It owns the pieces the
//! relay and the DHCP server deliberately do not know about:
//!
//! * **the conduit** — a `socketpair(AF_UNIX, SOCK_DGRAM)` per machine. The harness keeps one end,
//!   reads it on a thread, and hands the other end's **file descriptor** to QEMU
//!   (`-netdev dgram,local.type=fd,local.str=<n>`, §4.5). No interface, no device node, no capability.
//! * **the address book** — one [`LeaseTable`] for the whole harness, so two machines can never be
//!   given the same address (§4.2), and one DHCP server every machine's frames go through before the
//!   relay sees them.
//! * **the peers** — the directory the relay asks "who holds this address, and may this machine reach
//!   it?", which is where the isolation modes live (`none` / `per-workspace` / `all`, §4.2).
//! * **the port mappings** — the operator's host-side listeners, bound per machine and carried into
//!   the guest's conduit (§4.3).
//!
//! The reader thread is the only place a guest frame is dispatched: DHCP first (an address request is
//! not relay traffic), then the relay. Everything else here is bookkeeping — the interesting behaviour
//! lives in [`crate::relay`] and [`crate::dhcp`], where it is tested against a scripted guest.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::conduit::{Conduit, Framing, GuestConduit};
use crate::dhcp::{is_dhcp, DhcpConfig, DhcpServer, Lease, LeaseTable};
use crate::dhcp6::{is_dhcp6, Dhcp6Config, Dhcp6Server, Lease6, Lease6Table};
use crate::ports::{MappingStatus, PortMapping, PortTable};
use crate::relay::{
    FrameSender, GuestIdentity, NameDirectory, Peer, PeerDirectory, Relay, RelayConfig, RelaySnapshot,
};

/// Who may reach whom (`specs/qemu-vms-specs.md` §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Every machine in the harness can reach every other.
    None,
    /// Only the machines of the same workspace (the default).
    PerWorkspace,
    /// No machine reaches any other: each one talks to the gateway and the internet, and nothing else.
    All,
}

impl Isolation {
    /// Parse the deployment's flag.
    pub fn parse(value: &str) -> Result<Isolation, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Isolation::None),
            "per-workspace" | "workspace" | "per_workspace" => Ok(Isolation::PerWorkspace),
            "all" => Ok(Isolation::All),
            other => Err(format!("'{other}' is not an isolation mode (none, per-workspace, all)")),
        }
    }

    /// The word for a log line or a status.
    pub fn as_str(self) -> &'static str {
        match self {
            Isolation::None => "none",
            Isolation::PerWorkspace => "per-workspace",
            Isolation::All => "all",
        }
    }

    /// Whether a machine of `from` may reach one of `to`.
    pub fn allows(self, from: &str, to: &str) -> bool {
        match self {
            Isolation::None => true,
            Isolation::PerWorkspace => from == to,
            Isolation::All => false,
        }
    }
}

/// The deployment's network settings: one subnet, one policy, one set of knobs for every machine.
#[derive(Debug, Clone)]
pub struct NetworkSettings {
    /// The internal subnet (`10.177.0.0`), which never exists on an interface.
    pub subnet: Ipv4Addr,
    /// Its prefix length (`16`).
    pub prefix: u8,
    /// The machines' internal **IPv6** prefix (`fd10:177::`), which never exists on an interface
    /// either: the guests' ULA lives only inside the relay (`§4.10`).
    pub subnet6: Ipv6Addr,
    /// Its prefix length (`64`).
    pub prefix6: u8,
    /// Who may reach whom.
    pub isolation: Isolation,
    /// How long a lease is offered for.
    pub lease_secs: u32,
    /// How long a machine waits for a host connection.
    pub connect_timeout: Duration,
    /// How many flows one machine may have open at once.
    pub max_flows: usize,
    /// The host's resolvers, for the queries the relay does not answer itself.
    pub resolvers: Vec<SocketAddr>,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        NetworkSettings {
            subnet: Ipv4Addr::new(10, 177, 0, 0),
            prefix: 16,
            subnet6: Ipv6Addr::new(0xfd10, 0x177, 0, 0, 0, 0, 0, 0),
            prefix6: 64,
            isolation: Isolation::PerWorkspace,
            lease_secs: 86_400,
            connect_timeout: Duration::from_secs(10),
            max_flows: 256,
            resolvers: host_resolvers(),
        }
    }
}

impl NetworkSettings {
    /// Whether an IPv6 address belongs to the machines' internal subnet (another machine, not the
    /// internet).
    pub fn is_internal6(&self, address: Ipv6Addr) -> bool {
        if self.prefix6 == 0 || self.prefix6 > 128 {
            return false;
        }
        let mask = if self.prefix6 == 128 { u128::MAX } else { u128::MAX << (128 - self.prefix6 as u32) };
        (u128::from(address) & mask) == (u128::from(self.subnet6) & mask)
    }

    /// The DHCP layout implied by the subnet and the lease time.
    pub fn dhcp(&self) -> DhcpConfig {
        let mut config = DhcpConfig::for_subnet(self.subnet, self.prefix);
        config.lease_secs = self.lease_secs;
        config
    }
}

/// The host's own resolvers, read from `/etc/resolv.conf` (best effort, in the order the file lists
/// them).
///
/// The guest is told to use *us* as its resolver so `vm-<name>` works, and we forward everything else
/// to these: the same resolvers the harness's own commands use.
pub fn host_resolvers() -> Vec<SocketAddr> {
    let mut resolvers = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") {
        for line in text.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("nameserver") else { continue };
            if let Ok(address) = rest.trim().parse::<Ipv4Addr>() {
                resolvers.push(SocketAddr::from((address, 53)));
            }
        }
    }
    if resolvers.is_empty() {
        // Nothing readable (a container without one): these two are what a host very often has, and a
        // wrong guess is a refused lookup rather than a broken network.
        resolvers.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53)));
        resolvers.push(SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 53)));
    }
    resolvers
}

/// What another machine's conduit looks like from the directory.
#[derive(Clone)]
struct PeerEntry {
    mac: [u8; 6],
    /// The address the machine was leased (the directory's key).
    ip: Ipv4Addr,
    /// The machine's IPv6 address: its DHCPv6 lease once it has one, otherwise the link-local it
    /// forms for itself (which is what a peer would reach it at on this conduit).
    ip6: Ipv6Addr,
    /// The workspace it belongs to, for the isolation rules.
    workspace: String,
    /// A slug of its display name, so `vm-<name>` resolves (`§4.4`).
    slug: String,
    /// How to write a frame to its conduit.
    send: FrameSender,
}

/// The address book every machine's relay asks: who holds this address, and may I reach it.
#[derive(Clone)]
pub struct Directory {
    machines: Arc<Mutex<HashMap<String, PeerEntry>>>,
    isolation: Isolation,
}

/// The machine a DNS question names: its slug exactly (`debian-box`), or — when no machine holds that
/// name — the documented **`vm-<slug>`** (`vm-debian-box`, `§4.4`).
///
/// The exact match wins, so a machine literally named `vm-debian` cannot take `vm-debian` away from the
/// machine named `debian`: one name, one machine, decided by the name rather than by map order.
fn machine_named<'a>(machines: &'a HashMap<String, PeerEntry>, name: &str) -> Option<&'a PeerEntry> {
    machines.values().find(|entry| entry.slug == name).or_else(|| {
        let slug = name.strip_prefix("vm-")?;
        machines.values().find(|entry| entry.slug == slug)
    })
}

/// The entry a name resolves to **for the workspace asking** — the isolation rule applied *while*
/// looking, not after a match, and the exact slug still beating the `vm-<slug>` form.
///
/// This is what a name means on a network where two workspaces may each have a container called `web`:
/// an entry belonging to another workspace is not a candidate at all. Measured before this: the second
/// workspace's `ctr-web` shadowed the first's, whose own `ctr-web` then resolved to nothing — the lookup
/// had already committed to the other workspace's entry, and the isolation check could only refuse it.
fn entry_named_for<'a>(
    machines: &'a HashMap<String, PeerEntry>,
    isolation: Isolation,
    from: &str,
    name: &str,
) -> Option<&'a PeerEntry> {
    let visible = |entry: &&PeerEntry| isolation.allows(from, &entry.workspace);
    machines
        .values()
        .find(|entry| entry.slug == name && visible(entry))
        .or_else(|| {
            let slug = name.strip_prefix("vm-")?;
            machines.values().find(|entry| entry.slug == slug && visible(entry))
        })
}

impl Directory {
    /// The machine id holding `ip`, if any.
    pub fn machine_at(&self, ip: IpAddr) -> Option<String> {
        let machines = self.machines.lock().expect("the machine directory");
        machines
            .iter()
            .find(|(_, entry)| match ip {
                IpAddr::V4(address) => entry.ip == address,
                IpAddr::V6(address) => entry.ip6 == address,
            })
            .map(|(id, _)| id.clone())
    }

    /// The address of the machine a DNS question names: its slug (`debian-box`) or the documented
    /// **`vm-<slug>`** (`specs/qemu-vms-specs.md` §4.4), which is what a guest is told to look up.
    pub fn address_of_name(&self, name: &str) -> Option<Ipv4Addr> {
        let machines = self.machines.lock().expect("the machine directory");
        machine_named(&machines, name).map(|entry| entry.ip)
    }

    /// The same, for a machine that is allowed to see `from`'s workspace (`§4.2`): a guest resolves the
    /// names of its own workspace and no others.
    pub fn address_of_name_for(&self, from: &str, name: &str) -> Option<Ipv4Addr> {
        let machines = self.machines.lock().expect("the machine directory");
        entry_named_for(&machines, self.isolation, from, name).map(|entry| entry.ip)
    }

    /// The IPv6 address the same question names (`vm-<name>`, `§4.10`): the machine's DHCPv6 lease once
    /// it has one, otherwise the link-local it forms for itself.
    pub fn address_of_name6(&self, name: &str) -> Option<Ipv6Addr> {
        let machines = self.machines.lock().expect("the machine directory");
        machine_named(&machines, name).map(|entry| entry.ip6)
    }

    /// The same, scoped to the caller's workspace, as [`Directory::address_of_name_for`] is for IPv4.
    pub fn address_of_name6_for(&self, from: &str, name: &str) -> Option<Ipv6Addr> {
        let machines = self.machines.lock().expect("the machine directory");
        entry_named_for(&machines, self.isolation, from, name).map(|entry| entry.ip6)
    }

    /// Every attached machine, as `(id, address)`.
    pub fn leases(&self) -> Vec<(String, Ipv4Addr)> {
        let machines = self.machines.lock().expect("the machine directory");
        machines.iter().map(|(id, entry)| (id.clone(), entry.ip)).collect()
    }
}

impl PeerDirectory for Directory {
    fn peer_for(&self, from: &str, ip: IpAddr) -> Option<Peer> {
        let machines = self.machines.lock().expect("the machine directory");
        let (id, entry) = machines.iter().find(|(_, entry)| match ip {
            IpAddr::V4(address) => entry.ip == address,
            IpAddr::V6(address) => entry.ip6 == address,
        })?;
        if id == from {
            // A machine's own address is its own relay's business, never a forwarded frame.
            return None;
        }
        let source = machines.get(from)?;
        if !self.isolation.allows(&source.workspace, &entry.workspace) {
            return None;
        }
        Some(Peer { mac: entry.mac, send: Arc::clone(&entry.send) })
    }
}

/// The first host address of an IPv6 prefix (`fd10:177::1` for the machines' `/64`): the gateway's own
/// ULA, which the DHCPv6 range deliberately starts after.
fn first_host(prefix: Ipv6Addr, prefix_len: u8) -> Ipv6Addr {
    let bits = u128::from(prefix);
    let mask = if prefix_len == 0 || prefix_len > 128 { 0 } else { u128::MAX << (128 - prefix_len as u32) };
    Ipv6Addr::from((bits & mask) | 1)
}

/// The link-local address a machine with `mac` forms (`frame::link_local_of`, re-exported here so the
/// engine's peer directory can name it without importing the codec).
fn harness_vm_network_link_local(mac: [u8; 6]) -> Ipv6Addr {
    crate::frame::link_local_of(mac)
}

/// A slug for a machine's display name: lower-case, `-` between words (`vm-<slug>` resolves).
pub fn slug(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    slug.trim_matches('-').to_string()
}

/// What a machine's network reports to the API and the UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NetworkSnapshot {
    /// The mode (`socket`), so a status can say which network a machine has.
    pub mode: &'static str,
    /// The address the machine was leased.
    pub ip: Ipv4Addr,
    /// The machine's IPv6 address: its DHCPv6 lease once it has one, and the link-local it forms for
    /// itself before that (`§4.10`).
    pub ip6: Ipv6Addr,
    /// The machine's MAC (the one QEMU was told to use).
    pub mac: String,
    /// Who may reach this machine.
    pub isolation: &'static str,
    /// The relay's counters.
    pub relay: RelaySnapshot,
    /// The operator's port mappings and what happened to each.
    pub ports: Vec<MappingStatus>,
}

/// One machine's network.
pub struct MachineNetwork {
    vm: String,
    workspace: String,
    guest: GuestIdentity,
    isolation: Isolation,
    /// The harness's end of the conduit: frames the guest wrote are read from it, and frames for the
    /// guest are written to it. Which wire it speaks (`dgram` or a length-framed stream) depends on
    /// the backend this QEMU has (`§4.5`).
    conduit: Arc<Conduit>,
    relay: Arc<Relay>,
    ports: Mutex<Option<PortTable>>,
    /// The name the DHCP server tells the guest (`option 12`), from the machine's own name.
    hostname: Option<String>,
    /// The machine's **current** IPv6 address: the link-local it forms until DHCPv6 leases it a ULA,
    /// and the lease after that. Shared because the lease is learned long after the machine attached,
    /// and the port mappings and the directory must see the new address at once (`§4.10`).
    ip6: Arc<Mutex<Ipv6Addr>>,
    /// The engine-wide address book, so a DHCPv6 lease can be published to the peers the moment it is
    /// handed out (a peer reaching a ULA is what makes machine-to-machine IPv6 work at all).
    machines: Arc<Mutex<HashMap<String, PeerEntry>>>,
}

impl MachineNetwork {
    /// The machine's id.
    pub fn vm(&self) -> &str {
        &self.vm
    }

    /// The workspace it belongs to.
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// The guest's identity as the relay uses it.
    pub fn guest(&self) -> GuestIdentity {
        self.guest
    }

    /// Which wire this machine's conduit speaks (`dgram`, or the length-framed stream of `stream`
    /// and the legacy `socket` backend): the status can say it, and a test asserts it (`§4.5`).
    pub fn conduit_framing(&self) -> Framing {
        self.conduit.framing()
    }

    /// The machine's current IPv6 address (`§4.10`): its DHCPv6 lease, or the link-local it forms
    /// before it has one.
    pub fn ip6(&self) -> Ipv6Addr {
        *self.ip6.lock().expect("the machine's IPv6 address")
    }

    /// The relay behind this machine (which the port mappings' handler uses).
    pub fn relay(&self) -> &Arc<Relay> {
        &self.relay
    }

    /// Bind (or replace) this machine's host-side port mappings (`§4.3`).
    ///
    /// A **TCP** mapping becomes a connection into the guest; a **UDP** mapping becomes an entry in the
    /// NAT table, so the datagram reaches the guest from the real sender and the guest's answer leaves
    /// through the same host port the sender wrote to.
    pub fn bind_ports(&self, mappings: Vec<PortMapping>) -> Result<Vec<MappingStatus>, String> {
        let tcp_relay = Arc::clone(&self.relay);
        let guest = self.guest;
        let tcp_ip6 = Arc::clone(&self.ip6);
        let tcp = Arc::new(move |connection: crate::ports::InboundTcp| {
            // The listener's own family decides which of the machine's addresses the connection is
            // carried to: a v4 mapping reaches its v4 lease, a v6 one the ULA it holds **now** (read at
            // accept time, because DHCPv6 may have leased it after the mapping was bound; `§4.10`).
            let target = match connection.stream.local_addr() {
                Ok(address) if address.is_ipv6() => IpAddr::V6(*tcp_ip6.lock().expect("the machine's IPv6 address")),
                _ => IpAddr::V4(guest.ip),
            };
            if let Err(err) = tcp_relay.accept_inbound(connection.stream, connection.guest_port, connection.peer, target) {
                harness_log::warn(
                    "harness-vm-network",
                    format!("cannot carry a mapped connection to guest port {}: {err}", connection.guest_port),
                );
            }
        });
        let udp_relay = Arc::clone(&self.relay);
        let udp_ip6 = Arc::clone(&self.ip6);
        let udp = Arc::new(move |datagram: crate::ports::InboundUdp| {
            let host_port = datagram.socket.local_addr().map(|address| address.port()).unwrap_or(0);
            let target = match datagram.socket.local_addr() {
                Ok(address) if address.is_ipv6() => IpAddr::V6(*udp_ip6.lock().expect("the machine's IPv6 address")),
                _ => IpAddr::V4(guest.ip),
            };
            udp_relay.accept_inbound_udp(
                datagram.guest_port,
                Arc::clone(&datagram.socket),
                host_port,
                datagram.from,
                &datagram.payload,
                target,
            );
        });
        let table = PortTable::bind(mappings, tcp, udp);
        let statuses = table.statuses();
        let mut ports = self.ports.lock().expect("the port table");
        if let Some(previous) = ports.take() {
            previous.shutdown();
        }
        *ports = Some(table);
        Ok(statuses)
    }

    /// The port mappings' statuses.
    pub fn port_statuses(&self) -> Vec<MappingStatus> {
        self.ports
            .lock()
            .expect("the port table")
            .as_ref()
            .map(PortTable::statuses)
            .unwrap_or_default()
    }

    /// What this machine's network is doing, for the status.
    pub fn snapshot(&self) -> NetworkSnapshot {
        NetworkSnapshot {
            mode: "socket",
            ip: self.guest.ip,
            ip6: self.ip6(),
            mac: format!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                self.guest.mac[0], self.guest.mac[1], self.guest.mac[2], self.guest.mac[3], self.guest.mac[4], self.guest.mac[5]
            ),
            isolation: self.isolation.as_str(),
            relay: self.relay.snapshot(),
            ports: self.port_statuses(),
        }
    }

    /// Stop the network: no more frames are answered, and the listeners close.
    pub fn shutdown(&self) {
        self.relay.shutdown();
        if let Some(table) = self.ports.lock().expect("the port table").take() {
            table.shutdown();
        }
        // Closing our end of the conduit ends the reader thread's `recv` — and with it the machine's
        // last reference to the socket QEMU was handed.
        let _ = self.conduit.shutdown();
    }

    /// Dispatch one frame from the guest: the address servers first, then the relay.
    ///
    /// Called by the conduit's reader thread. Public so a test — or an embedder that reads the conduit
    /// itself — can drive a machine's network without the thread.
    ///
    /// DHCPv6 is dispatched here rather than in the relay because a lease is **bookkeeping the engine
    /// owns**: the address has to reach the directory (so peers can find the machine) and the port
    /// mappings (so a `::` mapping knows where to go), and neither is anything the relay knows about.
    pub fn feed(&self, frame: &[u8], servers: &AddressServers) {
        if is_dhcp(frame) {
            let answers = {
                let mut leases = servers.leases.lock().expect("the lease table");
                servers.dhcp.handle(frame, &mut leases, &self.vm, self.guest.mac, OUR_MAC, self.hostname.as_deref())
            };
            for answer in answers {
                let _ = self.conduit.send(&answer);
            }
            return;
        }
        if is_dhcp6(frame) {
            let answers = {
                let mut leases = servers.leases6.lock().expect("the IPv6 lease table");
                servers.dhcp6.handle(frame, &mut leases, &self.vm, self.hostname.as_deref())
            };
            if answers.is_empty() {
                return;
            }
            for answer in answers {
                let _ = self.conduit.send(&answer);
            }
            // A DHCPv6 exchange that produced an answer means this machine holds an address now: it is
            // what peers forward to and what a v6 port mapping reaches.
            let address = servers.leases6.lock().expect("the IPv6 lease table").by_key(&self.vm).map(|lease| lease.address);
            if let Some(address) = address {
                self.note_ip6(address);
            }
            return;
        }
        self.relay.handle(frame);
    }

    /// Publish the machine's IPv6 address to the directory and to the port mappings (`§4.10`).
    ///
    /// Called when DHCPv6 leases it an address. The link-local stays valid (a guest keeps it whatever
    /// happens), so this only ever **adds** a name for the machine: the directory matches either, and
    /// proxies Neighbor Solicitations for both.
    fn note_ip6(&self, address: Ipv6Addr) {
        *self.ip6.lock().expect("the machine's IPv6 address") = address;
        if let Some(entry) = self.machines.lock().expect("the machine directory").get_mut(&self.vm) {
            entry.ip6 = address;
        }
    }
}

/// The address servers a conduit's frames pass through before the relay (`§4.2`, `§4.10`): DHCP over
/// IPv4 and DHCPv6 over IPv6, each with the harness-wide lease table it answers from.
pub struct AddressServers {
    /// The IPv4 DHCP server.
    pub dhcp: Arc<DhcpServer>,
    /// Every IPv4 lease the harness has handed out.
    pub leases: Arc<Mutex<LeaseTable>>,
    /// The DHCPv6 server.
    pub dhcp6: Arc<Dhcp6Server>,
    /// Every IPv6 lease the harness has handed out.
    pub leases6: Arc<Mutex<Lease6Table>>,
}

/// A **command's** place on the machines' network (`§4.2`): an address, a MAC and its own identity.
///
/// It is a peer like a machine — same relay, same address book, same isolation — and the only
/// difference is who is at the other end of the wire: a tap inside the command's network namespace
/// rather than QEMU's socketpair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPeer {
    /// The id its lease and its address-book entry are keyed by (`cmd-…`).
    pub id: String,
    /// The address it holds on the machines' subnet.
    pub ip: Ipv4Addr,
    /// Its IPv6 address: the link-local it forms from its MAC (`§4.10`).
    pub ip6: Ipv6Addr,
    /// Its MAC, which the command's tap is configured with: the relay frames the answers to it.
    pub mac: [u8; 6],
    /// The machines' subnet prefix, for the tap's address (`16`).
    pub prefix: u8,
    /// The gateway the tap routes through: the relay's own address on that subnet.
    pub gateway: Ipv4Addr,
}

/// A stable MAC for a command peer, in the locally-administered range QEMU uses (`52:54:00:…`).
///
/// The tap gets exactly this address (`ip link set … address`), because the kernel drops a frame whose
/// destination MAC is not the interface's: the relay and the kernel have to agree on who the peer is.
fn local_mac(id: &str) -> [u8; 6] {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    let digest = hasher.finalize();
    [0x52, 0x54, 0x00, digest[0], digest[1], digest[2]]
}

/// A short, unique-enough suffix for a command peer's id: what it is, its pid, and a counter.
fn uuid_like(name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let slug: String = slug(name).chars().take(12).collect();
    format!("{slug}-{pid}-{counter}")
}

/// The fd QEMU must inherit, and the lease it will be given.
pub struct Attachment {
    /// The descriptor to pass as `-netdev dgram,…,local.type=fd,local.str=<fd>` (or
    /// `stream,…,addr.type=fd,addr.str=<fd>` where `dgram` is unavailable): the **guest's** end of the
    /// socketpair, already connected and cleared of `FD_CLOEXEC` so `exec` carries it into QEMU.
    ///
    /// Drop [`Attachment::keepalive`] once QEMU has been spawned: this process must not keep a second
    /// copy of the guest's end open, or the conduit would outlive the machine.
    pub fd: RawFd,
    /// The end to close after the spawn (the same socket as [`Attachment::fd`]).
    pub keepalive: GuestConduit,
    /// Which wire the conduit speaks (`dgram`, or a length-framed stream for `stream`/`socket`).
    pub framing: Framing,
    /// The address the DHCP server hands this machine.
    pub ip: Ipv4Addr,
    /// The machine's IPv6 address at attach time: the link-local it forms for itself, replaced by its
    /// DHCPv6 lease once the guest asks for one (`§4.10`).
    pub ip6: Ipv6Addr,
    /// The MAC QEMU is told to use.
    pub mac: [u8; 6],
    /// The machine's network, for the manager to keep and to bind ports on.
    pub engine: Arc<MachineNetwork>,
}

/// The harness's networks: one address book, one DHCP server, one directory, one engine per machine.
pub struct NetworkHub {
    settings: NetworkSettings,
    /// The host's own addresses and subnets, discovered once (`crate::host`, `§4.2`): every machine's
    /// relay refuses to dial them, so a guest has the internet and its peers and nothing else here.
    host_guard: Arc<crate::host::HostGuard>,
    /// The two address servers and their tables, as one value the reader threads share.
    servers: Arc<AddressServers>,
    machines: Arc<Mutex<HashMap<String, PeerEntry>>>,
    /// Ids whose address has been handed out but whose conduit has not attached yet (`§4.2`). A
    /// reservation is a **live claim**: between `reserve_local_peer` and `attach_local_peer` the peer
    /// already owns its address, so a MAC collision must not re-key the lease away from it.
    reservations: Arc<Mutex<std::collections::HashSet<String>>>,
    engines: Mutex<HashMap<String, Arc<MachineNetwork>>>,
    /// The ports published on the workspace gateways (`§13.8`): one shared table, because the peer that
    /// dials a published port and the peer that answers it are served by different relays.
    gateway_ports: Arc<crate::gateway::GatewayPorts>,
}

impl NetworkHub {
    /// A hub with the deployment's settings.
    pub fn new(settings: NetworkSettings) -> Arc<NetworkHub> {
        let dhcp = Arc::new(DhcpServer::new(settings.dhcp()));
        // The DHCPv6 layout follows the deployment's IPv6 prefix, and its server address is our own
        // link-local: the same address the Router Advertisement names as the resolver (`§4.10`).
        let dhcp6 = Arc::new(Dhcp6Server::new(Dhcp6Config::for_prefix(settings.subnet6, settings.prefix6, OUR_MAC)));
        let machines: Arc<Mutex<HashMap<String, PeerEntry>>> = Arc::new(Mutex::new(HashMap::new()));
        let reservations: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        // The lease tables may move an address from one key to another only when the old holder is
        // **gone**: a reinstall keeps its address, while a live peer — attached, or reserved and on its
        // way — never loses it to a collision. That question is the hub's, so the tables are handed a
        // check to ask.
        let live_of = |machines: Arc<Mutex<HashMap<String, PeerEntry>>>,
                       reservations: Arc<Mutex<std::collections::HashSet<String>>>|
         -> crate::dhcp::LiveCheck {
            Arc::new(move |key: &str| {
                // Reservations first, then the directory — the order every caller uses, because this
                // runs with a lease lock held and must not be the second half of a cycle.
                let reserved = reservations.lock().expect("the reservations").contains(key);
                let attached = machines.lock().expect("the machine directory").contains_key(key);
                reserved || attached
            })
        };
        let leases = {
            let mut leases = LeaseTable::new();
            leases.set_liveness(live_of(Arc::clone(&machines), Arc::clone(&reservations)));
            Arc::new(Mutex::new(leases))
        };
        let leases6 = {
            let mut leases = Lease6Table::new();
            leases.set_liveness(live_of(Arc::clone(&machines), Arc::clone(&reservations)));
            Arc::new(Mutex::new(leases))
        };
        Arc::new(NetworkHub {
            host_guard: Arc::new(crate::host::HostGuard::discover()),
            settings,
            servers: Arc::new(AddressServers { dhcp, leases, dhcp6, leases6 }),
            machines,
            reservations,
            engines: Mutex::new(HashMap::new()),
            gateway_ports: Arc::new(crate::gateway::GatewayPorts::new()),
        })
    }

    /// The deployment's settings.
    pub fn settings(&self) -> &NetworkSettings {
        &self.settings
    }

    /// The address book, for a caller that wants to look a lease up (a status, and the DNS answers the
    /// relay gives).
    pub fn directory(&self) -> Directory {
        Directory { machines: Arc::clone(&self.machines), isolation: self.settings.isolation }
    }

    /// Every attached machine's lease, as `(id, address)`.
    pub fn leases(&self) -> Vec<(String, Ipv4Addr)> {
        self.directory().leases()
    }

    /// The address a machine was leased, if it is attached.
    pub fn lease_of(&self, vm: &str) -> Option<Ipv4Addr> {
        self.machines.lock().expect("the machine directory").get(vm).map(|entry| entry.ip)
    }

    /// Every machine currently attached.
    pub fn attached(&self) -> Vec<String> {
        self.engines.lock().expect("the machine engines").keys().cloned().collect()
    }

    /// The engine of one machine.
    pub fn engine(&self, vm: &str) -> Option<Arc<MachineNetwork>> {
        self.engines.lock().expect("the machine engines").get(vm).cloned()
    }

    /// Give a machine a network: its lease, its conduit, and the fd QEMU must inherit.
    ///
    /// The lease is **sticky by machine id**, so a restart is the same address (§4.2), and it comes
    /// from the harness-wide table, so two machines can never collide.
    pub fn attach(
        &self,
        vm: &str,
        workspace: &str,
        name: &str,
        mac: [u8; 6],
        hostname: Option<String>,
        framing: Framing,
    ) -> Result<Attachment, String> {
        if self.engines.lock().expect("the machine engines").contains_key(vm) {
            return Err(format!("the machine '{vm}' already has a network"));
        }
        let ip = self.lease(vm, mac)?;
        // The conduit: the harness keeps `ours`, QEMU inherits `guest`. The wire follows the backend
        // this QEMU has — a datagram socketpair for `dgram`, a stream one for `stream`/`socket` — and
        // the framing is the harness's problem from here on (`crate::conduit`, `§4.5`).
        let (conduit, guest) = match framing {
            Framing::Datagram => {
                let (ours, guest) = UnixDatagram::pair()
                    .map_err(|err| format!("cannot create the machine's conduit: {err}"))?;
                (Conduit::datagram(ours), GuestConduit::Datagram(guest))
            }
            Framing::Stream => {
                let (ours, guest) = UnixStream::pair()
                    .map_err(|err| format!("cannot create the machine's conduit: {err}"))?;
                let conduit = Conduit::stream(ours).map_err(|err| format!("cannot prepare the machine's conduit: {err}"))?;
                (conduit, GuestConduit::Stream(guest))
            }
            // A tap is a *local* peer's wire, never a QEMU machine's: see `attach_local_peer`.
            Framing::Tap => return Err("a tap conduit is for a command, not for a machine".to_string()),
        };
        let fd = guest.as_raw_fd();
        if let Err(err) = clear_cloexec(&guest) {
            return Err(format!("cannot prepare the machine's conduit: {err}"));
        }
        let engine = self.register(vm, workspace, name, mac, hostname, conduit, ip)?;
        harness_log::info(
            "harness-vm-network",
            format!(
                "machine {vm} ({name}) has the address {ip} on the socket conduit, isolation {}",
                self.settings.isolation.as_str()
            ),
        );
        Ok(Attachment { fd, keepalive: guest, framing, ip, ip6: engine.ip6(), mac, engine })
    }

    /// Lease `vm` an address, or say why there is none (`§4.2`).
    fn lease(&self, vm: &str, mac: [u8; 6]) -> Result<Ipv4Addr, String> {
        let dhcp = self.servers.dhcp.config();
        let mut leases = self.servers.leases.lock().expect("the lease table");
        leases.allocate(vm, mac, dhcp.range_start, dhcp.range_end).ok_or_else(|| {
            format!(
                "the machine subnet ({}/{}) has no free address: {} machines hold leases",
                self.settings.subnet,
                self.settings.prefix,
                leases.len()
            )
        })
    }

    /// Put one endpoint on the machines' network: its relay, its address book entry, and the reader
    /// that turns its frames into `Relay::handle`.
    ///
    /// A QEMU machine and a **command** differ only in where the frames come from — a socketpair the
    /// guest inherits, or a tap inside a namespace the sandbox wrapper made — which is why they share
    /// this: the ARP, DHCP, DNS, NAT, IPv6 and isolation code a machine exercises is what a command
    /// gets, unchanged.
    fn register(
        &self,
        vm: &str,
        workspace: &str,
        name: &str,
        mac: [u8; 6],
        hostname: Option<String>,
        conduit: Conduit,
        ip: Ipv4Addr,
    ) -> Result<Arc<MachineNetwork>, String> {
        let dhcp = self.servers.dhcp.config();
        let ip6 = harness_vm_network_link_local(mac);
        let _ = ip6;
        let conduit = Arc::new(conduit);
        let writer = Arc::clone(&conduit);
        let send: FrameSender = Arc::new(move |frame: Vec<u8>| {
            // One `send` is one frame: a datagram keeps the boundary itself, and the stream wire gets
            // the length prefix from the conduit. A peer that is gone is a dropped frame, not a
            // blocked network thread.
            let _ = writer.send(&frame);
        });
        let directory = self.directory();
        let names_directory = directory.clone();
        let names6_directory = directory.clone();
        // A machine resolves the names of **its own workspace**: `vm-<name>` is a convenience between
        // peers, and a name that answers for another workspace would leak that machine's address (and
        // its existence) to a guest the isolation rules refuse to let near it (`§4.2`).
        let names_workspace = workspace.to_string();
        let names6_workspace = workspace.to_string();
        let names = NameDirectory {
            addr4: Arc::new(move |name: &str| names_directory.address_of_name_for(&names_workspace, name)),
            addr6: Arc::new(move |name: &str| names6_directory.address_of_name6_for(&names6_workspace, name)),
        };
        let relay = Relay::new(
            vm,
            RelayConfig {
                gateway_ports: Arc::clone(&self.gateway_ports),
                workspace: workspace.to_string(),
                our_mac: OUR_MAC,
                our_ip: dhcp.server_ip,
                dns_ip: dhcp.dns_ip,
                // Our IPv6 addresses on this conduit: the link-local from our own MAC, which is also
                // the resolver the guest is told about (`§4.10`).
                our_ip6: harness_vm_network_link_local(OUR_MAC),
                // The gateway's ULA: the first host of the machines' prefix, which DHCPv6's range
                // starts after (`§4.10`).
                our_ula6: first_host(self.settings.subnet6, self.settings.prefix6),
                dns_ip6: harness_vm_network_link_local(OUR_MAC),
                subnet: self.settings.subnet,
                prefix: self.settings.prefix,
                subnet6: self.settings.subnet6,
                prefix6: self.settings.prefix6,
                connect_timeout: self.settings.connect_timeout,
                max_flows: self.settings.max_flows,
                resolvers: self.settings.resolvers.clone(),
                host_guard: Some(Arc::clone(&self.host_guard)),
            },
            GuestIdentity { mac, ip, ip6: harness_vm_network_link_local(mac) },
            Arc::clone(&send),
            Arc::new(directory),
            Some(names),
        );
        let ip6 = harness_vm_network_link_local(mac);
        let engine = Arc::new(MachineNetwork {
            vm: vm.to_string(),
            workspace: workspace.to_string(),
            guest: GuestIdentity { mac, ip, ip6 },
            isolation: self.settings.isolation,
            conduit: Arc::clone(&conduit),
            relay,
            ports: Mutex::new(None),
            hostname,
            ip6: Arc::new(Mutex::new(ip6)),
            machines: Arc::clone(&self.machines),
        });
        self.machines.lock().expect("the machine directory").insert(
            vm.to_string(),
            PeerEntry {
                mac,
                ip,
                // Until DHCPv6 hands the machine its ULA, its address on this conduit is the
                // link-local it forms for itself — which is where a peer reaches it anyway.
                ip6: harness_vm_network_link_local(mac),
                workspace: workspace.to_string(),
                slug: slug(name),
                send,
            },
        );
        self.engines.lock().expect("the machine engines").insert(vm.to_string(), Arc::clone(&engine));

        // The reader: everything the guest writes goes through DHCP and then the relay.
        let reader = Arc::clone(&conduit);
        let reader_engine = Arc::clone(&engine);
        let servers = Arc::clone(&self.servers);
        if let Err(err) = std::thread::Builder::new()
            .name(format!("vmnet-{vm}"))
            .spawn(move || {
                let mut buffer = vec![0u8; crate::frame::MAX_FRAME];
                loop {
                    match reader.recv(&mut buffer) {
                        Ok(read) if read > 0 => reader_engine.feed(&buffer[..read], &servers),
                        // A conduit with nothing on it (`WouldBlock` on a datagram socket, or a read
                        // timeout a test set) is not an event: wait for the next frame. A stream's
                        // `recv` blocks until a whole frame is there, so this is the datagram path.
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock || err.kind() == std::io::ErrorKind::Interrupted => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        // A zero-length read, or any other error (a closed conduit, or a stream that
                        // is speaking something that is not frames), ends the machine's network: the
                        // thread must not spin on a socket nobody will write to again.
                        _ => break,
                    }
                }
            })
        {
            self.detach(vm);
            return Err(format!("cannot start its network thread: {err}"));
        }
        Ok(engine)
    }

    /// Reserve a place on `workspace`'s machines' network for a **command** (`§4.2`).
    ///
    /// Two steps, because the address has to be known before the command's namespace exists: the
    /// sandbox wrapper configures the tap with it, and only then can the frames arrive here. Between
    /// the two the address is held, so nothing else takes it.
    pub fn reserve_local_peer(&self, name: &str) -> Result<LocalPeer, String> {
        let id = format!("cmd-{}", uuid_like(name));
        // The two maps are read one after the other, never nested: the lease tables' liveness check
        // holds a directory lock while it asks, so a second lock order here would be a deadlock.
        let reserved = self.reservations.lock().expect("the reservations").contains(&id);
        let attached = self.machines.lock().expect("the machine directory").contains_key(&id);
        if reserved || attached {
            return Err(format!(
                "a peer is already on this network as '{id}': a name is an identity, so it is refused \
                 rather than shared (the previous element is still running)"
            ));
        }
        let mac = local_mac(&id);
        // The address is this peer's from here, whether or not its conduit ever attaches: the lease
        // table treats a reservation as live, and `detach_local_peer` gives it back.
        self.reservations.lock().expect("the reservations").insert(id.clone());
        let ip = match self.lease(&id, mac) {
            Ok(ip) => ip,
            Err(reason) => {
                self.reservations.lock().expect("the reservations").remove(&id);
                return Err(reason);
            }
        };
        let dhcp = self.servers.dhcp.config();
        Ok(LocalPeer {
            id,
            ip,
            ip6: harness_vm_network_link_local(mac),
            mac,
            prefix: self.settings.prefix,
            gateway: dhcp.server_ip,
        })
    }

    /// Publish a container's port on its workspace's **gateway** (`§13.8`).
    ///
    /// A workspace has **one port number each**: a second container asking for the same one is refused
    /// **naming the holder** — that is the operator's rule, and it is what makes a published port a name
    /// inside the workspace rather than a race. Another workspace's same number is a different binding,
    /// because the networks are isolated. Only **TCP** is served: a UDP datagram can be fragmented and a
    /// fragment carries no port to translate, so a UDP mapping is refused here rather than working for
    /// small datagrams and failing silently for large ones.
    pub fn publish_gateway_port(
        &self,
        workspace: &str,
        holder: &str,
        proto: crate::ports::Proto,
        gateway_port: u16,
        peer: Ipv4Addr,
        peer_port: u16,
    ) -> Result<(), String> {
        if proto != crate::ports::Proto::Tcp {
            return Err(format!(
                "a {proto} mapping is not served yet: a UDP datagram can be fragmented and a fragment                  carries no port to translate, so this build publishes TCP only",
                proto = proto.as_str()
            ));
        }
        if gateway_port == 0 {
            return Err("a published port cannot be 0: it is the port peers in the workspace dial".to_string());
        }
        self.gateway_ports.publish(
            workspace,
            crate::gateway::PublishedPort {
                gateway_port,
                peer,
                peer_port,
                holder: holder.to_string(),
            },
        )
    }

    /// Take every port a holder has off its workspace's gateway. Safe for a holder that has none.
    pub fn unpublish_gateway_ports(&self, workspace: &str, holder: &str) {
        self.gateway_ports.unpublish(workspace, holder);
    }

    /// A workspace's published ports, for a status line and for the tests.
    pub fn gateway_ports(&self, workspace: &str) -> Vec<crate::gateway::PublishedPort> {
        self.gateway_ports.of(workspace)
    }

    /// Give a reserved command peer its wire: from here the harness reads and writes its frames.
    ///
    /// `workspace` is the **session's** workspace, which is what makes the isolation rules apply to a
    /// command exactly as they apply to a machine: it reaches the machines of its own workspace and
    /// nothing else, and a machine reaches it.
    pub fn attach_local_peer(&self, peer: &LocalPeer, workspace: &str, name: &str, conduit: Conduit) -> Result<Arc<MachineNetwork>, String> {
        // The machine path refuses a second network for one id; a command must too. Otherwise a retry
        // leaves two live relays on one address, and the first one's reader thread is never stopped.
        if self.engines.lock().expect("the machine engines").contains_key(&peer.id) {
            return Err(format!("a peer is already on this network as '{}'", peer.id));
        }
        let engine = self.register(&peer.id, workspace, name, peer.mac, None, conduit, peer.ip)?;
        harness_log::info(
            "harness-vm-network",
            format!(
                "command '{name}' joined workspace {workspace} at {} (isolation {})",
                peer.ip,
                self.settings.isolation.as_str()
            ),
        );
        Ok(engine)
    }

    /// Take a command off the network: its lease and its entry go, and the next command may take the
    /// address. Called when the command exits; the reader thread also ends by itself if the tap closes.
    pub fn detach_local_peer(&self, peer: &LocalPeer) {
        // The reservation goes with the peer: from here its address is free to hand out again (the
        // lease is released by `forget`, so no one adopts a lease that is no longer claimed).
        self.reservations.lock().expect("the reservations").remove(&peer.id);
        self.forget(&peer.id);
    }

    /// Stop a machine's network. Its lease is **kept** (a restart is the same address, §4.2).
    pub fn detach(&self, vm: &str) {
        if let Some(engine) = self.engines.lock().expect("the machine engines").remove(vm) {
            engine.shutdown();
        }
        self.machines.lock().expect("the machine directory").remove(vm);
    }

    /// Forget a machine entirely: its network stops **and** its lease is freed.
    pub fn forget(&self, vm: &str) {
        self.detach(vm);
        let mut leases = self.servers.leases.lock().expect("the lease table");
        if let Some(ip) = leases.by_key(vm).map(|lease| lease.ip) {
            let _ = leases.release(ip);
        }
        let mut leases6 = self.servers.leases6.lock().expect("the IPv6 lease table");
        if let Some(address) = leases6.by_key(vm).map(|lease| lease.address) {
            let _ = leases6.release(address);
        }
    }

    /// Every lease the DHCP server has handed out (a status, and a test's assertion).
    pub fn lease_table(&self) -> Vec<Lease> {
        self.servers.leases.lock().expect("the lease table").all().into_iter().cloned().collect()
    }

    /// Every **IPv6** lease DHCPv6 has handed out, as `(id, address)` (`§4.10`).
    pub fn leases6(&self) -> Vec<(String, Ipv6Addr)> {
        self.servers
            .leases6
            .lock()
            .expect("the IPv6 lease table")
            .all()
            .into_iter()
            .map(|lease| (lease.key.clone(), lease.address))
            .collect()
    }

    /// The IPv6 address a machine holds, if DHCPv6 has leased it one.
    pub fn lease6_of(&self, vm: &str) -> Option<Ipv6Addr> {
        self.servers.leases6.lock().expect("the IPv6 lease table").by_key(vm).map(|lease| lease.address)
    }

    /// Every IPv6 lease, as the table holds it.
    pub fn lease_table6(&self) -> Vec<Lease6> {
        self.servers.leases6.lock().expect("the IPv6 lease table").all().into_iter().cloned().collect()
    }
}

/// The MAC of the harness's end of every conduit.
///
/// Every machine's conduit is a separate socketpair, so the same address on each is not a collision:
/// each guest only ever sees its own two ends (§4.1).
pub const OUR_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x00, 0x00, 0x01];

/// Clear `FD_CLOEXEC` so the descriptor survives the `exec` into QEMU (`§4.5`).
fn clear_cloexec(socket: &impl AsRawFd) -> std::io::Result<()> {
    let fd = socket.as_raw_fd();
    // SAFETY: `fd` is open (we just made the socketpair), and `fcntl` with these commands takes an int.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        build_arp_request, build_ethernet, build_ipv4, build_ipv6, build_tcp, build_udp, build_udp_v6, link_local_of,
        multicast_mac, parse_arp, parse_ethernet, parse_ipv4, parse_ipv6, parse_tcp, parse_udp, ALL_DHCP_SERVERS_MULTICAST,
        ARP_REPLY, ETHERTYPE_ARP, ETHERTYPE_IPV4, ETHERTYPE_IPV6, IPPROTO_ICMP, IPPROTO_TCP, IPPROTO_UDP, TCP_ACK,
        TCP_RST, TCP_SYN,
    };
    use crate::ports::{MappingState, Proto};
    use std::net::TcpStream;

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().expect("an address")
    }

    fn ip6(text: &str) -> Ipv6Addr {
        text.parse().expect("an address")
    }

    fn settings() -> NetworkSettings {
        NetworkSettings { resolvers: Vec::new(), connect_timeout: Duration::from_secs(2), ..NetworkSettings::default() }
    }

    fn mac(last: u8) -> [u8; 6] {
        [0x52, 0x54, 0x00, 0x00, 0x00, last]
    }

    /// A BOOTP/DHCP DISCOVER from `mac`: the frame a guest's DHCP client writes.
    fn dhcp_discover(mac: [u8; 6], xid: [u8; 4]) -> Vec<u8> {
        let mut bootp = vec![0u8; 236];
        bootp[0] = 1; // request
        bootp[1] = 1; // ethernet
        bootp[2] = 6;
        bootp[4..8].copy_from_slice(&xid);
        bootp[28..34].copy_from_slice(&mac);
        bootp.extend_from_slice(&[99, 130, 83, 99]);
        bootp.extend_from_slice(&[53, 1, 1]); // DHCP DISCOVER
        bootp.push(255);
        bootp.resize(300, 0);
        let udp = build_udp(Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, 68, 67, &bootp);
        let packet = build_ipv4(Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, IPPROTO_UDP, 64, &udp);
        build_ethernet([0xff; 6], mac, ETHERTYPE_IPV4, &packet)
    }

    /// A DHCPv6 SOLICIT from `mac` to the all-DHCP-servers multicast: what a guest's own client
    /// writes when its interface comes up (`§4.10`).
    fn dhcp6_solicit(mac: [u8; 6], xid: [u8; 3]) -> Vec<u8> {
        let mut message = vec![1]; // SOLICIT
        message.extend_from_slice(&xid);
        // Client Identifier (1), a DUID-LL of this machine.
        let mut duid = vec![0x00, 0x03, 0x00, 0x01];
        duid.extend_from_slice(&mac);
        message.extend_from_slice(&1u16.to_be_bytes());
        message.extend_from_slice(&(duid.len() as u16).to_be_bytes());
        message.extend_from_slice(&duid);
        // IA_NA (3): IAID, T1, T2, with no address asked for.
        message.extend_from_slice(&3u16.to_be_bytes());
        message.extend_from_slice(&12u16.to_be_bytes());
        message.extend_from_slice(&[0, 0, 0, 7]);
        message.extend_from_slice(&0u32.to_be_bytes());
        message.extend_from_slice(&0u32.to_be_bytes());
        let guest = link_local_of(mac);
        let datagram = build_udp_v6(guest, ALL_DHCP_SERVERS_MULTICAST, 546, 547, &message);
        let packet = build_ipv6(guest, ALL_DHCP_SERVERS_MULTICAST, IPPROTO_UDP, 1, &datagram);
        build_ethernet(multicast_mac(ALL_DHCP_SERVERS_MULTICAST), mac, ETHERTYPE_IPV6, &packet)
    }

    /// The options of a DHCPv6 message: `(code, value)` in the order they appear.
    fn dhcp6_options(payload: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut options = Vec::new();
        let mut offset = 4;
        while offset + 4 <= payload.len() {
            let code = u16::from_be_bytes([payload[offset], payload[offset + 1]]);
            let length = u16::from_be_bytes([payload[offset + 2], payload[offset + 3]]) as usize;
            if offset + 4 + length > payload.len() {
                break;
            }
            options.push((code, payload[offset + 4..offset + 4 + length].to_vec()));
            offset += 4 + length;
        }
        options
    }

    /// Wait for a frame the machine's network delivered to QEMU's end of the conduit.
    fn next_frame(guest: &GuestConduit) -> Vec<u8> {
        let _ = guest.set_read_timeout(Some(Duration::from_millis(2000)));
        let mut buffer = vec![0u8; 65536];
        let read = guest.recv(&mut buffer).expect("a frame from the machine's network");
        buffer.truncate(read);
        buffer
    }

    fn hears_nothing(guest: &GuestConduit) -> bool {
        let _ = guest.set_read_timeout(Some(Duration::from_millis(120)));
        let mut buffer = vec![0u8; 4096];
        guest.recv(&mut buffer).is_err()
    }

    #[test]
    fn an_exact_slug_wins_over_the_vm_prefixed_form() {
        // `vm-debian` is a name an operator may really give a machine. It must answer for itself, and
        // `vm-debian` must not drift to the machine named `debian` because of map order.
        let hub = NetworkHub::new(settings());
        let _debian = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        let literal = hub.attach("vm-2", "ws-1", "vm-debian", mac(2), None, Framing::Datagram).expect("attach");
        let directory = hub.directory();
        assert_eq!(directory.address_of_name_for("ws-1", "vm-debian"), Some(literal.ip));
        // …and the machine named `debian` keeps the name that is its own.
        assert_eq!(directory.address_of_name_for("ws-1", "debian"), Some(ip("10.177.0.16")));
    }

    #[test]
    fn attaching_a_machine_leases_it_an_address_and_hands_over_a_conduit() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "Debian box", mac(1), Some("debian".to_string()), Framing::Datagram).expect("attach");
        assert!(ip("10.177.0.16") <= attachment.ip, "the lease is in the range: {}", attachment.ip);
        assert!(attachment.ip <= ip("10.177.255.254"));
        assert_eq!(hub.lease_of("vm-1"), Some(attachment.ip));
        assert_eq!(attachment.engine.guest().mac, mac(1));
        assert!(attachment.fd >= 0, "the descriptor handed to QEMU is real");

        // A second machine gets its own address, and the directory knows both.
        let second = hub.attach("vm-2", "ws-1", "Alpine box", mac(2), None, Framing::Datagram).expect("attach");
        assert_ne!(second.ip, attachment.ip, "two machines never share an address");
        assert_eq!(hub.leases().len(), 2);

        // Detaching keeps the lease (a restart is the same address), and forgetting frees it.
        hub.detach("vm-1");
        assert_eq!(hub.lease_of("vm-1"), None, "the engine is gone");
        let again = hub.attach("vm-1", "ws-1", "Debian box", mac(1), None, Framing::Datagram).expect("reattach");
        assert_eq!(again.ip, attachment.ip, "the lease stuck to the machine");
        hub.forget("vm-2");
        assert!(hub.lease_table().iter().all(|lease| lease.key != "vm-2"));
    }

    #[test]
    fn a_guest_asks_for_an_address_over_the_conduit_and_is_answered() {
        // The whole DHCP path as the guest experiences it: a DISCOVER written on QEMU's end comes back
        // as an OFFER for the machine's lease.
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), Some("debian".to_string()), Framing::Datagram).expect("attach");
        attachment.keepalive.send(&dhcp_discover(mac(1), [0xde, 0xad, 0xbe, 0xef])).expect("the guest writes");
        let answer = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        assert_eq!(ethernet.dst, mac(1), "the answer is for this machine");
        let packet = parse_ipv4(ethernet.payload).expect("a packet");
        let datagram = parse_udp(packet.payload).expect("a datagram");
        assert_eq!(datagram.src_port, 67);
        assert_eq!(datagram.dst_port, 68);
        let bootp = datagram.payload;
        assert_eq!(bootp[0], 2, "a BOOTP reply");
        let offered = Ipv4Addr::new(bootp[16], bootp[17], bootp[18], bootp[19]);
        assert_eq!(offered, attachment.ip, "the machine's own lease");
        assert_eq!(&bootp[4..8], &[0xde, 0xad, 0xbe, 0xef], "the transaction id comes back");
    }

    #[test]
    fn the_gateway_answers_arp_over_the_conduit() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        let gateway = settings().dhcp().server_ip;
        let request = build_arp_request(mac(1), attachment.ip, gateway);
        attachment.keepalive.send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_ARP, &request)).expect("the guest writes");
        let answer = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        assert_eq!(ethernet.ethertype, ETHERTYPE_ARP);
        assert_eq!(ethernet.dst, mac(1));
        let reply = parse_arp(ethernet.payload).expect("ARP");
        assert_eq!(reply.op, ARP_REPLY);
        assert_eq!(reply.sender_ip, gateway);
        assert_eq!(reply.sender_mac, OUR_MAC);
    }

    #[test]
    fn two_machines_reach_each_other_through_their_conduits() {
        // Guest-to-guest is a real L2 path: the frame arrives on the peer's conduit with the peer's MAC.
        let hub = NetworkHub::new(settings());
        let first = hub.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram).expect("attach");
        let second = hub.attach("vm-2", "ws-1", "two", mac(2), None, Framing::Datagram).expect("attach");
        let payload = build_udp(first.ip, second.ip, 40000, 40001, b"hello peer");
        let packet = build_ipv4(first.ip, second.ip, IPPROTO_UDP, 64, &payload);
        first
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");
        let forwarded = next_frame(&second.keepalive);
        let ethernet = parse_ethernet(&forwarded).expect("a frame");
        assert_eq!(ethernet.dst, mac(2), "addressed to the peer");
        let inner = parse_ipv4(ethernet.payload).expect("a packet");
        assert_eq!(inner.dst, second.ip);
        assert_eq!(parse_udp(inner.payload).expect("a datagram").payload, b"hello peer");

        // The same frame under `all` isolation goes nowhere.
        let quiet = NetworkHub::new(NetworkSettings { isolation: Isolation::All, ..settings() });
        let one = quiet.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram).expect("attach");
        let two = quiet.attach("vm-2", "ws-1", "two", mac(2), None, Framing::Datagram).expect("attach");
        let payload = build_udp(one.ip, two.ip, 40000, 40001, b"nope");
        let packet = build_ipv4(one.ip, two.ip, IPPROTO_UDP, 64, &payload);
        one.keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");
        assert!(hears_nothing(&two.keepalive), "an isolated peer hears nothing");
        assert_eq!(quiet.engine("vm-1").expect("engine").snapshot().relay.dropped_isolation, 1);
    }

    /// A port published on the workspace's **gateway** (`§13.8`): the operator's answer to the port
    /// question, proven at the frame level — a client dials the gateway's port, the holder answers on its
    /// own, and each side sees the other through the gateway's address.
    #[test]
    fn a_port_published_on_the_gateway_reaches_the_holder_and_the_answer_comes_from_the_gateway() {
        let hub = NetworkHub::new(settings());
        let client = hub.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram).expect("attach");
        let holder = hub.attach("vm-2", "ws-1", "two", mac(2), None, Framing::Datagram).expect("attach");
        let gateway = ip("10.177.0.1");

        // The holder is a container listening on 80; the workspace publishes it as 8080.
        hub.publish_gateway_port("ws-1", "ctr-two", Proto::Tcp, 8080, holder.ip, 80).expect("publish");

        // One port number per workspace: a second container asking for 8080 is refused, naming the holder.
        let refused = hub
            .publish_gateway_port("ws-1", "ctr-three", Proto::Tcp, 8080, client.ip, 80)
            .expect_err("the duplicate");
        assert!(refused.contains("8080"), "{refused}");
        assert!(refused.contains("'ctr-two'"), "the refusal names the container that holds it: {refused}");
        // Another workspace's same number is a different binding, and a UDP mapping is refused by name.
        hub.publish_gateway_port("ws-2", "ctr-four", Proto::Tcp, 8080, client.ip, 80).expect("another workspace");
        let refused = hub
            .publish_gateway_port("ws-1", "ctr-four", Proto::Udp, 8081, client.ip, 81)
            .expect_err("udp");
        assert!(refused.contains("UDP"), "{refused}");

        // The client dials **the gateway** on 8080. The frame arrives at the holder, on the port it listens
        // on, from the client's own address — an ordinary connection to the holder.
        let segment = build_tcp(client.ip, gateway, 40000, 8080, 1000, 0, TCP_SYN, 64240, &[]);
        let packet = build_ipv4(client.ip, gateway, IPPROTO_TCP, 64, &segment);
        client
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &packet))
            .expect("the client writes");
        let forwarded = next_frame(&holder.keepalive);
        let ethernet = parse_ethernet(&forwarded).expect("a frame");
        assert_eq!(ethernet.dst, mac(2), "carried to the holder's conduit");
        let inner = parse_ipv4(ethernet.payload).expect("a packet");
        assert_eq!(inner.dst, holder.ip, "addressed to the holder");
        assert_eq!(inner.src, client.ip, "and the holder sees the client, not the gateway");
        let segment = parse_tcp(inner.payload).expect("a segment");
        assert_eq!(segment.dst_port, 80, "on the port the holder listens on");
        assert_eq!(segment.src_port, 40000, "from the port the client dialled with");

        // The holder answers, and the answer reaches the client **from the gateway**, on the published
        // port, so the client's own stack matches it to the connection it opened.
        let segment = build_tcp(holder.ip, client.ip, 80, 40000, 2000, 1001, TCP_SYN | TCP_ACK, 64240, &[]);
        let packet = build_ipv4(holder.ip, client.ip, IPPROTO_TCP, 64, &segment);
        holder
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(2), ETHERTYPE_IPV4, &packet))
            .expect("the holder writes");
        let answer = next_frame(&client.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        assert_eq!(ethernet.dst, mac(1), "carried back to the client");
        let inner = parse_ipv4(ethernet.payload).expect("a packet");
        assert_eq!(inner.src, gateway, "the answer comes from the gateway");
        assert_eq!(inner.dst, client.ip);
        let segment = parse_tcp(inner.payload).expect("a segment");
        assert_eq!(segment.src_port, 8080, "on the published port");
        assert_eq!(segment.dst_port, 40000);

        // Nothing is published for a port nobody holds, and removing the holder frees the number.
        let segment = build_tcp(client.ip, gateway, 40001, 9999, 1500, 0, TCP_SYN, 64240, &[]);
        let packet = build_ipv4(client.ip, gateway, IPPROTO_TCP, 64, &segment);
        client
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &packet))
            .expect("the client writes");
        assert!(hears_nothing(&holder.keepalive), "a port nobody published carries nothing");

        hub.unpublish_gateway_ports("ws-1", "ctr-two");
        assert!(hub.gateway_ports("ws-1").is_empty(), "removing the holder frees its port");
        assert_eq!(hub.gateway_ports("ws-2").len(), 1, "another workspace's port is untouched");
    }

    #[test]
    fn a_machine_in_another_workspace_is_out_of_reach_by_default() {
        // The default policy is per-workspace: two machines of one workspace talk, two of different
        // workspaces do not.
        let hub = NetworkHub::new(settings());
        let mine = hub.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram).expect("attach");
        let theirs = hub.attach("vm-2", "ws-2", "two", mac(2), None, Framing::Datagram).expect("attach");
        let payload = build_udp(mine.ip, theirs.ip, 40000, 40001, b"across the fence");
        let packet = build_ipv4(mine.ip, theirs.ip, IPPROTO_UDP, 64, &payload);
        mine.keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");
        assert!(hears_nothing(&theirs.keepalive));
        assert_eq!(hub.engine("vm-1").expect("engine").snapshot().relay.dropped_isolation, 1);
    }

    #[test]
    fn a_machine_cannot_reach_the_hosts_own_network() {
        // The machines get the internet and their peers, and nothing else on this host (`§4.2`): the
        // harness's own API, a dev server on 127.0.0.1, the operator's LAN — all of it refused, with a
        // counter, before a host socket is opened. A policy that lived only in the relay's tests would
        // not be this: the engine builds every machine's relay with the host's real addresses.
        let hub = NetworkHub::new(settings());
        let machine = hub.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram).expect("attach");
        let guest_mac = mac(1);

        // A real server on the host's loopback, which the guest must not be able to reach.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a host server");
        let port = listener.local_addr().expect("an address").port();
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&reached);
        std::thread::spawn(move || {
            if listener.accept().is_ok() {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });

        // TCP: the SYN is answered with a RST, so the guest's `connect()` fails immediately.
        let our_isn = 4242u32;
        let syn = build_tcp(machine.ip, std::net::Ipv4Addr::LOCALHOST, 50000, port, our_isn, 0, TCP_SYN, 64240, &[]);
        let packet = build_ipv4(machine.ip, std::net::Ipv4Addr::LOCALHOST, IPPROTO_TCP, 64, &syn);
        machine
            .keepalive
            .send(&build_ethernet(OUR_MAC, guest_mac, ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");
        let answer = next_frame(&machine.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        let packet = parse_ipv4(ethernet.payload).expect("a packet");
        let segment = parse_tcp(packet.payload).expect("a TCP segment");
        assert!(segment.has(TCP_RST), "the host is not reachable, and the guest is told: {segment:?}");
        assert_eq!(segment.src_port, port, "the answer looks like it came from the address asked");

        // UDP: dropped, with the same counter (an ICMP port-unreachable would be a lie about a host
        // that was never dialed).
        let datagram = build_udp(machine.ip, std::net::Ipv4Addr::LOCALHOST, 40000, 53, b"query");
        let packet = build_ipv4(machine.ip, std::net::Ipv4Addr::LOCALHOST, IPPROTO_UDP, 64, &datagram);
        machine
            .keepalive
            .send(&build_ethernet(OUR_MAC, guest_mac, ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");

        // An echo of the host's own address is not pinged on the guest's behalf either.
        let echo = crate::frame::build_icmp_echo_request(0x1234, 1, b"ping");
        let packet = build_ipv4(machine.ip, std::net::Ipv4Addr::LOCALHOST, IPPROTO_ICMP, 64, &echo);
        machine
            .keepalive
            .send(&build_ethernet(OUR_MAC, guest_mac, ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");

        std::thread::sleep(Duration::from_millis(200));
        let snapshot = machine.engine.snapshot();
        assert_eq!(snapshot.relay.dropped_host, 3, "TCP, UDP and ICMP all refused: {snapshot:?}");
        assert_eq!(snapshot.relay.icmp_replies, 0, "nothing was pinged: {snapshot:?}");
        assert!(!reached.load(std::sync::atomic::Ordering::Relaxed), "the host's server was never connected to");
    }

    #[test]
    fn a_command_joins_its_workspaces_machines_and_nothing_else() {
        // The feature the operator asked for: a command of a session gets a place **on the machines'
        // network of its workspace**, so `ping` and `ssh` reach the machines by address — and it is a
        // peer like any other, so the isolation rules apply to it unchanged.
        let hub = NetworkHub::new(settings());
        let machine = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        let peer = hub.reserve_local_peer("bash").expect("a reservation");
        assert_eq!(peer.ip.octets()[..2], [10, 177], "an address of the machines' subnet: {}", peer.ip);
        let (ours, theirs) = UnixDatagram::pair().expect("a pair");
        hub.attach_local_peer(&peer, "ws-1", "bash", Conduit::datagram(ours)).expect("the command joins");
        let _ = theirs.set_read_timeout(Some(Duration::from_millis(500)));

        // It ARPs for the machine and the relay answers for it — the machine is a peer its workspace
        // may reach, which is what makes `ping <address>` work at all.
        let request = build_arp_request(peer.mac, peer.ip, machine.ip);
        theirs.send(&build_ethernet(OUR_MAC, peer.mac, ETHERTYPE_ARP, &request)).expect("the command writes");
        let mut buffer = [0u8; 2048];
        let read = theirs.recv(&mut buffer).expect("an answer");
        let frame = parse_ethernet(&buffer[..read]).expect("a frame");
        let arp = parse_arp(frame.payload).expect("an ARP reply");
        assert_eq!(arp.op, ARP_REPLY);
        assert_eq!(arp.sender_ip, machine.ip, "the answer names the machine's own address");

        // …and the machine can reach the command back: the address book has it too.
        assert!(hub.directory().peer_for("vm-1", IpAddr::V4(peer.ip)).is_some(), "both directions");

        // A command in **another** workspace is refused exactly like a machine of another workspace.
        let other = hub.reserve_local_peer("bash-2").expect("another reservation");
        let (other_ours, other_theirs) = UnixDatagram::pair().expect("a pair");
        hub.attach_local_peer(&other, "ws-2", "bash-2", Conduit::datagram(other_ours)).expect("joins");
        let _ = other_theirs.set_read_timeout(Some(Duration::from_millis(150)));
        let request = build_arp_request(other.mac, other.ip, machine.ip);
        other_theirs.send(&build_ethernet(OUR_MAC, other.mac, ETHERTYPE_ARP, &request)).expect("writes");
        assert!(other_theirs.recv(&mut buffer).is_err(), "no answer across the fence");
        assert!(hub.directory().peer_for("vm-1", IpAddr::V4(other.ip)).is_none(), "and no way back either");

        // A command that exits gives its address back: the lease and the entry go together.
        hub.detach_local_peer(&peer);
        assert!(hub.lease_of(&peer.id).is_none(), "the lease is released");
        assert!(hub.directory().peer_for("vm-1", IpAddr::V4(peer.ip)).is_none(), "and the entry is gone");
    }

    #[test]
    fn a_machine_resolves_the_names_of_its_own_workspace_only() {
        // `vm-<name>` is a convenience between peers, not a directory of the whole host: a name that
        // answered for another workspace would leak that machine's address (`§4.2`).
        let hub = NetworkHub::new(settings());
        hub.attach("vm-1", "ws-1", "mine", mac(1), None, Framing::Datagram).expect("attach");
        hub.attach("vm-2", "ws-2", "theirs", mac(2), None, Framing::Datagram).expect("attach");
        let directory = hub.directory();
        // A guest has exactly one discovery mechanism: DNS on the gateway. It answers for its own
        // workspace — by the bare slug and by the documented `vm-<slug>`, in **both** families.
        assert!(directory.address_of_name_for("ws-1", "mine").is_some(), "its own workspace resolves");
        assert!(directory.address_of_name_for("ws-1", "vm-mine").is_some(), "and by `vm-<slug>` too");
        assert!(directory.address_of_name6_for("ws-1", "vm-mine").is_some(), "over IPv6 as well");
        assert!(
            directory.address_of_name_for("ws-1", "theirs").is_none(),
            "another workspace's name does not"
        );
        assert!(
            directory.address_of_name_for("ws-1", "vm-theirs").is_none(),
            "not even by the prefixed form: a name is not a directory of the host"
        );
        assert!(directory.address_of_name_for("ws-2", "theirs").is_some(), "and the other way round");
        assert!(directory.address_of_name_for("ws-1", "nobody").is_none(), "an unknown name never does");
        assert!(directory.address_of_name_for("ws-1", "vm-").is_none(), "the prefix alone is not a name");
        assert!(directory.address_of_name6_for("ws-1", "theirs").is_none(), "the same for IPv6");
    }

    #[test]
    fn the_same_peer_name_in_two_workspaces_resolves_to_each_workspaces_own() {
        // Two workspaces may each name a container `web` (`ctr-web`). A name must resolve to the
        // **caller's own** peer — not to "the first entry with that name", which is what made one
        // workspace's container shadow the other's and left it with no name at all. Measured live
        // before this: workspace A's `ctr-web` answered NODATA while B's answered B's container.
        let hub = NetworkHub::new(settings());
        let mine = hub.reserve_local_peer("ctr-web").expect("a reservation");
        let (ours, _) = UnixDatagram::pair().expect("a pair");
        hub.attach_local_peer(&mine, "ws-1", "ctr-web", Conduit::datagram(ours)).expect("joins");
        let theirs = hub.reserve_local_peer("ctr-web").expect("another reservation");
        let (their_wire, _) = UnixDatagram::pair().expect("a pair");
        hub.attach_local_peer(&theirs, "ws-2", "ctr-web", Conduit::datagram(their_wire)).expect("joins");

        let directory = hub.directory();
        assert_ne!(mine.ip, theirs.ip, "each gets its own address");
        assert_eq!(directory.address_of_name_for("ws-1", "ctr-web"), Some(mine.ip), "ws-1's own");
        assert_eq!(directory.address_of_name_for("ws-2", "ctr-web"), Some(theirs.ip), "ws-2's own");
        assert!(
            directory.address_of_name_for("ws-2", "ctr-other").is_none(),
            "and a name neither workspace holds resolves nowhere"
        );
    }

    #[test]
    fn the_isolation_modes_say_what_they_mean() {
        assert_eq!(Isolation::parse("PER-WORKSPACE").unwrap(), Isolation::PerWorkspace);
        assert_eq!(Isolation::parse("workspace").unwrap(), Isolation::PerWorkspace);
        assert!(Isolation::parse("some").unwrap_err().contains("none, per-workspace, all"));
        assert!(Isolation::None.allows("a", "b"));
        assert!(Isolation::PerWorkspace.allows("a", "a"));
        assert!(!Isolation::PerWorkspace.allows("a", "b"));
        assert!(!Isolation::All.allows("a", "a"));
    }

    #[test]
    fn a_port_mapping_reaches_the_guest_through_its_conduit() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        // Bind on port 0 and read back what the OS chose (the status reports the real address).
        let statuses = attachment
            .engine
            .bind_ports(vec![PortMapping { host: "127.0.0.1:0".parse().unwrap(), guest_port: 22, proto: Proto::Tcp }])
            .expect("the mapping binds");
        assert_eq!(statuses.len(), 1);
        let bound = match &statuses[0].state {
            MappingState::Bound => statuses[0].host,
            other => panic!("expected a bound mapping, got {other:?}"),
        };
        let client = std::thread::spawn(move || {
            let _ = TcpStream::connect(bound);
            std::thread::sleep(Duration::from_millis(200));
        });
        // The guest sees our SYN on its conduit, for its own port.
        let syn = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&syn).expect("a frame");
        let packet = parse_ipv4(ethernet.payload).expect("a packet");
        let segment = parse_tcp(packet.payload).expect("a segment");
        assert!(segment.has(TCP_SYN), "a SYN into the guest");
        assert_eq!(segment.dst_port, 22, "the guest's port");
        assert_eq!(packet.dst, attachment.ip);
        client.join().expect("the client finishes");
        assert_eq!(attachment.engine.port_statuses().len(), 1, "the status keeps the mapping");

        // A **UDP** mapping: the datagram reaches the guest from the real sender, and the guest's
        // answer leaves through the **mapped** host port — which is what the NAT table is for.
        let statuses = attachment
            .engine
            .bind_ports(vec![PortMapping { host: "127.0.0.1:0".parse().unwrap(), guest_port: 5353, proto: Proto::Udp }])
            .expect("the UDP mapping binds");
        let mapped = statuses[0].host;
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("a host sender");
        sender.set_read_timeout(Some(Duration::from_secs(2))).expect("a timeout");
        sender.send_to(b"who is there", mapped).expect("the datagram arrives");

        // The guest sees it, from the sender's own address and port.
        let frame = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&frame).expect("a frame");
        let packet = parse_ipv4(ethernet.payload).expect("a packet");
        let datagram = parse_udp(packet.payload).expect("a datagram");
        assert_eq!(packet.dst, attachment.ip, "for the machine");
        assert_eq!(datagram.dst_port, 5353, "on the mapped guest port");
        assert_eq!(datagram.payload, b"who is there");
        let sender_address = sender.local_addr().expect("the sender's address");
        let sender_ip = match sender_address.ip() {
            std::net::IpAddr::V4(address) => address,
            other => panic!("the test's sender is IPv4, got {other}"),
        };

        // The guest answers the sender from its own port; the answer must arrive from the mapped port.
        let reply = build_udp(attachment.ip, sender_ip, 5353, sender_address.port(), b"it is me");
        let reply_packet = build_ipv4(attachment.ip, sender_ip, IPPROTO_UDP, 64, &reply);
        attachment
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV4, &reply_packet))
            .expect("the guest answers");
        let mut buffer = [0u8; 256];
        let (read, from) = sender.recv_from(&mut buffer).expect("the answer arrives");
        assert_eq!(&buffer[..read], b"it is me");
        assert_eq!(from, mapped, "and it comes from the mapped host port: {from}");
        // Both associations are in the built-in NAT table, and the status reports them: the TCP
        // mapping's flow and the UDP mapping's datagram association.
        let snapshot = attachment.engine.snapshot();
        assert_eq!(snapshot.relay.nat.udp, 1, "one UDP association: {snapshot:?}");
        assert_eq!(snapshot.relay.nat.tcp, 1, "and the TCP mapping's flow: {snapshot:?}");
        assert_eq!(snapshot.relay.nat.inbound, 2, "both were started by a mapping: {snapshot:?}");
        assert_eq!(snapshot.relay.nat.refused, 0);
        assert_eq!(snapshot.relay.inbound_udp, 1);
    }

    #[test]
    fn a_status_reports_the_mode_the_address_and_the_counters() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        let gateway = settings().dhcp().server_ip;
        let request = build_arp_request(mac(1), attachment.ip, gateway);
        attachment.keepalive.send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_ARP, &request)).expect("the guest writes");
        let _ = next_frame(&attachment.keepalive);
        let snapshot = attachment.engine.snapshot();
        assert_eq!(snapshot.mode, "socket");
        assert_eq!(snapshot.ip, attachment.ip);
        assert_eq!(snapshot.mac, "52:54:00:00:00:01");
        assert_eq!(snapshot.isolation, "per-workspace");
        assert_eq!(snapshot.relay.frames_in, 1, "the ARP request was counted");
        assert_eq!(snapshot.relay.frames_out, 1, "and so was the answer");
        assert!(snapshot.ports.is_empty());
    }

    #[test]
    fn a_name_resolves_to_the_machines_lease() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "Debian box!", mac(1), None, Framing::Datagram).expect("attach");
        let directory = hub.directory();
        // Both forms answer: the bare slug the directory has always used, and the documented
        // `vm-<slug>` (`§4.4`) — which is what a guest is told to look up.
        assert_eq!(directory.address_of_name("debian-box"), Some(attachment.ip));
        assert_eq!(directory.address_of_name("vm-debian-box"), Some(attachment.ip));
        assert_eq!(directory.address_of_name6("vm-debian-box"), Some(attachment.ip6));
        assert_eq!(directory.address_of_name("nothing"), None);
        assert_eq!(directory.machine_at(IpAddr::V4(attachment.ip)).as_deref(), Some("vm-1"));
        assert_eq!(slug("Debian box!"), "debian-box");
        assert_eq!(slug("  "), "");
    }

    #[test]
    fn detaching_a_machine_ends_its_network() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        let gateway = settings().dhcp().server_ip;
        let request = build_arp_request(mac(1), attachment.ip, gateway);
        attachment.keepalive.send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_ARP, &request)).expect("the guest writes");
        let _ = next_frame(&attachment.keepalive);

        hub.detach("vm-1");
        assert!(hub.engine("vm-1").is_none());
        // A frame written afterwards is answered by nobody: the harness's end is closed, so QEMU's end
        // reports the end of the conduit.
        let _ = attachment.keepalive.send(&build_ethernet(
            OUR_MAC,
            mac(1),
            ETHERTYPE_ARP,
            &build_arp_request(mac(1), attachment.ip, gateway),
        ));
        let _ = attachment.keepalive.set_read_timeout(Some(Duration::from_millis(200)));
        let mut buffer = vec![0u8; 4096];
        match attachment.keepalive.recv(&mut buffer) {
            Ok(read) => assert_eq!(read, 0, "the conduit is closed"),
            Err(_) => {}
        }
    }

    #[test]
    fn a_guest_asks_for_an_ipv6_address_over_the_conduit_and_is_answered() {
        // The whole DHCPv6 path as the guest experiences it: a SOLICIT written on QEMU's end comes back
        // as an ADVERTISE carrying an address inside the machines' ULA prefix, and that address is what
        // the directory and the port mappings use from then on (`§4.10`).
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), Some("debian".to_string()), Framing::Datagram).expect("attach");
        attachment.keepalive.send(&dhcp6_solicit(mac(1), [0xde, 0xad, 0xbe])).expect("the guest writes");
        let answer = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        assert_eq!(ethernet.ethertype, ETHERTYPE_IPV6);
        assert_eq!(ethernet.dst, mac(1));
        let packet = parse_ipv6(ethernet.payload).expect("a packet");
        assert_eq!(packet.src, link_local_of(OUR_MAC), "the answer comes from our link-local");
        let datagram = parse_udp(packet.payload).expect("a datagram");
        assert_eq!((datagram.src_port, datagram.dst_port), (547, 546));
        let message = datagram.payload;
        assert_eq!(message[0], 2, "a DHCPv6 ADVERTISE");
        assert_eq!(&message[1..4], &[0xde, 0xad, 0xbe], "the transaction id comes back");
        let ia_na = dhcp6_options(message)
            .into_iter()
            .find(|(code, _)| *code == 3)
            .expect("an IA_NA")
            .1;
        let advertised = Ipv6Addr::from(<[u8; 16]>::try_from(&ia_na[16..32]).expect("the address"));
        let lease = hub.lease6_of("vm-1").expect("the machine holds an IPv6 lease");
        assert_eq!(advertised, lease);
        assert_eq!(lease, ip6("fd10:177::1000"), "the first address of the range");
        assert_eq!(attachment.engine.ip6(), lease, "the engine published the lease");
        assert_eq!(hub.leases6(), vec![("vm-1".to_string(), lease)]);
        assert_eq!(hub.directory().address_of_name6("debian"), Some(lease));

        // Forgetting the machine frees the IPv6 lease, like the IPv4 one.
        hub.forget("vm-1");
        assert_eq!(hub.lease6_of("vm-1"), None);
        assert!(hub.lease_table6().is_empty());
    }

    #[test]
    fn a_v6_port_mapping_reaches_the_machines_ula_through_the_conduit() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        attachment.keepalive.send(&dhcp6_solicit(mac(1), [1, 2, 3])).expect("the guest writes");
        let _ = next_frame(&attachment.keepalive);
        let lease = hub.lease6_of("vm-1").expect("the machine holds an IPv6 lease");

        let statuses = attachment
            .engine
            .bind_ports(vec![PortMapping { host: "[::1]:0".parse().unwrap(), guest_port: 22, proto: Proto::Tcp }])
            .expect("the mapping binds");
        let bound = match &statuses[0].state {
            MappingState::Bound => statuses[0].host,
            other => panic!("expected a bound mapping, got {other:?}"),
        };
        let client = std::thread::spawn(move || {
            let _ = TcpStream::connect(bound);
            std::thread::sleep(Duration::from_millis(200));
        });
        // The guest sees our SYN over IPv6, addressed to the ULA it was leased.
        let syn = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&syn).expect("a frame");
        assert_eq!(ethernet.ethertype, ETHERTYPE_IPV6, "a v6 mapping speaks IPv6");
        let packet = parse_ipv6(ethernet.payload).expect("a packet");
        assert_eq!(packet.dst, lease, "carried to the address DHCPv6 leased");
        assert_eq!(packet.src, link_local_of(OUR_MAC));
        let segment = parse_tcp(packet.payload).expect("a segment");
        assert!(segment.has(TCP_SYN));
        assert_eq!(segment.dst_port, 22);
        client.join().expect("the client finishes");
    }

    #[test]
    fn a_v6_udp_mapping_carries_a_datagram_and_its_answer_comes_from_the_mapped_port() {
        let hub = NetworkHub::new(settings());
        let attachment = hub.attach("vm-1", "ws-1", "debian", mac(1), None, Framing::Datagram).expect("attach");
        attachment.keepalive.send(&dhcp6_solicit(mac(1), [4, 5, 6])).expect("the guest writes");
        let _ = next_frame(&attachment.keepalive);
        let lease = hub.lease6_of("vm-1").expect("the machine holds an IPv6 lease");

        let statuses = attachment
            .engine
            .bind_ports(vec![PortMapping { host: "[::1]:0".parse().unwrap(), guest_port: 5353, proto: Proto::Udp }])
            .expect("the UDP mapping binds");
        let mapped = statuses[0].host;
        let sender = std::net::UdpSocket::bind("[::1]:0").expect("a host sender");
        sender.set_read_timeout(Some(Duration::from_secs(2))).expect("a timeout");
        sender.send_to(b"v6 knock", mapped).expect("the datagram arrives");

        let frame = next_frame(&attachment.keepalive);
        let packet = parse_ipv6(parse_ethernet(&frame).expect("a frame").payload).expect("a packet");
        assert_eq!(packet.dst, lease, "for the machine's ULA");
        let datagram = parse_udp(packet.payload).expect("a datagram");
        assert_eq!(datagram.dst_port, 5353);
        assert_eq!(datagram.payload, b"v6 knock");

        // The guest answers the sender; the answer leaves through the **mapped** host port.
        let from = sender.local_addr().expect("the sender's address");
        let sender_ip = match from.ip() {
            std::net::IpAddr::V6(address) => address,
            other => panic!("the test's sender is IPv6, got {other}"),
        };
        let reply = build_udp_v6(lease, sender_ip, 5353, from.port(), b"v6 pong");
        let reply_packet = build_ipv6(lease, sender_ip, IPPROTO_UDP, 64, &reply);
        attachment
            .keepalive
            .send(&build_ethernet(OUR_MAC, mac(1), ETHERTYPE_IPV6, &reply_packet))
            .expect("the guest answers");
        let mut buffer = [0u8; 256];
        let (read, source) = sender.recv_from(&mut buffer).expect("the answer arrives");
        assert_eq!(&buffer[..read], b"v6 pong");
        assert_eq!(source, mapped, "and from the mapped host port: {source}");
    }

    #[test]
    fn a_machine_on_the_stream_conduit_frames_every_frame_the_way_qemu_does() {
        // The `stream`/legacy-`socket` wire: QEMU puts a 4-byte big-endian length before each frame,
        // and it may deliver a frame in pieces. The machine's network must put it back together and
        // answer in the same framing (this is what a pre-7.2 QEMU needs, `§4.5`).
        let hub = NetworkHub::new(settings());
        let attachment = hub
            .attach("vm-1", "ws-1", "debian", mac(1), Some("debian".to_string()), Framing::Stream)
            .expect("attach");
        assert_eq!(attachment.engine.conduit_framing(), Framing::Stream);
        assert_eq!(attachment.framing, Framing::Stream);
        // The guest end frames the frame the way QEMU does (the split-frame case is the framing's own
        // unit test, `conduit::tests::a_stream_conduit_reads_a_frame_that_arrives_in_pieces`).
        let discover = dhcp_discover(mac(1), [0xde, 0xad, 0xbe, 0xef]);
        attachment.keepalive.send(&discover).expect("the framed DISCOVER");

        let answer = next_frame(&attachment.keepalive);
        let ethernet = parse_ethernet(&answer).expect("a frame");
        let packet = parse_ipv4(ethernet.payload).expect("a packet");
        let datagram = parse_udp(packet.payload).expect("a datagram");
        assert_eq!(datagram.src_port, 67);
        assert_eq!(datagram.dst_port, 68);
        let bootp = datagram.payload;
        assert_eq!(bootp[0], 2, "a BOOTP reply");
        assert_eq!(Ipv4Addr::new(bootp[16], bootp[17], bootp[18], bootp[19]), attachment.ip);
        assert_eq!(&bootp[4..8], &[0xde, 0xad, 0xbe, 0xef], "the transaction id comes back");
    }

    #[test]
    fn a_subnet_with_no_room_is_a_sentence_not_a_panic() {
        // A prefix narrower than a /24 is smaller than the range's first slot (`.16`), so the layout
        // refuses to invent an address rather than handing out one outside the subnet: the machine
        // gets a sentence naming the subnet. (Exhaustion of a range that *does* have room is the
        // lease table's own test, in `dhcp`.)
        let hub = NetworkHub::new(NetworkSettings { prefix: 29, ..settings() });
        let refused = match hub.attach("vm-1", "ws-1", "one", mac(1), None, Framing::Datagram) {
            Ok(_) => panic!("a /29 has no room for a lease"),
            Err(refused) => refused,
        };
        assert!(refused.contains("no free address"), "{refused}");
        assert!(refused.contains("/29"), "the sentence names the subnet: {refused}");
        assert!(hub.attached().is_empty(), "nothing was registered");
    }
}
