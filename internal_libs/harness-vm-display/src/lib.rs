//! A **graphical VM's screen**: QEMU's own VNC server, and the two ways the harness uses it.
//!
//! `specs/qemu-vms-specs.md` §6.2. A machine whose definition asks for `display: vnc` is started with
//! QEMU's built-in RFB server on a **unix socket inside the machine's private `/tmp`**
//! (`-vnc unix:/tmp/vnc.sock,share=force-shared`), so there is no TCP port, no VNC password and
//! nothing on the host that can reach it. This crate is everything on our side of that socket:
//!
//! | module | what it is |
//! |---|---|
//! | [`rfb`] | the **client**: the RFB handshake, a 32-bit true-colour pixel format, Raw framebuffer updates, and the input events (pointer, keysym, clipboard) a viewer sends |
//! | [`frame`] | one captured screen as RGB, with the clip/scale a capture needs and the PNG encoder |
//! | [`keys`] | the key vocabulary the tools speak: named keys, `ctrl+shift+t` combinations and typed text, as X11 keysyms |
//! | [`relay`] | the **relay**: QEMU's socket on one side, a browser WebSocket on the other, with the view-only gate enforced here rather than in the viewer |
//! | [`testing`] | a scripted VNC server, so the client, the relay and the tools can be tested without QEMU |
//!
//! It is deliberately **independent of [`harness_display`](https://docs.rs/harness-display)**, the
//! desktop's X server and RFB server: a VM's screen belongs to QEMU, not to the harness's virtual
//! desktop, and nothing here reads a framebuffer we drew. The two share a vocabulary (X11 keysyms,
//! RFB as the wire), not a code path — which is why the VM display keeps working when the desktop
//! switch is off, and vice versa.

pub mod frame;
pub mod keys;
pub mod relay;
pub mod rfb;
pub mod testing;

pub use frame::Frame;
pub use rfb::RfbClient;
