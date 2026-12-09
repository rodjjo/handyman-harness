//! Taps and descriptor passing: how a peer that is **not** a QEMU process joins the machines' network.
//!
//! A machine hands the relay a socket conduit, because QEMU can be told to write its frames to one. A
//! **command** and a **container** cannot: they are namespaces this harness created, and the tap device
//! inside the namespace is the only interface the relay can speak to. So the namespace's owner creates
//! the tap (unprivileged — the namespace is its own, `/dev/net/tun` is world-writable on a normal host,
//! and the capabilities that configure an interface are namespaced), configures it with the address the
//! hub leased, and **sends the descriptor back** to the harness, which attaches it to the relay as a
//! peer (`Conduit::tap`).
//!
//! This lives here rather than in either caller because both need exactly it: `harness-sandbox-exec`
//! for a command, `harness-container-exec` for a container. The wrapper still carries its own copy of
//! `configure_tap`; it is the same code, and the day it is deleted in favour of these functions nothing
//! observable changes (its twenty-four sandbox tests are the guard).
//!
//! Everything is IPv4 and in the namespace that owns the tap, which is what the machines' network is.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};

/// Create a tap device named `name` in the namespace this process is in.
///
/// `TUNSETIFF` with `IFF_TAP | IFF_NO_PI`: Ethernet frames, which is what the relay speaks, and no
/// four-byte packet header in front of each one.
#[cfg(target_os = "linux")]
pub fn create(name: &str) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .map_err(|err| format!("cannot open /dev/net/tun ({err}); this host cannot join the machines' network"))?;
    // `struct ifreq { char ifr_name[16]; short ifr_flags; … }`.
    let mut request = [0u8; 40];
    for (index, byte) in name.bytes().take(15).enumerate() {
        request[index] = byte;
    }
    let flags = (libc::IFF_TAP | libc::IFF_NO_PI) as u16;
    request[16..18].copy_from_slice(&flags.to_ne_bytes());
    // SAFETY: `TUNSETIFF` with a 40-byte `ifreq` this function owns, on a descriptor it owns.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, request.as_mut_ptr()) } < 0 {
        return Err(format!("cannot create the tap '{name}': {}", io::Error::last_os_error()));
    }
    Ok(file)
}

/// Give a tap its MAC, its address, its netmask, its default route and bring it up.
///
/// Four ioctls and an `rtentry`, because that is what configuring an interface without `ip(8)` means —
/// and `ip` is what the harness does *not* want to depend on, since the capabilities that can touch
/// this interface do not survive an exec into an unrelated binary.
#[cfg(target_os = "linux")]
pub fn configure(name: &str, cidr: &str, gateway: &str, mac: &str) -> Result<(), String> {
    // The `ifreq` layout the kernel expects: a 16-byte name, then a union this code only ever uses as
    // an address, a hardware address or a short.
    #[repr(C)]
    struct IfReq {
        name: [libc::c_char; 16],
        data: [u8; 24],
    }
    // The kernel's `struct rtentry`, which no libc binding for glibc exposes: the leading `rt_pad1`
    // is not decoration — without it every field after it is misread, and the ioctl answers
    // `EAFNOSUPPORT` for a family the kernel never found.
    #[repr(C)]
    struct RtEntry {
        pad1: libc::c_ulong,
        destination: libc::sockaddr,
        gateway: libc::sockaddr,
        genmask: libc::sockaddr,
        flags: libc::c_ushort,
        pad2: libc::c_short,
        pad3: libc::c_ulong,
        tos: libc::c_uchar,
        class: libc::c_uchar,
        pad4: [libc::c_short; 3],
        metric: libc::c_short,
        device: *mut libc::c_char,
        mtu: libc::c_ulong,
        window: libc::c_ulong,
        irtt: libc::c_ushort,
    }

    const SIOCSIFHWADDR: libc::c_ulong = 0x8924;
    const SIOCSIFADDR: libc::c_ulong = 0x8916;
    const SIOCSIFNETMASK: libc::c_ulong = 0x891c;
    const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
    const SIOCGIFFLAGS: libc::c_ulong = 0x8913;
    const SIOCADDRT: libc::c_ulong = 0x890B;
    const IFF_UP: libc::c_short = 0x1;
    const IFF_RUNNING: libc::c_short = 0x40;
    const IFF_NOARP: libc::c_short = 0x80;
    const RTF_UP: libc::c_ushort = 0x0001;
    const RTF_GATEWAY: libc::c_ushort = 0x0002;

    // Everything that can be refused is refused *before* a socket is opened: a bad address must not
    // half-configure an interface.
    let (address, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| format!("'{cidr}' is not an address with a prefix"))?;
    let address: std::net::Ipv4Addr = address.parse().map_err(|_| format!("'{address}' is not an IPv4 address"))?;
    let prefix: u8 = prefix.parse().map_err(|_| format!("'{prefix}' is not a prefix length"))?;
    let gateway: std::net::Ipv4Addr = gateway.parse().map_err(|_| format!("'{gateway}' is not an IPv4 address"))?;
    let hardware: Vec<u8> = mac
        .split(':')
        .map(|byte| u8::from_str_radix(byte, 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| format!("'{mac}' is not a MAC address"))?;
    if hardware.len() != 6 {
        return Err(format!("'{mac}' is not a MAC address"));
    }

    let sockaddr_of = |address: std::net::Ipv4Addr| -> libc::sockaddr_in {
        let mut socket_address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        socket_address.sin_family = libc::AF_INET as libc::sa_family_t;
        socket_address.sin_addr.s_addr = u32::from(address).to_be();
        socket_address
    };
    let bytes_of = |address: &libc::sockaddr_in| -> Vec<u8> {
        // SAFETY: reading the bytes of a value this function owns.
        unsafe { std::slice::from_raw_parts(address as *const _ as *const u8, std::mem::size_of::<libc::sockaddr_in>()) }.to_vec()
    };
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    let mut netmask: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    netmask.sin_family = libc::AF_INET as libc::sa_family_t;
    netmask.sin_addr.s_addr = mask.to_be();
    let address = sockaddr_of(address);
    let gateway_address = sockaddr_of(gateway);

    let mut request = IfReq { name: [0; 16], data: [0; 24] };
    for (index, byte) in name.bytes().take(15).enumerate() {
        request.name[index] = byte as libc::c_char;
    }
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(format!("cannot open a socket to configure the tap: {}", io::Error::last_os_error()));
    }
    let result = (|| -> Result<(), String> {
        let ioctl = |request: &mut IfReq, command: libc::c_ulong, what: &str| -> Result<(), String> {
            // SAFETY: `request` is an `ifreq` this function owns, and `fd` is an `AF_INET` socket.
            if unsafe { libc::ioctl(fd, command as _, request) } < 0 {
                return Err(format!("cannot {what}: {}", io::Error::last_os_error()));
            }
            Ok(())
        };
        // The hardware address, before the interface is up: the relay frames this peer's answers to
        // exactly this MAC. `SIOCSIFHWADDR` carries it as a `sockaddr` — writing it at offset zero is a
        // family of 0x5254 and an `EINVAL`.
        const ARPHRD_ETHER: u16 = 1;
        request.data[..2].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
        request.data[2..8].copy_from_slice(&hardware);
        ioctl(&mut request, SIOCSIFHWADDR, "give the tap its MAC")?;
        // The address and its mask: one ioctl each, because the old API carries one field per call.
        request.data[..].fill(0);
        request.data[..std::mem::size_of::<libc::sockaddr_in>()].copy_from_slice(&bytes_of(&address));
        ioctl(&mut request, SIOCSIFADDR, "give the tap its address")?;
        request.data[..].fill(0);
        request.data[..std::mem::size_of::<libc::sockaddr_in>()].copy_from_slice(&bytes_of(&netmask));
        ioctl(&mut request, SIOCSIFNETMASK, "give the tap its netmask")?;
        // Up and running, keeping whatever flags the interface already had.
        request.data[..].fill(0);
        let mut current: libc::c_short = 0;
        // SAFETY: `SIOCGIFFLAGS` writes the short at the start of the union.
        unsafe {
            if libc::ioctl(fd, SIOCGIFFLAGS as _, &mut request) == 0 {
                current = libc::c_short::from_ne_bytes([request.data[0], request.data[1]]);
            }
        }
        let flags: libc::c_short = current | IFF_UP | IFF_RUNNING | IFF_NOARP;
        request.data[..2].copy_from_slice(&flags.to_ne_bytes());
        ioctl(&mut request, SIOCSIFFLAGS, "bring the tap up")?;
        // The default route through the relay: without it the peer has an address and nowhere to send a
        // packet that is not on its own subnet.
        let zero: libc::sockaddr = unsafe { std::mem::zeroed() };
        let mut route = RtEntry {
            pad1: 0,
            destination: zero,
            gateway: zero,
            genmask: zero,
            flags: RTF_UP | RTF_GATEWAY,
            pad2: 0,
            pad3: 0,
            tos: 0,
            class: 0,
            pad4: [0; 3],
            metric: 0,
            device: std::ptr::null_mut(),
            mtu: 0,
            window: 0,
            irtt: 0,
        };
        route.destination = unsafe { std::mem::transmute(sockaddr_of(std::net::Ipv4Addr::UNSPECIFIED)) };
        route.genmask = route.destination;
        route.gateway = unsafe { std::mem::transmute(gateway_address) };
        // The device name has to outlive the ioctl, so it is a local the route borrows.
        let mut device = [0 as libc::c_char; 16];
        for (index, byte) in name.bytes().take(15).enumerate() {
            device[index] = byte as libc::c_char;
        }
        route.device = device.as_mut_ptr();
        // SAFETY: a `rtentry` this function owns, with a device name alive for the call.
        if unsafe { libc::ioctl(fd, SIOCADDRT as _, &route) } < 0 {
            return Err(format!("cannot route the tap: {}", io::Error::last_os_error()));
        }
        Ok(())
    })();
    // SAFETY: the socket this function opened, closed once.
    unsafe { libc::close(fd) };
    result
}

/// Bring an interface **up**, keeping whatever flags it already has.
///
/// A fresh network namespace starts with `lo` down **and without its address**: the kernel assigns
/// `127.0.0.1/8` to the loopback interface when it is brought up, so until then a process inside cannot
/// even *bind* it — `python3 -m http.server --bind 127.0.0.1` in a container failed with
/// `OSError: [Errno 99] Cannot assign requested address` (measured), and with it every image that binds
/// loopback at start-up. Containers and sandboxed commands both build their own namespace, so both call
/// this before they run anything.
pub fn bring_up(name: &str) -> Result<(), String> {
    #[repr(C)]
    struct IfReq {
        name: [libc::c_char; 16],
        data: [u8; 24],
    }
    const SIOCGIFFLAGS: libc::c_ulong = 0x8913;
    const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
    const IFF_UP: libc::c_short = 0x1;
    const IFF_RUNNING: libc::c_short = 0x40;

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(format!("cannot open a socket to configure {name}: {}", io::Error::last_os_error()));
    }
    let mut request = IfReq { name: [0; 16], data: [0; 24] };
    for (index, byte) in name.bytes().take(15).enumerate() {
        request.name[index] = byte as libc::c_char;
    }
    // SAFETY: an `ifreq` this function owns, with a name that fits the kernel's 16 bytes.
    let outcome = unsafe {
        if libc::ioctl(fd, SIOCGIFFLAGS as _, &mut request) < 0 {
            Err(format!("cannot read the flags of {name}: {}", io::Error::last_os_error()))
        } else {
            let current = libc::c_short::from_ne_bytes([request.data[0], request.data[1]]);
            let flags: libc::c_short = current | IFF_UP | IFF_RUNNING;
            request.data[..2].copy_from_slice(&flags.to_ne_bytes());
            if libc::ioctl(fd, SIOCSIFFLAGS as _, &request) < 0 {
                Err(format!("cannot bring {name} up: {}", io::Error::last_os_error()))
            } else {
                Ok(())
            }
        }
    };
    unsafe { libc::close(fd) };
    outcome
}

/// Hand `fd` to the process at the other end of `socket` (`SCM_RIGHTS`), with one byte of payload.
///
/// The mirror of the wrapper's `--pass-fd`: that gives a descriptor *to* a command, this gives the
/// namespace's tap *back* to the harness.
pub fn send_fd(socket: RawFd, fd: RawFd) -> Result<(), String> {
    let byte = [1u8];
    let mut iov = libc::iovec { iov_base: byte.as_ptr() as *mut libc::c_void, iov_len: byte.len() };
    let mut control = [0u8; 64];
    // SAFETY: a zeroed `msghdr` is a valid starting point; every field it needs is set below.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    // SAFETY: the control buffer is large enough for one descriptor (`CMSG_SPACE(4)` is 24 bytes here),
    // and `CMSG_FIRSTHDR`/`CMSG_DATA` are read only after `msg_controllen` is set.
    unsafe {
        message.msg_controllen = libc::CMSG_SPACE(4) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() {
            return Err("no control buffer for the descriptor".to_string());
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(4) as _;
        std::ptr::copy_nonoverlapping(&fd as *const RawFd as *const u8, libc::CMSG_DATA(header), 4);
        if libc::sendmsg(socket, &message, 0) < 0 {
            return Err(format!("cannot send the descriptor: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Receive a descriptor (and its one byte) from the other end of `socket`.
///
/// The descriptor is returned **owned**: it is closed when the caller drops the `OwnedFd`.
pub fn recv_fd(socket: &std::os::unix::net::UnixStream) -> io::Result<(OwnedFd, u8)> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr() as *mut libc::c_void, iov_len: 1 };
    let mut control = [0u8; 64];
    // SAFETY: as above: a zeroed `msghdr` with the iovec and control buffer this frame owns.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    message.msg_controllen = control.len() as _;
    // SAFETY: `recvmsg` fills `message` and the buffers it points at, all of which are alive here.
    let read = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    if read == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the other end closed before sending its tap"));
    }
    // SAFETY: `recvmsg` set `msg_controllen`, and the first header is inside the control buffer.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() || (*header).cmsg_type != libc::SCM_RIGHTS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the other end sent no descriptor"));
        }
        let mut fd: RawFd = -1;
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(header), &mut fd as *mut RawFd as *mut u8, 4);
        if fd < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the other end sent an invalid descriptor"));
        }
        Ok((OwnedFd::from_raw_fd(fd), byte[0]))
    }
}

/// Make a descriptor survive an `exec` (clear `FD_CLOEXEC`).
///
/// A parent that wants to *receive* a descriptor has to give the child a socket it can write to, and
/// `Command::spawn` marks everything close-on-exec unless told otherwise.
pub fn inherit(fd: RawFd) -> Result<(), String> {
    // SAFETY: `fcntl` with `F_GETFD`/`F_SETFD` on a descriptor this process owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!("descriptor {fd} cannot be read ({})", io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(format!("descriptor {fd} cannot be inherited ({})", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_or_a_mac_that_is_not_one_is_refused_before_anything_is_configured() {
        // These all fail while parsing, so nothing is opened and no interface is touched — which is the
        // property worth having: a bad lease must not half-configure a tap.
        assert!(configure("tap0", "10.177.0.5", "10.177.0.1", "02:00:00:00:00:01").expect_err("no prefix").contains("prefix"));
        assert!(configure("tap0", "not-an-address/16", "10.177.0.1", "02:00:00:00:00:01").expect_err("no address").contains("IPv4"));
        assert!(configure("tap0", "10.177.0.5/wide", "10.177.0.1", "02:00:00:00:00:01").expect_err("no prefix length").contains("prefix length"));
        assert!(configure("tap0", "10.177.0.5/16", "nowhere", "02:00:00:00:00:01").expect_err("no gateway").contains("IPv4"));
        assert!(configure("tap0", "10.177.0.5/16", "10.177.0.1", "not-a-mac").expect_err("no MAC").contains("MAC"));
        assert!(configure("tap0", "10.177.0.5/16", "10.177.0.1", "02:00:00:00:01").expect_err("a short MAC").contains("MAC"));
    }

    #[test]
    fn a_descriptor_crosses_a_socket_pair_and_arrives_owned() {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::net::UnixStream;
        let (parent, child) = UnixStream::pair().expect("a socket pair");
        let file = std::fs::File::open("/dev/null").expect("/dev/null");
        let sent = file.as_raw_fd();
        let sender = std::thread::spawn(move || send_fd(child.as_raw_fd(), sent).expect("the send"));
        let (received, byte) = recv_fd(&parent).expect("the receive");
        sender.join().expect("the sender");
        assert_eq!(byte, 1, "one byte of payload, as the protocol says");
        // The descriptor is the same file, and it is ours to close.
        let received = std::fs::File::from(received);
        let original = std::fs::metadata("/dev/null").expect("the metadata");
        let arrived = received.metadata().expect("the metadata");
        assert_eq!(arrived.dev(), original.dev());
        assert_eq!(arrived.ino(), original.ino());
    }

    #[test]
    fn a_descriptor_can_be_made_inheritable() {
        let file = std::fs::File::open("/dev/null").expect("/dev/null");
        // Inheritable after the call, and the flags are otherwise left alone.
        inherit(file.as_raw_fd()).expect("the descriptor can be inherited");
        // SAFETY: `fcntl` with `F_GETFD` on a descriptor this process owns.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
    }
}
