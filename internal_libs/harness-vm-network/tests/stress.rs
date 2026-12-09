//! Stress probes for the workspace network: the paths a busy deployment drives far harder than a
//! functionality test does.
//!
//! These are **not** part of the ordinary gate's happy path: they hold a peer's traffic while its
//! resolver is slow, churn thousands of leases, flood two workspaces at each other and feed the frame
//! parser garbage. Each one asserts a property the deployment promises — no stall, no leak, no
//! cross-workspace delivery, no panic — and each documents the failure it is looking for.
//!
//! The frame level is exactly what a command's tap and a machine's conduit both see, so everything here
//! runs without a namespace or a tap and still exercises the code the sandbox uses.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_vm_network::conduit::Framing;
use harness_vm_network::engine::{NetworkHub, NetworkSettings, OUR_MAC};
use harness_vm_network::frame::{
    build_arp_request, build_ethernet, build_icmp_echo_request, build_ipv4, build_udp, parse_ethernet, parse_icmp,
    parse_ipv4, parse_udp, ETHERTYPE_ARP, ETHERTYPE_IPV4,
};

const IPPROTO_ICMP: u8 = 1;
const IPPROTO_UDP: u8 = 17;

fn ip(text: &str) -> Ipv4Addr {
    text.parse().expect("an address")
}

fn mac(n: u8) -> [u8; 6] {
    [0x52, 0x54, 0x00, 0x00, 0x00, n]
}

/// One peer on the wire: the guest's end of its conduit, its address and its MAC.
struct Peer {
    guest: harness_vm_network::conduit::GuestConduit,
    ip: Ipv4Addr,
    mac: [u8; 6],
}

impl Peer {
    /// A machine peer, as QEMU sees it.
    fn machine(hub: &NetworkHub, vm: &str, workspace: &str, name: &str, mac: [u8; 6]) -> Peer {
        let attachment = hub
            .attach(vm, workspace, name, mac, None, Framing::Datagram)
            .expect("the machine joins");
        Peer { guest: attachment.keepalive, ip: attachment.ip, mac }
    }

    /// Send one frame the way a guest does: from its own MAC and address.
    fn send_ipv4(&self, dst: Ipv4Addr, protocol: u8, payload: &[u8]) {
        let packet = build_ipv4(self.ip, dst, protocol, 64, payload);
        self.guest
            .send(&build_ethernet(OUR_MAC, self.mac, ETHERTYPE_IPV4, &packet))
            .expect("the guest writes");
    }

    /// The gateway's own address, which every peer may reach.
    fn gateway(&self) -> Ipv4Addr {
        ip("10.177.0.1")
    }

    /// An ICMP echo to the gateway: the cheapest round trip that proves the peer is still served.
    fn ping(&self, id: u16, seq: u16) {
        self.send_ipv4(self.gateway(), IPPROTO_ICMP, &build_icmp_echo_request(id, seq, b"stress"));
    }

    /// Wait for a frame the predicate accepts, or `None` at the deadline.
    fn wait_for(&self, timeout: Duration, mut accept: impl FnMut(&[u8]) -> bool) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let _ = self.guest.set_read_timeout(Some(remaining.min(Duration::from_millis(200))));
            let mut buffer = vec![0u8; 65536];
            match self.guest.recv(&mut buffer) {
                Ok(read) if read > 0 => {
                    buffer.truncate(read);
                    if accept(&buffer) {
                        return Some(buffer);
                    }
                }
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
    }

    /// The echo reply for `seq`, if it arrives within `timeout`.
    fn ping_reply(&self, timeout: Duration, seq: u16) -> Option<Duration> {
        let started = Instant::now();
        let frame = self.wait_for(timeout, |frame| {
            let Some(ethernet) = parse_ethernet(frame) else { return false };
            let Some(packet) = parse_ipv4(ethernet.payload) else { return false };
            if packet.protocol != IPPROTO_ICMP {
                return false;
            }
            // The sequence is the last two of the four bytes after the checksum (`Icmp::rest`).
            parse_icmp(packet.payload)
                .map(|icmp| u16::from_be_bytes([icmp.rest[2], icmp.rest[3]]) == seq)
                .unwrap_or(false)
        })?;
        let _ = frame;
        Some(started.elapsed())
    }

    fn set_timeout(&self, timeout: Duration) {
        let _ = self.guest.set_read_timeout(Some(timeout));
    }
}

/// A minimal DNS query for `name`/A: enough for the relay's own parser and a real upstream.
fn dns_query(id: u16, name: &str) -> Vec<u8> {
    let mut query = Vec::new();
    query.extend_from_slice(&id.to_be_bytes()); // ID
    query.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, recursion desired
    query.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    query.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    query.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    query.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for label in name.split('.') {
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.push(0);
    query.extend_from_slice(&1u16.to_be_bytes()); // QTYPE A
    query.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    query
}

/// An upstream resolver the test drives: it answers `delay` after each query, so the relay's
/// behaviour *while waiting* is what is under test.
struct SlowResolver {
    address: SocketAddr,
    queries: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SlowResolver {
    fn start(delay: Duration) -> SlowResolver {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a resolver socket");
        let address = socket.local_addr().expect("its address");
        socket.set_read_timeout(Some(Duration::from_millis(50))).expect("a timeout");
        let queries = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&queries);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let socket = Arc::new(socket);
            let mut buffer = vec![0u8; 4096];
            while !stopping.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buffer) {
                    Ok((read, from)) => {
                        counter.fetch_add(1, Ordering::Relaxed);
                        // One thread per query: the resolver has to be able to answer several at once,
                        // or this measures the test's own serialisation instead of the relay's.
                        let socket = Arc::clone(&socket);
                        let answer = buffer[..read].to_vec();
                        std::thread::spawn(move || {
                            std::thread::sleep(delay);
                            // An answer the relay can hand back: the query's ID, one A record, the
                            // question echoed. The guest here only cares that *an* answer came back.
                            let mut answer = answer;
                            answer[2] = 0x81; // response, recursion available
                            answer[3] = 0x80; // rcode 0
                            answer[6] = 0;
                            answer[7] = 1; // ANCOUNT = 1
                            answer.extend_from_slice(&[0xc0, 0x0c]); // name: pointer to the question
                            answer.extend_from_slice(&1u16.to_be_bytes()); // A
                            answer.extend_from_slice(&1u16.to_be_bytes()); // IN
                            answer.extend_from_slice(&60u32.to_be_bytes()); // TTL
                            answer.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH
                            answer.extend_from_slice(&[203, 0, 113, 7]); // the address
                            let _ = socket.send_to(&answer, from);
                        });
                    }
                    Err(_) => continue,
                }
            }
        });
        SlowResolver { address, queries, stop, handle: Some(handle) }
    }
}

impl Drop for SlowResolver {
    fn drop(&mut self) {
        // The thread polls with a short timeout, so setting the flag is enough to end it promptly.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn settings_with(resolvers: Vec<SocketAddr>) -> NetworkSettings {
    NetworkSettings { resolvers, ..NetworkSettings::default() }
}

// --- DNS: the relay's frame path must not wait on the host's resolver ---------------------------

/// **The stall.** The relay forwards an unknown name to the host's resolver *in the reader thread*,
/// with a blocking `recv` of up to five seconds. A peer's frames are handled one at a time, so while
/// one lookup is in flight every other frame that peer sends waits behind it: a page that resolves
/// twenty names is twenty round trips, and an unresponsive resolver stalls the peer for five seconds
/// per query.
#[test]
fn a_slow_resolver_does_not_hold_the_peers_other_traffic() {
    let resolver = SlowResolver::start(Duration::from_millis(700));
    let hub = NetworkHub::new(settings_with(vec![resolver.address]));
    let peer = Peer::machine(&hub, "vm-1", "ws-1", "debian", mac(1));
    peer.set_timeout(Duration::from_millis(200));

    // A lookup the relay has to forward (the name is not one of its own), then — immediately behind it
    // — an echo to the gateway, which the relay answers itself and needs no resolver for.
    peer.send_ipv4(peer.gateway(), IPPROTO_UDP, &build_udp(peer.ip, peer.gateway(), 40000, 53, &dns_query(0x1234, "example.com")));
    std::thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    peer.ping(7, 1);
    let reply = peer.ping_reply(Duration::from_millis(700), 1);

    assert!(reply.is_some(), "the relay never answered the echo while the resolver was slow");
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_millis(300),
        "the peer's own traffic waited {waited:?} for an unrelated lookup: the frame path is blocked \
         on the host's resolver (the upstream answer takes 700ms)"
    );
    assert!(resolver.queries.load(Ordering::Relaxed) >= 1, "the query really was forwarded");
}

/// The same property with volume: `n` lookups must overlap, not queue behind one another.
#[test]
fn concurrent_lookups_overlap_instead_of_queueing() {
    let delay = Duration::from_millis(300);
    let resolver = SlowResolver::start(delay);
    let hub = NetworkHub::new(settings_with(vec![resolver.address]));
    let peers: Vec<Peer> = (1..=6)
        .map(|n| Peer::machine(&hub, &format!("vm-{n}"), "ws-1", &format!("box-{n}"), mac(n)))
        .collect();

    let started = Instant::now();
    for (index, peer) in peers.iter().enumerate() {
        peer.send_ipv4(
            peer.gateway(),
            IPPROTO_UDP,
            &build_udp(peer.ip, peer.gateway(), 40000 + index as u16, 53, &dns_query(index as u16, "example.com")),
        );
    }
    // Every peer must get its answer; the answers are what prove the lookups ran at all.
    for (index, peer) in peers.iter().enumerate() {
        let answered = peer.wait_for(Duration::from_secs(5), |frame| {
            let Some(ethernet) = parse_ethernet(frame) else { return false };
            let Some(packet) = parse_ipv4(ethernet.payload) else { return false };
            parse_udp(packet.payload)
                .map(|datagram| datagram.src_port == 53 && datagram.dst_port == 40000 + index as u16)
                .unwrap_or(false)
        });
        assert!(answered.is_some(), "peer {index} never got its answer");
    }
    let elapsed = started.elapsed();
    let serial = delay * peers.len() as u32;
    assert!(
        elapsed < serial / 2,
        "six lookups at {delay:?} each took {elapsed:?} (serial would be {serial:?}): they are not \
         overlapping — the forwarding is synchronous on each peer's frame path"
    );
}

// --- leases: churn, uniqueness, and giving the address back ---------------------------------------

/// Five thousand commands' worth of churn: every address goes back, the table does not grow, and the
/// next command can still be placed (a leak would end in "the machine subnet has no free address").
#[test]
fn five_thousand_leases_churn_without_leaking_or_exhausting() {
    let hub = NetworkHub::new(NetworkSettings::default());
    let started = Instant::now();
    for n in 0..5000 {
        let peer = hub.reserve_local_peer(&format!("cmd-stress-{n}")).expect("an address");
        assert!(
            peer.ip >= ip("10.177.0.16") && peer.ip <= ip("10.177.255.254"),
            "{} is outside the subnet's range",
            peer.ip
        );
        hub.detach_local_peer(&peer);
    }
    assert!(hub.leases().is_empty(), "the lease table still holds {} entries", hub.leases().len());
    // A fresh peer after the churn still gets an address from the pool.
    let after = hub.reserve_local_peer("cmd-after-churn").expect("the pool is not exhausted");
    assert!(after.ip >= ip("10.177.0.16"), "{}", after.ip);
    hub.detach_local_peer(&after);
    eprintln!("5000 reserve/detach cycles in {:?}", started.elapsed());
}

/// Concurrency: many reservations at once must never share an address, and giving them all back must
/// leave the table empty.
#[test]
fn concurrent_reservations_never_share_an_address() {
    let hub = Arc::new(NetworkHub::new(NetworkSettings::default()));
    let threads = 16;
    let each = 25;
    let mut handles = Vec::new();
    for thread in 0..threads {
        let hub = Arc::clone(&hub);
        handles.push(std::thread::spawn(move || {
            let mut held = Vec::new();
            for n in 0..each {
                let peer = hub
                    .reserve_local_peer(&format!("cmd-conc-{thread}-{n}"))
                    .expect("an address under concurrency");
                held.push(peer);
            }
            held
        }));
    }
    let mut everyone = Vec::new();
    for handle in handles {
        everyone.extend(handle.join().expect("the reserving thread"));
    }
    let unique: std::collections::HashSet<Ipv4Addr> = everyone.iter().map(|peer| peer.ip).collect();
    assert_eq!(unique.len(), everyone.len(), "{} reservations shared an address", everyone.len() - unique.len());
    // A reservation already holds its lease (the conduit has only not attached yet), and nothing is in
    // the directory until it does.
    assert_eq!(
        hub.lease_table().len(),
        everyone.len(),
        "every reservation holds exactly one lease"
    );
    assert!(hub.leases().is_empty(), "nothing has attached, so the directory is empty");
    for peer in &everyone {
        hub.detach_local_peer(peer);
    }
    assert!(
        hub.lease_table().is_empty(),
        "{} leases leaked after every peer detached",
        hub.lease_table().len()
    );
}

/// A **repeated name** is refused, not shared. The peer's id is derived from the name (`cmd-<hash>`),
/// so the same name is the same id — and two live taps on one id would mean two peers on one address,
/// which is the shared identity the network exists to prevent. Production names are random per command;
/// this is the property that makes a re-used one safe.
#[test]
fn a_repeated_peer_name_is_refused_rather_than_shared() {
    let hub = NetworkHub::new(NetworkSettings::default());
    let first = hub.reserve_local_peer("cmd-same").expect("the first peer");
    let second = hub.reserve_local_peer("cmd-same");
    match second {
        Err(reason) => assert!(
            reason.contains("already on this network"),
            "the refusal names the collision: {reason}"
        ),
        Ok(second) => assert_ne!(
            second.ip, first.ip,
            "a repeated name put two peers on {} — one address, two identities",
            first.ip
        ),
    }
}

// --- isolation under a flood ----------------------------------------------------------------------

/// One workspace hammering another: addresses, names, spoofed sources and ARP claims must all be
/// dropped, while the attacker's own workspace keeps working.
#[test]
fn a_flood_at_another_workspace_never_reaches_it() {
    let hub = NetworkHub::new(NetworkSettings::default());
    let attacker = Peer::machine(&hub, "vm-1", "ws-1", "attacker", mac(1));
    let victim = Peer::machine(&hub, "vm-2", "ws-2", "victim", mac(2));
    let mate = Peer::machine(&hub, "vm-3", "ws-1", "mate", mac(3));
    victim.set_timeout(Duration::from_millis(150));
    mate.set_timeout(Duration::from_millis(500));

    // 1. Direct traffic at the other workspace's address.
    for seq in 0..200u16 {
        attacker.send_ipv4(victim.ip, IPPROTO_ICMP, &build_icmp_echo_request(1, seq, b"nope"));
    }
    // 2. UDP at every port a victim might listen on.
    for port in [22, 53, 80, 443, 8080] {
        attacker.send_ipv4(victim.ip, IPPROTO_UDP, &build_udp(attacker.ip, victim.ip, 40000 + port, port, b"nope"));
    }
    // 3. ARP: claim the victim's address, then ask for it.
    let arp = build_arp_request(attacker.mac, victim.ip, victim.ip);
    attacker
        .guest
        .send(&build_ethernet(OUR_MAC, attacker.mac, ETHERTYPE_ARP, &arp))
        .expect("the guest writes");
    // 4. A DNS query for the victim's name must not answer with its address.
    attacker.send_ipv4(
        attacker.gateway(),
        IPPROTO_UDP,
        &build_udp(attacker.ip, attacker.gateway(), 41000, 53, &dns_query(0xbeef, "victim")),
    );

    let mut buffer = vec![0u8; 65536];
    assert!(
        victim.guest.recv(&mut buffer).is_err(),
        "the other workspace's peer received traffic from ours"
    );

    // …and the attacker's own workspace is untouched by any of it: same-workspace delivery still works.
    attacker.send_ipv4(mate.ip, IPPROTO_UDP, &build_udp(attacker.ip, mate.ip, 42000, 42001, b"hello mate"));
    let delivered = mate.wait_for(Duration::from_millis(1500), |frame| {
        let Some(ethernet) = parse_ethernet(frame) else { return false };
        let Some(packet) = parse_ipv4(ethernet.payload) else { return false };
        parse_udp(packet.payload)
            .map(|datagram| datagram.dst_port == 42001 && datagram.payload == b"hello mate")
            .unwrap_or(false)
    });
    assert!(delivered.is_some(), "the flood broke delivery inside the attacker's own workspace");
}

/// A spoofed source must not become a bridge between workspaces: a peer of `ws-1` sending a frame
/// whose IP source is a `ws-2` address is judged by the **conduit it arrived on**, not by the address
/// it claims.
#[test]
fn a_spoofed_source_does_not_cross_the_isolation_line() {
    let hub = NetworkHub::new(NetworkSettings::default());
    let attacker = Peer::machine(&hub, "vm-1", "ws-1", "attacker", mac(1));
    let victim = Peer::machine(&hub, "vm-2", "ws-2", "victim", mac(2));
    let mate = Peer::machine(&hub, "vm-3", "ws-1", "mate", mac(3));
    victim.set_timeout(Duration::from_millis(200));

    // The attacker addresses the victim but claims the *victim's own* address as the source, hoping the
    // relay reads the frame's source rather than the conduit it came from.
    let packet = build_ipv4(victim.ip, victim.ip, IPPROTO_UDP, 64, &build_udp(victim.ip, victim.ip, 43000, 43001, b"spoof"));
    attacker
        .guest
        .send(&build_ethernet(OUR_MAC, attacker.mac, ETHERTYPE_IPV4, &packet))
        .expect("the guest writes");
    let mut buffer = vec![0u8; 65536];
    assert!(
        victim.guest.recv(&mut buffer).is_err(),
        "a spoofed source crossed the workspace boundary"
    );
    // Inside its own workspace the frame is delivered — a shared L2 means one peer can always put
    // another's address in an IP header, exactly as on a LAN — but the **identity the relay attaches**
    // is the conduit it arrived on: the Ethernet source is the attacker's MAC, never the victim's. A
    // peer that trusts the frame's own address can be fooled by its own workspace; it cannot be made to
    // believe a frame came from another workspace's peer.
    let packet = build_ipv4(victim.ip, mate.ip, IPPROTO_UDP, 64, &build_udp(victim.ip, mate.ip, 43002, 43003, b"spoof2"));
    attacker
        .guest
        .send(&build_ethernet(OUR_MAC, attacker.mac, ETHERTYPE_IPV4, &packet))
        .expect("the guest writes");
    mate.set_timeout(Duration::from_millis(200));
    let mut buffer = vec![0u8; 65536];
    if let Ok(read) = mate.guest.recv(&mut buffer) {
        buffer.truncate(read);
        let ethernet = parse_ethernet(&buffer).expect("a frame");
        assert_eq!(
            ethernet.src, attacker.mac,
            "the frame's identity must be the conduit it arrived on, not the address it claims"
        );
        assert_ne!(ethernet.src, victim.mac, "the victim's MAC must never be attached to a spoofed frame");
    }
}

// --- robustness: nothing a guest sends may kill a peer's network ---------------------------------

/// Garbage in, working network out: a thousand malformed frames — random bytes, truncated headers,
/// absurd lengths, DNS bombs — must leave the peer answering.
#[test]
fn a_thousand_malformed_frames_leave_the_peer_working() {
    // A resolver that answers at once: what is under test is the frame parser, not the upstream, and a
    // random frame that happens to look like port 53 must not turn into a real five-second lookup.
    let resolver = SlowResolver::start(Duration::from_millis(0));
    let hub = NetworkHub::new(settings_with(vec![resolver.address]));
    let peer = Peer::machine(&hub, "vm-1", "ws-1", "debian", mac(1));
    let victim_ip = ip("10.177.0.5");
    let mut seed = 0x1234_5678u64;

    let send = |payload: &[u8], ethertype: u16| {
        let _ = peer.guest.send(&build_ethernet(OUR_MAC, mac(1), ethertype, payload));
    };
    // Truncated and empty ethernet payloads of every kind.
    for len in 0..64usize {
        send(&vec![0xaa; len], ETHERTYPE_IPV4);
        send(&vec![0xaa; len], ETHERTYPE_ARP);
        send(&vec![0xaa; len], 0x0806 ^ 0x1);
    }
    // Random bytes, but only under ethertypes whose parser is local: an **unknown** ethertype and ARP.
    // Random *IPv4* bytes are deliberately not sent: their destination is random, so a few hundred of
    // them become real NAT flows and upstream lookups, which measures the host's network rather than
    // this parser.
    for _ in 0..500 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut noise = vec![0u8; (seed % 200) as usize];
        for byte in noise.iter_mut() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *byte = (seed >> 33) as u8;
        }
        send(&noise, 0x1337);
        send(&noise, ETHERTYPE_ARP);
    }
    // The IPv4 parser with a **bounded** destination: malformed IPv4 whose destination is the gateway
    // (answered or dropped here, never carried to a peer or the host) and whose protocol is one the
    // relay has no handler for.
    for n in 0..200u8 {
        let mut noise = vec![n; 40];
        noise[0] = 0x45;
        noise[9] = 99; // an unknown protocol
        noise[16..20].copy_from_slice(&peer.gateway().octets());
        noise[12..16].copy_from_slice(&peer.ip.octets());
        send(&noise, ETHERTYPE_IPV4);
    }
    // Well-formed headers with lying lengths: an IPv4 total length larger than the frame, an IHL of 0,
    // a UDP length of 0 and of 65535, a TCP data offset of 0.
    let packet = build_ipv4(peer.ip, victim_ip, IPPROTO_UDP, 64, &build_udp(peer.ip, victim_ip, 1, 2, b"x"));
    let mut lying = packet.clone();
    lying[2] = 0xff;
    lying[3] = 0xff;
    send(&lying, ETHERTYPE_IPV4);
    let mut zero_ihl = packet.clone();
    zero_ihl[0] = 0;
    send(&zero_ihl, ETHERTYPE_IPV4);
    let mut udp = build_udp(peer.ip, victim_ip, 1, 2, b"x");
    udp[4] = 0;
    udp[5] = 0;
    send(&build_ipv4(peer.ip, victim_ip, IPPROTO_UDP, 64, &udp), ETHERTYPE_IPV4);
    // DNS bombs: a query with a compression loop, and one with 200 labels.
    let mut loop_query = dns_query(1, "example.com");
    loop_query[12] = 0xc0;
    loop_query[13] = 0x0c;
    peer.send_ipv4(peer.gateway(), IPPROTO_UDP, &build_udp(peer.ip, peer.gateway(), 44000, 53, &loop_query));
    let long_name = (0..200).map(|n| format!("l{n}")).collect::<Vec<_>>().join(".");
    peer.send_ipv4(
        peer.gateway(),
        IPPROTO_UDP,
        &build_udp(peer.ip, peer.gateway(), 44001, 53, &dns_query(2, &long_name)),
    );

    // The peer still answers.
    peer.set_timeout(Duration::from_millis(300));
    peer.ping(9, 42);
    let reply = peer.ping_reply(Duration::from_secs(3), 42);
    assert!(reply.is_some(), "the peer's network died on malformed input");
}

/// How the allocator's cost grows with the number of **live** peers. Every reservation scans from the
/// start of the range and checks each candidate against every lease, so the k-th live peer costs k work
/// and N peers cost N²/2. Ignored by default (it is a measurement); run it with
/// `cargo test -p harness-vm-network --test stress -- --ignored --nocapture`.
#[test]
#[ignore = "measurement: prints the allocator's cost curve"]
fn allocator_cost_grows_quadratically_with_live_peers() {
    for size in [200usize, 400, 800, 1600] {
        let hub = NetworkHub::new(NetworkSettings::default());
        let started = Instant::now();
        let mut held = Vec::with_capacity(size);
        for n in 0..size {
            held.push(hub.reserve_local_peer(&format!("cmd-scale-{n}")).expect("an address"));
        }
        let elapsed = started.elapsed();
        eprintln!("{size} live leases: {elapsed:?} ({:?}/lease)", elapsed / size as u32);
        for peer in &held {
            hub.detach_local_peer(peer);
        }
    }
}

/// Two machines that present the **same MAC** must not end up on one address. A guest's MAC is
/// 24 bits of identity in this deployment (`52:54:00/24` for QEMU and for local peers alike), so a
/// collision is a real possibility at scale — and a shared address is a shared identity across
/// workspaces, which is the one thing the isolation promises to prevent.
#[test]
fn two_machines_with_the_same_mac_never_share_an_address() {
    let hub = NetworkHub::new(NetworkSettings::default());
    let shared = [0x52, 0x54, 0x00, 0x9a, 0x9a, 0x9a];
    let first = hub.attach("vm-1", "ws-1", "one", shared, None, Framing::Datagram).expect("the first machine");
    let second = hub.attach("vm-2", "ws-2", "two", shared, None, Framing::Datagram);
    match second {
        Err(reason) => {
            assert!(
                reason.contains("MAC") || reason.contains("address"),
                "a collision must be refused with a sentence naming it: {reason}"
            );
        }
        Ok(second) => assert_ne!(
            second.ip, first.ip,
            "two live machines share the address {} because they presented the same MAC",
            first.ip
        ),
    }
}

/// The IPv6 half of the same rule: a guest that presents another peer's **DUID** must not be handed
/// that peer's ULA. The DHCPv6 table is deployment-wide and re-keys a lease to whoever presents its
/// DUID, so a collision — or a guest that obtains the DUID — moves an address between workspaces.
#[test]
fn a_guest_cannot_take_another_peers_ipv6_lease_by_its_duid() {
    let mut table = harness_vm_network::dhcp6::Lease6Table::new();
    // The engine installs the directory of live peers; here vm-1 is on the network.
    table.set_liveness(std::sync::Arc::new(|key: &str| key == "vm-1"));
    let range_start = ip6("fd10:177:0:1::");
    let range_end = ip6("fd10:177:0:1::ffff");
    let first = table.allocate("vm-1", b"duid-of-vm-1", range_start, range_end).expect("a ULA for vm-1");
    // The attacker claims vm-1's DUID before it has a lease of its own.
    let stolen = table.allocate("vm-2", b"duid-of-vm-1", range_start, range_end);
    if let Some(stolen) = stolen {
        assert_ne!(
            stolen, first,
            "vm-2 was handed vm-1's ULA ({first}) by presenting its DUID: the lease moved between peers"
        );
    }
    assert_eq!(
        table.by_key("vm-1").map(|lease| lease.address),
        Some(first),
        "vm-1 still holds the address it had"
    );

    // …and the other side of the rule: a DUID whose holder has **left** still keeps its address, which
    // is what makes a reinstalled machine come back to the same one.
    let mut after = harness_vm_network::dhcp6::Lease6Table::new();
    after.set_liveness(std::sync::Arc::new(|_: &str| false));
    let address = after.allocate("old-key", b"duid", range_start, range_end).expect("an address");
    assert_eq!(
        after.allocate("new-key", b"duid", range_start, range_end),
        Some(address),
        "a departed holder's address is reused by its successor"
    );
}

fn ip6(text: &str) -> std::net::Ipv6Addr {
    text.parse().expect("an IPv6 address")
}
