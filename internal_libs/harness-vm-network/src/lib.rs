//! The VMs' network: a unix-socket conduit to QEMU, our DHCP, and a userspace relay to host sockets.
//!
//! `specs/qemu-vms-specs.md` §4. There is **no TAP** and no host interface: QEMU is handed one end of a
//! unix `socketpair` (`-netdev dgram,local.type=fd,local.str=<n>`) and every Ethernet frame it writes is
//! ours to answer. The modules:
//!
//! | module | what it is |
//! |---|---|
//! | [`conduit`] | the conduit's wire: one datagram per frame (`dgram`), or QEMU's 4-byte length framing over a stream (`stream`, and the legacy `socket,fd=` an older QEMU has) |
//! | [`frame`] | the Ethernet/IPv4/TCP/UDP/ICMP/ARP codec: one frame in, one frame out, total and panic-free |
//! | `dhcp` | the lease allocator and the DHCPv4 server: one address per machine, no collisions |
//! | `dhcp6` | the DHCPv6 server: the machine's IPv6 lease, its DNS servers and its domain (`§4.10`) |
//! | `ntp` | the built-in NTP server: the gateway answers a time query from the host's clock, so a guest's clock is right (`§4.12`) |
//! | `ndp` | Neighbour Discovery for IPv6: Router Advertisements, Neighbor Solicitation/Advertisement and their options (`§4.10`) |
//! | `relay` | the userspace NAT: a guest flow becomes a host socket, and the bytes are relayed both ways |
//! | `nat` | the **built-in NAT table**: every association crossing between the guest subnet and host sockets, which is the reply path for a mapped port and the answer to "what is this machine talking to?" |
//! | `ports` | the host-side port mappings: a listener the operator asked for, and its per-mapping status |
//! | `engine` | one machine's network: the conduit, the peers, the counters, and the isolation rules |
//! | [`host`] | what a machine may **not** reach: the host's own addresses and subnets (`§4.2`) |

pub mod conduit;
pub mod dhcp;
pub mod dhcp6;
pub mod engine;
pub mod host;
pub mod frame;
pub mod gateway;
pub mod nat;
pub mod ndp;
pub mod ntp;
pub mod ports;
pub mod relay;
pub mod tap;
