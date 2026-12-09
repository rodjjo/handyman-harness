//! The live proof of `specs/qemu-vms-specs.md` §4.11: a **command** joins the machines' network.
//!
//! Everything here is real — a user and network namespace, a tap the wrapper creates inside it, the
//! descriptor handed back over `SCM_RIGHTS`, and the engine's relay at the other end — because the
//! parts that can only fail together are exactly the parts a unit test would stub. The two things a
//! command needs are asserted: it reaches the relay (an echo of the gateway, which only the relay can
//! answer) and it reaches a **machine** of its workspace (the relay routes the packet into that
//! machine's conduit, which this test plays).
//!
//! A host without unprivileged namespaces or `/dev/net/tun` cannot run any of it: the test says so and
//! returns, the way the sandbox's own tests do, rather than failing for the machine it runs on.

use std::net::Ipv4Addr;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use harness_sandbox::exec::{wrap_command_with, SandboxProfile, VmTap};
use harness_sandbox::PathPolicy;
use harness_vm_network::conduit::{Conduit, Framing};
use harness_vm_network::engine::{NetworkHub, NetworkSettings};

/// A directory the sandboxed command may call its workspace (and where it may write).
fn workspace() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vm-network-workspace");
    std::fs::create_dir_all(&dir).expect("a workspace directory");
    dir
}

/// Whether this host can run the test: the wrapper's namespaces, and `/dev/net/tun`.
fn namespaces_available() -> bool {
    if !std::path::Path::new("/dev/net/tun").exists() {
        eprintln!("skipping: no /dev/net/tun on this host");
        return false;
    }
    // The probe goes through the same argv builder the test uses — including the read roots the
    // caller supplies, without which the wrapper is (rightly) a refusal rather than a sandbox.
    let profile = SandboxProfile::isolated();
    let policy = PathPolicy::new();
    let (wrapper, argv) = match wrap_command_with(&profile, &policy, &workspace(), "true", &[]) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("skipping: the wrapper cannot be prepared here: {err}");
            return false;
        }
    };
    let status = Command::new(wrapper)
        .args(argv)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => true,
        _ => {
            eprintln!("skipping: this host refuses unprivileged user/network namespaces");
            false
        }
    }
}

fn mac_string(mac: [u8; 6]) -> String {
    mac.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(":")
}

/// Run `program args…` in a namespace whose tap is attached to `hub` as a peer of `workspace`.
///
/// Returns the command's output and the peer it was given, so the caller can assert on both.
fn run_in_the_machines_network(
    hub: &NetworkHub,
    workspace_id: &str,
    program: &str,
    args: &[&str],
) -> (std::process::Output, harness_vm_network::engine::LocalPeer) {
    let peer = hub.reserve_local_peer("shell").expect("an address for the command");
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("the report socket");
    harness_bash_tools::vmnet::clear_cloexec(theirs.as_raw_fd()).expect("the wrapper inherits its end");
    // The resolver the harness writes for a command's namespace: the relay's own address, which
    // answers `vm-<name>` and forwards everything else. Written here exactly as the runtime writes it.
    let resolv_dir = workspace().join(".harness");
    std::fs::create_dir_all(&resolv_dir).expect("the workspace's harness directory");
    let resolv = resolv_dir.join("vm-resolv.conf");
    std::fs::write(&resolv, format!("nameserver {}\n", peer.gateway)).expect("the resolver file");
    let tap = VmTap {
        cidr: format!("{}/{}", peer.ip, peer.prefix),
        gateway: peer.gateway.to_string(),
        mac: mac_string(peer.mac),
        report_fd: theirs.as_raw_fd(),
        resolv: Some(resolv),
    };
    let profile = SandboxProfile::isolated().with_vm_tap(tap);
    let policy = PathPolicy::new();
    let (wrapper, argv) = wrap_command_with(&profile, &policy, &workspace(), program, args).expect("the wrapper's argv");
    let child = Command::new(wrapper)
        .args(argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the sandboxed command");
    // The wrapper has the descriptor now: this process's copy of that end goes, so a wrapper that
    // refuses reads as end-of-file rather than a wait on a socket this test is itself holding open.
    drop(theirs);
    // The wrapper makes the tap before it forks the command, so the descriptor is on its way already.
    let (fd, _report) = harness_bash_tools::vmnet::recv_fd(&ours).expect("the command's tap");
    // The descriptor arrives owned, so the file holds it for the peer's whole life.
    let tap = std::fs::File::from(fd);
    hub.attach_local_peer(&peer, workspace_id, "shell", Conduit::tap(tap)).expect("the command joins");
    let output = child.wait_with_output().expect("the command's output");
    (output, peer)
}

/// Whether this host itself can reach the internet, so the test below is about the command rather
/// than about the network this machine happens to be on.
fn host_has_internet() -> bool {
    std::net::TcpStream::connect_timeout(
        &"1.1.1.1:443".parse().expect("an address"),
        Duration::from_secs(4),
    )
    .is_ok()
}

#[test]
fn a_command_reaches_the_internet_through_the_relay() {
    // The operator asked for this in so many words: the shell on the machines' network must still
    // reach the internet. It does, the same way a guest does — the relay opens a real host socket on
    // the command's behalf and NATs the flow — and the host's own network stays out of reach (`§4.2`).
    if !namespaces_available() {
        return;
    }
    if !host_has_internet() {
        eprintln!("skipping: this host has no internet to lend the command");
        return;
    }
    let hub = NetworkHub::new(NetworkSettings::default());

    // 1. TCP, the path almost everything uses: bash's own `/dev/tcp` opens a connection to a public
    //    address, which can only have happened through the relay's NAT.
    let (output, peer) = run_in_the_machines_network(
        &hub,
        "ws-1",
        "bash",
        &["-c", "exec 3<>/dev/tcp/1.1.1.1/443 && echo connected"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("connected"),
        "the command reached the internet through the relay: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    hub.detach_local_peer(&peer);

    // 2. A name, which needs the resolver the harness binds over `/etc/resolv.conf`: without it the
    //    namespace would ask the host's nameservers, which are not reachable through the tap.
    let (output, peer) = run_in_the_machines_network(&hub, "ws-1", "getent", &["hosts", "example.com"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains('.'),
        "the command resolved a name through the relay: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    hub.detach_local_peer(&peer);
}

#[test]
fn a_command_downloads_a_real_package_through_the_relay() {
    // The property that makes the sandbox usable as a workspace: **packages still download**. It is a
    // stronger claim than a handshake — a multi-megabyte body means the relay's flow loop writing into
    // a *tap*, where a frame larger than the interface's MTU is refused outright, and the whole
    // download crosses the NAT in the guest's own segments.
    if !namespaces_available() {
        return;
    }
    if !host_has_internet() {
        eprintln!("skipping: this host has no internet to lend the command");
        return;
    }
    let hub = NetworkHub::new(NetworkSettings::default());
    // A real artifact from a real registry (the npm packument for a large package: several megabytes).
    let url = "https://registry.npmjs.org/typescript";
    let started = std::time::Instant::now();
    let (output, peer) = run_in_the_machines_network(
        &hub,
        "ws-1",
        "curl",
        &["-sS", "-o", "/dev/null", "-w", "%{http_code} %{size_download}", "--max-time", "120", url],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    hub.detach_local_peer(&peer);
    let mut parts = stdout.split_whitespace();
    let code = parts.next().unwrap_or_default().to_string();
    let size: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    assert_eq!(code, "200", "the download succeeded: {stdout}{stderr}");
    assert!(size > 1_000_000, "a real body came back, not a page: {size} bytes in {:?}", started.elapsed());
    eprintln!("downloaded {size} bytes through the tap in {:?}", started.elapsed());
}

#[test]
fn a_command_reaches_the_relay_and_the_machines_of_its_workspace() {
    if !namespaces_available() {
        return;
    }
    let hub = NetworkHub::new(NetworkSettings::default());
    let machine = hub
        .attach("vm-1", "ws-1", "debian", [0x52, 0x54, 0x00, 0x11, 0x22, 0x33], None, Framing::Datagram)
        .expect("a machine on the same workspace");
    let gateway = Ipv4Addr::new(10, 177, 0, 1);

    // 0. The namespace's own `ping_group_range`, widened by the wrapper to the command's gid. A fresh
    //    network namespace starts at `65534 65534` (nobody), and the command is a non-root uid inside a
    //    user namespace — where `/usr/bin/ping`'s `cap_net_raw` file capability is ignored and `execve`
    //    clears the capability set — so without this widening the command has **no ICMP path at all**
    //    (`ping: socket: Operation not permitted`). It is asserted here, and not only through the echo
    //    below, because a namespace that happened to inherit a permissive range would hide the bug
    //    behind a ping that passes.
    let (range, _) = run_in_the_machines_network(&hub, "ws-1", "cat", &["/proc/sys/net/ipv4/ping_group_range"]);
    // SAFETY: `getgid` reads this process's own gid and cannot fail. The command keeps the operator's
    // gid (the wrapper's identity mapping), so this is the range the command must find.
    let gid = unsafe { libc::getgid() };
    assert_eq!(
        String::from_utf8_lossy(&range.stdout).trim(),
        format!("{gid}\t{gid}"),
        "the command's own ICMP group range (was `65534 65534`, which no one may use): {}",
        String::from_utf8_lossy(&range.stderr)
    );

    // 1. The relay itself: an echo of the gateway, which nothing but the relay can answer. This proves
    //    the tap, its address and route, and the descriptor hand-off in one command.
    let (output, peer) = run_in_the_machines_network(&hub, "ws-1", "ping", &["-c", "1", "-W", "3", &gateway.to_string()]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 received") || stdout.contains("1 packets received"),
        "the command reached the relay: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // 2. A machine of the same workspace: the relay routes the echo into that machine's conduit, which
    //    this test plays. (A real guest answers it; what is asserted here is that the harness carried
    //    it there, from the command's own address.)
    let _ = machine.keepalive.set_read_timeout(Some(Duration::from_millis(4000)));
    let (output, peer2) = run_in_the_machines_network(&hub, "ws-1", "ping", &["-c", "1", "-W", "3", &machine.ip.to_string()]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 received") || stdout.contains("1 packets received") || output.status.code() == Some(1),
        "the command ran: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut buffer = vec![0u8; 65536];
    let read = machine.keepalive.recv(&mut buffer).expect("the machine's conduit saw the command's echo");
    buffer.truncate(read);
    let ethernet = harness_vm_network::frame::parse_ethernet(&buffer).expect("a frame");
    let packet = harness_vm_network::frame::parse_ipv4(ethernet.payload).expect("an IPv4 packet");
    assert_eq!(packet.src, peer2.ip, "it came from the command, with the command's own address");
    assert_eq!(packet.dst, machine.ip, "addressed to the machine");
    assert_eq!(packet.protocol, harness_vm_network::frame::IPPROTO_ICMP, "the echo the command sent");

    hub.detach_local_peer(&peer);
    hub.detach_local_peer(&peer2);
}

// --- the elements that outlive one tool call ------------------------------------------------
//
// A one-shot command's internet is proven above. The **persistent shell** and a **background job**
// take the same path through the runtime, and this slice is what put them on it: they hold their
// address for as long as they live, so the proof has to be about *them*, not about the guard they
// share with a one-shot command.

/// The deployment's side of the workspace network, as a runtime sees it: a real hub and a real tap,
/// exactly what `harness-core`'s own `VmNetwork` adapter does (minus the session lookups).
struct HubNetwork {
    hub: std::sync::Arc<NetworkHub>,
}

impl HubNetwork {
    fn local(peer: &harness_bash_tools::vmnet::ReservedPeer) -> harness_vm_network::engine::LocalPeer {
        harness_vm_network::engine::LocalPeer {
            id: peer.id.clone(),
            ip: peer.ip,
            ip6: peer.ip6,
            mac: peer.mac,
            prefix: peer.prefix,
            gateway: peer.gateway,
        }
    }
}

impl harness_bash_tools::vmnet::VmNetwork for HubNetwork {
    fn reserve(&self, _session_id: &str) -> Result<harness_bash_tools::vmnet::ReservedPeer, String> {
        let peer = self.hub.reserve_local_peer("shell")?;
        Ok(harness_bash_tools::vmnet::ReservedPeer {
            id: peer.id,
            ip: peer.ip,
            ip6: peer.ip6,
            mac: peer.mac,
            prefix: peer.prefix,
            gateway: peer.gateway,
            workspace: "ws-1".to_string(),
            name: "shell".to_string(),
        })
    }

    fn attach(&self, peer: &harness_bash_tools::vmnet::ReservedPeer, tap: std::fs::File) -> Result<(), String> {
        self.hub
            .attach_local_peer(&Self::local(peer), &peer.workspace, &peer.name, Conduit::tap(tap))
            .map(|_| ())
    }

    fn detach(&self, peer: &harness_bash_tools::vmnet::ReservedPeer) {
        self.hub.detach_local_peer(&Self::local(peer));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persistent_shell_reaches_the_internet_through_the_relay() {
    if !namespaces_available() {
        return;
    }
    if !host_has_internet() {
        eprintln!("skipping: this host has no internet to lend the shell");
        return;
    }
    let network = std::sync::Arc::new(HubNetwork { hub: NetworkHub::new(NetworkSettings::default()) });
    let mut shell = harness_bash_tools::pty_session::PtySession::open_with_profile(
        &workspace(),
        "persistent-internet",
        &PathPolicy::new(),
        None,
        SandboxProfile::isolated(),
        Vec::new(),
        Some(network),
        false,
    )
    .await
    .expect("the persistent shell joins its workspace's network");

    let tcp = shell.exec_command("exec 3<>/dev/tcp/1.1.1.1/443 && echo connected").await.render();
    assert!(tcp.contains("connected"), "the persistent shell reached the internet: {tcp}");

    let named = shell.exec_command("getent hosts example.com").await.render();
    assert!(named.contains('.'), "and resolved a name through the relay: {named}");

    shell.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_job_reaches_the_internet_through_the_relay() {
    if !namespaces_available() {
        return;
    }
    if !host_has_internet() {
        eprintln!("skipping: this host has no internet to lend the job");
        return;
    }
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vm-network-background");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let registry = std::sync::Arc::new(harness_jobs::JobRegistry::new(harness_jobs::SpillDir::at(&dir), None));
    let resolver: harness_jobs::JobRegistryResolver = {
        let registry = std::sync::Arc::clone(&registry);
        std::sync::Arc::new(move |_: &str| Some(std::sync::Arc::clone(&registry)))
    };
    let runtime = harness_bash_tools::BashRuntime::new(true, Some(resolver))
        .with_policy(harness_sandbox::shared_policy(PathPolicy::new()))
        .with_vm_network(std::sync::Arc::new(HubNetwork { hub: NetworkHub::new(NetworkSettings::default()) }));
    let tool = harness_bash_tools::bash_tool(runtime);
    let caller = harness_tools::CallerContext::human_session("s1").with_workspace_root(Some(workspace()));
    let answer = tool
        .spawn(
            "call".to_string(),
            serde_json::json!({
                "command": "exec 3<>/dev/tcp/1.1.1.1/443 && echo connected; getent hosts example.com",
                "description": "reach the internet from a background job",
                "run_in_background": true,
            }),
            caller,
        )
        .await
        .expect("the job starts");
    assert!(answer.starts_with("started background job"), "the job was handed back: {answer}");

    let job = registry.get("bash-1").expect("the job is registered");
    let status = job.wait_terminal(Duration::from_secs(120)).await;
    assert_eq!(
        status,
        harness_jobs::JobStatus::Completed { exit_code: Some(0) },
        "the job's command ran"
    );
    let read = registry.read("bash-1", false, Duration::ZERO).await.expect("the job's output");
    assert!(
        read.chunk.text.contains("connected"),
        "the background job reached the internet: {:?}",
        read.chunk.text
    );
    assert!(read.chunk.text.contains('.'), "and resolved a name through the relay: {:?}", read.chunk.text);

    registry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_command_cannot_reach_another_workspaces_peer() {
    // The other half of the rule the operator stated: *elements of one workspace reach each other,
    // elements of another are isolated from them*. The relay decides this per workspace, and a
    // command is a peer like a machine — so the proof runs through the command's own tap.
    if !namespaces_available() {
        return;
    }
    let hub = NetworkHub::new(NetworkSettings::default());
    // A machine of **another** workspace, with a conduit this test holds: if anything reaches it, it
    // shows up here.
    let foreign = hub
        .attach("vm-2", "ws-2", "debian", [0x52, 0x54, 0x00, 0x44, 0x55, 0x66], None, Framing::Datagram)
        .expect("a machine on another workspace");
    foreign.keepalive.set_read_timeout(Some(Duration::from_millis(700))).expect("a read timeout");

    let (output, peer) = run_in_the_machines_network(
        &hub,
        "ws-1",
        "ping",
        &["-c", "1", "-W", "2", &foreign.ip.to_string()],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("1 received") && !stdout.contains("1 packets received"),
        "another workspace's machine must not answer: {stdout}{stderr}"
    );
    let mut buffer = vec![0u8; 65536];
    match foreign.keepalive.recv(&mut buffer) {
        Ok(read) => panic!("the other workspace's conduit received {} bytes from our command", read),
        Err(err) => {
            let timeout = matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            );
            assert!(timeout, "the read failed for another reason than the isolation: {err}");
        }
    }
    hub.detach_local_peer(&peer);
}
