//! The key vocabulary the agent's tools speak, as X11 keysyms.
//!
//! A VM viewer sends **keysyms**, not scancodes (`rfb`'s `KeyEvent`), so a tool call like
//! `keyboard { action: "key", keys: "ctrl+shift+t" }` has to become a short sequence of press and
//! release events. That translation is here, as pure functions, so it is testable without a VM, a
//! socket or QEMU — and so the VM tools and the desktop's screen tools can be checked against the
//! same vocabulary rather than drifting apart silently.
//!
//! The vocabulary is the one the desktop's `pointer`/`mouse`/`keyboard` tools use
//! (`harness-display-tools/src/input.rs`): the same named keys, the same modifier names, the same
//! shifted-character rule, and the same honest report of what a keymap cannot type.

/// One key event, in the order it must be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    /// The X11 keysym.
    pub keysym: u32,
    /// Whether this is a press (`true`) or a release.
    pub down: bool,
    /// The **physical** key the viewer pressed: the PC scancode QEMU's extended key event carries
    /// beside the keysym (`None` from a plain `KeyEvent`, or from a caller that only has characters,
    /// like `type_text`).
    ///
    /// It is recorded for the log and **not** used to decide what is typed, and the reason is the
    /// operator's own report: they switch their keyboard between ABNT2 and English at will, so the
    /// physical key means one thing to them and another to the guest — with the host in English and the
    /// guest in ABNT2, injecting the position of `;` types `ç`. The **character** is the invariant, and
    /// [`Layout`] places it on the guest's own layout. (A second reason: QEMU's field is 32 bits and
    /// carries the `E0` prefix for the arrows and the keypad, so reading it as one byte turns `Up` into
    /// keypad `8`.)
    pub scancode: Option<u8>,
}

/// X11 keysyms for the named keys and modifiers.
pub mod keysym {
    /// The Return/Enter key.
    pub const RETURN: u32 = 0xff0d;
    /// Tab.
    pub const TAB: u32 = 0xff09;
    /// Backspace.
    pub const BACKSPACE: u32 = 0xff08;
    /// Escape.
    pub const ESCAPE: u32 = 0xff1b;
    /// Delete.
    pub const DELETE: u32 = 0xffff;
    /// Insert.
    pub const INSERT: u32 = 0xff63;
    /// The left Shift key.
    pub const SHIFT: u32 = 0xffe1;
    /// The left Control key.
    pub const CONTROL: u32 = 0xffe3;
    /// The left Alt key.
    pub const ALT: u32 = 0xffe9;
    /// The left Super/Meta/Windows key.
    pub const SUPER: u32 = 0xffeb;
    /// The menu key.
    pub const MENU: u32 = 0xff67;
    /// Pause/Break.
    pub const PAUSE: u32 = 0xff13;
    /// Caps Lock.
    pub const CAPS_LOCK: u32 = 0xffe5;
}

/// The strokes that press and release one combination: `ctrl+shift+t`, `Return`, `f5`.
///
/// Modifiers are pressed in the order written and released in reverse, which is what a person's
/// fingers do and what a guest's keymap expects.
pub fn combination(text: &str) -> Result<Vec<KeyStroke>, String> {
    let parts: Vec<&str> = text.split('+').map(str::trim).filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err(format!("{text:?} is not a key or combination"));
    }
    let (modifiers, key) = parts.split_at(parts.len() - 1);
    let mut modifier_keysyms = Vec::with_capacity(modifiers.len());
    for name in modifiers {
        modifier_keysyms.push(modifier(name)?);
    }
    let key = named(key[0]).ok_or_else(|| format!("{:?} is not a key this tool knows", key[0]))?;
    let mut strokes = Vec::with_capacity(modifier_keysyms.len() * 2 + 2);
    for modifier in &modifier_keysyms {
        strokes.push(KeyStroke { keysym: *modifier, down: true, scancode: None });
    }
    strokes.push(KeyStroke { keysym: key, down: true, scancode: None });
    strokes.push(KeyStroke { keysym: key, down: false, scancode: None });
    for modifier in modifier_keysyms.iter().rev() {
        strokes.push(KeyStroke { keysym: *modifier, down: false, scancode: None });
    }
    Ok(strokes)
}

/// The keysym for a named key (case-insensitive), or `None` when the name means nothing here.
pub fn named(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "return" | "enter" => keysym::RETURN,
        "tab" => keysym::TAB,
        "backspace" => keysym::BACKSPACE,
        "escape" | "esc" => keysym::ESCAPE,
        "delete" | "del" => keysym::DELETE,
        "insert" | "ins" => keysym::INSERT,
        "space" => 0x0020,
        "up" => 0xff52,
        "down" => 0xff54,
        "left" => 0xff51,
        "right" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "prior" => 0xff55,
        "pagedown" | "next" => 0xff56,
        "menu" => keysym::MENU,
        "pause" => keysym::PAUSE,
        "capslock" | "caps_lock" => keysym::CAPS_LOCK,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        // A single character names itself: "a", "7", ","
        _ => return single_char(&lower),
    };
    Some(named)
}

/// The modifier a name means (`ctrl` → Control_L, …), or a sentence naming the ones we know.
pub fn modifier(name: &str) -> Result<u32, String> {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Ok(keysym::CONTROL),
        "shift" => Ok(keysym::SHIFT),
        "alt" | "mod1" => Ok(keysym::ALT),
        "super" | "meta" | "win" | "mod4" => Ok(keysym::SUPER),
        other => Err(format!("{other:?} is not a modifier this tool knows (ctrl, shift, alt, super)")),
    }
}

/// One character as a keysym, when X11's Latin-1 layout has one.
///
/// This is the same rule X11 itself uses: for the printable Latin-1 range the keysym **is** the code
/// point. Anything else (CJK, emoji) has no keysym this vocabulary can send, and the caller is told
/// so rather than being sent a wrong key.
pub fn for_char(character: char) -> Option<u32> {
    let code = character as u32;
    match code {
        0x20..=0x7e | 0xa0..=0xff => Some(code),
        _ => None,
    }
}

/// Whether typing this character needs Shift held (an uppercase letter or a shifted symbol).
pub fn needs_shift(character: char) -> bool {
    matches!(character, 'A'..='Z') || "!@#$%^&*()_+{}|:\"<>?~".contains(character)
}

/// A character name for a single-character key name (`"a"`, `"7"`), uppercase accepted.
fn single_char(name: &str) -> Option<u32> {
    let mut characters = name.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    for_char(character)
}

/// The strokes that type `text`, plus the characters no keysym can deliver.
///
/// A shifted character is typed the way a person types it: Shift down, the key, Shift up. The
/// returned list is what the caller must send **in order**; `untypeable` is what to report honestly
/// instead of typing something else.
pub fn type_text(text: &str) -> (Vec<KeyStroke>, Vec<char>) {
    let mut strokes = Vec::new();
    let mut untypeable = Vec::new();
    for character in text.chars() {
        let Some(keysym) = for_char(character) else {
            untypeable.push(character);
            continue;
        };
        let shifted = needs_shift(character);
        if shifted {
            strokes.push(KeyStroke { keysym: keysym::SHIFT, down: true, scancode: None });
        }
        strokes.push(KeyStroke { keysym, down: true, scancode: None });
        strokes.push(KeyStroke { keysym, down: false, scancode: None });
        if shifted {
            strokes.push(KeyStroke { keysym: keysym::SHIFT, down: false, scancode: None });
        }
    }
    (strokes, untypeable)
}

/// The bytes a **terminal line** sends for one named key or combination, in this module's vocabulary.
///
/// A serial console is not a screen: there is no keymap and no scancode, only the bytes a terminal
/// writes into the tty (`specs/vm-console-specs.md` §7.2). This is the other half of [`combination`]:
/// the same names — `ctrl+c`, `up`, `f5`, `enter` — as the bytes, so an agent driving an installer's
/// menu does not have to inline control characters, which models emit unreliably.
///
/// The rules a terminal follows, and nothing beyond them:
///
/// * `ctrl` maps a letter or one of `@ [ \ ] ^ _ ?` to its control byte (`ctrl+c` = `0x03`), and
///   `alt` is the `ESC` prefix a Meta key sends (`alt+f` = `ESC f`).
/// * A named key is the sequence xterm sends: `up` = `ESC [ A`, `delete` = `ESC [ 3 ~`, `f5` =
///   `ESC [ 15 ~`, and so on. `backspace` is `DEL` (`0x7f`), which is what a getty expects —
///   `ctrl+h` is the `0x08` some guests want instead.
/// * `shift` means nothing on a line except for `shift+tab`, which is the one key whose shifted form
///   is a different sequence (`ESC [ Z`). Any other shifted key is refused rather than guessed: a
///   terminal sends the character, and `shift+a` is `A`, not a modifier.
/// * A single printable character names itself.
pub fn tty_bytes(text: &str) -> Result<Vec<u8>, String> {
    let parts: Vec<&str> = text.split('+').map(str::trim).filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err(format!("{text:?} is not a key a serial console can send"));
    }
    let (modifiers, key) = parts.split_at(parts.len() - 1);
    let mut control = false;
    let mut alt = false;
    let mut shift = false;
    for name in modifiers {
        match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => control = true,
            "alt" | "meta" | "mod1" => alt = true,
            "shift" => shift = true,
            other => {
                return Err(format!(
                    "{other:?} is not a modifier a serial console sends (ctrl, alt, and shift only for Tab)"
                ))
            }
        }
    }
    let key = key[0];
    let mut bytes = Vec::new();
    if shift {
        if !key.eq_ignore_ascii_case("tab") {
            return Err(format!(
                "shift+{key} is not a sequence a terminal sends: a line carries the *character* a key \
                 produces, so name that (`A`, `!`) rather than a modifier"
            ));
        }
        bytes.extend_from_slice(b"\x1b[Z");
    } else if control {
        bytes.push(control_byte(key).ok_or_else(|| format!("{key:?} has no control character"))?);
    } else {
        bytes.extend_from_slice(&plain_bytes(key).ok_or_else(|| {
            format!("{key:?} is not a key a serial console can send (a character, `enter`, `tab`, an arrow, `f1`…)")
        })?);
    }
    if alt {
        bytes.insert(0, 0x1b);
    }
    Ok(bytes)
}

/// The control byte `ctrl+<key>` sends, or `None` when the key has none.
fn control_byte(key: &str) -> Option<u8> {
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        // The ASCII rule, as a terminal implements it: `@` is 0, `A`..`Z` are 1..26, and the six
        // punctuation keys between `Z` and `a` are 27..31 — except `?`, which is 127 (DEL).
        "space" | "@" => Some(0x00),
        "[" => Some(0x1b),
        "\\" => Some(0x1c),
        "]" => Some(0x1d),
        "^" => Some(0x1e),
        "_" => Some(0x1f),
        "?" => Some(0x7f),
        _ => {
            let mut characters = lower.chars();
            let character = characters.next()?;
            if characters.next().is_some() || !character.is_ascii_lowercase() {
                return None;
            }
            Some(character as u8 - b'a' + 1)
        }
    }
}

/// The bytes a named key (or a printable character) sends on a terminal line.
fn plain_bytes(key: &str) -> Option<Vec<u8>> {
    let lower = key.to_ascii_lowercase();
    let sequence: &[u8] = match lower.as_str() {
        // A line's newline is CR (`ICRNL`): this is the measured defect the console spec fixes (§1.3).
        "return" | "enter" => b"\r",
        "tab" => b"\t",
        "backspace" => b"\x7f",
        "escape" | "esc" => b"\x1b",
        "space" => b" ",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "insert" | "ins" => b"\x1b[2~",
        "delete" | "del" => b"\x1b[3~",
        "pageup" | "prior" => b"\x1b[5~",
        "pagedown" | "next" => b"\x1b[6~",
        "f1" => b"\x1bOP",
        "f2" => b"\x1bOQ",
        "f3" => b"\x1bOR",
        "f4" => b"\x1bOS",
        "f5" => b"\x1b[15~",
        "f6" => b"\x1b[17~",
        "f7" => b"\x1b[18~",
        "f8" => b"\x1b[19~",
        "f9" => b"\x1b[20~",
        "f10" => b"\x1b[21~",
        "f11" => b"\x1b[23~",
        "f12" => b"\x1b[24~",
        _ => {
            let mut characters = key.chars();
            let character = characters.next()?;
            if characters.next().is_some() || !character.is_ascii_graphic() && character != ' ' {
                return None;
            }
            return Some(vec![character as u8]);
        }
    };
    Some(sequence.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serial_console_gets_the_bytes_a_terminal_sends() {
        // The vocabulary an agent needs to drive an installer's menu without inlining raw control
        // bytes: the combination names become the bytes a terminal writes into the tty.
        assert_eq!(tty_bytes("ctrl+c").unwrap(), vec![0x03], "the interrupt a menu is left with");
        assert_eq!(tty_bytes("Ctrl+D").unwrap(), vec![0x04], "case does not matter");
        assert_eq!(tty_bytes("ctrl+[").unwrap(), vec![0x1b], "which is also Escape");
        assert_eq!(tty_bytes("alt+f").unwrap(), b"\x1bf", "Meta is the ESC prefix");
        assert_eq!(tty_bytes("enter").unwrap(), b"\r", "a line submits on CR, not LF");
        assert_eq!(tty_bytes("tab").unwrap(), b"\t");
        assert_eq!(tty_bytes("shift+tab").unwrap(), b"\x1b[Z", "the one shifted key with its own sequence");
        assert_eq!(tty_bytes("backspace").unwrap(), vec![0x7f], "what a getty expects");
        assert_eq!(tty_bytes("ctrl+h").unwrap(), vec![0x08], "the other backspace, asked for by name");
        assert_eq!(tty_bytes("up").unwrap(), b"\x1b[A");
        assert_eq!(tty_bytes("pageup").unwrap(), b"\x1b[5~", "and its xterm spelling");
        assert_eq!(tty_bytes("f5").unwrap(), b"\x1b[15~", "F1-F4 are SS3, F5 onwards are CSI");
        assert_eq!(tty_bytes("f1").unwrap(), b"\x1bOP");
        assert_eq!(tty_bytes("y").unwrap(), b"y", "and a character is itself");
        assert_eq!(tty_bytes("Y").unwrap(), b"Y", "shift is already in the character");

        // What a line cannot carry is refused by name rather than guessed at.
        let err = tty_bytes("shift+a").unwrap_err();
        assert!(err.contains("shift+a"), "{err}");
        assert!(tty_bytes("ctrl+up").unwrap_err().contains("control character"));
        assert!(tty_bytes("super+l").unwrap_err().contains("not a modifier"));
        assert!(tty_bytes("f13").unwrap_err().contains("not a key"));
        assert!(tty_bytes("").unwrap_err().contains("not a key"));
    }

    #[test]
    fn the_guests_layout_decides_where_a_character_lives() {
        // The operator's two reports, and the design that answers both. They type `;` on an **ABNT2**
        // keyboard and the guest showed `ç`; `/` arrived as `;`. Both are the same mistake — a
        // character placed where the **US** layout keeps it — and the guest is the one whose layout
        // decides. (Their own keyboard switches between ABNT2 and English, so the physical key cannot
        // be the answer either: with the host in English, the `;` key is at the US position.)
        let directory = std::path::Path::new("/usr/share/qemu/keymaps");
        if !directory.join("pt-br").exists() {
            eprintln!("skipping: this host has no QEMU `pt-br` keymap");
            return;
        }
        let abnt2 = Layout::load("pt-br", directory);
        // `;` → ABNT2's position for it, which QEMU names after the US key that sits there.
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0x3b, down: true, scancode: None }], &abnt2);
        assert!(unknown.is_empty());
        assert_eq!(codes, vec![("slash", true)], "ABNT2's `;`");
        // `/` → the Brazilian extra key, QEMU's `ro`: the position that was missing from our table, and
        // so fell through to the US table and typed `;` instead.
        let (codes, _) = qcodes(&[KeyStroke { keysym: 0x2f, down: true, scancode: None }], &abnt2);
        assert_eq!(codes, vec![("ro", true)], "ABNT2's `/`");
        // `ç` → the position right of `L`.
        let (codes, _) = qcodes(&[KeyStroke { keysym: 0xe7, down: true, scancode: None }], &abnt2);
        assert_eq!(codes, vec![("semicolon", true)], "ABNT2's `ç`");

        // The **same keysyms** on a US guest keep the US positions: one character, two layouts, two
        // answers — which is why the machine has to declare its layout.
        let us = Layout::en_us();
        assert_eq!(qcodes(&[KeyStroke { keysym: 0x3b, down: true, scancode: None }], &us).0, vec![("semicolon", true)]);
        assert_eq!(qcodes(&[KeyStroke { keysym: 0x2f, down: true, scancode: None }], &us).0, vec![("slash", true)]);

        // The **AltGr** characters, which is what `~` is on ABNT2 (`asciitilde 0x28 altgr`): the layout
        // says where the character lives, the viewer's browser holds AltGr, and the guest's own layout
        // turns that position into the character. An AltGr row used to be dropped, so `~` fell through to
        // the *US* table and arrived as `"`.
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0x7e, down: true, scancode: None }], &abnt2);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(codes, vec![("apostrophe", true)], "ABNT2's `~`, behind AltGr");
        // Where a character has both a shifted row and an AltGr one, the **shifted** row wins: `{` is
        // `shift`+`[` on ABNT2 as well as `altgr`+`8`, and the position must be the one being held. The
        // position is `0x1b` — QEMU's `bracket_right` — because ABNT2's `[`/`{` sits where the US layout
        // keeps `]`: the qcode names a *position*, and this is the clearest place to see it.
        let (codes, _) = qcodes(&[KeyStroke { keysym: 0x7b /* { */, down: true, scancode: None }], &abnt2);
        assert_eq!(codes, vec![("bracket_right", true)], "ABNT2's brace, behind Shift");
        // AltGr itself: the keysym the browser sends for it becomes the guest's right-alt.
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0xfe03 /* ISO_Level3_Shift */, down: true, scancode: None }], &abnt2);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(codes, vec![("alt_r", true)], "the viewer's AltGr reaches the guest's");

        // A key no layout file names (an arrow) falls back to the static table, which is
        // position-identical everywhere.
        assert_eq!(qcodes(&[KeyStroke { keysym: 0xff52 /* Up */, down: true, scancode: None }], &abnt2).0, vec![("up", true)]);
    }

    #[test]
    fn an_abnt2_guest_gets_the_character_it_was_asked_for() {
        // The operator's two reports, answered from QEMU's own `pt-br` keymap rather than from a table
        // of ours: `;` is at position `0x35` (US `slash`) and `/` is the Brazilian extra key at `0x73`
        // (QEMU's `ro`). A shortcut that treats the *physical* key as the answer works only while the
        // operator's layout matches the guest's — and the operator switches between ABNT2 and English,
        // so it does not. The character is the invariant and the **guest's** layout places it.
        let directory = std::path::Path::new("/usr/share/qemu/keymaps");
        if !directory.join("pt-br").exists() {
            eprintln!("skipping: this host has no QEMU `pt-br` keymap to load");
            return;
        }
        let abnt2 = Layout::load("pt-br", directory);
        assert!(abnt2.knows(0x3b), "the layout has `;`");
        // `;` → the position ABNT2 keeps it on, named `slash` after the US key that sits there.
        assert_eq!(abnt2.qcode(0x3b), Some("slash"), "ABNT2's `;`");
        // `/` → the extra ABNT key, which QEMU calls `ro`. This is the case that was broken: without
        // 0x73 in the table the lookup found nothing and the US `slash` position typed `;` instead.
        assert_eq!(abnt2.qcode(0x2f), Some("ro"), "ABNT2's `/` is the extra ABNT key");
        // `ç` → the position right of `L`.
        assert_eq!(abnt2.qcode(0xe7), Some("semicolon"), "ABNT2's `ç`");
        // `:` needs shift, and the caller sends it: what matters here is the position.
        assert_eq!(abnt2.qcode(0x3a), Some("slash"), "ABNT2's `:` is Shift+;");
        // A character the layout does not have is reported rather than guessed at.
        assert!(!abnt2.knows(0x1000174), "a keysym no keyboard here types");

        // The US layout, loaded the same way, keeps `;` where it is: the *same* keysym, a different
        // position — which is exactly why the guest's layout has to be known.
        let us = Layout::load("en-us", directory);
        assert_eq!(us.qcode(0x3b), Some("semicolon"), "US `;`");
        assert_eq!(us.qcode(0x2f), Some("slash"), "US `/`");
    }

    #[test]
    fn every_key_a_brazilian_keyboard_has_is_in_the_position_table() {
        // The class of bug behind the operator's second report: a position the guest's layout can
        // produce, missing from our table, silently falls back to the US keysym table — a wrong
        // character with no error anywhere. Every scancode QEMU's `pt-br` keymap names must therefore
        // have a qcode, apart from the keys this emulated keyboard does not have (the E0-prefixed
        // XF86/Sun/Japanese ones, which are beyond a PC keyboard's eight-bit scancode).
        let directory = std::path::Path::new("/usr/share/qemu/keymaps");
        if !directory.join("pt-br").exists() {
            eprintln!("skipping: this host has no QEMU `pt-br` keymap");
            return;
        }
        let text = std::fs::read_to_string(directory.join("pt-br")).expect("the keymap");
        let mut missing = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(_name), Some(scancode)) = (parts.next(), parts.next()) else { continue };
            let Ok(scancode) = u8::from_str_radix(scancode.trim_start_matches("0x"), 16) else { continue };
            // Up to 0x58 is the classic PS/2 set this emulated keyboard has; 0x73 is the ABNT extra key.
            if scancode > 0x58 && scancode != 0x73 {
                continue;
            }
            if qcode_for_scancode(scancode).is_none() {
                missing.push(format!("0x{scancode:02x}"));
            }
        }
        missing.sort();
        missing.dedup();
        assert!(missing.is_empty(), "positions the guest can press that we cannot inject: {missing:?}");
    }

    #[test]
    fn a_viewer_whose_keyboard_is_not_us_is_noticed() {
        // The hint that would have saved two round-trips: the extended event's keysym and scancode
        // together say what the *viewer's* layout is doing. On a US keyboard `;` is at `0x27`; an ABNT2
        // keyboard sends `;` from `0x35`, so the machine that declares `en-us` is translating through the
        // wrong layout — which is exactly the operator's `;`→`ç`, `ç`→nothing, `~`→nothing, `[`→`` ` ``.
        assert!(!viewer_is_not_us(0x3b, Some(0x27)), "a US `;` agrees with itself");
        assert!(viewer_is_not_us(0x3b, Some(0x35)), "an ABNT2 `;` does not");
        assert!(viewer_is_not_us(0x2f, Some(0x73)), "nor an ABNT2 `/` (the extra ABNT key)");
        assert!(!viewer_is_not_us(0x3b, None), "no scancode, no claim");
        assert!(!viewer_is_not_us(0xff52, Some(0x48)), "an arrow says nothing about the layout");
    }

    #[test]
    fn a_dead_key_is_a_position_the_guest_can_read() {
        // The operator's *"~ does not work"*, and the half of it no layout can fix: a browser has no
        // keysym for a dead key (`evt.key` is `"Dead"`), so noVNC sends QEMU's extended key event with
        // `keysym = keysym || 0` and the physical key beside it. `~`, `^` and `´` are dead keys on an
        // ABNT2 keyboard, so what arrives is a position with no character attached — and that is enough:
        // a dead key is a *key*, and the guest's own layout gives it its meaning.
        let us = Layout::en_us();
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0, down: true, scancode: Some(0x28) }], &us);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(codes, vec![("apostrophe", true)], "the dead key's own position");
        // …and its release, so the key does not stay down in the guest while the next one is typed.
        let (codes, _) = qcodes(&[KeyStroke { keysym: 0, down: false, scancode: Some(0x28) }], &us);
        assert_eq!(codes, vec![("apostrophe", false)]);
        // A keysym-less stroke with no position at all is reported rather than invented.
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0, down: true, scancode: None }], &us);
        assert!(codes.is_empty() && unknown == vec![0]);
    }

    #[test]
    fn numlock_and_the_keypad_are_reachable() {
        // *"numlock does not work"*: neither the lock key nor a single keypad key had a qcode, so the
        // keypad did nothing at all and NumLock had nothing to govern.
        let us = Layout::en_us();
        for (keysym, qcode) in [
            (0xff7f, "num_lock"),
            (0xffb7, "kp_7"),
            (0xffb0, "kp_0"),
            (0xffab, "kp_add"),
            (0xffad, "kp_subtract"),
            (0xffaa, "kp_multiply"),
            (0xffaf, "kp_divide"),
            (0xffae, "kp_decimal"),
            (0xff8d, "kp_enter"),
            // …and what the keypad sends while the viewer's NumLock is off.
            (0xff97, "up"),
            (0xff95, "home"),
            (0xff9d, "pgdn"),
        ] {
            let (codes, unknown) = qcodes(&[KeyStroke { keysym, down: true, scancode: None }], &us);
            assert_eq!(codes, vec![(qcode, true)], "0x{keysym:04x}");
            assert!(unknown.is_empty());
        }

        // With the physical key known, the **position** is injected for the keypad, so the *guest's*
        // NumLock decides whether keypad-7 is a `7` or a `Home` — not the operator's, and not a layout.
        let keypad7 = KeyStroke { keysym: 0xffb7, down: true, scancode: Some(0x47) };
        assert_eq!(qcodes(&[keypad7], &Layout::en_us()).0, vec![("kp_7", true)]);
        // Even when the keysym says "Home" (the viewer's NumLock is off), the guest gets the *keypad*
        // position and makes its own mind up.
        let navigation = KeyStroke { keysym: 0xff95, down: true, scancode: Some(0x47) };
        assert_eq!(qcodes(&[navigation], &Layout::en_us()).0, vec![("kp_7", true)]);
        // A key that is not the keypad keeps the character path.
        let shift7 = KeyStroke { keysym: 0x26, down: true, scancode: Some(0x09) };
        assert_eq!(qcodes(&[shift7], &Layout::en_us()).0, vec![("7", true)]);
    }

    #[test]
    fn the_position_table_is_qemus_own() {
        // **The review, pinned.** Every entry is QEMU's own answer for that position, taken from
        // keycodemapdb's `data/keymaps.csv` — the table QEMU generates its `qcode ↔ scancode` maps from
        // — by joining `AT set1 keycode` to `QEMU QKeyCode`. It is vendored here so a normal test run
        // needs no network and no host files, and so any future edit to the runtime table has to face
        // the upstream one. Reading it back is also what found `asterisk` (the keypad `*`), the missing
        // ABNT key `0x73`/`ro`, the keypad, `dot`, the function keys and the 102nd key.
        const UPSTREAM: &[(u8, &str)] = &[
        (0x01, "esc"),
        (0x02, "1"),
        (0x03, "2"),
        (0x04, "3"),
        (0x05, "4"),
        (0x06, "5"),
        (0x07, "6"),
        (0x08, "7"),
        (0x09, "8"),
        (0x0a, "9"),
        (0x0b, "0"),
        (0x0c, "minus"),
        (0x0d, "equal"),
        (0x0e, "backspace"),
        (0x0f, "tab"),
        (0x10, "q"),
        (0x11, "w"),
        (0x12, "e"),
        (0x13, "r"),
        (0x14, "t"),
        (0x15, "y"),
        (0x16, "u"),
        (0x17, "i"),
        (0x18, "o"),
        (0x19, "p"),
        (0x1a, "bracket_left"),
        (0x1b, "bracket_right"),
        (0x1c, "ret"),
        (0x1d, "ctrl"),
        (0x1e, "a"),
        (0x1f, "s"),
        (0x20, "d"),
        (0x21, "f"),
        (0x22, "g"),
        (0x23, "h"),
        (0x24, "j"),
        (0x25, "k"),
        (0x26, "l"),
        (0x27, "semicolon"),
        (0x28, "apostrophe"),
        (0x29, "grave_accent"),
        (0x2a, "shift"),
        (0x2b, "backslash"),
        (0x2c, "z"),
        (0x2d, "x"),
        (0x2e, "c"),
        (0x2f, "v"),
        (0x30, "b"),
        (0x31, "n"),
        (0x32, "m"),
        (0x33, "comma"),
        (0x34, "dot"),
        (0x35, "slash"),
        (0x36, "shift_r"),
        (0x37, "asterisk"),  // the keypad `*`; QEMU names the AT position `asterisk`
        (0x38, "alt"),
        (0x39, "spc"),
        (0x3a, "caps_lock"),
        (0x3b, "f1"),
        (0x3c, "f2"),
        (0x3d, "f3"),
        (0x3e, "f4"),
        (0x3f, "f5"),
        (0x40, "f6"),
        (0x41, "f7"),
        (0x42, "f8"),
        (0x43, "f9"),
        (0x44, "f10"),
        (0x45, "num_lock"),
        (0x46, "scroll_lock"),
        (0x47, "kp_7"),
        (0x48, "kp_8"),
        (0x49, "kp_9"),
        (0x4a, "kp_subtract"),
        (0x4b, "kp_4"),
        (0x4c, "kp_5"),
        (0x4d, "kp_6"),
        (0x4e, "kp_add"),
        (0x4f, "kp_1"),
        (0x50, "kp_2"),
        (0x51, "kp_3"),
        (0x52, "kp_0"),
        (0x53, "kp_decimal"),
        (0x54, "print"),
        (0x55, "f16"),
        (0x56, "less"),  // the 102nd key (`<>` on European keyboards)
        (0x57, "f11"),
        (0x58, "f12"),
        (0x73, "ro"),  // the Brazilian ABNT extra key (`/?°`), which no US layout has
        ];
        assert_eq!(SCANCODE_QCODES, UPSTREAM, "the runtime table must be QEMU's own");
    }

    #[test]
    fn a_combination_presses_modifiers_first_and_releases_them_last() {
        let strokes = combination("ctrl+shift+t").expect("a combination");
        assert_eq!(
            strokes,
            vec![
                KeyStroke { keysym: keysym::CONTROL, down: true, scancode: None },
                KeyStroke { keysym: keysym::SHIFT, down: true, scancode: None },
                KeyStroke { keysym: 0x0074, down: true, scancode: None },
                KeyStroke { keysym: 0x0074, down: false, scancode: None },
                KeyStroke { keysym: keysym::SHIFT, down: false, scancode: None },
                KeyStroke { keysym: keysym::CONTROL, down: false, scancode: None },
            ],
            "the release order is the reverse of the press order"
        );
    }

    #[test]
    fn named_keys_and_single_characters_resolve() {
        assert_eq!(combination("Return").expect("a key"), vec![
            KeyStroke { keysym: keysym::RETURN, down: true, scancode: None },
            KeyStroke { keysym: keysym::RETURN, down: false, scancode: None },
        ]);
        assert_eq!(named("F5"), Some(0xffc2), "function keys are case-insensitive");
        assert_eq!(named("a"), Some(0x61));
        assert_eq!(named("A"), Some(0x61), "a name is case-insensitive, like the desktop tools'");
        assert_eq!(for_char('A'), Some(0x41), "while the *character* keeps its own keysym");
        assert_eq!(named("nonsense"), None, "a multi-character non-name resolves to nothing");
        assert!(combination("ctrl+nonsense").is_err());
        assert!(combination("hyper+x").is_err(), "an unknown modifier is a sentence, not a guess");
        assert!(combination("   ").is_err());
    }

    #[test]
    fn typing_holds_shift_for_the_shifted_level_only() {
        let (strokes, untypeable) = type_text("Hi 7!");
        assert!(untypeable.is_empty(), "ASCII is typeable");
        assert_eq!(
            strokes,
            vec![
                KeyStroke { keysym: keysym::SHIFT, down: true, scancode: None },
                KeyStroke { keysym: 0x0048, down: true, scancode: None },
                KeyStroke { keysym: 0x0048, down: false, scancode: None },
                KeyStroke { keysym: keysym::SHIFT, down: false, scancode: None },
                KeyStroke { keysym: 0x0069, down: true, scancode: None },
                KeyStroke { keysym: 0x0069, down: false, scancode: None },
                KeyStroke { keysym: 0x0020, down: true, scancode: None },
                KeyStroke { keysym: 0x0020, down: false, scancode: None },
                KeyStroke { keysym: 0x0037, down: true, scancode: None },
                KeyStroke { keysym: 0x0037, down: false, scancode: None },
                KeyStroke { keysym: keysym::SHIFT, down: true, scancode: None },
                KeyStroke { keysym: 0x0021, down: true, scancode: None },
                KeyStroke { keysym: 0x0021, down: false, scancode: None },
                KeyStroke { keysym: keysym::SHIFT, down: false, scancode: None },
            ]
        );
    }

    #[test]
    fn a_keymap_that_cannot_type_a_character_says_so() {
        // The letter e with an acute is inside Latin-1 (typeable); an emoji is not.
        let (strokes, untypeable) = type_text("é🙂");
        assert_eq!(untypeable, vec!['🙂'], "the character no keysym can deliver is reported");
        assert_eq!(strokes.len(), 2, "the typeable one is still typed");
        assert_eq!(strokes[0].keysym, 0xe9);
    }

    #[test]
    fn the_shifted_symbol_set_matches_the_desktop_tools() {
        // The same set `harness-display-tools` shifts: if one grows, this test should fail with it.
        for character in "!@#$%^&*()_+{}|:\"<>?~".chars() {
            assert!(needs_shift(character), "{character} is a shifted symbol");
        }
        for character in "abc123 -=".chars() {
            assert!(!needs_shift(character), "{character} is not shifted");
        }
    }
}

/// The **keysym names** a keymap file uses, and the numbers they mean.
///
/// A layout file (`/usr/share/qemu/keymaps/<layout>`, the data `-k` and QEMU's own VNC path use) names
/// keysyms rather than numbering them, and the harness works in numbers, so this is the bridge. It holds
/// the keys a keyboard can produce — the printable range, Latin-1, the dead keys and the ordinary named
/// keys — which is what typing needs; function keys and modifiers are handled by the static table above.
///
/// Generated from X11's `keysymdef.h`, filtered to the names QEMU's layouts actually use.
const KEYSYM_NAMES: &[(&str, u32)] = &[
    ("0", 0x30),
    ("1", 0x31),
    ("2", 0x32),
    ("3", 0x33),
    ("4", 0x34),
    ("5", 0x35),
    ("6", 0x36),
    ("7", 0x37),
    ("8", 0x38),
    ("9", 0x39),
    ("A", 0x41),
    ("AE", 0xc6),
    ("Aacute", 0xc1),
    ("Acircumflex", 0xc2),
    ("Adiaeresis", 0xc4),
    ("Agrave", 0xc0),
    ("Alt_L", 0xffe9),
    ("Alt_R", 0xffea),
    ("Amacron", 0x3c0),
    ("Aogonek", 0x1a1),
    ("Arabic_ain", 0x5d9),
    ("Arabic_alef", 0x5c7),
    ("Arabic_alefmaksura", 0x5e9),
    ("Arabic_beh", 0x5c8),
    ("Arabic_comma", 0x5ac),
    ("Arabic_dad", 0x5d6),
    ("Arabic_dal", 0x5cf),
    ("Arabic_damma", 0x5ef),
    ("Arabic_dammatan", 0x5ec),
    ("Arabic_fatha", 0x5ee),
    ("Arabic_fathatan", 0x5eb),
    ("Arabic_feh", 0x5e1),
    ("Arabic_ghain", 0x5da),
    ("Arabic_ha", 0x5e7),
    ("Arabic_hah", 0x5cd),
    ("Arabic_hamza", 0x5c1),
    ("Arabic_hamzaonalef", 0x5c3),
    ("Arabic_hamzaonwaw", 0x5c4),
    ("Arabic_hamzaonyeh", 0x5c6),
    ("Arabic_hamzaunderalef", 0x5c5),
    ("Arabic_jeem", 0x5cc),
    ("Arabic_kaf", 0x5e3),
    ("Arabic_kasra", 0x5f0),
    ("Arabic_kasratan", 0x5ed),
    ("Arabic_khah", 0x5ce),
    ("Arabic_lam", 0x5e4),
    ("Arabic_maddaonalef", 0x5c2),
    ("Arabic_meem", 0x5e5),
    ("Arabic_noon", 0x5e6),
    ("Arabic_qaf", 0x5e2),
    ("Arabic_question_mark", 0x5bf),
    ("Arabic_ra", 0x5d1),
    ("Arabic_sad", 0x5d5),
    ("Arabic_seen", 0x5d3),
    ("Arabic_semicolon", 0x5bb),
    ("Arabic_shadda", 0x5f1),
    ("Arabic_sheen", 0x5d4),
    ("Arabic_sukun", 0x5f2),
    ("Arabic_tah", 0x5d7),
    ("Arabic_tatweel", 0x5e0),
    ("Arabic_teh", 0x5ca),
    ("Arabic_tehmarbuta", 0x5c9),
    ("Arabic_thal", 0x5d0),
    ("Arabic_theh", 0x5cb),
    ("Arabic_waw", 0x5e8),
    ("Arabic_yeh", 0x5ea),
    ("Arabic_zah", 0x5d8),
    ("Arabic_zain", 0x5d2),
    ("Aring", 0xc5),
    ("B", 0x42),
    ("BackSpace", 0xff08),
    ("C", 0x43),
    ("Cacute", 0x1c6),
    ("Cancel", 0xff69),
    ("Caps_Lock", 0xffe5),
    ("Ccaron", 0x1c8),
    ("Ccedilla", 0xc7),
    ("Control_L", 0xffe3),
    ("Control_R", 0xffe4),
    ("Cyrillic_A", 0x6e1),
    ("Cyrillic_BE", 0x6e2),
    ("Cyrillic_CHE", 0x6fe),
    ("Cyrillic_DE", 0x6e4),
    ("Cyrillic_DZHE", 0x6bf),
    ("Cyrillic_E", 0x6fc),
    ("Cyrillic_EF", 0x6e6),
    ("Cyrillic_EL", 0x6ec),
    ("Cyrillic_EM", 0x6ed),
    ("Cyrillic_EN", 0x6ee),
    ("Cyrillic_ER", 0x6f2),
    ("Cyrillic_ES", 0x6f3),
    ("Cyrillic_GHE", 0x6e7),
    ("Cyrillic_HA", 0x6e8),
    ("Cyrillic_HARDSIGN", 0x6ff),
    ("Cyrillic_I", 0x6e9),
    ("Cyrillic_IE", 0x6e5),
    ("Cyrillic_IO", 0x6b3),
    ("Cyrillic_JE", 0x6b8),
    ("Cyrillic_KA", 0x6eb),
    ("Cyrillic_LJE", 0x6b9),
    ("Cyrillic_NJE", 0x6ba),
    ("Cyrillic_O", 0x6ef),
    ("Cyrillic_PE", 0x6f0),
    ("Cyrillic_SHA", 0x6fb),
    ("Cyrillic_SHCHA", 0x6fd),
    ("Cyrillic_SHORTI", 0x6ea),
    ("Cyrillic_SOFTSIGN", 0x6f8),
    ("Cyrillic_TE", 0x6f4),
    ("Cyrillic_TSE", 0x6e3),
    ("Cyrillic_U", 0x6f5),
    ("Cyrillic_VE", 0x6f7),
    ("Cyrillic_YA", 0x6f1),
    ("Cyrillic_YERU", 0x6f9),
    ("Cyrillic_YU", 0x6e0),
    ("Cyrillic_ZE", 0x6fa),
    ("Cyrillic_ZHE", 0x6f6),
    ("Cyrillic_a", 0x6c1),
    ("Cyrillic_be", 0x6c2),
    ("Cyrillic_che", 0x6de),
    ("Cyrillic_de", 0x6c4),
    ("Cyrillic_dzhe", 0x6af),
    ("Cyrillic_e", 0x6dc),
    ("Cyrillic_ef", 0x6c6),
    ("Cyrillic_el", 0x6cc),
    ("Cyrillic_em", 0x6cd),
    ("Cyrillic_en", 0x6ce),
    ("Cyrillic_er", 0x6d2),
    ("Cyrillic_es", 0x6d3),
    ("Cyrillic_ghe", 0x6c7),
    ("Cyrillic_ha", 0x6c8),
    ("Cyrillic_hardsign", 0x6df),
    ("Cyrillic_i", 0x6c9),
    ("Cyrillic_ie", 0x6c5),
    ("Cyrillic_io", 0x6a3),
    ("Cyrillic_je", 0x6a8),
    ("Cyrillic_ka", 0x6cb),
    ("Cyrillic_lje", 0x6a9),
    ("Cyrillic_nje", 0x6aa),
    ("Cyrillic_o", 0x6cf),
    ("Cyrillic_pe", 0x6d0),
    ("Cyrillic_sha", 0x6db),
    ("Cyrillic_shcha", 0x6dd),
    ("Cyrillic_shorti", 0x6ca),
    ("Cyrillic_softsign", 0x6d8),
    ("Cyrillic_te", 0x6d4),
    ("Cyrillic_tse", 0x6c3),
    ("Cyrillic_u", 0x6d5),
    ("Cyrillic_ve", 0x6d7),
    ("Cyrillic_ya", 0x6d1),
    ("Cyrillic_yeru", 0x6d9),
    ("Cyrillic_yu", 0x6c0),
    ("Cyrillic_ze", 0x6da),
    ("Cyrillic_zhe", 0x6d6),
    ("D", 0x44),
    ("Delete", 0xffff),
    ("Down", 0xff54),
    ("Dstroke", 0x1d0),
    ("E", 0x45),
    ("ENG", 0x3bd),
    ("ETH", 0xd0),
    ("Eabovedot", 0x3cc),
    ("Eacute", 0xc9),
    ("Egrave", 0xc8),
    ("Eisu_toggle", 0xff30),
    ("Emacron", 0x3aa),
    ("End", 0xff57),
    ("Eogonek", 0x1ca),
    ("Escape", 0xff1b),
    ("EuroSign", 0x20ac),
    ("Execute", 0xff62),
    ("F", 0x46),
    ("F1", 0xffbe),
    ("F10", 0xffc7),
    ("F11", 0xffc8),
    ("F12", 0xffc9),
    ("F2", 0xffbf),
    ("F3", 0xffc0),
    ("F4", 0xffc1),
    ("F5", 0xffc2),
    ("F6", 0xffc3),
    ("F7", 0xffc4),
    ("F8", 0xffc5),
    ("F9", 0xffc6),
    ("Find", 0xff68),
    ("G", 0x47),
    ("Gbreve", 0x2ab),
    ("Gcedilla", 0x3ab),
    ("Greek_OMEGA", 0x7d9),
    ("Greek_PI", 0x7d0),
    ("Greek_mu", 0x7ec),
    ("Greek_pi", 0x7f0),
    ("H", 0x48),
    ("Help", 0xff6a),
    ("Henkan_Mode", 0xff23),
    ("Hiragana", 0xff25),
    ("Hiragana_Katakana", 0xff27),
    ("Home", 0xff50),
    ("Hstroke", 0x2a1),
    ("I", 0x49),
    ("ISO_Left_Tab", 0xfe20),
    ("ISO_Level3_Latch", 0xfe04),
    ("ISO_Level3_Shift", 0xfe03),
    ("Iabovedot", 0x2a9),
    ("Iacute", 0xcd),
    ("Icircumflex", 0xce),
    ("Idiaeresis", 0xcf),
    ("Igrave", 0xcc),
    ("Imacron", 0x3cf),
    ("Insert", 0xff63),
    ("Iogonek", 0x3c7),
    ("J", 0x4a),
    ("K", 0x4b),
    ("KP_0", 0xffb0),
    ("KP_1", 0xffb1),
    ("KP_2", 0xffb2),
    ("KP_3", 0xffb3),
    ("KP_4", 0xffb4),
    ("KP_5", 0xffb5),
    ("KP_6", 0xffb6),
    ("KP_7", 0xffb7),
    ("KP_8", 0xffb8),
    ("KP_9", 0xffb9),
    ("KP_Add", 0xffab),
    ("KP_Begin", 0xff9d),
    ("KP_Decimal", 0xffae),
    ("KP_Delete", 0xff9f),
    ("KP_Divide", 0xffaf),
    ("KP_Down", 0xff99),
    ("KP_End", 0xff9c),
    ("KP_Enter", 0xff8d),
    ("KP_Equal", 0xffbd),
    ("KP_Home", 0xff95),
    ("KP_Insert", 0xff9e),
    ("KP_Left", 0xff96),
    ("KP_Multiply", 0xffaa),
    ("KP_Next", 0xff9b),
    ("KP_Prior", 0xff9a),
    ("KP_Right", 0xff98),
    ("KP_Separator", 0xffac),
    ("KP_Subtract", 0xffad),
    ("KP_Up", 0xff97),
    ("Kcedilla", 0x3d3),
    ("L", 0x4c),
    ("Lcedilla", 0x3a6),
    ("Left", 0xff51),
    ("Linefeed", 0xff0a),
    ("Lstroke", 0x1a3),
    ("M", 0x4d),
    ("Macedonia_DSE", 0x6b5),
    ("Macedonia_GJE", 0x6b2),
    ("Macedonia_KJE", 0x6bc),
    ("Macedonia_dse", 0x6a5),
    ("Macedonia_gje", 0x6a2),
    ("Macedonia_kje", 0x6ac),
    ("Menu", 0xff67),
    ("Meta_L", 0xffe7),
    ("Meta_R", 0xffe8),
    ("Mode_switch", 0xff7e),
    ("Muhenkan", 0xff22),
    ("Multi_key", 0xff20),
    ("N", 0x4e),
    ("Nacute", 0x1d1),
    ("Ncedilla", 0x3d1),
    ("Next", 0xff56),
    ("Ntilde", 0xd1),
    ("Num_Lock", 0xff7f),
    ("O", 0x4f),
    ("OE", 0x13bc),
    ("Oacute", 0xd3),
    ("Ocircumflex", 0xd4),
    ("Odiaeresis", 0xd6),
    ("Odoubleacute", 0x1d5),
    ("Ograve", 0xd2),
    ("Omacron", 0x3d2),
    ("Ooblique", 0xd8),
    ("Oslash", 0xd8),
    ("P", 0x50),
    ("Page_Down", 0xff56),
    ("Page_Up", 0xff55),
    ("Pause", 0xff13),
    ("Print", 0xff61),
    ("Prior", 0xff55),
    ("Q", 0x51),
    ("R", 0x52),
    ("Rcedilla", 0x3a3),
    ("Redo", 0xff66),
    ("Return", 0xff0d),
    ("Right", 0xff53),
    ("S", 0x53),
    ("Sacute", 0x1a6),
    ("Scaron", 0x1a9),
    ("Scedilla", 0x1aa),
    ("Scroll_Lock", 0xff14),
    ("Shift_L", 0xffe1),
    ("Shift_R", 0xffe2),
    ("Super_L", 0xffeb),
    ("Super_R", 0xffec),
    ("Sys_Req", 0xff15),
    ("T", 0x54),
    ("THORN", 0xde),
    ("Tab", 0xff09),
    ("Thai_baht", 0xddf),
    ("Thai_bobaimai", 0xdba),
    ("Thai_chochan", 0xda8),
    ("Thai_chochang", 0xdaa),
    ("Thai_choching", 0xda9),
    ("Thai_chochoe", 0xdac),
    ("Thai_dochada", 0xdae),
    ("Thai_dodek", 0xdb4),
    ("Thai_fofa", 0xdbd),
    ("Thai_fofan", 0xdbf),
    ("Thai_hohip", 0xdcb),
    ("Thai_honokhuk", 0xdce),
    ("Thai_khokhai", 0xda2),
    ("Thai_khokhon", 0xda5),
    ("Thai_khokhuat", 0xda3),
    ("Thai_khokhwai", 0xda4),
    ("Thai_khorakhang", 0xda6),
    ("Thai_kokai", 0xda1),
    ("Thai_lakkhangyao", 0xde5),
    ("Thai_lekchet", 0xdf7),
    ("Thai_lekha", 0xdf5),
    ("Thai_lekhok", 0xdf6),
    ("Thai_lekkao", 0xdf9),
    ("Thai_leknung", 0xdf1),
    ("Thai_lekpaet", 0xdf8),
    ("Thai_leksam", 0xdf3),
    ("Thai_leksi", 0xdf4),
    ("Thai_leksong", 0xdf2),
    ("Thai_leksun", 0xdf0),
    ("Thai_lochula", 0xdcc),
    ("Thai_loling", 0xdc5),
    ("Thai_lu", 0xdc6),
    ("Thai_maichattawa", 0xdeb),
    ("Thai_maiek", 0xde8),
    ("Thai_maihanakat", 0xdd1),
    ("Thai_maitaikhu", 0xde7),
    ("Thai_maitho", 0xde9),
    ("Thai_maitri", 0xdea),
    ("Thai_maiyamok", 0xde6),
    ("Thai_moma", 0xdc1),
    ("Thai_ngongu", 0xda7),
    ("Thai_nikhahit", 0xded),
    ("Thai_nonen", 0xdb3),
    ("Thai_nonu", 0xdb9),
    ("Thai_oang", 0xdcd),
    ("Thai_paiyannoi", 0xdcf),
    ("Thai_phinthu", 0xdda),
    ("Thai_phophan", 0xdbe),
    ("Thai_phophung", 0xdbc),
    ("Thai_phosamphao", 0xdc0),
    ("Thai_popla", 0xdbb),
    ("Thai_rorua", 0xdc3),
    ("Thai_ru", 0xdc4),
    ("Thai_saraa", 0xdd0),
    ("Thai_saraaa", 0xdd2),
    ("Thai_saraae", 0xde1),
    ("Thai_saraaimaimalai", 0xde4),
    ("Thai_saraaimaimuan", 0xde3),
    ("Thai_saraam", 0xdd3),
    ("Thai_sarae", 0xde0),
    ("Thai_sarai", 0xdd4),
    ("Thai_saraii", 0xdd5),
    ("Thai_sarao", 0xde2),
    ("Thai_sarau", 0xdd8),
    ("Thai_saraue", 0xdd6),
    ("Thai_sarauee", 0xdd7),
    ("Thai_sarauu", 0xdd9),
    ("Thai_sorusi", 0xdc9),
    ("Thai_sosala", 0xdc8),
    ("Thai_soso", 0xdab),
    ("Thai_sosua", 0xdca),
    ("Thai_thanthakhat", 0xdec),
    ("Thai_thonangmontho", 0xdb1),
    ("Thai_thophuthao", 0xdb2),
    ("Thai_thothahan", 0xdb7),
    ("Thai_thothan", 0xdb0),
    ("Thai_thothong", 0xdb8),
    ("Thai_thothung", 0xdb6),
    ("Thai_topatak", 0xdaf),
    ("Thai_totao", 0xdb5),
    ("Thai_wowaen", 0xdc7),
    ("Thai_yoyak", 0xdc2),
    ("Thai_yoying", 0xdad),
    ("Tslash", 0x3ac),
    ("U", 0x55),
    ("Uacute", 0xda),
    ("Ucircumflex", 0xdb),
    ("Udiaeresis", 0xdc),
    ("Udoubleacute", 0x1db),
    ("Ugrave", 0xd9),
    ("Umacron", 0x3de),
    ("Undo", 0xff65),
    ("Uogonek", 0x3d9),
    ("Up", 0xff52),
    ("V", 0x56),
    ("W", 0x57),
    ("X", 0x58),
    ("Y", 0x59),
    ("Z", 0x5a),
    ("Zabovedot", 0x1af),
    ("Zacute", 0x1ac),
    ("Zcaron", 0x1ae),
    ("Zenkaku_Hankaku", 0xff2a),
    ("a", 0x61),
    ("aacute", 0xe1),
    ("abovedot", 0x1ff),
    ("acircumflex", 0xe2),
    ("acute", 0xb4),
    ("adiaeresis", 0xe4),
    ("ae", 0xe6),
    ("agrave", 0xe0),
    ("amacron", 0x3e0),
    ("ampersand", 0x26),
    ("aogonek", 0x1b1),
    ("apostrophe", 0x27),
    ("aring", 0xe5),
    ("asciicircum", 0x5e),
    ("asciitilde", 0x7e),
    ("asterisk", 0x2a),
    ("at", 0x40),
    ("b", 0x62),
    ("backslash", 0x5c),
    ("bar", 0x7c),
    ("braceleft", 0x7b),
    ("braceright", 0x7d),
    ("bracketleft", 0x5b),
    ("bracketright", 0x5d),
    ("breve", 0x1a2),
    ("brokenbar", 0xa6),
    ("c", 0x63),
    ("cacute", 0x1e6),
    ("caron", 0x1b7),
    ("ccaron", 0x1e8),
    ("ccedilla", 0xe7),
    ("cedilla", 0xb8),
    ("cent", 0xa2),
    ("colon", 0x3a),
    ("comma", 0x2c),
    ("copyright", 0xa9),
    ("currency", 0xa4),
    ("d", 0x64),
    ("dead_abovedot", 0xfe56),
    ("dead_abovering", 0xfe58),
    ("dead_acute", 0xfe51),
    ("dead_belowcomma", 0xfe6e),
    ("dead_belowdot", 0xfe60),
    ("dead_belowmacron", 0xfe68),
    ("dead_breve", 0xfe55),
    ("dead_caron", 0xfe5a),
    ("dead_cedilla", 0xfe5b),
    ("dead_circumflex", 0xfe52),
    ("dead_diaeresis", 0xfe57),
    ("dead_doubleacute", 0xfe59),
    ("dead_grave", 0xfe50),
    ("dead_hook", 0xfe61),
    ("dead_horn", 0xfe62),
    ("dead_macron", 0xfe54),
    ("dead_ogonek", 0xfe5c),
    ("dead_stroke", 0xfe63),
    ("dead_tilde", 0xfe53),
    ("degree", 0xb0),
    ("diaeresis", 0xa8),
    ("division", 0xf7),
    ("dollar", 0x24),
    ("doubleacute", 0x1bd),
    ("doublelowquotemark", 0xafe),
    ("downarrow", 0x8fe),
    ("dstroke", 0x1f0),
    ("e", 0x65),
    ("eabovedot", 0x3ec),
    ("eacute", 0xe9),
    ("ecaron", 0x1ec),
    ("egrave", 0xe8),
    ("ellipsis", 0xaae),
    ("emacron", 0x3ba),
    ("emdash", 0xaa9),
    ("endash", 0xaaa),
    ("eng", 0x3bf),
    ("eogonek", 0x1ea),
    ("equal", 0x3d),
    ("eth", 0xf0),
    ("exclam", 0x21),
    ("exclamdown", 0xa1),
    ("f", 0x66),
    ("fiveeighths", 0xac5),
    ("g", 0x67),
    ("gbreve", 0x2bb),
    ("gcedilla", 0x3bb),
    ("grave", 0x60),
    ("greater", 0x3e),
    ("greaterthanequal", 0x8be),
    ("guillemotleft", 0xab),
    ("guillemotright", 0xbb),
    ("h", 0x68),
    ("horizconnector", 0x8a3),
    ("hstroke", 0x2b1),
    ("hyphen", 0xad),
    ("i", 0x69),
    ("iacute", 0xed),
    ("icircumflex", 0xee),
    ("idiaeresis", 0xef),
    ("idotless", 0x2b9),
    ("igrave", 0xec),
    ("imacron", 0x3ef),
    ("infinity", 0x8c2),
    ("iogonek", 0x3e7),
    ("j", 0x6a),
    ("k", 0x6b),
    ("kcedilla", 0x3f3),
    ("kra", 0x3a2),
    ("l", 0x6c),
    ("lcedilla", 0x3b6),
    ("leftarrow", 0x8fb),
    ("leftdoublequotemark", 0xad2),
    ("leftsinglequotemark", 0xad0),
    ("less", 0x3c),
    ("lessthanequal", 0x8bc),
    ("logicaland", 0x8de),
    ("logicalor", 0x8df),
    ("lstroke", 0x1b3),
    ("m", 0x6d),
    ("macron", 0xaf),
    ("masculine", 0xba),
    ("minus", 0x2d),
    ("mu", 0xb5),
    ("multiply", 0xd7),
    ("n", 0x6e),
    ("nacute", 0x1f1),
    ("ncedilla", 0x3f1),
    ("nobreakspace", 0xa0),
    ("notequal", 0x8bd),
    ("notsign", 0xac),
    ("ntilde", 0xf1),
    ("numbersign", 0x23),
    ("numerosign", 0x6b0),
    ("o", 0x6f),
    ("oacute", 0xf3),
    ("ocircumflex", 0xf4),
    ("odiaeresis", 0xf6),
    ("odoubleacute", 0x1f5),
    ("oe", 0x13bd),
    ("ogonek", 0x1b2),
    ("ograve", 0xf2),
    ("omacron", 0x3f2),
    ("oneeighth", 0xac3),
    ("onehalf", 0xbd),
    ("onequarter", 0xbc),
    ("onesuperior", 0xb9),
    ("ordfeminine", 0xaa),
    ("oslash", 0xf8),
    ("p", 0x70),
    ("paragraph", 0xb6),
    ("parenleft", 0x28),
    ("parenright", 0x29),
    ("percent", 0x25),
    ("period", 0x2e),
    ("periodcentered", 0xb7),
    ("permille", 0xad5),
    ("plus", 0x2b),
    ("plusminus", 0xb1),
    ("q", 0x71),
    ("question", 0x3f),
    ("questiondown", 0xbf),
    ("quotedbl", 0x22),
    ("r", 0x72),
    ("rcaron", 0x1f8),
    ("rcedilla", 0x3b3),
    ("registered", 0xae),
    ("rightarrow", 0x8fd),
    ("rightdoublequotemark", 0xad3),
    ("rightsinglequotemark", 0xad1),
    ("s", 0x73),
    ("sacute", 0x1b6),
    ("scaron", 0x1b9),
    ("scedilla", 0x1ba),
    ("section", 0xa7),
    ("semicolon", 0x3b),
    ("seveneighths", 0xac6),
    ("singlelowquotemark", 0xafd),
    ("slash", 0x2f),
    ("space", 0x20),
    ("ssharp", 0xdf),
    ("sterling", 0xa3),
    ("t", 0x74),
    ("thorn", 0xfe),
    ("threeeighths", 0xac4),
    ("threequarters", 0xbe),
    ("threesuperior", 0xb3),
    ("trademark", 0xac9),
    ("tslash", 0x3bc),
    ("twosuperior", 0xb2),
    ("u", 0x75),
    ("uacute", 0xfa),
    ("ucircumflex", 0xfb),
    ("udiaeresis", 0xfc),
    ("udoubleacute", 0x1fb),
    ("ugrave", 0xf9),
    ("umacron", 0x3fe),
    ("underscore", 0x5f),
    ("uogonek", 0x3f9),
    ("uparrow", 0x8fc),
    ("uring", 0x1f9),
    ("v", 0x76),
    ("w", 0x77),
    ("x", 0x78),
    ("y", 0x79),
    ("yacute", 0xfd),
    ("ydiaeresis", 0xff),
    ("yen", 0xa5),
    ("z", 0x7a),
    ("zabovedot", 0x1bf),
    ("zacute", 0x1bc),
    ("zcaron", 0x1be),
];

/// The keysym number a keymap file's name means.
fn keysym_number(name: &str) -> Option<u32> {
    KEYSYM_NAMES.iter().find(|(known, _)| *known == name).map(|(_, number)| *number)
}

/// A machine's **keyboard layout**, loaded from QEMU's own keymap data.
///
/// This is what makes typing correct when the operator's layout and the guest's differ — and when the
/// operator switches their own layout, which is the report that settled the design: injecting the
/// *physical* key is only right while both layouts agree, and a host that can switch between ABNT2 and
/// English no longer agrees with a guest running one of them. The **character** is the invariant, so it
/// is translated through the **guest's** layout: `keysym ; → the position ABNT2 puts `;` on` regardless
/// of what the operator's keyboard is doing.
#[derive(Debug, Clone)]
pub struct Layout {
    /// The layout's name (`en-us`), i.e. the file it came from.
    pub name: String,
    /// `keysym number → (qcode, how hard the character is to reach)` in this layout, where the third
    /// field ranks the row: `0` plain, `1` behind Shift, `2` behind AltGr. The lowest row wins, because
    /// the position has to be the one the operator's own fingers are on (see [`Layout::load`]).
    keys: Vec<(u32, &'static str, u8)>,
}

impl Layout {
    /// The layout QEMU uses by default, and the one the static table already is.
    pub fn en_us() -> Layout {
        Layout { name: "en-us".to_string(), keys: Vec::new() }
    }

    /// Load a layout from a directory of QEMU keymaps (`/usr/share/qemu/keymaps` by default).
    ///
    /// A missing directory, a missing file or a malformed line is **not** an error the caller has to
    /// handle: it falls back to the built-in US table, which is what a harness on a host without QEMU's
    /// keymaps has always used.
    pub fn load(name: &str, directory: &std::path::Path) -> Layout {
        let mut layout = Layout { name: name.to_string(), keys: Vec::new() };
        let Ok(text) = std::fs::read_to_string(directory.join(name)) else {
            return layout;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(key), Some(scancode)) = (parts.next(), parts.next()) else { continue };
            let modifiers: Vec<&str> = parts.collect();
            let Some(number) = keysym_number(key) else { continue };
            let Ok(scancode) = u8::from_str_radix(scancode.trim_start_matches("0x"), 16) else { continue };
            let Some(qcode) = qcode_for_scancode(scancode) else { continue };
            // A row's modifiers say **how the character is reached**, and the caller is the one who
            // presses them: a browser sends Shift and AltGr itself, and the injector gives the guest
            // AltGr for the keysym the viewer's AltGr key carries (`qcode`). What is needed here is
            // therefore the *position*. The only rows to drop are the ones whose modifier we cannot
            // honour — `numlock`, the keypad, which is injected by position already and whose rows
            // name the same keys a second time.
            if modifiers.iter().any(|modifier| !matches!(*modifier, "shift" | "altgr")) {
                continue;
            }
            // **Fewest modifiers first**: the plain row beats the shifted one, and both beat what only
            // AltGr reaches. An ABNT2 `{` is `shift`+`[` *and* `altgr`+`8`, and the position has to be
            // the one the operator's hand is on — the shifted row, not the AltGr one.
            let rank = match modifiers.as_slice() {
                [] => 0,
                ["shift"] => 1,
                _ => 2,
            };
            match layout.keys.iter_mut().find(|(existing, _, _)| *existing == number) {
                Some(entry) if rank < entry.2 => *entry = (number, qcode, rank),
                Some(_) => {}
                None => layout.keys.push((number, qcode, rank)),
            }
        }
        layout
    }

    /// Whether this layout knows `keysym` at all.
    pub fn knows(&self, keysym: u32) -> bool {
        self.keys.iter().any(|(known, _, _)| *known == keysym)
    }

    /// The qcode that types `keysym` in this layout, or `None` when the layout does not have it.
    pub fn qcode(&self, keysym: u32) -> Option<&'static str> {
        self.keys.iter().find(|(known, _, _)| *known == keysym).map(|(_, qcode, _)| *qcode)
    }
}

/// QEMU's **qcode** for one **PC scancode**: the physical key, named as QEMU names it.
///
/// QEMU's qcode vocabulary is the US layout's *names* on the physical positions (`0x27` is
/// `semicolon`, `0x35` is `slash`), which is why a position is not a character: the guest's own layout
/// decides what a position types. That is the whole fix for a non-US keyboard — see
/// [`KeyStroke::scancode`].
///
/// The table is generated from QEMU's own data (`/usr/share/qemu/keymaps/en-us`, the keymap `-k` uses,
/// joined to `X11/keysymdef.h`), and `the_scancode_table_agrees_with_qemus_own_keymap` re-derives it on
/// a host that has both files, so a drift in either is a failing test rather than a keyboard that types
/// the wrong character. Eight-two keys: the whole PC keyboard except the keys with no qcode (the
/// international/multi-key keys, and `Pause`'s second code).
pub const SCANCODE_QCODES: &[(u8, &str)] = &[
        (0x01, "esc"),
        (0x02, "1"),
        (0x03, "2"),
        (0x04, "3"),
        (0x05, "4"),
        (0x06, "5"),
        (0x07, "6"),
        (0x08, "7"),
        (0x09, "8"),
        (0x0a, "9"),
        (0x0b, "0"),
        (0x0c, "minus"),
        (0x0d, "equal"),
        (0x0e, "backspace"),
        (0x0f, "tab"),
        (0x10, "q"),
        (0x11, "w"),
        (0x12, "e"),
        (0x13, "r"),
        (0x14, "t"),
        (0x15, "y"),
        (0x16, "u"),
        (0x17, "i"),
        (0x18, "o"),
        (0x19, "p"),
        (0x1a, "bracket_left"),
        (0x1b, "bracket_right"),
        (0x1c, "ret"),
        (0x1d, "ctrl"),
        (0x1e, "a"),
        (0x1f, "s"),
        (0x20, "d"),
        (0x21, "f"),
        (0x22, "g"),
        (0x23, "h"),
        (0x24, "j"),
        (0x25, "k"),
        (0x26, "l"),
        (0x27, "semicolon"),
        (0x28, "apostrophe"),
        (0x29, "grave_accent"),
        (0x2a, "shift"),
        (0x2b, "backslash"),
        (0x2c, "z"),
        (0x2d, "x"),
        (0x2e, "c"),
        (0x2f, "v"),
        (0x30, "b"),
        (0x31, "n"),
        (0x32, "m"),
        (0x33, "comma"),
        (0x34, "dot"),
        (0x35, "slash"),
        (0x36, "shift_r"),
        (0x37, "asterisk"),  // the keypad `*`; QEMU names the AT position `asterisk`
        (0x38, "alt"),
        (0x39, "spc"),
        (0x3a, "caps_lock"),
        (0x3b, "f1"),
        (0x3c, "f2"),
        (0x3d, "f3"),
        (0x3e, "f4"),
        (0x3f, "f5"),
        (0x40, "f6"),
        (0x41, "f7"),
        (0x42, "f8"),
        (0x43, "f9"),
        (0x44, "f10"),
        (0x45, "num_lock"),
        (0x46, "scroll_lock"),
        (0x47, "kp_7"),
        (0x48, "kp_8"),
        (0x49, "kp_9"),
        (0x4a, "kp_subtract"),
        (0x4b, "kp_4"),
        (0x4c, "kp_5"),
        (0x4d, "kp_6"),
        (0x4e, "kp_add"),
        (0x4f, "kp_1"),
        (0x50, "kp_2"),
        (0x51, "kp_3"),
        (0x52, "kp_0"),
        (0x53, "kp_decimal"),
        (0x54, "print"),
        (0x55, "f16"),
        (0x56, "less"),  // the 102nd key (`<>` on European keyboards)
        (0x57, "f11"),
        (0x58, "f12"),
        (0x73, "ro"),  // the Brazilian ABNT extra key (`/?°`), which no US layout has
];
/// The qcode for a physical key, or `None` for a scancode QEMU has no name for.
pub fn qcode_for_scancode(scancode: u8) -> Option<&'static str> {
    SCANCODE_QCODES
        .iter()
        .find(|(code, _)| *code == scancode)
        .map(|(_, qcode)| *qcode)
}

/// QEMU's **qcode** for one keysym: the name `input-send-event` wants (`"ret"`, `"a"`, `"down"`).
///
/// A second vocabulary exists because a second channel does: the harness can inject input through
/// QEMU's **QMP** (`§3.8`) instead of through the RFB socket, which is what gives a viewer a keyboard
/// that does not depend on the VNC relay at all. QEMU takes a *qcode* rather than a keysym, so this is
/// the translation — pure, so it is testable without a VM, and deliberately **position keys only**:
/// a shifted character is reached by the `shift` strokes the caller already sends (the browser sends
/// them, and `type_text` does too), and an AltGr character by the `alt_r` stroke that comes with it,
/// rather than by inventing a modifier here.
pub fn qcode(keysym: u32) -> Option<&'static str> {
    Some(match keysym {
        0x20 => "spc",
        0x21 => "1",              // !
        0x22 => "apostrophe",     // "
        0x23 => "3",              // #
        0x24 => "4",              // $
        0x25 => "5",              // %
        0x26 => "7",              // &
        0x27 => "apostrophe",     // '
        0x28 => "9",              // (
        0x29 => "0",              // )
        0x2a => "8",              // *
        0x2b => "equal",          // +
        0x2c => "comma",
        0x2d => "minus",
        0x2e => "dot",
        0x2f => "slash",
        0x30..=0x39 => ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"][(keysym - 0x30) as usize],
        0x3a => "semicolon",      // :
        0x3b => "semicolon",
        0x3c => "comma",          // <
        0x3d => "equal",
        0x3e => "dot",            // >
        0x3f => "slash",          // ?
        0x40 => "2",              // @
        0x41..=0x5a => ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m",
                        "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z"]
            [(keysym - 0x41) as usize],
        0x5b => "bracket_left",
        0x5c => "backslash",
        0x5d => "bracket_right",
        0x5e => "6",              // ^
        0x5f => "minus",          // _
        0x60 => "grave_accent",
        0x61..=0x7a => ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m",
                        "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z"]
            [(keysym - 0x61) as usize],
        0x7b => "bracket_left",   // {
        0x7c => "backslash",      // |
        0x7d => "bracket_right",  // }
        0x7e => "grave_accent",   // ~
        keysym::RETURN => "ret",
        keysym::TAB => "tab",
        keysym::BACKSPACE => "backspace",
        keysym::ESCAPE => "esc",
        keysym::DELETE => "delete",
        keysym::INSERT => "insert",
        0xff50 => "home",
        0xff51 => "left",
        0xff52 => "up",
        0xff53 => "right",
        0xff54 => "down",
        0xff55 => "pgup",
        0xff56 => "pgdn",
        0xff57 => "end",
        // **AltGr**, which is the whole of `~`/`^`/`` ` `` on an ABNT2 keyboard and of half the
        // punctuation on a European one. A browser sends it as `ISO_Level3_Shift` (a real AltGr) or
        // `Mode_switch` (X11's other name for it, and what noVNC sends on macOS), and QEMU has no qcode
        // under either name — the *key* is its right-alt, which is what the guest's X reads as the
        // level-3 shift its own layout asks for.
        0xfe03 => "alt_r",        // ISO_Level3_Shift
        0xff7e => "alt_r",        // Mode_switch
        keysym::SHIFT => "shift",
        keysym::CONTROL => "ctrl",
        keysym::ALT => "alt",
        keysym::SUPER => "meta_l",
        keysym::MENU => "menu",
        keysym::CAPS_LOCK => "caps_lock",
        keysym::PAUSE => "pause",
        0xff7f => "num_lock",
        // **The keypad**, which was missing entirely — the operator's *"numlock does not work"*, twice
        // over: the lock key had no qcode, and neither did a single key it governs.
        0xffb0..=0xffb9 => ["kp_0", "kp_1", "kp_2", "kp_3", "kp_4", "kp_5", "kp_6", "kp_7", "kp_8", "kp_9"]
            [(keysym - 0xffb0) as usize],
        0xffaa => "kp_multiply",
        0xffab => "kp_add",
        0xffac => "kp_comma",
        0xffad => "kp_subtract",
        0xffae => "kp_decimal",
        0xffaf => "kp_divide",
        0xff8d => "kp_enter",
        // …and what those same keys send while the **viewer's** NumLock is off: the guest is told to
        // navigate, which is what the operator's own keyboard is doing.
        0xff95 => "home",
        0xff97 => "up",
        0xff9a => "pgup",
        0xff96 => "left",
        // The keypad's 5 with NumLock off. QEMU has **no `begin`** qcode (it refuses the name), and the
        // position is what the keypad path means anyway: `kp_5` is the key, and the guest's NumLock
        // decides whether it is a 5 or a `begin`.
        0xff9c => "kp_5",
        0xff98 => "right",
        0xff9b => "end",
        0xff99 => "down",
        0xff9d => "pgdn",
        0xff9e => "insert",
        0xff9f => "delete",
        0xffbe..=0xffc9 => ["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12"]
            [(keysym - 0xffbe) as usize],
        _ => return None,
    })
}

/// Whether a keystroke proves the **viewer's** keyboard is not the US layout.
///
/// The extended key event carries both the *character* (keysym) and the *physical* key (scancode), so
/// comparing them says what the viewer's own layout is doing: on a US keyboard `;` is at `0x27` and the
/// two agree, while an ABNT2 keyboard sends `;` from `0x35` and they do not. A machine that declares
/// `en-us` while its viewer's keyboard is not US is a machine whose keystrokes are being placed by the
/// wrong layout — the operator's report, in one line of log instead of two round-trips.
///
/// It is a *hint*, never a decision: the guest's layout is only known when the machine declares it, and
/// a viewer on ABNT2 with a US guest is a perfectly good pairing that must keep working.
pub fn viewer_is_not_us(keysym: u32, scancode: Option<u8>) -> bool {
    let Some(scancode) = scancode else { return false };
    match qcode(keysym).and_then(scancode_qcode) {
        // The character's US position, and the key the viewer actually pressed, disagree: their layout
        // is not the US one.
        Some(us_position) => us_position != scancode,
        None => false,
    }
}

/// The **scancode** QEMU's table gives a qcode (`semicolon` → `0x27`), so a character's US position can
/// be compared with the key the viewer pressed.
fn scancode_qcode(qcode: &str) -> Option<u8> {
    SCANCODE_QCODES.iter().find(|(_, name)| *name == qcode).map(|(scancode, _)| *scancode)
}

/// Whether a PC scancode is a **keypad** key, whose meaning depends on the guest's NumLock rather than
/// on any layout: `0x37` is its `*`, and `0x47`–`0x53` its digits and operators.
///
/// **The scancode alone is not enough to take this path** (see [`qcodes`]): the arrow cluster reports
/// the same codes when the *viewer's* NumLock is on, so a keystroke is placed by position only when its
/// keysym is the keypad's own ([`is_keypad_keysym`]).
///
/// The keypad's `/` is `E0 0x35`, which our one-byte view of the extended event cannot tell from the
/// main `/` — that key keeps the keysym path (`KP_Divide`), which QEMU resolves to the right position.
fn is_keypad_position(scancode: u8) -> bool {
    scancode == 0x37 || (0x47..=0x53).contains(&scancode)
}

/// Whether a keysym is one of the **keypad's own** (`XK_KP_Space` 0xFF80 … `XK_KP_Equal` 0xFFBD).
///
/// A keypad key's meaning is the guest's NumLock to decide, so its *position* is what gets injected.
/// A navigation keysym (`XK_Up`, `XK_Home`, …) is not in this range even when the viewer's NumLock made
/// the browser report it with a keypad code, and it keeps its own meaning.
fn is_keypad_keysym(keysym: u32) -> bool {
    (0xff80..=0xffbd).contains(&keysym)
}

/// The same strokes in QEMU's vocabulary, with the keysyms it has no qcode for reported rather than
/// dropped silently: a caller that typed a character the guest will not see deserves to know.
pub fn qcodes(strokes: &[KeyStroke], layout: &Layout) -> (Vec<(&'static str, bool)>, Vec<u32>) {
    let mut out = Vec::with_capacity(strokes.len());
    let mut unknown = Vec::new();
    for stroke in strokes {
        // **A keystroke with no keysym is a dead key** — `~`, `^` and `´` on an ABNT2 keyboard, and a
        // browser has no keysym for one: noVNC sends QEMU's extended key event with `keysym = keysym ||
        // 0` and the **physical** key beside it, so what arrives is a position with no character
        // attached — the operator's *"`~` does not work"*. There is nothing to translate through a
        // layout: a dead key is a *key*, and the guest's own layout gives it its meaning
        // (`dead_tilde` on ABNT2), which is also what composes it with the vowel that follows.
        if stroke.keysym == 0 {
            if let Some(position) = stroke.scancode.and_then(qcode_for_scancode) {
                out.push((position, stroke.down));
                continue;
            }
            // No position either: it falls through and is *reported* below, not guessed at.
        }
        // **The keypad** is the other place a position is the right answer, and it is not a character:
        // the same key is a digit or a navigation key depending on NumLock, and the one that should
        // decide is the **guest's** — so the position is injected and the guest's own state does the
        // rest. It is also layout-independent, which is why the physical key is safe here.
        //
        // It is gated on the **keypad's own keysyms**, and that gate is the fix for the arrows: a
        // viewer whose NumLock is on reports the arrow cluster as the keypad's codes (noVNC's
        // `getKeycode` turns `ArrowUp` into `Numpad8`), so an `Up` with scancode `0x48` would take the
        // keypad path and be injected as the keypad's 8 — a digit in any guest whose NumLock is on,
        // where the operator pressed *up*. A navigation keysym is a navigation key whatever its
        // physical code says; the keypad's own keysyms (`KP_1`…`KP_9`, `KP_Enter`, …) are the ones that
        // ask for the position.
        if is_keypad_keysym(stroke.keysym) {
            if let Some(keypad) = stroke.scancode.filter(|scancode| is_keypad_position(*scancode)).and_then(qcode_for_scancode) {
                out.push((keypad, stroke.down));
                continue;
            }
        }
        // The **guest's layout** first — it is the machine's own declaration of what its keyboard
        // types — and the static US table as the fallback for the keys a layout file does not name
        // (arrows, function keys, modifiers, which are position-identical everywhere).
        match layout.qcode(stroke.keysym).or_else(|| qcode(stroke.keysym)) {
            Some(qcode) => out.push((qcode, stroke.down)),
            None => unknown.push(stroke.keysym),
        }
    }
    (out, unknown)
}

#[cfg(test)]
mod qcode_tests {
    use super::*;

    #[test]
    fn a_keysym_becomes_the_qcode_qemu_names() {
        // The keys a boot menu needs first: ENTER and the arrows are the reason this exists.
        assert_eq!(qcode(keysym::RETURN), Some("ret"));
        assert_eq!(qcode(0xff52), Some("up"));
        assert_eq!(qcode(0xff54), Some("down"));
        assert_eq!(qcode(0xff51), Some("left"));
        assert_eq!(qcode(0xff53), Some("right"));
        // Letters and digits, either case, and the punctuation a shell needs.
        assert_eq!(qcode('a' as u32), Some("a"));
        assert_eq!(qcode('A' as u32), Some("a"), "a shifted letter is its base key plus the shift stroke");
        assert_eq!(qcode('7' as u32), Some("7"));
        assert_eq!(qcode('-' as u32), Some("minus"));
        assert_eq!(qcode('/' as u32), Some("slash"));
        assert_eq!(qcode(' ' as u32), Some("spc"));
        assert_eq!(qcode(keysym::ESCAPE), Some("esc"));
        // A combination keeps its order and its shape.
        let (codes, unknown) = qcodes(&combination("ctrl+alt+Delete").expect("a combination"), &Layout::en_us());
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(
            codes,
            vec![("ctrl", true), ("alt", true), ("delete", true), ("delete", false), ("alt", false), ("ctrl", false)]
        );
        // And a key nobody knows is reported, not invented.
        let (codes, unknown) = qcodes(&[KeyStroke { keysym: 0x1234_5678, down: true, scancode: None }], &Layout::en_us());
        assert!(codes.is_empty() && unknown == vec![0x1234_5678]);
    }

    #[test]
    fn an_arrow_key_is_the_arrow_even_when_the_viewers_numlock_calls_it_a_keypad() {
        // The reported bug, in one table: a viewer whose **NumLock is on** reports the arrow cluster as
        // the keypad's codes (noVNC's `getKeycode` maps `ArrowUp` → `Numpad8`), so the extended key event
        // carries `XK_Up` **and** scancode `0x48`. The position path used to win, and the guest was sent
        // the keypad's 8 — a digit in any guest whose own NumLock is on, where the operator pressed up.
        for (keysym, scancode, expected) in [
            (0xff52, 0x48, "up"),
            (0xff54, 0x50, "down"),
            (0xff51, 0x4b, "left"),
            (0xff53, 0x4d, "right"),
            (0xff50, 0x47, "home"),
            (0xff57, 0x4f, "end"),
            (0xff55, 0x49, "pgup"),
            (0xff56, 0x51, "pgdn"),
            // The **navigation** Insert/Delete (XK_Insert 0xFF63, XK_Delete 0xFFFF) — not the keypad's
            // `KP_Insert`/`KP_Delete`, which keep the position path below.
            (0xff63, 0x52, "insert"),
            (0xffff, 0x53, "delete"),
        ] {
            let (codes, unknown) = qcodes(
                &[KeyStroke { keysym, down: true, scancode: Some(scancode) }],
                &Layout::en_us(),
            );
            assert!(unknown.is_empty(), "{keysym:#x}: {unknown:?}");
            assert_eq!(codes, vec![(expected, true)], "keysym {keysym:#x} with scancode {scancode:#x}");
        }
        // The **keypad's own** keysyms still take the position — that is what the keypad is: the guest's
        // NumLock decides whether its 8 is an `up` or an 8, and the physical key is the same either way.
        let (codes, unknown) = qcodes(
            &[KeyStroke { keysym: 0xffb8, down: true, scancode: Some(0x48) }],
            &Layout::en_us(),
        );
        assert!(unknown.is_empty());
        assert_eq!(codes, vec![("kp_8", true)], "KP_8 is the keypad's 8, positionally");
        // …and the keypad's 5 with NumLock off is `KP_Begin`, which QEMU has **no qcode for**: it is the
        // keypad's 5, so that is what it is injected as — never the name QEMU refuses.
        let (codes, unknown) = qcodes(
            &[KeyStroke { keysym: 0xff9c, down: true, scancode: Some(0x4c) }],
            &Layout::en_us(),
        );
        assert!(unknown.is_empty());
        assert_eq!(codes, vec![("kp_5", true)]);
        let (codes, _) = qcodes(&[KeyStroke { keysym: 0xff9c, down: true, scancode: None }], &Layout::en_us());
        assert_eq!(codes, vec![("kp_5", true)], "and with no scancode at all");
        // Names this harness can emit that QEMU does not accept are a dead key. `begin` was one: this is
        // the check that keeps the next one from shipping (QEMU's own list, verified live in
        // `temp/qcode_check.py`).
        assert!(qcode(0xff9c) != Some("begin"), "QEMU has no `begin` qcode");
    }

    #[test]
    fn the_special_keys_are_the_names_qemu_knows() {
        // The vocabulary an operator's arrows, navigation cluster, function keys and modifiers must land
        // in. The names are QEMU's own `QKeyCode` values — a typo is an `input-send-event` refusal, which
        // the injector drops, so the key silently does nothing (`begin`, for the keypad's 5, shipped that
        // way once; `temp/qcode_check.py` checks all of them against a real QEMU).
        for (keysym, expected) in [
            (keysym::RETURN, "ret"),
            (keysym::TAB, "tab"),
            (keysym::BACKSPACE, "backspace"),
            (keysym::ESCAPE, "esc"),
            (0xff50, "home"),
            (0xff51, "left"),
            (0xff52, "up"),
            (0xff53, "right"),
            (0xff54, "down"),
            (0xff55, "pgup"),
            (0xff56, "pgdn"),
            (0xff57, "end"),
            (0xff63, "insert"),
            (0xffff, "delete"),
            (keysym::SHIFT, "shift"),
            (keysym::CONTROL, "ctrl"),
            (keysym::ALT, "alt"),
            (keysym::SUPER, "meta_l"),
            (keysym::MENU, "menu"),
            (keysym::CAPS_LOCK, "caps_lock"),
            (0xff7f, "num_lock"),
            (keysym::PAUSE, "pause"),
            (0xffbe, "f1"),
            (0xffc9, "f12"),
            (0xff8d, "kp_enter"),
            (0xffaf, "kp_divide"),
            (0xffaa, "kp_multiply"),
            (0xffad, "kp_subtract"),
            (0xffab, "kp_add"),
            (0xffae, "kp_decimal"),
            (0xffac, "kp_comma"),
            (0xffb5, "kp_5"),
            (0xfe03, "alt_r"),
        ] {
            assert_eq!(qcode(keysym), Some(expected), "keysym {keysym:#x}");
        }
        // And the function keys and keypad digits are whole ranges, so one row is one run.
        for (index, name) in ["kp_0", "kp_1", "kp_2", "kp_3", "kp_4", "kp_5", "kp_6", "kp_7", "kp_8", "kp_9"]
            .iter()
            .enumerate()
        {
            assert_eq!(qcode(0xffb0 + index as u32), Some(*name));
        }
        for (index, name) in ["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12"]
            .iter()
            .enumerate()
        {
            assert_eq!(qcode(0xffbe + index as u32), Some(*name));
        }
    }

    #[test]
    fn typed_text_becomes_the_keys_a_guest_expects() {
        // `type_text` is about *characters*; Return is a named key, and both meet in the same table.
        let (strokes, untypeable) = type_text("root");
        assert!(untypeable.is_empty(), "{untypeable:?}");
        let (codes, unknown) = qcodes(&strokes, &Layout::en_us());
        assert!(unknown.is_empty(), "{unknown:?}");
        // One press and one release per character, in order: "root" is eight events.
        let names: Vec<&str> = codes.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, vec!["r", "r", "o", "o", "o", "o", "t", "t"]);

        let (codes, unknown) = qcodes(&combination("Return").expect("a key"), &Layout::en_us());
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(codes, vec![("ret", true), ("ret", false)], "the key a boot menu waits for");
    }
}
