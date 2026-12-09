//! `harness-display`: the session's screen, owned by the harness.
//!
//! Two things live here, and they are deliberately independent:
//!
//! * a **framebuffer** ([`Frame`]) that the display produces and that every reader sees through a
//!   published snapshot ([`Source`]), and
//! * an **RFB (VNC) server** ([`serve`]) that encodes that framebuffer for noVNC over a byte
//!   stream — the harness's WebSocket, in production.
//!
//! Nothing here knows about X, about the sandbox, or about the browser. That is what lets the
//! same server serve a synthetic test pattern (this stage), an `Xvfb` framebuffer (the fallback
//! backend) and our own X server (the target) without changing a line of protocol code.
//!
//! The wire contract is the one our front end actually drives; the details were read out of the
//! vendored noVNC, not from memory:
//!
//! * RFB 3.8, security type `None`, `SecurityResult` after it, `ClientInit`, `ServerInit`.
//! * noVNC negotiates 32 bpp / depth 24 / little-endian with red-shift 0, green-shift 8 and
//!   blue-shift 16 (`core/rfb.js`), i.e. the wire bytes are `R G B X` — the opposite byte order
//!   from Xvfb's own framebuffer, which is why [`PixelFormat::convert`] exists.
//! * ZRLE is the encoding noVNC prefers among the ones we implement; its decoder inflates one
//!   continuous zlib stream per connection and never resets it (`core/decoders/zrle.js`,
//!   `core/inflator.js`), so our encoder keeps one `Compress` per connection and flushes with
//!   `Z_SYNC_FLUSH` per rectangle.

pub mod frame;
pub mod pixel;
pub mod rfb;
pub mod synthetic;
pub mod xserver;
pub mod zrle;

pub use frame::{Frame, Rect, Source, SourceHandle};
pub use pixel::PixelFormat;
pub use rfb::{serve, InputEvent, RfbOptions};
pub use xserver::{InputHandle, XServer};

/// The protocol version string the server opens with (RFB 3.8).
pub const VERSION_STRING: &[u8; 12] = b"RFB 003.008\n";

/// Where a frame's pixels come from. Reported in status so an operator can tell which backend
/// produced the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOrigin {
    /// A test pattern: no X server, no display process (stage S0).
    Synthetic,
    /// An X server we own (§4 of the spec).
    Harness,
    /// `Xvfb`'s `-fbdir` mapping, read directly (the fallback, spec §13 P2).
    XvfbFbdir,
}

impl FrameOrigin {
    /// The name the status API and the logs use.
    pub fn as_str(self) -> &'static str {
        match self {
            FrameOrigin::Synthetic => "synthetic",
            FrameOrigin::Harness => "harness",
            FrameOrigin::XvfbFbdir => "xvfb-fbdir",
        }
    }
}
