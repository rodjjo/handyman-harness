//! The containers' place on the machines' network (`specs/feature-sandboxed-containers.md` §5).
//!
//! `harness-docker-containers` speaks to a `ContainerNetwork`; this is that contract over the hub the
//! machines already use, which is the whole point of §5 — **one network**, so a container, a machine
//! and a sandboxed command are peers of the same relay and see each other inside a workspace:
//!
//! * **an address** comes from the same allocator a machine's does (`reserve_local_peer`), so nothing
//!   can collide, and it is leased *before* the container exists because it goes into the OCI plan the
//!   helper reads;
//! * **the tap** the helper creates inside its own namespace is attached with `Conduit::tap`, which is
//!   what makes the container a peer rather than a NAT: the relay answers ARP for it, routes to it, and
//!   relays its traffic out through the host;
//! * **the name** it answers to is `ctr-<name>`. The relay's directory matches a peer's slug exactly, so
//!   this is the name rather than a convention we translate: a machine of the workspace resolves
//!   `ctr-web` to the container's address, and `vm-<name>` still means a machine;
//! * **isolation is the hub's** (`per-workspace`, the machines' own setting): a container of another
//!   workspace is as far away as any host, and neither the address nor the name answers for it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use harness_docker_containers::network::{ContainerNetwork, PortMapping, Reservation};
use harness_vm_network::conduit::Conduit;
use harness_vm_network::engine::{LocalPeer, NetworkHub};
use harness_vm_network::ports::Proto;

/// The containers' network, backed by the hub the machines use.
pub struct HubNetwork {
    hub: Arc<NetworkHub>,
    /// The hub's own peer records, by reservation id: what `attach` needs and what the `Reservation`
    /// (deliberately typed in plain values) does not carry. Only live reservations are here, so the map
    /// is also the record of what this process owes the hub.
    peers: Mutex<HashMap<String, LocalPeer>>,
}

impl HubNetwork {
    /// A network over `hub`.
    pub fn new(hub: Arc<NetworkHub>) -> HubNetwork {
        HubNetwork { hub, peers: Mutex::new(HashMap::new()) }
    }

    /// The name a container answers to in its workspace's DNS view.
    ///
    /// `ctr-<name>`, and it is the name the relay is given rather than a prefix we strip: the directory
    /// matches a peer's slug exactly (or `vm-<slug>` for a machine), so `ctr-web` resolves on its own
    /// and can never take a machine's name.
    pub fn dns_name(name: &str) -> String {
        format!("ctr-{name}")
    }

    /// How many reservations this process still owes the hub, for a test or a status line.
    pub fn outstanding(&self) -> usize {
        self.peers.lock().expect("the reservations").len()
    }
}

impl ContainerNetwork for HubNetwork {
    fn reserve(&self, workspace: &str, name: &str) -> Result<Reservation, String> {
        let peer = self.hub.reserve_local_peer(&Self::dns_name(name))?;
        let reservation = Reservation {
            id: peer.id.clone(),
            workspace: workspace.to_string(),
            cidr: format!("{}/{}", peer.ip, peer.prefix),
            gateway: peer.gateway.to_string(),
            mac: peer.mac.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(":"),
            name: name.to_string(),
        };
        self.peers.lock().expect("the reservations").insert(peer.id.clone(), peer);
        Ok(reservation)
    }

    fn attach(&self, reservation: &Reservation, tap: std::fs::File) -> Result<(), String> {
        let peer = self
            .peers
            .lock()
            .expect("the reservations")
            .get(&reservation.id)
            .cloned()
            .ok_or_else(|| format!("no reservation '{}' is outstanding", reservation.id))?;
        // The **workspace** is what the hub isolates by, so a container attaches as its workspace's peer
        // and inherits the machines' `per-workspace` rule rather than a rule of its own.
        self.hub
            .attach_local_peer(&peer, &reservation.workspace, &Self::dns_name(&reservation.name), Conduit::tap(tap))
            .map(|_| ())
    }

    fn publish(&self, reservation: &Reservation, ports: &[PortMapping]) -> Result<(), String> {
        if ports.is_empty() {
            return Ok(());
        }
        // The address the relay will carry a flow to: the reservation's own, without its prefix.
        let address = reservation
            .cidr
            .split('/')
            .next()
            .and_then(|address| address.parse().ok())
            .ok_or_else(|| format!("the reservation's address '{}' is not one", reservation.cidr))?;
        let holder = Self::dns_name(&reservation.name);
        for port in ports {
            if let Err(err) = self.hub.publish_gateway_port(
                &reservation.workspace,
                &holder,
                if port.protocol.eq_ignore_ascii_case("udp") { Proto::Udp } else { Proto::Tcp },
                port.gateway_port,
                address,
                port.container_port,
            ) {
                // A workspace has one port number each: a partial publish would leave the first ports
                // reserved for a container that does not exist, so what was taken is given back.
                self.hub.unpublish_gateway_ports(&reservation.workspace, &holder);
                return Err(err);
            }
        }
        Ok(())
    }

    fn unpublish(&self, reservation: &Reservation) {
        self.hub
            .unpublish_gateway_ports(&reservation.workspace, &Self::dns_name(&reservation.name));
    }

    fn release(&self, reservation: &Reservation) {
        // A released address takes its published ports with it: the peer is gone, and a port pointing at
        // an address nobody holds would be a mapping that silently answers nothing.
        self.unpublish(reservation);
        if let Some(peer) = self.peers.lock().expect("the reservations").remove(&reservation.id) {
            self.hub.detach_local_peer(&peer);
        }
    }

    fn is_outstanding(&self, reservation: &Reservation) -> bool {
        self.peers.lock().expect("the reservations").contains_key(&reservation.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_vm_network::engine::NetworkSettings;

    /// A container's tap, as far as the hub is concerned: a descriptor the relay can read frames from.
    /// The engine only needs *a* conduit; nothing in these tests writes frames.
    fn a_tap() -> std::fs::File {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        drop(theirs);
        std::fs::File::from(std::os::fd::OwnedFd::from(ours))
    }

    fn a_network() -> HubNetwork {
        HubNetwork::new(NetworkHub::new(NetworkSettings::default()))
    }

    #[test]
    fn a_container_is_leased_an_address_of_its_own_and_answers_to_ctr_its_name() {
        let network = a_network();
        let first = network.reserve("ws-1", "web").expect("an address");
        let second = network.reserve("ws-1", "db").expect("another address");
        assert_ne!(first.cidr, second.cidr, "two containers, two addresses");
        assert_eq!(first.name, "web");
        assert_eq!(HubNetwork::dns_name("web"), "ctr-web");
        assert!(first.cidr.contains('/'), "the plan wants the address with its prefix: {first:?}");
        assert_eq!(network.outstanding(), 2);

        // The name a workspace resolves is the one the relay was given, and only for the container's own
        // workspace: the hub's directory is what the guests' DNS answers from.
        network.attach(&first, a_tap()).expect("the tap joins");
        let directory = network.hub.directory();
        assert!(directory.address_of_name_for("ws-1", "ctr-web").is_some(), "its own workspace resolves it");
        assert!(directory.address_of_name_for("ws-2", "ctr-web").is_none(), "and another does not");
        assert!(directory.address_of_name_for("ws-1", "web").is_none(), "the bare name is not a container's");
        assert!(directory.address_of_name_for("ws-1", "vm-web").is_none(), "and `vm-` still means a machine");
    }

    #[test]
    fn a_reservation_is_given_back_once_and_releasing_twice_is_not_an_error() {
        let network = a_network();
        let reservation = network.reserve("ws-1", "web").expect("an address");
        network.attach(&reservation, a_tap()).expect("the tap joins");
        assert!(network.hub.directory().address_of_name_for("ws-1", "ctr-web").is_some());

        network.release(&reservation);
        assert_eq!(network.outstanding(), 0);
        assert!(network.hub.directory().address_of_name_for("ws-1", "ctr-web").is_none(), "the peer is gone");
        // A harness that died took its peers with it, so a release for something the hub has already
        // forgotten must not be an error — the sweeps call it unconditionally.
        network.release(&reservation);
        assert_eq!(network.outstanding(), 0);
    }

    #[test]
    fn a_tap_for_a_reservation_that_is_not_outstanding_is_refused_with_a_sentence() {
        let network = a_network();
        let reservation = network.reserve("ws-1", "web").expect("an address");
        network.release(&reservation);
        let refused = network.attach(&reservation, a_tap()).expect_err("the reservation is gone");
        assert!(refused.contains("no reservation"), "{refused}");
    }
}
