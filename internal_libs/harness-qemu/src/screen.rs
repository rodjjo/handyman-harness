//! The screen of a graphical machine: one RFB connection per machine, kept while it works.
//!
//! A machine started with `display: vnc` has QEMU's own VNC server on a unix socket in its private
//! `/tmp` (`§6.2`). This module is the harness's side of that socket for the two callers that need
//! one: the **agent's tools** (`vm_screenshot`, `vm_pointer`, `vm_mouse`, `vm_keyboard`) and the
//! **operator's screenshot route**. A browser viewer does not come through here — it is proxied
//! straight to QEMU by the WebSocket relay, so a viewer never shares a connection with a tool call.
//!
//! Why a connection is **kept** rather than reopened per call: a drag. `mouse { action: "down" }`,
//! `pointer { action: "move" }`, `mouse { action: "up" }` are three tool calls, and a button held on
//! one connection would be released by the next one if each call reconnected. The client, the pointer
//! position and the button mask therefore live here, per machine, and are dropped when the machine
//! stops.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_vm_display::frame::{Frame, Region};
use harness_vm_display::keys::KeyStroke;
use harness_vm_display::rfb::RfbClient;
use tokio::net::UnixStream;
use tokio::sync::Mutex as AsyncMutex;

/// One machine's live connection, and where the pointer and buttons are.
struct Screen {
    client: Arc<AsyncMutex<RfbClient<UnixStream>>>,
    /// The last position a tool sent (RFB has no "where is the pointer now" for a client that has not
    /// asked for the PointerPos pseudo-encoding), and the buttons held right now.
    pointer: Mutex<PointerState>,
}

/// Where we last put the pointer, and which buttons are down.
#[derive(Debug, Clone, Copy, Default)]
struct PointerState {
    x: u16,
    y: u16,
    buttons: u8,
}

/// Every machine's screen connection.
#[derive(Default)]
pub struct ScreenHub {
    screens: Mutex<HashMap<String, Arc<Screen>>>,
}

impl ScreenHub {
    /// A hub with nothing connected.
    pub fn new() -> ScreenHub {
        ScreenHub::default()
    }

    /// Forget a machine's screen (it stopped, or its definition changed).
    pub fn forget(&self, vm: &str) {
        self.screens.lock().expect("the screen hub").remove(vm);
    }

    /// The machine's screen size, connecting if it is not connected yet.
    pub async fn size(&self, vm: &str, socket: &Path) -> Result<(u16, u16), String> {
        let screen = self.screen(vm, socket).await?;
        let client = screen.client.lock().await;
        Ok(client.size())
    }

    /// Where the pointer was last put, and which buttons are held.
    pub fn pointer_state(&self, vm: &str) -> Option<(u16, u16, u8)> {
        self.screens
            .lock()
            .expect("the screen hub")
            .get(vm)
            .map(|screen| {
                let state = screen.pointer.lock().expect("the pointer state");
                (state.x, state.y, state.buttons)
            })
    }

    /// One frame of the machine's screen, as RGB.
    pub async fn capture(&self, vm: &str, socket: &Path) -> Result<Frame, String> {
        let screen = self.screen(vm, socket).await?;
        let mut client = screen.client.lock().await;
        match client.capture().await {
            Ok(frame) => Ok(frame),
            Err(err) => {
                // A connection that has gone bad is dropped so the next call reconnects: a machine
                // that was restarted is a new VNC server on the same path.
                self.forget(vm);
                Err(format!("cannot read the machine's screen: {err}"))
            }
        }
    }

    /// Move the pointer and/or set the button mask.
    pub async fn pointer(&self, vm: &str, socket: &Path, x: u16, y: u16, buttons: u8) -> Result<(), String> {
        let screen = self.screen(vm, socket).await?;
        let mut client = screen.client.lock().await;
        client
            .pointer(x, y, buttons)
            .await
            .map_err(|err| format!("cannot move the machine's pointer: {err}"))?;
        let mut state = screen.pointer.lock().expect("the pointer state");
        state.x = x;
        state.y = y;
        state.buttons = buttons;
        Ok(())
    }

    /// Press or release one keysym.
    pub async fn key(&self, vm: &str, socket: &Path, keysym: u32, down: bool) -> Result<(), String> {
        let screen = self.screen(vm, socket).await?;
        let mut client = screen.client.lock().await;
        client
            .key(keysym, down)
            .await
            .map_err(|err| format!("cannot send a key to the machine: {err}"))
    }

    /// Send a whole sequence of key strokes (a combination, or typed text).
    pub async fn strokes(&self, vm: &str, socket: &Path, strokes: &[KeyStroke]) -> Result<(), String> {
        let screen = self.screen(vm, socket).await?;
        let mut client = screen.client.lock().await;
        client
            .strokes(strokes)
            .await
            .map_err(|err| format!("cannot type into the machine: {err}"))
    }

    /// Send the clipboard to the guest.
    pub async fn cut_text(&self, vm: &str, socket: &Path, text: &str) -> Result<(), String> {
        let screen = self.screen(vm, socket).await?;
        let mut client = screen.client.lock().await;
        client
            .cut_text(text)
            .await
            .map_err(|err| format!("cannot paste into the machine: {err}"))
    }

    /// The machine's connection, opening one if this is the first call since it started.
    async fn screen(&self, vm: &str, socket: &Path) -> Result<Arc<Screen>, String> {
        if let Some(screen) = self.screens.lock().expect("the screen hub").get(vm) {
            return Ok(Arc::clone(screen));
        }
        let stream = tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(socket))
            .await
            .map_err(|_| "the machine's screen did not answer".to_string())?
            .map_err(|err| {
                format!(
                    "the machine's screen is not running ({}): {err}",
                    socket.display()
                )
            })?;
        let client = RfbClient::connect(stream)
            .await
            .map_err(|err| format!("cannot speak to the machine's screen: {err}"))?;
        harness_log::debug(
            "harness-qemu",
            format!("connected to {vm}'s screen: {}x{} ({})", client.size().0, client.size().1, client.name()),
        );
        let screen = Arc::new(Screen { client: Arc::new(AsyncMutex::new(client)), pointer: Mutex::new(PointerState::default()) });
        self.screens.lock().expect("the screen hub").insert(vm.to_string(), Arc::clone(&screen));
        Ok(screen)
    }
}

/// The region a capture asked for, from a `region` object (`{x, y, width, height}`).
///
/// A malformed region is a sentence naming the field, never a silently different picture.
pub fn parse_region(value: &serde_json::Value) -> Result<Region, String> {
    let field = |name: &str| -> Result<u16, String> {
        value
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .and_then(|number| u16::try_from(number).ok())
            .ok_or_else(|| format!("region.{name} is required and must be a number that fits in 16 bits"))
    };
    Ok(Region { x: field("x")?, y: field("y")?, width: field("width")?, height: field("height")? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_is_read_from_its_fields_or_named_when_it_is_wrong() {
        let region = parse_region(&serde_json::json!({ "x": 1, "y": 2, "width": 3, "height": 4 })).expect("a region");
        assert_eq!(region, Region { x: 1, y: 2, width: 3, height: 4 });
        let error = parse_region(&serde_json::json!({ "x": 1, "y": 2, "width": 3 })).unwrap_err();
        assert!(error.contains("region.height"), "{error}");
        let negative = parse_region(&serde_json::json!({ "x": -1, "y": 0, "width": 1, "height": 1 })).unwrap_err();
        assert!(negative.contains("region.x"), "{negative}");
    }

    #[tokio::test]
    async fn a_screen_that_is_not_there_is_a_sentence_not_a_hang() {
        let hub = ScreenHub::new();
        let missing = std::path::Path::new("/nonexistent/vnc.sock");
        let error = hub.size("vm-1", missing).await.unwrap_err();
        assert!(error.contains("screen is not running"), "{error}");
        assert!(error.contains("vnc.sock"), "the sentence names the socket: {error}");
        // And nothing was cached, so a machine that starts can still be reached.
        assert!(hub.pointer_state("vm-1").is_none());
    }
}
