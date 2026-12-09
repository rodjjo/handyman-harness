//! The container end of the workspace network: giving its gateway ports back and releasing the
//! address lease a start took, kept apart from the lifecycle transitions that call it.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// Take a container's published ports off the workspace's gateway (`§13.8`).
    ///
    /// Safe for a container with none, and safe twice: a stop calls it, a removal calls it through the
    /// release, and a container that never had a network has nothing to give back.
    pub(crate) fn release_ports(&self, record: &ContainerRecord) {
        if record.ports.is_empty() {
            return;
        }
        if let (Some(network), Some(reservation)) = (&self.network, &record.network) {
            network.unpublish(reservation);
        }
    }

    /// Give a container's address back to the network it came from.
    ///
    /// Safe to call for a container that never had one, and safe to call twice: the hub forgets a peer
    /// it does not have.
    pub(crate) fn release_network(&self, record: &ContainerRecord) {
        if let (Some(network), Some(reservation)) = (&self.network, &record.network) {
            network.release(reservation);
        }
    }
}
