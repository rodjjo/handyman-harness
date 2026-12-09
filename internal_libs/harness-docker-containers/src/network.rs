//! The network seam: where a container's address comes from, and where its tap goes.
//!
//! A container is a **peer** on the workspace's network (§5), not a NAT, and it is a peer of exactly the
//! kind a command is: the hub leases it an address from the same allocator a machine uses, its helper
//! creates the tap inside its own network namespace, and the descriptor comes back to be attached to the
//! relay. This module is the contract the manager speaks so that it stays ignorant of the hub; the
//! hub-backed implementation is `harness-docker-network`, and a test can drive the manager with its own.
//!
//! The reservation is made **before** the container exists (the address goes into the OCI plan the
//! helper reads) and released when the container stops, so an address is never held by a container that
//! is not there.

use std::sync::Arc;

/// The address a container was leased, and what the relay needs to reach it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reservation {
    /// The id the lease and the address-book entry are keyed by.
    pub id: String,
    /// The workspace the address belongs to — which is the scope the hub isolates by, so the
    /// reservation carries it rather than every caller having to remember it.
    #[serde(default)]
    pub workspace: String,
    /// The address with its prefix (`10.177.0.7/16`).
    pub cidr: String,
    /// The relay's own address on that subnet, which is the container's router and resolver.
    pub gateway: String,
    /// The MAC the relay frames this peer's answers to.
    pub mac: String,
    /// The container's name, which is its name in the workspace's DNS view (`ctr-<name>`).
    pub name: String,
}

/// A port a container publishes on its workspace's **gateway** (`specs/feature-sandboxed-containers.md`
/// §13.8).
///
/// A container's mapping is **not** a host port: it is a reservation in the workspace's own table, and
/// peers of that workspace reach the service at the **gateway's** `gateway_port`, which the relay carries
/// to the container's `container_port`. The number therefore belongs to the workspace (a duplicate is
/// refused naming the holder), and the same number in another workspace is a different binding because
/// the networks are isolated.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PortMapping {
    /// The protocol, in Docker's spelling (`tcp`). `tcp` is the only one served: a UDP datagram can be
    /// fragmented and a fragment carries no port to translate, so a `udp` mapping is refused by name.
    #[serde(default = "tcp")]
    pub protocol: String,
    /// The port peers in the workspace dial on the gateway.
    pub gateway_port: u16,
    /// The port the container's own process listens on.
    pub container_port: u16,
}

fn tcp() -> String {
    "tcp".to_string()
}

impl PortMapping {
    /// Docker's spelling of the mapping's container side: `80/tcp`.
    pub fn container_side(&self) -> String {
        format!("{}/{}", self.container_port, self.protocol)
    }
}

/// Where a container's place on the network comes from.
pub trait ContainerNetwork: Send + Sync {
    /// Lease an address for a container of `workspace` called `name`.
    fn reserve(&self, workspace: &str, name: &str) -> Result<Reservation, String>;

    /// Attach the tap the container's helper reported. This is what makes it a peer: the relay now
    /// answers for its address and frames to its MAC.
    fn attach(&self, reservation: &Reservation, tap: std::fs::File) -> Result<(), String>;

    /// Publish the container's ports on its workspace's gateway (§13.8), or refuse — a duplicate within
    /// the workspace is refused **naming the holder**, and a protocol this build does not serve is
    /// refused naming it.
    fn publish(&self, reservation: &Reservation, ports: &[PortMapping]) -> Result<(), String>;

    /// Take a container's ports off the gateway: called when it stops and when it is removed, and safe
    /// when it has none.
    fn unpublish(&self, reservation: &Reservation);

    /// Give the address back. Called when the container stops, and safe to call twice or for a
    /// reservation the hub has already forgotten (a harness that died took its peers with it).
    fn release(&self, reservation: &Reservation);

    /// Whether a reservation is one this network still knows — i.e. whether a start can attach with it.
    ///
    /// A stop **releases** the address (§5: it returns to the workspace's pool), so the reservation in a
    /// stopped container's record is no longer good and a start has to lease a fresh one and rewrite the
    /// plan the helper reads, because the address, the prefix and the MAC live there. A network that does
    /// not track leases answers `true`, and a start simply re-attaches.
    fn is_outstanding(&self, _reservation: &Reservation) -> bool {
        true
    }
}

/// The manager's network, or none at all: a container with no network gets a network namespace of its
/// own with nothing in it, which is the honest reading of "no network" (§5).
pub type SharedNetwork = Arc<dyn ContainerNetwork>;
