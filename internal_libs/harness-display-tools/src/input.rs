//! The agent's input tools: `pointer`, `mouse` and `keyboard` (`specs/harness-display.md` §15).
//!
//! They drive the **session's own input**, the same producer the operator's browser drives: the
//! events go into the session core as host input (§7.7), so there is no `xdotool`, no client
//! connection and no process spawned. That is why they work when no X utilities are installed, why
//! they are session-scoped by construction (a tool call can only reach its own screen), and why the
//! viewer and the agent agree about where the pointer is and which buttons are held.
//!
//! Two rules from §15.4 shape the code:
//!
//! * **Nothing is left held.** Every path releases what it pressed — on success, on a bad argument
//!   and on the way out — because a stuck button or modifier would break the screen for the operator
//!   watching it. `mouse down` is the deliberate exception: it is a request to hold, and
//!   `mouse up`/`release_all` is how it ends.
//! * **Typing says what it did.** X11 can only type what the keymap has keysyms for, so `keyboard
//!   type` reports the method it used and the characters it could not deliver rather than silently
//!   dropping them (§15.3).

use std::sync::Arc;

use harness_display::InputHandle;
use harness_tools::{Tool, ToolError, ToolContext, ToolResult};

/// One session's screen as the input tools need it: the input producer plus the screen's size.
#[derive(Clone)]
pub struct SessionInput {
    pub input: InputHandle,
    pub width: u16,
    pub height: u16,
}

/// Where a session's input is. `None` means this session has no screen to inject into — a
/// workspace with the desktop switched off, or one that does not exist — and the tools say so
/// instead of pretending.
pub type SessionInputResolver = Arc<dyn Fn(&str) -> Option<SessionInput> + Send + Sync>;

/// The registered names of the input tools (the screen tools a workspace's desktop switch governs).
pub const POINTER_TOOL_NAME: &str = "pointer";
pub const MOUSE_TOOL_NAME: &str = "mouse";
pub const KEYBOARD_TOOL_NAME: &str = "keyboard";

/// The keysyms X11 defines for the characters `type` can deliver, plus the control keys typing needs.
mod keysym {
    pub const RETURN: u32 = 0xff0d;
    pub const TAB: u32 = 0xff09;
    pub const BACKSPACE: u32 = 0xff08;
    pub const ESCAPE: u32 = 0xff1b;
    pub const DELETE: u32 = 0xffff;
    pub const SHIFT: u32 = 0xffe1;
    pub const CONTROL: u32 = 0xffe3;
    pub const ALT: u32 = 0xffe9;
    pub const SUPER: u32 = 0xffeb;
}

/// The `pointer` tool: where the pointer is, and how to move it.
pub fn pointer_tool(resolve: SessionInputResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "action": { "type": "string", "enum": ["get", "move"] },
            "x": { "type": "integer", "description": "Target x (screen coordinates, or a delta when `relative`)." },
            "y": { "type": "integer" },
            "relative": { "type": "boolean", "description": "Treat x/y as a movement from the current position." },
            "clamp": { "type": "boolean", "description": "Keep the pointer on the screen (default true)." }
        }
    });
    Tool::builder(POINTER_TOOL_NAME, Some("Read or move the session's pointer.".to_string()), parameters)
        .short_system_prompt("move the pointer with `pointer` and click with `mouse` instead of shelling out to xdotool.")
        .handler(Arc::new(move |context, arguments| {
            let resolve = Arc::clone(&resolve);
            Box::pin(async move { pointer(&context, &arguments, &*resolve) })
        }))
}

/// The `mouse` tool: clicks, holds and the wheel.
pub fn mouse_tool(resolve: SessionInputResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "action": { "type": "string", "enum": ["click", "down", "up", "scroll"] },
            "button": {
                "description": "left|middle|right or 1..9 (default left).",
                "oneOf": [{ "type": "string" }, { "type": "integer" }]
            },
            "count": { "type": "integer", "description": "Clicks to send (default 1)." },
            "interval_ms": { "type": "integer", "description": "Delay between clicks (default 60)." },
            "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
            "amount": { "type": "integer", "description": "Wheel notches (default 1)." },
            "at": {
                "type": "object",
                "description": "Move the pointer here before clicking.",
                "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
                "required": ["x", "y"]
            },
            "modifiers": { "type": "string", "description": "Modifiers to hold, e.g. \"ctrl+shift\"." },
            "hold_ms": { "type": "integer", "description": "Hold each button this long before releasing." }
        }
    });
    Tool::builder(MOUSE_TOOL_NAME, Some("Click, hold or scroll the session's pointer.".to_string()), parameters)
        .short_system_prompt("click with `mouse` instead of shelling out to xdotool; it injects the same events into the session's own server.")
        .handler(Arc::new(move |context, arguments| {
            let resolve = Arc::clone(&resolve);
            Box::pin(async move { mouse(&context, &arguments, &*resolve) })
        }))
}

/// The `keyboard` tool: single keys, combinations and text.
pub fn keyboard_tool(resolve: SessionInputResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "action": { "type": "string", "enum": ["key", "type"] },
            "keys": {
                "description": "A key or combination: \"Return\", \"ctrl+shift+t\", or a list of them.",
                "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }]
            },
            "text": { "type": "string", "description": "Text to type (action `type`)." },
            "delay_ms": { "type": "integer", "description": "Delay between characters (default 12)." },
            "clear_modifiers": { "type": "boolean", "description": "Release held modifiers first (default true)." }
        }
    });
    Tool::builder(KEYBOARD_TOOL_NAME, Some("Type text or press keys on the session's screen.".to_string()), parameters)
        .short_system_prompt("type with `keyboard` instead of shelling out to xdotool; it reports what it could not deliver.")
        .handler(Arc::new(move |context, arguments| {
            let resolve = Arc::clone(&resolve);
            Box::pin(async move { keyboard(&context, &arguments, &*resolve) })
        }))
}

/// Resolve the session's input, or explain why there is none.
fn session(context: &ToolContext, resolve: &dyn Fn(&str) -> Option<SessionInput>) -> Result<SessionInput, ToolError> {
    let session_id = context
        .caller
        .session_id
        .clone()
        .ok_or_else(|| ToolError::new("pointer", "this call is not scoped to a session"))?;
    resolve(&session_id).ok_or_else(|| {
        ToolError::new(
            "pointer",
            "this session has no screen to type into: its workspace may have the desktop switched \
             off, and a session with no screen has no pointer or keyboard to inject into",
        )
    })
}

/// `pointer`: report, or move.
fn pointer(context: &ToolContext, arguments: &serde_json::Value, resolve: &dyn Fn(&str) -> Option<SessionInput>) -> ToolResult {
    let session = session(context, resolve)?;
    match string_field(arguments, "action")?.as_str() {
        "get" => {
            let state = session.input.pointer_state();
            Ok(serde_json::json!({
                "x": state.x,
                "y": state.y,
                "screen": { "width": session.width, "height": session.height },
                // The window under the pointer is answered by the window tool, which reads the
                // server's own tree; `null` here is honest rather than a guess from the framebuffer.
                "window": serde_json::Value::Null,
                "buttons": buttons_down(state.buttons),
                "modifiers": modifiers_down(state.modifiers),
            })
            .to_string())
        }
        "move" => {
            let x = integer_field(arguments, "x").unwrap_or(0) as i32;
            let y = integer_field(arguments, "y").unwrap_or(0) as i32;
            let relative = bool_field(arguments, "relative").unwrap_or(false);
            let clamp = bool_field(arguments, "clamp").unwrap_or(true);
            let (mut target_x, mut target_y) = (x, y);
            if clamp {
                let state = session.input.pointer_state();
                let (raw_x, raw_y) = if relative {
                    (i32::from(state.x) + x, i32::from(state.y) + y)
                } else {
                    (x, y)
                };
                target_x = raw_x.clamp(0, i32::from(session.width).saturating_sub(1));
                target_y = raw_y.clamp(0, i32::from(session.height).saturating_sub(1));
            }
            if relative {
                session.input.move_pointer_relative(target_x as i16, target_y as i16);
            } else {
                session.input.move_pointer(target_x as i16, target_y as i16);
            }
            let state = session.input.pointer_state();
            Ok(serde_json::json!({
                "x": state.x,
                "y": state.y,
                "relative": relative,
                "clamped": clamp && (state.x != target_x as i16 || state.y != target_y as i16 || target_x != x || target_y != y),
                "screen": { "width": session.width, "height": session.height },
                "buttons": buttons_down(state.buttons),
            })
            .to_string())
        }
        other => Err(ToolError::new("pointer", format!("unknown action {other:?}: expected get or move"))),
    }
}

/// `mouse`: clicks, holds, the wheel — and never a button left held by accident.
fn mouse(context: &ToolContext, arguments: &serde_json::Value, resolve: &dyn Fn(&str) -> Option<SessionInput>) -> ToolResult {
    let session = session(context, resolve)?;
    let action = string_field(arguments, "action")?;
    let outcome = mouse_action(&session, arguments, &action);
    // The safety rule: whatever happened, a call that was not asked to *hold* releases what it
    // pressed. `down` is the one action whose whole point is to keep holding.
    if action != "down" {
        session.input.release_all();
    }
    outcome
}

fn mouse_action(session: &SessionInput, arguments: &serde_json::Value, action: &str) -> ToolResult {
    match action {
        "click" => {
            let button = button_number(arguments)?;
            let count = integer_field(arguments, "count").unwrap_or(1).clamp(1, 20);
            let interval = integer_field(arguments, "interval_ms").unwrap_or(60).clamp(0, 5000);
            let hold = integer_field(arguments, "hold_ms").unwrap_or(0).clamp(0, 5000);
            // `at`: move first, which is what makes a click land where the caller asked.
            if let Some(at) = arguments.get("at").filter(|value| !value.is_null()) {
                let x = integer_field(at, "x").ok_or_else(|| ToolError::new("mouse", "at needs x and y"))?;
                let y = integer_field(at, "y").ok_or_else(|| ToolError::new("mouse", "at needs x and y"))?;
                session.input.move_pointer(x as i16, y as i16);
            }
            let modifiers = modifiers_from(arguments.get("modifiers"));
            for modifier in &modifiers {
                session.input.key(true, *modifier);
            }
            for index in 0..count {
                session.input.button(button, true);
                if hold > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(hold as u64));
                }
                session.input.button(button, false);
                if index + 1 < count {
                    std::thread::sleep(std::time::Duration::from_millis(interval as u64));
                }
            }
            for modifier in modifiers.iter().rev() {
                session.input.key(false, *modifier);
            }
            let state = session.input.pointer_state();
            Ok(serde_json::json!({
                "action": "click",
                "button": button,
                "count": count,
                "at": { "x": state.x, "y": state.y },
                "modifiers": modifiers_down(state.modifiers),
            })
            .to_string())
        }
        "down" | "up" => {
            let button = button_number(arguments)?;
            session.input.button(button, action == "down");
            let state = session.input.pointer_state();
            Ok(serde_json::json!({
                "action": action,
                "button": button,
                "buttons": buttons_down(state.buttons),
            })
            .to_string())
        }
        "scroll" => {
            let direction = string_field(arguments, "direction")?;
            let amount = integer_field(arguments, "amount").unwrap_or(1).clamp(1, 100) as u32;
            let button = match direction.as_str() {
                "up" => 4,
                "down" => 5,
                "left" => 6,
                "right" => 7,
                other => {
                    return Err(ToolError::new(
                        "mouse",
                        format!("unknown scroll direction {other:?}: expected up, down, left or right"),
                    ))
                }
            };
            session.input.scroll(button, amount);
            Ok(serde_json::json!({ "action": "scroll", "direction": direction, "amount": amount }).to_string())
        }
        other => Err(ToolError::new("mouse", format!("unknown action {other:?}: expected click, down, up or scroll"))),
    }
}

/// `keyboard`: keys, combinations and text.
fn keyboard(context: &ToolContext, arguments: &serde_json::Value, resolve: &dyn Fn(&str) -> Option<SessionInput>) -> ToolResult {
    let session = session(context, resolve)?;
    let action = string_field(arguments, "action")?;
    let clear = bool_field(arguments, "clear_modifiers").unwrap_or(true);
    if clear {
        session.input.release_all();
    }
    match action.as_str() {
        "key" => {
            let keys = match arguments.get("keys") {
                Some(serde_json::Value::String(one)) => vec![one.clone()],
                Some(serde_json::Value::Array(list)) => list
                    .iter()
                    .map(|value| value.as_str().map(str::to_string).unwrap_or_default())
                    .filter(|value| !value.is_empty())
                    .collect(),
                _ => return Err(ToolError::new("keyboard", "keys is required: a key or combination like \"ctrl+shift+t\"")),
            };
            if keys.is_empty() {
                return Err(ToolError::new("keyboard", "keys is empty"));
            }
            let mut sent = Vec::new();
            for combination in &keys {
                press_combination(&session.input, combination)?;
                sent.push(combination.clone());
            }
            Ok(serde_json::json!({ "sent": sent, "method_used": "keysym" }).to_string())
        }
        "type" => {
            let text = arguments
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| ToolError::new("keyboard", "text is required for action `type`"))?;
            let delay = integer_field(arguments, "delay_ms").unwrap_or(12).clamp(0, 1000) as u64;
            let mut untypeable: Vec<String> = Vec::new();
            let mut typed = 0usize;
            for character in text.chars() {
                let Some(keysym) = keysym_for_char(character) else {
                    untypeable.push(character.to_string());
                    continue;
                };
                // A shifted character is the shifted level of its key: press Shift around it, which
                // is exactly what a person typing it does.
                let shifted = matches!(character, 'A'..='Z') || "!@#$%^&*()_+{}|:\"<>?~".contains(character);
                if shifted {
                    session.input.key(true, keysym::SHIFT);
                }
                session.input.key(true, keysym);
                session.input.key(false, keysym);
                if shifted {
                    session.input.key(false, keysym::SHIFT);
                }
                typed += 1;
                if delay > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
            }
            Ok(serde_json::json!({
                "sent": typed,
                "method_used": "keysym",
                "untypeable": untypeable,
                // X11 can only type what the keymap has keysyms for; the clipboard method of §15.3
                // arrives with the clipboard tool, and until then this is the honest report.
                "note": if untypeable.is_empty() { serde_json::Value::Null } else { serde_json::json!(
                    "characters outside the keymap were not typed; they need the clipboard method"
                ) },
            })
            .to_string())
        }
        other => Err(ToolError::new("keyboard", format!("unknown action {other:?}: expected key or type"))),
    }
}

/// Press and release one combination (`ctrl+shift+t`), releasing in reverse order.
fn press_combination(input: &InputHandle, combination: &str) -> Result<(), ToolError> {
    let parts: Vec<&str> = combination.split('+').map(str::trim).filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err(ToolError::new("keyboard", format!("{combination:?} is not a key or combination")));
    }
    let (modifiers, key) = parts.split_at(parts.len() - 1);
    let modifier_keysyms: Vec<u32> = modifiers
        .iter()
        .map(|name| modifier_keysym(name))
        .collect::<Result<_, _>>()?;
    let keysym = key_keysym(key[0])?;
    for modifier in &modifier_keysyms {
        input.key(true, *modifier);
    }
    input.key(true, keysym);
    input.key(false, keysym);
    for modifier in modifier_keysyms.iter().rev() {
        input.key(false, *modifier);
    }
    Ok(())
}

/// The modifier a name means (`ctrl` → Control_L, …).
fn modifier_keysym(name: &str) -> Result<u32, ToolError> {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Ok(keysym::CONTROL),
        "shift" => Ok(keysym::SHIFT),
        "alt" | "mod1" => Ok(keysym::ALT),
        "super" | "meta" | "win" | "mod4" => Ok(keysym::SUPER),
        other => Err(ToolError::new(
            "keyboard",
            format!("{other:?} is not a modifier this tool knows (ctrl, shift, alt, super)"),
        )),
    }
}

/// A named key (`Return`, `Escape`, `F5`, a single character) as a keysym.
fn key_keysym(name: &str) -> Result<u32, ToolError> {
    let named = match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => Some(keysym::RETURN),
        "tab" => Some(keysym::TAB),
        "backspace" => Some(keysym::BACKSPACE),
        "escape" | "esc" => Some(keysym::ESCAPE),
        "delete" | "del" => Some(keysym::DELETE),
        "space" => Some(0x0020),
        "up" => Some(0xff52),
        "down" => Some(0xff54),
        "left" => Some(0xff51),
        "right" => Some(0xff53),
        "home" => Some(0xff50),
        "end" => Some(0xff57),
        "pageup" | "prior" => Some(0xff55),
        "pagedown" | "next" => Some(0xff56),
        "f1" => Some(0xffbe),
        "f2" => Some(0xffbf),
        "f3" => Some(0xffc0),
        "f4" => Some(0xffc1),
        "f5" => Some(0xffc2),
        "f6" => Some(0xffc3),
        "f7" => Some(0xffc4),
        "f8" => Some(0xffc5),
        "f9" => Some(0xffc6),
        "f10" => Some(0xffc7),
        "f11" => Some(0xffc8),
        "f12" => Some(0xffc9),
        // The lock keys. Num Lock and Caps Lock *toggle* a bit server-side (`xserver::input::LOCKS`),
        // so `keyboard key Num_Lock` turns the numeric keypad (or capitals) on for everything that
        // follows; Scroll Lock is a plain key here — the layout has no Mod3 for it to latch.
        "num_lock" | "numlock" => Some(0xff7f),
        "caps_lock" | "capslock" => Some(0xffe5),
        "scroll_lock" | "scrolllock" => Some(0xff14),
        // The numeric keypad. A calculator is the obvious thing a session's screen is used for, and
        // the keypad is how one is driven by hand: a model that reached for `KP_Multiply`/`KP_Enter`
        // was told the names were not keys this tool knows. Every name here resolves to a keycode in
        // the server's layout, pinned by `every_named_key_has_a_keycode_on_the_server`.
        "kp_0" => Some(0xffb0),
        "kp_1" => Some(0xffb1),
        "kp_2" => Some(0xffb2),
        "kp_3" => Some(0xffb3),
        "kp_4" => Some(0xffb4),
        "kp_5" => Some(0xffb5),
        "kp_6" => Some(0xffb6),
        "kp_7" => Some(0xffb7),
        "kp_8" => Some(0xffb8),
        "kp_9" => Some(0xffb9),
        "kp_multiply" | "kp_mul" => Some(0xffaa),
        "kp_add" | "kp_plus" => Some(0xffab),
        "kp_subtract" | "kp_minus" => Some(0xffad),
        "kp_divide" => Some(0xffaf),
        "kp_decimal" | "kp_period" => Some(0xffae),
        "kp_separator" | "kp_comma" => Some(0xffac),
        "kp_equal" => Some(0xffbd),
        // The keypad's Enter — a distinct keysym from `Return`, which is what calculators and
        // terminals listen for on the keypad.
        "kp_enter" => Some(0xff8d),
        _ => None,
    };
    if let Some(keysym) = named {
        // A name this tool knows but the session's layout cannot send would be injected, dropped,
        // and reported as delivered — the model would believe the key was pressed. Say so instead.
        if !harness_display::xserver::input::has_keycode(keysym) {
            return Err(ToolError::new(
                "keyboard",
                format!("{name:?} has no keycode on this session's screen, so it cannot be sent"),
            ));
        }
        return Ok(keysym);
    }
    let mut characters = name.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => {
            let keysym = keysym_for_char(character)
                .ok_or_else(|| ToolError::new("keyboard", format!("{name:?} has no keysym")))?;
            if !harness_display::xserver::input::has_keycode(keysym) {
                return Err(ToolError::new(
                    "keyboard",
                    format!("{name:?} has no keycode on this session's screen, so it cannot be sent"),
                ));
            }
            Ok(keysym)
        }
        _ => Err(ToolError::new("keyboard", format!("{name:?} is not a key this tool knows"))),
    }
}

/// The keysym for a character, when the keymap has one: ASCII, Latin-1 and the control keys text
/// needs. `None` means X11 cannot type it with the core keymap, which the caller reports.
fn keysym_for_char(character: char) -> Option<u32> {
    match character {
        '\n' | '\r' => Some(keysym::RETURN),
        '\t' => Some(keysym::TAB),
        '\u{8}' | '\u{7f}' => Some(keysym::BACKSPACE),
        '\u{1b}' => Some(keysym::ESCAPE),
        ' '..='~' => Some(character as u32),
        // Latin-1's printable range has keysyms equal to the code points.
        '\u{a0}'..='\u{ff}' => Some(character as u32),
        _ => None,
    }
}

/// The X11 button number a name or number means.
fn button_number(arguments: &serde_json::Value) -> Result<u8, ToolError> {
    match arguments.get("button") {
        None | Some(serde_json::Value::Null) => Ok(1),
        Some(serde_json::Value::String(name)) => match name.to_ascii_lowercase().as_str() {
            "left" => Ok(1),
            "middle" => Ok(2),
            "right" => Ok(3),
            "scroll_up" => Ok(4),
            "scroll_down" => Ok(5),
            other => other
                .parse::<u8>()
                .ok()
                .filter(|button| (1..=9).contains(button))
                .ok_or_else(|| ToolError::new("mouse", format!("{other:?} is not a button (left, middle, right or 1..9)"))),
        },
        Some(value) => value
            .as_u64()
            .and_then(|button| u8::try_from(button).ok())
            .filter(|button| (1..=9).contains(button))
            .ok_or_else(|| ToolError::new("mouse", "button must be left, middle, right or 1..9")),
    }
}

/// The keysyms a `modifiers` string asks to hold.
fn modifiers_from(value: Option<&serde_json::Value>) -> Vec<u32> {
    let Some(text) = value.and_then(serde_json::Value::as_str) else { return Vec::new() };
    text.split('+').filter_map(|name| modifier_keysym(name.trim()).ok()).collect()
}

/// The names of the buttons a mask says are down.
fn buttons_down(mask: u16) -> Vec<u8> {
    (1..=9u8).filter(|button| mask & x_button_mask(*button) != 0).collect()
}

/// The names of the modifiers a mask says are held.
fn modifiers_down(mask: u16) -> Vec<&'static str> {
    let mut down = Vec::new();
    if mask & 0x0001 != 0 {
        down.push("shift");
    }
    if mask & 0x0002 != 0 {
        down.push("lock");
    }
    if mask & 0x0004 != 0 {
        down.push("ctrl");
    }
    if mask & 0x0008 != 0 {
        down.push("alt");
    }
    if mask & 0x0040 != 0 {
        down.push("super");
    }
    down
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

fn string_field(arguments: &serde_json::Value, name: &str) -> Result<String, ToolError> {
    arguments
        .get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::new("display", format!("{name} is required")))
}

fn integer_field(value: &serde_json::Value, name: &str) -> Option<i64> {
    match value.get(name)? {
        serde_json::Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

fn bool_field(value: &serde_json::Value, name: &str) -> Option<bool> {
    value.get(name).and_then(serde_json::Value::as_bool)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key the tool can name must be one the session's screen can actually send.
    ///
    /// A name in this table with no keycode in the layout is injected, dropped by
    /// `InputHandle::key`, and reported as `sent`: the model believes it pressed a key that never
    /// existed. Found live — a model reached for the keypad on a calculator
    /// (`["5","9","KP_Multiply","1","2","0","KP_Enter"]`) and got "not a key this tool knows"
    /// because the keypad was not in the table at all.
    #[test]
    fn every_named_key_has_a_keycode_on_the_server() {
        for name in [
            "Return", "Enter", "KP_Enter", "Tab", "Backspace", "Escape", "Delete", "space",
            "up", "down", "left", "right", "home", "end", "pageup", "pagedown",
            "F1", "F12", "Num_Lock", "Caps_Lock", "Scroll_Lock",
            "KP_0", "KP_1", "KP_2", "KP_3", "KP_4", "KP_5", "KP_6", "KP_7", "KP_8", "KP_9",
            "KP_Multiply", "KP_Add", "KP_Subtract", "KP_Divide", "KP_Decimal", "KP_Separator",
            "KP_Equal",
            "a", "Z", "0", "9", "*", "+", "-", "/", "=", ".", ",",
        ] {
            assert!(key_keysym(name).is_ok(), "{name} should be a key this tool knows");
        }
    }

    /// The keypad, spelled the way a model spells it — case-insensitively, and by its X11 names.
    #[test]
    fn the_keypad_names_resolve_to_their_keysyms() {
        assert_eq!(key_keysym("KP_Multiply").expect("KP_Multiply"), 0xffaa);
        assert_eq!(key_keysym("kp_enter").expect("kp_enter"), 0xff8d);
        for (name, keysym) in [
            ("KP_0", 0xffb0),
            ("KP_9", 0xffb9),
            ("KP_5", 0xffb5),
            ("KP_Add", 0xffab),
            ("KP_Subtract", 0xffad),
            ("KP_Divide", 0xffaf),
            ("KP_Decimal", 0xffae),
            ("KP_Equal", 0xffbd),
        ] {
            assert_eq!(key_keysym(name).expect(name), keysym, "{name}");
        }
        // An unknown key is still refused, and the refusal names the key.
        let error = key_keysym("KP_Nowhere").expect_err("not a key");
        assert!(error.to_string().contains("KP_Nowhere"), "{error}");
    }
}
