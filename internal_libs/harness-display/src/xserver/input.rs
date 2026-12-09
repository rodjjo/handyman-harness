//! Viewer input: the RFB events a browser sends, translated into the core's host-input messages.
//!
//! The core takes input as [`Message::HostInput`] — the same producer shape a KMS/libinput device
//! uses — and fans it out to clients through the backend (`Backend::on_host_input`). This module is
//! the *device*: it owns the pointer position, the button mask and the modifier state, turns an RFB
//! event into the one or two core events it means, and pushes them into the session's core.
//!
//! Why the translation lives here and not in the backend: the RFB wire speaks **X keysyms** and
//! absolute framebuffer coordinates, which are already X's terms; the core's `HostInputEvent` is
//! deliberately closer to Linux input (button *codes*, raw keycodes). Doing the mapping once, at the
//! producer, keeps the backend's `on_host_input` a thin fan-out call and makes the mapping testable
//! without a server.
//!
//! What is deliberately missing in v1: the keysym table is the **US layout** (letters, digits,
//! punctuation, the named keys and the modifiers). A viewer with another layout configured still
//! sends the keysyms that layout produces, so the table covers what noVNC actually sends — but a
//! keysym outside it is dropped and logged rather than guessed.

use std::sync::{Arc, Mutex};

use yserver_core::core_loop::message::HostInputEvent;
use yserver_core::core_loop::sender::CoreSender;
use yserver_core::core_loop::Message;
use yserver_core::host_x11::HostKeyEvent;

/// X11 modifier masks, as they appear in an event's `state` field.
const SHIFT_MASK: u16 = 0x0001;
const LOCK_MASK: u16 = 0x0002;
const CONTROL_MASK: u16 = 0x0004;
const MOD1_MASK: u16 = 0x0008; // Alt
const MOD2_MASK: u16 = 0x0010; // Num Lock
const MOD4_MASK: u16 = 0x0040; // Super

/// The lock modifiers: pressing them **toggles** the bit instead of holding it.
///
/// X models Caps Lock and Num Lock as locks (XKB's `LockMods` action), not as held modifiers: press
/// once and the bit stays set until the next press. Treating them as held is why the keypad stayed
/// on navigation keys — and Num Lock's keysym was not in the keymap at all, so the press was dropped
/// before it could do even that.
const LOCKS: u16 = LOCK_MASK | MOD2_MASK;

/// Linux input button codes, which is what `HostInputEvent::PointerButton` carries (the backend maps
/// them to X11 button numbers, exactly as it does for a real device).
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const SYNTH_SCROLL_UP: u16 = 0x180;
const SYNTH_SCROLL_DOWN: u16 = 0x181;
const SYNTH_SCROLL_LEFT: u16 = 0x182;
const SYNTH_SCROLL_RIGHT: u16 = 0x183;

/// The pointer and keyboard state one session's input adds up to.
///
/// One per **screen**, not per viewer: the operator's browser and the agent's tools move the same
/// pointer, so `pointer get` reports what the viewer just did and a button a tool holds is a button
/// the viewer can see is held.
#[derive(Clone, Copy, Debug, Default)]
pub struct InputState {
    pub x: i16,
    pub y: i16,
    /// The X11 button mask (bits 8.. for buttons 1.., as X reports them).
    pub buttons: u16,
    /// The modifier mask the keyboard is holding.
    pub modifiers: u16,
    /// The bits a lock key has toggled: Caps Lock and Num Lock. Kept apart from `modifiers` because
    /// they outlive the key press — that is what a lock *is*.
    pub locks: u16,
}

/// One session's input producer: cloneable, and safe to call from the viewer's task.
#[derive(Clone)]
pub struct InputHandle {
    sender: CoreSender,
    state: Arc<Mutex<InputState>>,
}

impl std::fmt::Debug for InputHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputHandle").finish_non_exhaustive()
    }
}

/// What the session's input state currently is (what `pointer get` reports).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointerState {
    pub x: i16,
    pub y: i16,
    /// The X11 button mask: `0x100` is button 1, `0x400` button 3, and so on.
    pub buttons: u16,
    /// The modifier mask the keyboard is holding.
    pub modifiers: u16,
}

impl InputHandle {
    /// A handle that pushes into `sender` (the session core's own sender), sharing the session's
    /// pointer and keyboard state.
    pub fn new(sender: CoreSender, state: Arc<Mutex<InputState>>) -> InputHandle {
        InputHandle { sender, state }
    }

    /// A fresh session state, for a screen that is starting.
    pub fn state() -> Arc<Mutex<InputState>> {
        Arc::new(Mutex::new(InputState::default()))
    }

    /// What the pointer and the keyboard are doing right now.
    pub fn pointer_state(&self) -> PointerState {
        let state = self.state.lock().expect("input state poisoned");
        // The effective modifier state: what a held key is doing *or* what a lock has latched, which
        // is the mask an event's `state` carries.
        PointerState { x: state.x, y: state.y, buttons: state.buttons, modifiers: state.modifiers | state.locks }
    }

    /// Move the pointer to an absolute position, keeping the buttons that are held.
    pub fn move_pointer(&self, x: i16, y: i16) {
        let mut state = self.state.lock().expect("input state poisoned");
        state.x = x;
        state.y = y;
        drop(state);
        self.send(HostInputEvent::PointerMotion { x: i32::from(x), y: i32::from(y), time: now_ms(), relative: false, dx: 0, dy: 0 });
    }

    /// Move the pointer by a delta.
    pub fn move_pointer_relative(&self, dx: i16, dy: i16) {
        let mut state = self.state.lock().expect("input state poisoned");
        state.x = state.x.saturating_add(dx);
        state.y = state.y.saturating_add(dy);
        let (x, y) = (state.x, state.y);
        drop(state);
        self.send(HostInputEvent::PointerMotion { x: i32::from(x), y: i32::from(y), time: now_ms(), relative: true, dx: i32::from(dx), dy: i32::from(dy) });
    }

    /// Press or release one X11 button (1..=9), keeping the session's mask in step.
    pub fn button(&self, button: u8, pressed: bool) {
        let Some(code) = linux_button_code(button) else { return };
        let bit = x_button_mask(button);
        let mut state = self.state.lock().expect("input state poisoned");
        if pressed {
            state.buttons |= bit;
        } else {
            state.buttons &= !bit;
        }
        drop(state);
        self.send(HostInputEvent::PointerButton { button: code, pressed, time: now_ms() });
    }

    /// One wheel notch: X models scrolling as a button press *and* release.
    pub fn scroll(&self, button: u8, notches: u32) {
        for _ in 0..notches.max(1) {
            self.button(button, true);
            self.button(button, false);
        }
    }

    /// Release every button and modifier this session is holding.
    ///
    /// The safety rule of §15.4: a stuck button or modifier would break the session for everyone,
    /// including the operator watching it.
    pub fn release_all(&self) {
        let held: Vec<u8> = (1..=9u8).filter(|button| self.pointer_state().buttons & x_button_mask(*button) != 0).collect();
        for button in held {
            self.button(button, false);
        }
        for modifier in [0xffe1u32, 0xffe2, 0xffe3, 0xffe4, 0xffe9, 0xffea, 0xffeb, 0xffec] {
            if let Some(entry) = keymap(modifier) {
                let held = self.pointer_state().modifiers & entry.modifier != 0;
                if held {
                    self.key(false, modifier);
                }
            }
        }
    }

    /// One RFB pointer event: an absolute position and the full button mask.
    ///
    /// The wire carries the whole mask every time, so what has to be *derived* is the difference: a
    /// motion when the position moved, and an event for every bit that changed. Scroll bits are
    /// momentary — X models a wheel notch as a button press *and* release — so they are sent as a
    /// pair the moment the bit appears.
    pub fn pointer(&self, x: u16, y: u16, buttons: u8) {
        let mut state = self.state.lock().expect("input state poisoned");
        let mask = rfb_buttons_to_x11(buttons);
        let moved = (state.x, state.y) != (x as i16, y as i16);
        let previous = state.buttons;
        state.x = x as i16;
        state.y = y as i16;
        state.buttons = mask;
        drop(state);

        if moved {
            self.send(HostInputEvent::PointerMotion {
                x: i32::from(x),
                y: i32::from(y),
                time: now_ms(),
                relative: false,
                dx: 0,
                dy: 0,
            });
        }
        // Releases first, then presses: a viewer that swaps one button for another in a single event
        // leaves a balanced mask behind, and a click that arrives without its release (a lost frame)
        // still gets its release the next time the bit is clear.
        for (bit, linux, scroll) in BUTTONS {
            if previous & bit != 0 && mask & bit == 0 && !scroll {
                self.send(HostInputEvent::PointerButton { button: linux, pressed: false, time: now_ms() });
            }
        }
        for (bit, linux, scroll) in BUTTONS {
            if previous & bit == 0 && mask & bit != 0 {
                self.send(HostInputEvent::PointerButton { button: linux, pressed: true, time: now_ms() });
                if scroll {
                    // A wheel notch is a click: press and release.
                    self.send(HostInputEvent::PointerButton { button: linux, pressed: false, time: now_ms() });
                }
            }
        }
    }

    /// One RFB key event: `keysym` is what noVNC read from the browser's keyboard event.
    pub fn key(&self, down: bool, keysym: u32) {
        let Some(entry) = keymap(keysym) else {
            harness_log::debug(
                "harness-display",
                format!("input: no keycode for keysym 0x{keysym:04x}; dropping it"),
            );
            return;
        };
        let mut state = self.state.lock().expect("input state poisoned");
        // X11's `state` is the modifier state *immediately before* the event takes effect, so a
        // modifier's own press reports the state without it and its release reports the state with
        // it. A *lock* key toggles its bit on the press and keeps it: the press reports the state
        // before the toggle, and every later event carries the latched bit.
        let before = state.modifiers | state.locks;
        let mut press_state = before;
        if down && entry.modifier & LOCKS != 0 {
            state.locks ^= entry.modifier;
        } else {
            state.modifiers = apply_modifier(state.modifiers, entry, down);
        }
        if !down {
            press_state |= entry.modifier;
        }
        let state_bits = press_state;
        let (x, y) = (state.x, state.y);
        drop(state);
        // A shifted keysym carries Shift in the event even when no Shift key is held: noVNC sends the
        // *character* the browser produced, and X decides what to type from the state.
        let shift = if entry.shifted { SHIFT_MASK } else { 0 };
        self.send(HostInputEvent::Key(HostKeyEvent {
            pressed: down,
            keycode: entry.keycode,
            time: now_ms(),
            root_x: x,
            root_y: y,
            event_x: x,
            event_y: y,
            state: state_bits | shift,
        }));
    }

    /// Send one viewer event, whatever it is.
    pub fn send_event(&self, event: &crate::InputEvent) {
        match event {
            crate::InputEvent::Pointer { x, y, buttons } => self.pointer(*x, *y, *buttons),
            crate::InputEvent::Key { down, keysym } => self.key(*down, *keysym),
            // The clipboard half of S3: a viewer's paste has to reach the X selection owner.
            crate::InputEvent::CutText(_) => {}
        }
    }

    /// The session's raw state, for a caller that needs to watch it (tests, diagnostics).
    pub fn shared_state(&self) -> Arc<Mutex<InputState>> {
        Arc::clone(&self.state)
    }

    fn send(&self, event: HostInputEvent) {
        // A closed channel means the session's screen is gone; the viewer is about to be told by
        // the disconnect that follows.
        if let Err(err) = self.sender.send(Message::HostInput(event)) {
            harness_log::debug("harness-display", format!("input: the session's core is gone: {err}"));
        }
    }
}

/// The Linux input code for an X11 button number, which is what a core input event carries.
fn linux_button_code(button: u8) -> Option<u16> {
    Some(match button {
        1 => BTN_LEFT,
        2 => BTN_MIDDLE,
        3 => BTN_RIGHT,
        4 => SYNTH_SCROLL_UP,
        5 => SYNTH_SCROLL_DOWN,
        6 => SYNTH_SCROLL_LEFT,
        7 => SYNTH_SCROLL_RIGHT,
        8 => 0x113, // BTN_SIDE
        9 => 0x114, // BTN_EXTRA
        _ => return None,
    })
}

/// The bit an X11 button occupies in an event's `state` mask.
fn x_button_mask(button: u8) -> u16 {
    match button {
        1..=5 => 0x100u16 << (button - 1),
        8 => 0x0080,
        9 => 0x0100,
        _ => 0,
    }
}

/// RFB button bits → X11 button mask bits (`Button1Mask` = 0x100).
fn rfb_buttons_to_x11(buttons: u8) -> u16 {
    let mut mask = 0u16;
    for (bit, _, _) in BUTTONS {
        if buttons & (bit >> 8) as u8 != 0 {
            mask |= bit;
        }
    }
    mask
}

/// Every button, as `(X11 mask bit, Linux code, is-scroll)`.
const BUTTONS: [(u16, u16, bool); 7] = [
    (0x0100, BTN_LEFT, false),
    (0x0200, BTN_MIDDLE, false),
    (0x0400, BTN_RIGHT, false),
    (0x0800, SYNTH_SCROLL_UP, true),
    (0x1000, SYNTH_SCROLL_DOWN, true),
    (0x2000, SYNTH_SCROLL_LEFT, true),
    (0x4000, SYNTH_SCROLL_RIGHT, true),
];

/// One keymap entry: where the key is, which modifier it is, and whether the keysym is the shifted
/// level of that key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    keycode: u8,
    /// The X11 modifier mask this key sets while held (0 for an ordinary key).
    modifier: u16,
    /// Whether this keysym is the shift level of its key (so the delivered event carries Shift).
    shifted: bool,
}

impl Key {
    /// A key with no modifier and no shift level (test shorthand).
    #[cfg(test)]
    const fn plain(keycode: u8) -> Key {
        Key { keycode, modifier: 0, shifted: false }
    }
    /// The shifted level of a key (test shorthand).
    #[cfg(test)]
    const fn shifted(keycode: u8) -> Key {
        Key { keycode, modifier: 0, shifted: true }
    }
}

fn apply_modifier(before: u16, key: Key, down: bool) -> u16 {
    if key.modifier == 0 {
        return before;
    }
    if down { before | key.modifier } else { before & !key.modifier }
}

/// The US-layout keymap: `keysym -> keycode`.
///
/// Keycodes are the X11 ones (evdev code + 8), which is what every X client's keymap expects. The
/// table is the standard 105-key US layout, written out rather than generated so a reader can see
/// exactly what the server can type.
/// The US keyboard layout: `(keysym, keycode, level)`, where level 0 is the unshifted symbol and
/// level 1 the shifted one.
///
/// Keycodes are X11's (evdev code + 8), which is what every client's keymap expects. The same table
/// answers both directions: an incoming keysym finds its key (`keymap`), and a client asking for the
/// keyboard mapping (`GetKeyboardMapping`) gets these keysyms back — that mapping is how a client
/// turns the keycode in an event into the character it means.
#[rustfmt::skip]
const LAYOUT: &[(u32, u8, u8)] = &[
    (0xff1b, 9, 0),
    (0x0031, 10, 0), // 1
    (0x0021, 10, 1), // !
    (0x0032, 11, 0), // 2
    (0x0040, 11, 1), // @
    (0x0033, 12, 0), // 3
    (0x0023, 12, 1), // #
    (0x0034, 13, 0), // 4
    (0x0024, 13, 1), // $
    (0x0035, 14, 0), // 5
    (0x0025, 14, 1), // %
    (0x0036, 15, 0), // 6
    (0x005e, 15, 1), // ^
    (0x0037, 16, 0), // 7
    (0x0026, 16, 1), // &
    (0x0038, 17, 0), // 8
    (0x002a, 17, 1), // *
    (0x0039, 18, 0), // 9
    (0x0028, 18, 1), // (
    (0x0030, 19, 0), // 0
    (0x0029, 19, 1), // )
    (0x002d, 20, 0), // -
    (0x005f, 20, 1), // _
    (0x003d, 21, 0), // =
    (0x002b, 21, 1), // +
    (0xff08, 22, 0),
    (0xff09, 23, 0),
    (0x0071, 24, 0), // q
    (0x0051, 24, 1), // Q
    (0x0077, 25, 0), // w
    (0x0057, 25, 1), // W
    (0x0065, 26, 0), // e
    (0x0045, 26, 1), // E
    (0x0072, 27, 0), // r
    (0x0052, 27, 1), // R
    (0x0074, 28, 0), // t
    (0x0054, 28, 1), // T
    (0x0079, 29, 0), // y
    (0x0059, 29, 1), // Y
    (0x0075, 30, 0), // u
    (0x0055, 30, 1), // U
    (0x0069, 31, 0), // i
    (0x0049, 31, 1), // I
    (0x006f, 32, 0), // o
    (0x004f, 32, 1), // O
    (0x0070, 33, 0), // p
    (0x0050, 33, 1), // P
    (0x005b, 34, 0), // [
    (0x007b, 34, 1), // {
    (0x005d, 35, 0), // ]
    (0x007d, 35, 1), // }
    (0xff0d, 36, 0),
    (0xffe3, 37, 0),
    (0x0061, 38, 0), // a
    (0x0041, 38, 1), // A
    (0x0073, 39, 0), // s
    (0x0053, 39, 1), // S
    (0x0064, 40, 0), // d
    (0x0044, 40, 1), // D
    (0x0066, 41, 0), // f
    (0x0046, 41, 1), // F
    (0x0067, 42, 0), // g
    (0x0047, 42, 1), // G
    (0x0068, 43, 0), // h
    (0x0048, 43, 1), // H
    (0x006a, 44, 0), // j
    (0x004a, 44, 1), // J
    (0x006b, 45, 0), // k
    (0x004b, 45, 1), // K
    (0x006c, 46, 0), // l
    (0x004c, 46, 1), // L
    (0x003b, 47, 0), // ;
    (0x003a, 47, 1), // :
    (0x0027, 48, 0), // '
    (0x0022, 48, 1), // "
    (0x0060, 49, 0), // `
    (0x007e, 49, 1), // ~
    (0xffe1, 50, 0),
    (0x005c, 51, 0), // \
    (0x007c, 51, 1), // |
    (0x007a, 52, 0), // z
    (0x005a, 52, 1), // Z
    (0x0078, 53, 0), // x
    (0x0058, 53, 1), // X
    (0x0063, 54, 0), // c
    (0x0043, 54, 1), // C
    (0x0076, 55, 0), // v
    (0x0056, 55, 1), // V
    (0x0062, 56, 0), // b
    (0x0042, 56, 1), // B
    (0x006e, 57, 0), // n
    (0x004e, 57, 1), // N
    (0x006d, 58, 0), // m
    (0x004d, 58, 1), // M
    (0x002c, 59, 0), // ,
    (0x003c, 59, 1), // <
    (0x002e, 60, 0), // .
    (0x003e, 60, 1), // >
    (0x002f, 61, 0), // /
    (0x003f, 61, 1), // ?
    (0xffe2, 62, 0),
    (0xffe9, 64, 0),
    (0x0020, 65, 0),
    (0xffe5, 66, 0),
    (0xffbe, 67, 0),
    (0xffbf, 68, 0),
    (0xffc0, 69, 0),
    (0xffc1, 70, 0),
    (0xffc2, 71, 0),
    (0xffc3, 72, 0),
    (0xffc4, 73, 0),
    (0xffc5, 74, 0),
    (0xffc6, 75, 0),
    (0xffc7, 76, 0),
    (0xffc8, 95, 0),
    (0xffc9, 96, 0),
    (0xff8d, 104, 0),
    (0xffe4, 105, 0),
    (0xffea, 108, 0),
    (0xff50, 110, 0),
    (0xff52, 111, 0),
    (0xff55, 112, 0),
    (0xff51, 113, 0),
    (0xff53, 114, 0),
    (0xff57, 115, 0),
    (0xff54, 116, 0),
    (0xff56, 117, 0),
    (0xff63, 118, 0),
    (0xffff, 119, 0),
    // Num Lock, at the keycode the modifier map already names for Mod2 (77 = evdev 69 + 8). Without
    // this row `keymap(0xff7f)` found nothing and the press was dropped.
    (0xff7f, 77, 0),
    (0xff7f, 77, 1),
    // Scroll Lock (78 = evdev 70 + 8). The keyboard tool has always been able to *name* it, but the
    // layout had no keycode for it, so the press was dropped on the way in while the tool reported it
    // sent. It is a plain key here: our modifier model has no Mod3 for it to latch, and inventing one
    // would disagree with the XKB map clients are served.
    (0xff14, 78, 0),
    // The numeric keypad, at the keycodes a real evdev keyboard uses (79-91 for the digits and the
    // operators, 63 for `*`, 106 for `/`, 104 for `KP_Enter`). They were simply absent, so a model
    // that reached for the keypad — "5", "9", "KP_Multiply", "1", "2", "0", "KP_Enter" — was told
    // the names were not keys this tool knows, and a keysym we did name would have been dropped on
    // the way in. The keypad is how a calculator is driven by hand, and GTK resolves these keycodes
    // through `GetKeyboardMapping`, exactly as it does for the main block.
    (0xffaa, 63, 0),
    (0xffb7, 79, 0),
    (0xffb8, 80, 0),
    (0xffb9, 81, 0),
    (0xffad, 82, 0),
    (0xffb4, 83, 0),
    (0xffb5, 84, 0),
    (0xffb6, 85, 0),
    (0xffab, 86, 0),
    (0xffb1, 87, 0),
    (0xffb2, 88, 0),
    (0xffb3, 89, 0),
    (0xffb0, 90, 0),
    (0xffae, 91, 0),
    // `KP_Separator` is the shifted level of the keypad's decimal key in a real layout (evdev binds
    // it to keycode 91 level 2), which is the one place the keypad uses the Shift level.
    (0xffac, 91, 1),
    (0xffaf, 106, 0),
    (0xffbd, 125, 0),
    (0xffeb, 133, 0),
    (0xffec, 134, 0),
];

/// The modifier keys and the mask each one sets while held.
const MODIFIERS: &[(u32, u16)] = &[
    (0xffe1, SHIFT_MASK),
    (0xffe2, SHIFT_MASK),
    (0xffe3, CONTROL_MASK),
    (0xffe4, CONTROL_MASK),
    (0xffe9, MOD1_MASK),
    (0xffea, MOD1_MASK),
    (0xffeb, MOD4_MASK),
    (0xffec, MOD4_MASK),
    (0xffe5, LOCK_MASK),
    (0xff7f, MOD2_MASK),
];

/// The keysym a keycode produces at `level` (0 or 1).
fn keysym_at(keycode: u8, level: u8) -> u32 {
    LAYOUT
        .iter()
        .find(|(_, code, row)| *code == keycode && *row == level)
        .map_or(0, |(keysym, _, _)| *keysym)
}

/// The mapping a client gets from `GetKeyboardMapping`: two keysyms per keycode (unshifted, then
/// shifted), `NoSymbol` where the layout has nothing.
pub fn keyboard_mapping(first_keycode: u8, keycode_count: u8) -> (u8, Vec<u32>) {
    /// X11's core protocol carries two levels per keycode; a layout with more needs XKB.
    const KEYSYMS_PER_KEYCODE: u8 = 2;
    let mut keysyms = vec![0u32; usize::from(keycode_count) * usize::from(KEYSYMS_PER_KEYCODE)];
    let last = u16::from(first_keycode) + u16::from(keycode_count);
    for keycode in u16::from(first_keycode)..last.min(256) {
        for level in 0..u16::from(KEYSYMS_PER_KEYCODE) {
            let index = (keycode - u16::from(first_keycode)) * u16::from(KEYSYMS_PER_KEYCODE) + level;
            keysyms[usize::from(index)] = keysym_at(keycode as u8, level as u8);
        }
    }
    (KEYSYMS_PER_KEYCODE, keysyms)
}

/// The key a keysym is typed with: its keycode, whether it is the shifted level of that key, and
/// the modifier mask it sets when it *is* a modifier key.
fn keymap(keysym: u32) -> Option<Key> {
    if let Some((_, mask)) = MODIFIERS.iter().find(|(candidate, _)| *candidate == keysym) {
        let keycode = LAYOUT
            .iter()
            .find(|(candidate, _, level)| *candidate == keysym && *level == 0)
            .map(|(_, code, _)| *code)?;
        return Some(Key { keycode, modifier: *mask, shifted: false });
    }
    LAYOUT
        .iter()
        .find(|(candidate, _, _)| *candidate == keysym)
        .map(|(_, code, level)| Key { keycode: *code, modifier: 0, shifted: *level == 1 })
}

/// Whether this keysym can be sent at all: it has a keycode in the screen's layout (or is one of
/// the modifier keys the map names).
///
/// The input tools ask before they claim to have pressed something. A name the tool knows but the
/// layout does not would otherwise be injected, dropped by `InputHandle::key`, and reported to the
/// model as `sent` — "the text did not appear" again, for a different reason.
pub fn has_keycode(keysym: u32) -> bool {
    keymap(keysym).is_some()
}

/// Milliseconds since the epoch, as X11 event timestamps are.
fn now_ms() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u32)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_rfb_button_mask_becomes_the_x11_one() {
        assert_eq!(rfb_buttons_to_x11(0), 0);
        assert_eq!(rfb_buttons_to_x11(1), 0x0100, "left is Button1Mask");
        assert_eq!(rfb_buttons_to_x11(4), 0x0400, "right is Button3Mask");
        assert_eq!(rfb_buttons_to_x11(2), 0x0200, "middle is Button2Mask");
        assert_eq!(rfb_buttons_to_x11(0b11), 0x0300);
    }

    #[test]
    fn the_keysym_table_covers_what_a_viewer_sends() {
        // The whole printable ASCII range must be typeable, shifted or not.
        for code in 0x20u32..=0x7e {
            assert!(keymap(code).is_some(), "keysym 0x{code:02x} ({:?}) is missing", char::from_u32(code));
        }
        assert_eq!(keymap(0x0061), Some(Key::plain(38)), "a");
        assert_eq!(keymap(0x0041), Some(Key::shifted(38)), "A");
        assert_eq!(keymap(0xff0d).map(|k| k.keycode), Some(36), "Return");
        assert_eq!(keymap(0xffe1).map(|k| k.modifier), Some(SHIFT_MASK), "Shift_L");
        assert_eq!(keymap(0x0100_0000), None, "an untypeable keysym is dropped, not guessed");
    }

    #[test]
    fn the_keyboard_mapping_is_what_a_client_needs_to_read_an_event() {
        // A client that gets a keycode in an event looks it up here: two keysyms per keycode, with
        // the shifted level second. Without it, `xev` prints `NoSymbol` and a toolkit cannot tell
        // which character a key is.
        let (per_keycode, keysyms) = keyboard_mapping(8, 248);
        assert_eq!(per_keycode, 2);
        assert_eq!(keysyms.len(), 248 * 2);
        let row = |keycode: u8| {
            let at = usize::from(keycode - 8) * 2;
            (keysyms[at], keysyms[at + 1])
        };
        assert_eq!(row(38), (0x0061, 0x0041), "keycode 38 is a/A");
        assert_eq!(row(10), (0x0031, 0x0021), "keycode 10 is 1/!");
        assert_eq!(row(65), (0x0020, 0), "space has no shifted level");
        assert_eq!(row(36).0, 0xff0d, "Return");
        assert_eq!(row(50).0, 0xffe1, "Shift_L");
        // An unmapped keycode is NoSymbol, not garbage.
        assert_eq!(row(200), (0, 0));
        // A partial request answers about the range it was asked for.
        let (_, tail) = keyboard_mapping(37, 4);
        assert_eq!(tail.len(), 8);
        assert_eq!(tail[0], 0xffe3, "the first requested keycode is Control_L");
    }

    #[test]
    fn the_numeric_keypad_is_there_too() {
        // Reported from a live session: a model asked to work out `59 * 120` on a calculator drove it
        // with the keypad — `["5", "9", "KP_Multiply", "1", "2", "0", "KP_Enter"]` — and the tool did
        // not know the names. The blocker was the layout: no keypad keysym had a keycode, so naming
        // one could inject nothing at all. They are at the keycodes a real evdev keyboard uses.
        for (keysym, keycode, name) in [
            (0xffaa, 63, "KP_Multiply"),
            (0xffb7, 79, "KP_7"),
            (0xffb8, 80, "KP_8"),
            (0xffb9, 81, "KP_9"),
            (0xffad, 82, "KP_Subtract"),
            (0xffb4, 83, "KP_4"),
            (0xffb5, 84, "KP_5"),
            (0xffb6, 85, "KP_6"),
            (0xffab, 86, "KP_Add"),
            (0xffb1, 87, "KP_1"),
            (0xffb2, 88, "KP_2"),
            (0xffb3, 89, "KP_3"),
            (0xffb0, 90, "KP_0"),
            (0xffae, 91, "KP_Decimal"),
            (0xffaf, 106, "KP_Divide"),
            (0xff8d, 104, "KP_Enter"),
            (0xffbd, 125, "KP_Equal"),
        ] {
            assert_eq!(keymap(keysym), Some(Key { keycode, modifier: 0, shifted: false }), "{name}");
            assert!(has_keycode(keysym), "{name} can be sent");
        }
        // `KP_Separator` is the shifted level of the keypad's decimal key.
        assert_eq!(keymap(0xffac), Some(Key { keycode: 91, modifier: 0, shifted: true }), "KP_Separator");

        // …and a client reading the keypad's keycodes sees the keypad keysyms, which is how GTK turns
        // the press into a digit rather than navigation.
        let (_, keysyms) = keyboard_mapping(90, 1);
        assert_eq!(keysyms[0], 0xffb0, "keycode 90 is KP_0");
        assert_eq!(keysyms[1], 0, "with no second level, as a real Num-Lock-off layout has it");

        // A keysym nobody bound is still honestly unsendable.
        assert!(!has_keycode(0xff9d), "KP_Begin is not in the layout");
    }

    #[test]
    fn num_lock_is_there_and_latches() {
        // Reported from a live session: "num lock is not working". Two reasons, both here. The
        // keysym was not in the keymap at all, so every press was dropped before it reached the
        // server; and Caps Lock/Num Lock were treated as *held* modifiers instead of locks, so even
        // a press that arrived would have cleared the moment the key came up.
        assert_eq!(keymap(0xff7f), Some(Key { keycode: 77, modifier: MOD2_MASK, shifted: false }), "Num_Lock maps to keycode 77 with Mod2");
        let (_, keysyms) = keyboard_mapping(77, 1);
        assert_eq!(keysyms[0], 0xff7f, "and a client reading keycode 77 gets Num_Lock");

        // The lock itself: a press toggles, a release leaves it alone.
        let mut state = InputState::default();
        let num_lock = keymap(0xff7f).expect("Num_Lock");
        let press = |state: &mut InputState| {
            let before = state.modifiers | state.locks;
            state.locks ^= num_lock.modifier;
            before
        };
        let before = press(&mut state);
        assert_eq!(before & MOD2_MASK, 0, "the press reports the state without the bit");
        assert_eq!(state.locks & MOD2_MASK, MOD2_MASK, "and latches it");
        assert_eq!(state.modifiers & MOD2_MASK, 0, "locks are not held modifiers");
        // The bit stays through the release, and through ordinary keys.
        assert_eq!(apply_modifier(state.modifiers, num_lock, false) & MOD2_MASK, 0);
        // A second press clears it — that is how a lock is turned off.
        let before = press(&mut state);
        assert_eq!(before & MOD2_MASK, MOD2_MASK, "the second press reports it set");
        assert_eq!(state.locks & MOD2_MASK, 0, "and clears it");

        // Caps Lock goes through the same path, which is why it now latches too.
        assert!(keymap(0xffe5).expect("Caps_Lock").modifier & LOCKS != 0);
        assert!(keymap(0xffe1).expect("Shift_L").modifier & LOCKS == 0, "Shift is not a lock");
    }

    #[test]
    fn the_modifier_state_travels_with_the_event() {
        let shift = keymap(0xffe1).expect("Shift_L");
        assert_eq!(apply_modifier(0, shift, true), SHIFT_MASK);
        assert_eq!(apply_modifier(SHIFT_MASK, shift, false), 0);
        // An ordinary key leaves the modifiers alone.
        assert_eq!(apply_modifier(SHIFT_MASK, keymap(0x0061).expect("a"), true), SHIFT_MASK);
        // A shifted keysym carries Shift in the event even with no Shift key held: noVNC sends the
        // *character*, and X decides what to type from `state`.
        assert_eq!(keymap(0x0041).expect("A").shifted, true);
        assert_eq!(keymap(0x0061).expect("a").shifted, false);
    }
}
