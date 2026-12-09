// The ported XKB surface is larger than what this server answers today: the `XkbGetKbdByName` path
// (runtime layout switching, `parse_symbols_layouts` and its helpers) is here because it is part of
// the same protocol and will be wired next, and the wire builders below use it the moment it is.
#![allow(dead_code)]

use xkbcommon::xkb::{Keycode, Keymap};

/// The rules/model/layout/variant/options this server's keymap was built from.
///
/// It is what `XkbGetNames` reports back to a client (`_XKB_RULES_NAMES`): a client that asks the
/// server what layout it is using gets the answer the server actually compiled, not a guess.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XkbRmlvo {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: String,
}

impl Default for XkbRmlvo {
    fn default() -> Self {
        XkbRmlvo {
            rules: "evdev".to_string(),
            model: "pc105".to_string(),
            layout: "us".to_string(),
            variant: String::new(),
            options: String::new(),
        }
    }
}

/// Clamp an xkbcommon keymap's keycode range into the X11 CARD8 `[8, 255]`
/// range used on the wire, guaranteeing `min <= max`.
pub(super) fn clamped_keycode_bounds(keymap: &Keymap) -> (u8, u8) {
    let min = u8::try_from(keymap.min_keycode().raw()).unwrap_or(8).max(8);
    let max = u8::try_from(keymap.max_keycode().raw().min(255))
        .unwrap_or(255)
        .max(min);
    (min, max)
}

/// Per-key data extracted from `xkbcommon::Keymap`, ready to lay
/// out into the `KeySymMap` wire structure xkb.xml defines.
struct KeyData {
    /// Width — the max level count across all published groups,
    /// capped at the wire `width` field's u8 range. xkb.xml uses a
    /// single width for every group in the entry. With
    /// `num_groups == 0` this is 0 and `nSyms == 0`, yielding the
    /// 8-byte fixed `KeySymMap` header.
    width: u8,
    /// Number of keyboard groups published for this key (0..=4);
    /// xkb.xml stores it in `groupInfo`'s low nibble.
    num_groups: u8,
    /// Per-group index into the `KeyTypes` table — 0 (`ONE_LEVEL`)
    /// when that group's level count is <= 1, 1 (`TWO_LEVEL`)
    /// otherwise. Groups beyond `num_groups` stay 0.
    kt_index: [u8; 4],
    /// `nSyms = width * num_groups` keysyms in group-major order:
    /// `[g0_l0, g0_l1, …, g1_l0, …]`. Levels beyond a group's own
    /// level count are filled with `NoSymbol` (0).
    syms: Vec<u32>,
    /// Real-modifier mask this key activates (0 when it is not a
    /// modifier key). Drives the synthesized `SetMods`/`LockMods`
    /// KeyAction so xkbcommon clients can update modifier state from
    /// key events — without it a client that starts with a modifier
    /// latched (e.g. kitty launched from a `super + Return` chord)
    /// can never clear it and every key resolves to NoSymbol (GH #59).
    mod_bit: u8,
    /// `true` for a lock modifier (Caps_Lock / Num_Lock) → `LockMods`;
    /// `false` for a plain modifier (Shift/Control/Super/…) → `SetMods`.
    mod_lock: bool,
}

/// Modifier-map entry for the `ModifierMap` section: keycode plus
/// the bitset of standard X11 modifier bits the key triggers
/// (Shift=0x01, Lock=0x02, Control=0x04, Mod1..Mod5=0x08..0x80).
struct ModMapEntry {
    keycode: u8,
    mods: u8,
}

/// The real-modifier mask (X11 KeyButMask bits 0..=7) a key actually
/// activates in THIS keymap, by pressing it in a scratch xkb state and
/// reading the effective mods. Correct across layouts/options (e.g. the
/// lv3 chooser binds ISO_Level3_Shift to Mod5, not the keysym-table guess).
fn real_mod_mask_for_keycode(keymap: &Keymap, kc: u32) -> u8 {
    let mut st = xkbcommon::xkb::State::new(keymap);
    st.update_key(
        xkbcommon::xkb::Keycode::new(kc),
        xkbcommon::xkb::KeyDirection::Down,
    );
    let mut mask = 0u8;
    for (name, bit) in [
        ("Shift", 0x01u8),
        ("Lock", 0x02),
        ("Control", 0x04),
        ("Mod1", 0x08),
        ("Mod2", 0x10),
        ("Mod3", 0x20),
        ("Mod4", 0x40),
        ("Mod5", 0x80),
    ] {
        if st.mod_name_is_active(name, xkbcommon::xkb::STATE_MODS_EFFECTIVE) {
            mask |= bit;
        }
    }
    mask
}

/// Map a level-0 keysym to the XKB *virtual* modifier name it
/// realises, or `None` for keys that are pure real modifiers
/// (Shift/Lock/Control) or non-modifiers. These names are the XKB
/// convention GDK/mutter match against (`gdkkeys-x11.c`'s
/// `update_keymaps` looks up "Super"/"Hyper"/"Meta"/"Alt"/…), so the
/// real-modifier *binding* for each is derived from the keymap (via
/// [`real_mod_mask_for_keycode`]) while only the name↔keysym pairing is
/// convention.
fn vmod_name_for_keysym(sym: u32) -> Option<&'static str> {
    match sym {
        0xFFE9 | 0xFFEA => Some("Alt"),   // Alt_L, Alt_R
        0xFFE7 | 0xFFE8 => Some("Meta"),  // Meta_L, Meta_R
        0xFFEB | 0xFFEC => Some("Super"), // Super_L, Super_R
        0xFFED | 0xFFEE => Some("Hyper"), // Hyper_L, Hyper_R
        0xFF7F => Some("NumLock"),        // Num_Lock
        0xFE03 => Some("LevelThree"),     // ISO_Level3_Shift
        0xFF14 => Some("ScrollLock"),     // Scroll_Lock
        _ => None,
    }
}

/// XKB caps virtual modifiers at 16 (`XkbNumVirtualMods`).
const XKB_NUM_VIRTUAL_MODS: usize = 16;

/// XKB caps keyboard groups at 4 (`XkbNumKbdGroups`). A `KeySymMap`
/// entry's `kt_index` is a fixed `[u8; 4]`, one type per group.
const XKB_NUM_KBD_GROUPS: u8 = 4;

const XKB_MAP_PART_KEY_TYPES: u16 = 1 << 0;
const XKB_MAP_PART_KEY_SYMS: u16 = 1 << 1;
const XKB_MAP_PART_MODIFIER_MAP: u16 = 1 << 2;
const XKB_MAP_PART_EXPLICIT_COMPONENTS: u16 = 1 << 3;
const XKB_MAP_PART_KEY_ACTIONS: u16 = 1 << 4;
const XKB_MAP_PART_KEY_BEHAVIORS: u16 = 1 << 5;
const XKB_MAP_PART_VIRTUAL_MODS: u16 = 1 << 6;
const XKB_MAP_PART_VIRTUAL_MOD_MAP: u16 = 1 << 7;

/// Map components this backend can actually serialize into GetMap.
///
/// KeyBehaviors (bit 5) is included even though we have no behaviours
/// to send. libX11 allocates `xkb->server->behaviors` from the reply's
/// `present` bit *alone* (`XkbGetUpdatedMap` still returns `Success`
/// when the bit is clear), so omitting it leaves that array NULL while
/// the client believes the map is complete — a Barrier client then
/// segfaults dereferencing `server->behaviors[9]` (GH #150). Xorg has
/// the same shape for an all-default keymap: `ProcXkbGetMap` echoes
/// `partial | full` into `present` (xkb.c:1489) and fills
/// `firstKeyBehavior`/`nKeyBehaviors` from the keycode range while
/// leaving `totalKeyBehaviors = 0` (xkb.c:1538-1549);
/// `XkbSizeKeyBehaviors` clears the bit only when the server has *no*
/// behaviors array at all (xkb.c:1230-1236), and `XkbSendMap` writes
/// section bytes only when `totalKeyBehaviors > 0` (xkb.c:1428-1429).
/// So we emit the three header fields with an **empty section body**:
/// the reply length is unchanged, and the client gets its allocation.
const XKB_MAP_PARTS_EMITTED: u16 = XKB_MAP_PART_KEY_TYPES
    | XKB_MAP_PART_KEY_SYMS
    | XKB_MAP_PART_MODIFIER_MAP
    | XKB_MAP_PART_EXPLICIT_COMPONENTS
    | XKB_MAP_PART_KEY_ACTIONS
    | XKB_MAP_PART_KEY_BEHAVIORS
    | XKB_MAP_PART_VIRTUAL_MODS
    | XKB_MAP_PART_VIRTUAL_MOD_MAP;

/// Virtual-modifier description derived from the live keymap.
///
/// Mutter/GDK devirtualize keybinding modifiers (`<Super>`, `<Alt>`)
/// by reading the XKB virtual-modifier section: it matches a vmod by
/// *name* (`VirtualModNames`, GetNames) then resolves it to a real
/// modifier mask via `XkbVirtualModsToReal` over the `vmods[]`
/// bindings (GetMap). With both empty (yserver's prior behaviour),
/// `<Super>` resolves to 0 and `<Super>p` collapses to bare `p`.
pub(super) struct VirtualModData {
    /// Bitmask (16-bit) of which vmod indices are present.
    pub present_mask: u16,
    /// `bindings[i]` = real-modifier mask bound to vmod index `i`.
    pub bindings: [u8; XKB_NUM_VIRTUAL_MODS],
    /// `(vmod_index, name)` for each present vmod, in index order.
    pub names: Vec<(u8, &'static str)>,
    /// `VirtualModMap`: `(keycode, vmod_bits)` pairs.
    pub vmodmap: Vec<(u8, u16)>,
}

/// Build the virtual-modifier section from the live keymap. Vmod
/// indices are assigned in first-seen order over the keycode range;
/// the same assignment feeds GetMap (`vmods[]` + `VirtualModMap`) and
/// GetNames (`VirtualModNames`), so a client matching by name reads a
/// consistent real-modifier binding.
pub(super) fn virtual_mods_from_keymap(keymap: &Keymap) -> VirtualModData {
    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);

    let mut present_mask: u16 = 0;
    let mut bindings = [0u8; XKB_NUM_VIRTUAL_MODS];
    let mut names: Vec<(u8, &'static str)> = Vec::new();
    let mut vmodmap: Vec<(u8, u16)> = Vec::new();
    // Name → assigned vmod index, so repeated keys (L/R) share an index.
    let mut index_for_name: Vec<(&'static str, u8)> = Vec::new();

    for kc_raw in min_kc..=max_kc {
        let kc = Keycode::new(u32::from(kc_raw));
        if keymap.num_layouts_for_key(kc) == 0 {
            continue;
        }
        let level_syms = keymap.key_get_syms_by_level(kc, 0, 0);
        let Some(sym) = level_syms.first().map(|s| s.raw()) else {
            continue;
        };
        let Some(name) = vmod_name_for_keysym(sym) else {
            continue;
        };
        // Real-modifier binding probed from THIS keymap (same source as
        // the modmap): the lv3 chooser binds ISO_Level3_Shift→Mod5, which
        // the keysym table got wrong (it guessed Mod1).
        let real_mod = real_mod_mask_for_keycode(keymap, u32::from(kc_raw));

        let idx = if let Some((_, idx)) = index_for_name.iter().find(|(n, _)| *n == name) {
            *idx
        } else {
            let idx = u8::try_from(index_for_name.len()).unwrap_or(0);
            if usize::from(idx) >= XKB_NUM_VIRTUAL_MODS {
                continue; // out of vmod slots; ignore extras
            }
            index_for_name.push((name, idx));
            names.push((idx, name));
            idx
        };
        present_mask |= 1 << idx;
        bindings[usize::from(idx)] |= real_mod;
        vmodmap.push((kc_raw, 1 << idx));
    }

    VirtualModData {
        present_mask,
        bindings,
        names,
        vmodmap,
    }
}

/// Build the core `GetModifierMapping` table from the live keymap.
///
/// Returns `(keycodes_per_modifier, data)` where `data` is
/// `8 * keycodes_per_modifier` bytes: the keycodes assigned to each
/// of Shift, Lock, Control, Mod1, Mod2, Mod3, Mod4, Mod5 in that
/// order, zero-padded per row. Derived by probing each keycode's
/// real-modifier mask in the live keymap ([`real_mod_mask_for_keycode`])
/// — the same source of truth as the XKB `GetMap` modifier-map — so the
/// core and XKB views of "which key is Super/Alt/…" never disagree.
pub(super) fn modifier_mapping_from_keymap(keymap: &Keymap) -> (u8, Vec<u8>) {
    // One row per standard X11 modifier bit, indexed by bit position
    // (Shift=0, Lock=1, Control=2, Mod1=3, …, Mod5=7).
    let mut rows: [Vec<u8>; 8] = Default::default();

    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);

    for kc_raw in min_kc..=max_kc {
        let kc = Keycode::new(u32::from(kc_raw));
        if keymap.num_layouts_for_key(kc) == 0 {
            continue;
        }
        if keymap.key_get_syms_by_level(kc, 0, 0).is_empty() {
            continue;
        }
        // Real-modifier mask probed from the live keymap (same source as
        // the XKB GetMap modifier-map), so the core and XKB views never
        // disagree. A key may activate more than one real-mod bit; push
        // it into every matching row.
        let mask = real_mod_mask_for_keycode(keymap, u32::from(kc_raw));
        if mask == 0 {
            continue;
        }
        for (row, kcs) in rows.iter_mut().enumerate() {
            if mask & (1u8 << row) != 0 {
                kcs.push(kc_raw);
            }
        }
    }

    let kpm = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let mut data = Vec::with_capacity(8 * kpm);
    for row in &rows {
        for i in 0..kpm {
            data.push(row.get(i).copied().unwrap_or(0));
        }
    }
    (u8::try_from(kpm).unwrap_or(u8::MAX), data)
}

/// X11 modifier-map bitmask that picks `Shift` (real-mod bit 0). The
/// derived `TWO_LEVEL` key-type's map entry uses it to say "Shift
/// selects level 1"; referenced from the GetMap structural tests.
#[cfg(test)]
const SHIFT_MASK: u8 = 0x01;

/// XKB UseExtension reply (minor=0). Fixed 32 bytes.
/// Reports success and server protocol version 1.0.
pub(super) fn reply_use_extension() -> Vec<u8> {
    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // success
    // [2..4] sequence: rewritten by caller
    // [4..8] extra length in 4-byte units = 0
    r[8] = 1; // server-major
    r[9] = 0; // server-minor
    r
}

/// XKB GetControls reply (minor=6). Fixed 92 bytes
/// (`sz_xkbGetControlsReply`). Field offsets follow `xkbGetControlsReply`
/// in `/usr/include/X11/extensions/XKBproto.h`:
///   [0] type, [1] deviceID, [2..4] seq, [4..8] length,
///   [8] mkDfltBtn, [9] numGroups, [10] groupsWrap, [11] internalMods,
///   [12] ignoreLockMods, [13] internalRealMods,
///   [14] ignoreLockRealMods, [15] pad1,
///   [16..18] internalVMods, [18..20] ignoreLockVMods,
///   [20..22] repeatDelay, [22..24] repeatInterval,
///   [24..26] slowKeysDelay, [26..28] debounceDelay,
///   [28..30] mkDelay, [30..32] mkInterval,
///   [32..34] mkTimeToMax, [34..36] mkMaxSpeed,
///   [36..38] mkCurve, [38..40] axOptions,
///   [40..42] axTimeout, [42..44] axtOptsMask,
///   [44..46] axtOptsValues, [46..48] pad2,
///   [48..52] axtCtrlsMask, [52..56] axtCtrlsValues,
///   [56..60] enabledCtrls, [60..92] perKeyRepeat[32].
///
/// xkbcommon's `get_controls` checks
/// `reply->numGroups > 0 && reply->numGroups <= 4` (verified
/// against `objdump` of libxkbcommon-x11.so.0.13.1) — so the
/// previous reply with `numGroups=0` and `repeatDelay/interval/
/// enabledCtrls` written at the wrong offsets failed the keymap
/// build for any xkbcommon-using client.
pub(super) fn reply_get_controls(keymap: &Keymap) -> Vec<u8> {
    let mut r = vec![0u8; 92];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [4..8] extra length = (92-32)/4 = 15
    r[4..8].copy_from_slice(&15u32.to_le_bytes());
    // numGroups: xkbcommon requires 1..=4; clamp from keymap.num_layouts()
    // (may be 0 for an empty keymap).
    let num_groups: u8 = u8::try_from(keymap.num_layouts()).unwrap_or(1).clamp(1, 4);
    r[9] = num_groups;
    // Repeat delay = 500ms, interval = 33ms (≈30 Hz)
    r[20..22].copy_from_slice(&500_u16.to_le_bytes());
    r[22..24].copy_from_slice(&33_u16.to_le_bytes());
    // EnabledControls: RepeatKeys (bit 0) | PerKeyRepeat — pick
    // RepeatKeys so xkbcommon enables auto-repeat by default.
    r[56..60].copy_from_slice(&0x0000_0001_u32.to_le_bytes());
    r
}

fn get_map_requested_parts(body: &[u8]) -> u16 {
    // Request body after the core X11 4-byte header:
    // deviceSpec:CARD16, full:MASK, partial:MASK, ...
    if body.len() < 6 {
        return XKB_MAP_PARTS_EMITTED;
    }

    let full = u16::from_le_bytes([body[2], body[3]]);
    let partial = u16::from_le_bytes([body[4], body[5]]);
    (full | partial) & XKB_MAP_PARTS_EMITTED
}

pub(super) fn reply_get_map_for_request(keymap: &Keymap, body: &[u8]) -> Vec<u8> {
    reply_get_map_for_parts(keymap, get_map_requested_parts(body))
}

/// XKB GetMap reply (minor=8). Builds a wire-correct full reply from
/// `xkbcommon::Keymap` — real key types, per-key syms, and a
/// modifier map — so xkbcommon-x11 clients (wezterm via xkbcommon-rs,
/// every modern toolkit using libxkbcommon) get a usable keymap
/// rather than `NULL`.
///
/// What's published:
/// * Two `KeyTypes`: `ONE_LEVEL` (no modifiers, single level) and
///   `TWO_LEVEL` (Shift→level 1). Wider keys still slot into
///   `TWO_LEVEL`; xkbcommon then derives higher levels from the
///   `kt_index` + level data without us having to encode
///   `ALPHABETIC` / `KEYPAD`.
/// * Per-key `KeySymMap` entries covering every keyboard group
///   (`num_groups = num_layouts_for_key`, capped at 4), `width =
///   max level count across those groups`, and the keysyms pulled
///   straight from xkbcommon in group-major order. Keys with no
///   syms get the 8-byte header only (width=0, num_groups=0).
/// * `ModifierMap` populated by probing each key's real-modifier mask
///   in the live keymap (`real_mod_mask_for_keycode`) so Shift/Ctrl/Alt/
///   Lock/AltGr translate correctly on the client — option-agnostic
///   (e.g. ISO_Level3_Shift→Mod5 under lv3:ralt_switch, not Mod1).
/// * `KeyActions` advertises the full `[min, max]` range with
///   per-key counts of zero — xkbcommon's `get_actions` requires
///   exact range coverage, but accepts no actions per key.
/// * `KeyBehaviors` advertises the full `[min, max]` range with
///   `totalKeyBehaviors = 0` and no section body — every key has the
///   default behaviour. The bit must be in `present` regardless:
///   libX11 allocates `server->behaviors` from it alone (GH #150).
/// * `ExplicitComponents` stays empty — xkbcommon's per-section
///   validators tolerate that here.
///
/// Reply layout follows xkb.xml's `GetMap` switch order, which is
/// XML order, *not* bit-position order:
///   KeyTypes → KeySyms → KeyActions → KeyBehaviors → VirtualMods
///   → ExplicitComponents → ModifierMap → VirtualModMap.
pub(super) fn reply_get_map(keymap: &Keymap) -> Vec<u8> {
    reply_get_map_for_parts(keymap, XKB_MAP_PARTS_EMITTED)
}

fn reply_get_map_for_parts(keymap: &Keymap, requested_parts: u16) -> Vec<u8> {
    let present = requested_parts & XKB_MAP_PARTS_EMITTED;
    let include_key_types = present & XKB_MAP_PART_KEY_TYPES != 0;
    let include_key_syms = present & XKB_MAP_PART_KEY_SYMS != 0;
    let include_key_actions = present & XKB_MAP_PART_KEY_ACTIONS != 0;
    let include_key_behaviors = present & XKB_MAP_PART_KEY_BEHAVIORS != 0;
    let include_virtual_mods = present & XKB_MAP_PART_VIRTUAL_MODS != 0;
    let include_explicit = present & XKB_MAP_PART_EXPLICIT_COMPONENTS != 0;
    let include_modifier_map = present & XKB_MAP_PART_MODIFIER_MAP != 0;
    let include_virtual_mod_map = present & XKB_MAP_PART_VIRTUAL_MOD_MAP != 0;

    // X11 keycodes are CARD8 — xkbcommon's keymap can carry a wider
    // range (min=9, max=709 for the default us layout). Clamp into
    // [8, 255] so wire counts fit in u8 and ensure min <= max.
    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);
    let n_keys: u8 = max_kc - min_kc + 1;

    // Derive the real key-type table once. Its `types` (≥ 4: the seeded
    // ONE_LEVEL/TWO_LEVEL/ALPHABETIC/KEYPAD plus any derived higher-level
    // types — notably the AltGr FOUR_LEVEL letters) are serialised into
    // the KeyTypes section below, and each key's `ktIndex[group]` is
    // taken from `type_index_for`. This is what lets a client reach
    // level ≥ 2 (AltGr+e → €): the published type's map says
    // LevelThree(Mod5 0x80) → level 2.
    let key_types = key_types_from_keymap(keymap);

    // Walk every keyboard group for each keycode in the published
    // range and snapshot the data we'll serialise. A multi-group
    // keymap (e.g. `us,de`) exposes each group's keysyms in a single
    // group-major KeySymMap entry so clients can resolve the active
    // group's level-0 keysym (AltGr / layout switch).
    let mut keys: Vec<KeyData> = Vec::with_capacity(usize::from(n_keys));
    let mut modmap: Vec<ModMapEntry> = Vec::new();
    let mut total_syms: u32 = 0;
    for kc_raw in min_kc..=max_kc {
        let kc = Keycode::new(u32::from(kc_raw));
        // Clamp the group count to the XKB ceiling (4). A key with no
        // layouts yields num_groups == 0 and the 8-byte header only.
        let layouts = keymap.num_layouts_for_key(kc);
        let mut num_groups: u8 =
            u8::try_from(layouts.min(u32::from(XKB_NUM_KBD_GROUPS))).unwrap_or(XKB_NUM_KBD_GROUPS);

        // width = max level count across the published groups. xkb.xml
        // uses a single width for all groups in the entry; narrower
        // groups get NoSymbol-padded up to it below.
        let mut width: u8 = 0;
        let mut kt_index = [0u8; 4];
        for group in 0..num_groups {
            let levels = keymap.num_levels_for_key(kc, u32::from(group));
            // u8::MAX is more than enough — XKB caps each key at 8
            // levels in practice; clamp defensively.
            let g_width: u8 = u8::try_from(levels).unwrap_or(u8::MAX);
            width = width.max(g_width);
            // Per-group type index from the derived table (C1). This is
            // the real type whose modifier map lets the client reach the
            // AltGr layer (level ≥ 2); the old `g_width >= 2 ? 1 : 0`
            // heuristic could only ever point at TWO_LEVEL.
            kt_index[usize::from(group)] = key_types.type_index_for(kc_raw, group);
        }
        // A key with no levels at all carries no syms; publish the
        // 8-byte header (num_groups == 0), matching prior behaviour.
        if width == 0 {
            num_groups = 0;
            kt_index = [0u8; 4];
        }

        // Group-major sym table: [g0_l0, g0_l1, …, g1_l0, …]. Levels
        // beyond a group's own level count are NoSymbol (0).
        let mut syms: Vec<u32> = Vec::with_capacity(usize::from(width) * usize::from(num_groups));
        for group in 0..u32::from(num_groups) {
            for level in 0..u32::from(width) {
                let level_syms = keymap.key_get_syms_by_level(kc, group, level);
                syms.push(level_syms.first().map(|s| s.raw()).unwrap_or(0));
            }
        }
        let nsyms_this = u32::from(width) * u32::from(num_groups);
        total_syms = total_syms.saturating_add(nsyms_this);
        // Capture modmap entry from the real-modifier mask this key
        // actually activates in the live keymap (probed via a scratch
        // xkb state). A key is a modifier key iff that mask is non-zero.
        // This is option-agnostic and correct where the keysym table was
        // not (e.g. ISO_Level3_Shift→Mod5 under lv3:ralt_switch, not Mod1).
        let mut mod_bit = 0u8;
        let mut mod_lock = false;
        if num_groups != 0 && !syms.is_empty() {
            let bit = real_mod_mask_for_keycode(keymap, u32::from(kc_raw));
            if bit != 0 {
                modmap.push(ModMapEntry {
                    keycode: kc_raw,
                    mods: bit,
                });
                mod_bit = bit;
                // Caps_Lock (0xFFE5) / Num_Lock (0xFF7F) are LOCK
                // modifiers (LockMods); everything else is SetMods.
                mod_lock = matches!(syms.first().copied(), Some(0xFFE5 | 0xFF7F));
            }
        }
        keys.push(KeyData {
            width,
            num_groups,
            kt_index,
            syms,
            mod_bit,
            mod_lock,
        });
    }

    let total_modmap = u8::try_from(modmap.len()).unwrap_or(u8::MAX);

    // Virtual-modifier section, derived from the keymap.
    let vmod = virtual_mods_from_keymap(keymap);

    // -- Section sizes --------------------------------------------
    // KeyTypes: the derived table (`key_types.types`), serialised in
    // index order. Each `xkbKeyTypeWireDesc` is an 8-byte header plus
    // `nMapEntries` × 8-byte `xkbKTMapEntryWireDesc`. The table always
    // carries ≥ 4 types (the XKB required seed: ONE_LEVEL / TWO_LEVEL /
    // ALPHABETIC / KEYPAD) — Xlib's `XkbAllocClientMap` rejects
    // `nTypes < XkbNumRequiredTypes` (= 4) with BadValue — but now also
    // carries the derived higher-level types (FOUR_LEVEL AltGr letters,
    // KEYPAD/NumLock, …) so clients can resolve level ≥ 2.
    let n_types = u8::try_from(key_types.types.len()).unwrap_or(u8::MAX);
    let key_types_bytes: usize = key_types
        .types
        .iter()
        .map(|t| 8 + 8 * t.map_entries.len())
        .sum();
    let key_types_bytes = if include_key_types {
        key_types_bytes
    } else {
        0
    };

    // KeySyms: 8-byte header + nSyms * 4 per key.
    let key_syms_bytes: usize = keys
        .iter()
        .map(|k| 8 + 4 * usize::from(k.width) * usize::from(k.num_groups))
        .sum();
    let key_syms_bytes = if include_key_syms { key_syms_bytes } else { 0 };

    // KeyActions: nKeyActions CARD8 counts + pad to 4-byte align +
    // `totalActs` × 8-byte action structs. A modifier key carries one
    // action per sym slot (SetMods/LockMods); every other key carries
    // none. Emitting these lets xkbcommon track modifier state from key
    // events (GH #59) — previously totalActs was 0 and a client that
    // started with a modifier latched could never clear it.
    let nk = usize::from(n_keys);
    let actions_count_pad = (4 - nk % 4) % 4;
    let total_acts: u32 = keys
        .iter()
        .filter(|k| k.mod_bit != 0)
        .map(|k| u32::from(k.width) * u32::from(k.num_groups))
        .sum();
    let key_actions_bytes: usize = nk + actions_count_pad + (total_acts as usize) * 8;
    let key_actions_bytes = if include_key_actions {
        key_actions_bytes
    } else {
        0
    };

    // ModifierMap: 2 bytes per entry + pad to 4-byte align.
    let modmap_raw_bytes: usize = usize::from(total_modmap) * 2;
    let modmap_pad = (4 - modmap_raw_bytes % 4) % 4;
    let modmap_bytes: usize = modmap_raw_bytes + modmap_pad;
    let modmap_bytes = if include_modifier_map {
        modmap_bytes
    } else {
        0
    };

    // VirtualMods: one CARD8 binding per present vmod, padded to a
    // 4-byte boundary (Xorg `XkbPaddedSize`).
    let vmod_count: usize = vmod.present_mask.count_ones() as usize;
    let vmod_pad = (4 - vmod_count % 4) % 4;
    let vmod_bytes: usize = vmod_count + vmod_pad;
    let vmod_bytes = if include_virtual_mods { vmod_bytes } else { 0 };
    // VirtualModMap: `xkbVModMapWireDesc` { key(1) pad(1) vmods(2) } per
    // entry — already 4-byte sized, no extra pad.
    let vmodmap_bytes: usize = vmod.vmodmap.len() * 4;
    let vmodmap_bytes = if include_virtual_mod_map {
        vmodmap_bytes
    } else {
        0
    };
    // ExplicitComponents stays empty (0 bytes).

    let extra = key_types_bytes
        + key_syms_bytes
        + key_actions_bytes
        + vmod_bytes
        + modmap_bytes
        + vmodmap_bytes;
    let total = 40 + extra;
    let length_words = u32::try_from((total - 32) / 4).unwrap_or(u32::MAX);

    // -- Fixed 40-byte reply header ------------------------------
    let mut r = vec![0u8; total];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    r[4..8].copy_from_slice(&length_words.to_le_bytes());
    r[10] = min_kc;
    r[11] = max_kc;
    r[12..14].copy_from_slice(&present.to_le_bytes());
    if include_key_types {
        // [14] firstType=0
        r[15] = n_types; // nTypes — derived table size (≥ 4)
        r[16] = n_types; // totalTypes
    }
    if include_key_syms {
        r[17] = min_kc; // firstKeySym
        r[18..20].copy_from_slice(&u16::try_from(total_syms).unwrap_or(u16::MAX).to_le_bytes());
        r[20] = n_keys; // nKeySyms — covers full range
    }
    if include_key_actions {
        r[21] = min_kc; // firstKeyAction
        r[22..24].copy_from_slice(&u16::try_from(total_acts).unwrap_or(u16::MAX).to_le_bytes());
        r[24] = n_keys; // nKeyActions — covers full range
    }
    // KeyBehaviors: header fields only, no section body. We have no
    // non-default behaviours, so `totalKeyBehaviors` stays 0 and the
    // reply length is unaffected — but the range fields and the bit in
    // `present` must still be there, because libX11 allocates its
    // client-side `server->behaviors` array off that bit (GH #150).
    // Xorg does exactly this for an all-default keymap (xkb.c:1538-1549,
    // 1428-1429): first = min_key_code, n = the full keycode range,
    // total = 0. Offsets 25/26/27 per `xkbGetMapReply` in XKBproto.h.
    if include_key_behaviors {
        r[25] = min_kc; // firstKeyBehavior
        r[26] = n_keys; // nKeyBehaviors — covers full range
        // [27] totalKeyBehaviors = 0 — empty section, no body bytes
    }
    if include_explicit {
        r[28] = min_kc; // firstKeyExplicit; empty section
    }
    if include_modifier_map {
        r[31] = min_kc; // firstModMapKey
        r[32] = n_keys; // nModMapKeys (range; totalModMapKeys is actual list length)
        r[33] = total_modmap;
    }
    if include_virtual_mod_map {
        r[34] = min_kc; // firstVModMapKey
        r[35] = n_keys; // nVModMapKeys — covers full range
        r[36] = u8::try_from(vmod.vmodmap.len()).unwrap_or(u8::MAX); // totalVModMapKeys
    }
    if include_virtual_mods {
        r[38..40].copy_from_slice(&vmod.present_mask.to_le_bytes()); // virtualMods
    }

    // -- Section bodies ------------------------------------------
    let mut off = 40;

    // KeyTypes: serialise the derived table in index order. We use
    // REAL modifiers only (no virtual mods in our types): the type
    // header `mask`/`realMods` is the OR of all entry real-mod masks,
    // `vmods=0`. Each `xkbKTMapEntryWireDesc` carries
    // { active=1, mask=real_mods, level, realMods=real_mods, vmods=0,
    // pad=0 }. The client matches the key event's effective real-mod
    // state against entry `mask` to pick the level (e.g. 0x80 matches
    // the `{mask:0x80 → 2}` entry → € at level 2). ONE_LEVEL is an
    // 8-byte header with no entries.
    if include_key_types {
        for t in &key_types.types {
            let or_mods: u8 = t.map_entries.iter().fold(0u8, |acc, e| acc | e.real_mods);
            r[off] = or_mods; // mods_mask
            r[off + 1] = or_mods; // mods_mods (realMods)
            // [off+2..off+4] mods_vmods = 0
            r[off + 4] = t.num_levels; // numLevels
            r[off + 5] = u8::try_from(t.map_entries.len()).unwrap_or(u8::MAX); // nMapEntries
            // [off+6] hasPreserve=0, [off+7] pad
            let mut eoff = off + 8;
            for e in &t.map_entries {
                r[eoff] = 1; // active = true
                r[eoff + 1] = e.real_mods; // mask
                r[eoff + 2] = e.level; // level
                r[eoff + 3] = e.real_mods; // realMods
                // [eoff+4..+6] virtualMods=0, [eoff+6..+8] pad
                eoff += 8;
            }
            off = eoff;
        }
    }

    // KeySyms: per-key KeySymMap.
    if include_key_syms {
        for k in &keys {
            // [off..off+4] kt_index[4] — one KeyTypes index per group;
            // groups beyond num_groups stay 0 (ONE_LEVEL), within nTypes.
            r[off..off + 4].copy_from_slice(&k.kt_index);
            // [off+4] groupInfo: low 4 bits = num_groups
            r[off + 4] = k.num_groups & 0x0F;
            r[off + 5] = k.width;
            let nsyms = u16::try_from(k.syms.len()).unwrap_or(u16::MAX);
            r[off + 6..off + 8].copy_from_slice(&nsyms.to_le_bytes());
            let mut sym_off = off + 8;
            for sym in &k.syms {
                r[sym_off..sym_off + 4].copy_from_slice(&sym.to_le_bytes());
                sym_off += 4;
            }
            off = sym_off;
        }
    }

    // KeyActions: per-key action count (modifier keys = nSyms, else 0),
    // padded to a 4-byte boundary, then the action structs in key order.
    if include_key_actions {
        for k in &keys {
            r[off] = if k.mod_bit != 0 {
                u8::try_from(usize::from(k.width) * usize::from(k.num_groups)).unwrap_or(u8::MAX)
            } else {
                0
            };
            off += 1;
        }
        off += actions_count_pad;
        // One XkbModAction per sym slot of each modifier key: SetMods
        // (type 1) for plain modifiers, LockMods (type 3) for Caps/Num lock.
        // mask = realMods = the key's real-mod bit; flags = 0; vmods = 0.
        // (8-byte action: type, flags, mask, realMods, vmods1, vmods2, pad,
        // pad.) This is what tells xkbcommon "this key sets/clears Mod4".
        for k in &keys {
            if k.mod_bit == 0 {
                continue;
            }
            let act_type: u8 = if k.mod_lock { 3 } else { 1 };
            let n_acts = usize::from(k.width) * usize::from(k.num_groups);
            for _ in 0..n_acts {
                r[off] = act_type; // type
                // [off + 1] flags = 0
                r[off + 2] = k.mod_bit; // mask
                r[off + 3] = k.mod_bit; // realMods
                // [off + 4 ..= off + 7] vmods (2) + pad (2) = 0
                off += 8;
            }
        }
    }

    // VirtualMods: one CARD8 real-mod binding per present vmod, in
    // ascending bit order, then pad to a 4-byte boundary. Matches
    // Xorg `XkbSendMap` (xkb.c:1430-1438).
    if include_virtual_mods {
        for i in 0..XKB_NUM_VIRTUAL_MODS {
            if vmod.present_mask & (1 << i) != 0 {
                r[off] = vmod.bindings[i];
                off += 1;
            }
        }
        off += vmod_pad;
    }
    // ExplicitComponents empty (0 entries, 0 pad).

    // ModifierMap: 2 bytes per entry, then pad.
    if include_modifier_map {
        for entry in &modmap {
            r[off] = entry.keycode;
            r[off + 1] = entry.mods;
            off += 2;
        }
        off += modmap_pad;
    }

    // VirtualModMap: `xkbVModMapWireDesc` { key, pad, vmods(CARD16) }
    // per entry. Combined with the ModifierMap, lets clients resolve
    // each vmod to its real modifier (`XkbVirtualModsToReal`).
    if include_virtual_mod_map {
        for (key, vmods) in &vmod.vmodmap {
            r[off] = *key;
            // r[off + 1] pad = 0
            r[off + 2..off + 4].copy_from_slice(&vmods.to_le_bytes());
            off += 4;
        }
    }

    debug_assert_eq!(off, total, "GetMap reply body length matches total");
    r
}

/// XKB GetNames reply (minor=17). The `which` mask advertises
/// `KeyTypeNames|KTLevelNames|KeyNames|VirtualModNames`
/// (bits 6,7,9,11 = 0x40|0x80|0x200|0x800 = `0xAC0`), the bitset
/// xkbcommon's `get_names_required` validates. (Verified against
/// `objdump` of `libxkbcommon-x11.so.0.13.1`'s `get_names`: the
/// AND-mask in the `FAIL_UNLESS` is `0xac0`.)
///
/// The reply must agree with `reply_get_map` on `[min_kc, max_kc]`
/// and the type count: xkbcommon's `get_key_names` asserts
/// `firstKey == min_key_code`, `firstKey + nKeys - 1 == max_key_code`,
/// and `reply->{min,max}KeyCode == keymap->{min,max}_key_code`;
/// `get_type_names` asserts `reply->nTypes == keymap->num_types`.
///
/// All name slots carry REAL interned atoms (component names from
/// the compiled RMLVO, canonical type/level names, per-key names
/// from `xkb_keymap_key_get_name`). Plain libX11 clients
/// (xdotool, e16) `XGetAtomName` every atom in this reply — the
/// previous zero-atom stub made them exit on BadAtom. The `nTypes`,
/// `nLevelsPerType` list, and `nKTLevels` are all sourced from the
/// SAME `key_types_from_keymap` derivation `reply_get_map` uses, so
/// the two replies agree by construction.
///
/// Canonical type name by table index / shape ([`type_name_for`]):
/// seeded indices 0..=3 are ONE_LEVEL / TWO_LEVEL / ALPHABETIC /
/// KEYPAD; derived types take ONE_LEVEL / TWO_LEVEL / FOUR_LEVEL by
/// `num_levels`, falling back to a synthesized `type<N>`. Level
/// names by index ([`level_name_for`]): Base / Shift / Alt Base /
/// Shift Alt, then `Level<n+1>`.
fn type_name_for(index: usize, t: &KeyTypeDesc) -> String {
    // Seeded indices 0..=3 carry the canonical XKB required-type names
    // (matches the C1 seed order in `key_types_from_keymap`).
    match index {
        0 => return "ONE_LEVEL".to_owned(),
        1 => return "TWO_LEVEL".to_owned(),
        2 => return "ALPHABETIC".to_owned(),
        3 => return "KEYPAD".to_owned(),
        _ => {}
    }
    // Derived types: name by level count; unknown shapes fall back to a
    // synthesized non-empty name so every slot interns a real atom.
    match t.num_levels {
        1 => "ONE_LEVEL".to_owned(),
        2 => "TWO_LEVEL".to_owned(),
        4 => "FOUR_LEVEL".to_owned(),
        _ => format!("type{index}"),
    }
}

/// Canonical XKB shift-level name for a 0-based level index.
fn level_name_for(level: u8) -> String {
    match level {
        0 => "Base".to_owned(),
        1 => "Shift".to_owned(),
        2 => "Alt Base".to_owned(),
        3 => "Shift Alt".to_owned(),
        n => format!("Level{}", u16::from(n) + 1),
    }
}

pub(super) fn reply_get_names(
    keymap: &Keymap,
    rmlvo: &XkbRmlvo,
    intern_atom: &mut dyn FnMut(&str) -> u32,
) -> Vec<u8> {
    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);
    let n_keys: u8 = max_kc - min_kc + 1;

    // Virtual modifiers (same derivation as GetMap). VirtualModNames
    // must carry one atom per present vmod, in ascending bit order, so
    // a client can match "Super"/"Alt"/… to the binding GetMap sent.
    let vmod = virtual_mods_from_keymap(keymap);
    let vmod_count: usize = vmod.present_mask.count_ones() as usize;

    // -- which mask -----------------------------------------------
    // KeyTypeNames|KTLevelNames|VirtualModNames|KeyNames is what
    // xkbcommon's `get_names_required` enforces (0xAC0). But
    // `get_names()` in libxkbcommon also unconditionally reads
    // `list.keycodesName`, `list.symbolsName`, `list.typesName`,
    // and `list.compatName` from a *stack-uninitialized*
    // `xcb_xkb_get_names_value_list_t list;` (keymap.c:1139-1146).
    // xcb-generated `value_list_unpack` only writes fields whose
    // bit is set in `which`; an absent bit leaves stack garbage
    // there, which xkbcommon then dispatches as GetAtomName
    // requests. We saw the resulting bogus atoms (0xAE4BAA70,
    // 22057, …) in the wire log. Set Keycodes|Symbols|Types|Compat
    // (0x35) on top of 0xAC0 so xcb actually writes zeros into
    // those fields.
    const REQUIRED: u32 = 0x0000_0AC0; // KeyTypeNames|KTLevelNames|VirtualModNames|KeyNames
    const UNCONDITIONALLY_READ: u32 = 0x0000_0035; // Keycodes|Symbols|Types|Compat
    let which: u32 = REQUIRED | UNCONDITIONALLY_READ;

    // Derive the SAME key-type table reply_get_map serialises (C1).
    // `key_types_from_keymap` is deterministic, so the table here is
    // byte-for-byte the one GetMap published: identical `nTypes` and
    // identical per-type `num_levels` ordering. That is the load-bearing
    // GetMap/GetNames consistency invariant — xkbcommon-x11 reads both
    // replies and rejects a keymap whose nTypes / level counts disagree.
    let key_types = key_types_from_keymap(keymap);
    let n_types: usize = key_types.types.len();
    // nKTLevels = Σ over the derived types of `num_levels` — the total
    // level-name ATOM count.
    let kt_level_names_count: usize = key_types
        .types
        .iter()
        .map(|t| usize::from(t.num_levels))
        .sum();

    // -- Section sizes (in xkb.xml switch order, which is bit
    // order — Keycodes(0)→Geometry(1)→Symbols(2)→PhysSymbols(3)→
    // Types(4)→Compat(5)→KeyTypeNames(6)→KTLevelNames(7)→
    // IndicatorNames(8)→VirtualModNames(9)→GroupNames(10)→
    // KeyNames(11)→KeyAliases(12)→RGNames(13)). For us:
    //
    // * keycodesName   ATOM = 4 bytes  (Keycodes)
    // * symbolsName    ATOM = 4 bytes  (Symbols)
    // * typesName      ATOM = 4 bytes  (Types)
    // * compatName     ATOM = 4 bytes  (Compat)
    // * typeNames[nTypes] ATOM = nTypes*4 bytes (KeyTypeNames) — must
    //                                  match GetMap's nTypes
    // * nLevelsPerType[nTypes] + pad-to-4 + ktLevelNames[ΣnumLevels]*4
    //                                  bytes (KTLevelNames)
    // * virtualModNames: one ATOM per present vmod (VirtualModNames)
    // * keyNames[nKeys] KeyName(4) = nKeys * 4 bytes (KeyNames)
    let unconditional_names_bytes = 4 * 4;
    let key_type_names_bytes = n_types * 4;
    let kt_levels_count = n_types;
    let kt_levels_count_pad = (4 - kt_levels_count % 4) % 4;
    let kt_level_names_bytes = kt_levels_count + kt_levels_count_pad + kt_level_names_count * 4;
    let nk = usize::from(n_keys);
    let key_names_bytes = nk * 4;
    // VirtualModNames: one ATOM per present vmod (4 bytes each).
    let vmod_names_bytes = vmod_count * 4;
    let extra = unconditional_names_bytes
        + key_type_names_bytes
        + kt_level_names_bytes
        + vmod_names_bytes
        + key_names_bytes;
    let total = 32 + extra;

    let mut r = vec![0u8; total];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID
    let length_words = u32::try_from(extra / 4).unwrap_or(u32::MAX);
    r[4..8].copy_from_slice(&length_words.to_le_bytes());
    r[8..12].copy_from_slice(&which.to_le_bytes());
    r[12] = min_kc;
    r[13] = max_kc;
    r[14] = u8::try_from(n_types).unwrap_or(u8::MAX); // nTypes — matches GetMap
    // [15] groupNames = 0
    r[16..18].copy_from_slice(&vmod.present_mask.to_le_bytes()); // virtualMods
    r[18] = min_kc; // firstKey
    r[19] = n_keys; // nKeys — full range
    // [20..24] indicators = 0
    // [24] nRadioGroups = 0
    // [25] nKeyAliases = 0
    // [26..28] nKTLevels = Σ num_levels over the derived types.
    r[26..28].copy_from_slice(
        &u16::try_from(kt_level_names_count)
            .unwrap_or(u16::MAX)
            .to_le_bytes(),
    );
    // [28..32] pad

    // -- Body ----------------------------------------------------
    // Every ATOM slot carries a REAL interned atom. The previous
    // zero-atom stub was tuned for xkbcommon (whose
    // `get_escaped_atom_name` short-circuits atom == 0) but plain
    // libX11 clients (xdotool, e16) XGetAtomName every name in the
    // reply — atom 0 → BadAtom → the default error handler exits
    // the client (the e16-in-vng blocker).
    let mut off = 32;
    // keycodesName + symbolsName + typesName + compatName, in bit
    // order (Keycodes=0, Symbols=2, Types=4, Compat=5).
    //
    // `symbolsName` is derived from the active RMLVO so it reflects
    // the layout the server actually compiled. This is a best-effort
    // approximation of the KcCGST `symbols` string — NOT what
    // `xkbcomp` would resolve: it omits `options` and uses a
    // simplified per-group join for a multi-layout RMLVO (`us,ru`).
    // The actual keysyms reach clients via GetMap; symbolsName is
    // informational metadata only. keycodesName/typesName/compatName
    // stay at the canonical values for the evdev rules the server uses.
    //
    // Per-layout segment: "<layout>" or "<layout>(<variant>)".
    let layouts: Vec<&str> = rmlvo.layout.split(',').collect();
    let variants: Vec<&str> = rmlvo.variant.split(',').collect();
    let mut segs = Vec::with_capacity(layouts.len());
    for (i, l) in layouts.iter().enumerate() {
        match variants.get(i) {
            Some(v) if !v.is_empty() => segs.push(format!("{l}({v})")),
            _ => segs.push((*l).to_string()),
        }
    }
    // Approximate KcCGST symbols string; informational only.
    let symbols_name = format!("pc+{}+inet(evdev)", segs.join("+"));
    let names: [&str; 4] = [
        "evdev+aliases(qwerty)", // keycodesName
        &symbols_name,           // symbolsName — derived from active RMLVO
        "complete",              // typesName
        "complete",              // compatName
    ];
    for name in names {
        let atom = intern_atom(name);
        r[off..off + 4].copy_from_slice(&atom.to_le_bytes());
        off += 4;
    }
    // typeNames: one ATOM per derived type, in the SAME index order
    // GetMap serialised. Every slot interns a REAL non-zero atom —
    // plain libX11 clients XGetAtomName every name and atom 0 → BadAtom
    // → client exit. Canonical name by index/shape (see
    // `type_name_for`); unknown shapes fall back to a synthesized
    // "type<N>" so no slot is ever empty.
    for (i, t) in key_types.types.iter().enumerate() {
        let name = type_name_for(i, t);
        let atom = intern_atom(&name);
        r[off..off + 4].copy_from_slice(&atom.to_le_bytes());
        off += 4;
    }
    // KTLevelNames: nLevelsPerType[nTypes] = each type's `num_levels`,
    // padded to a 4-byte boundary, then Σ num_levels level-name ATOMs
    // emitted type-by-type (the canonical XKB shift-level names).
    for (i, t) in key_types.types.iter().enumerate() {
        r[off + i] = t.num_levels;
    }
    off += kt_levels_count + kt_levels_count_pad;
    for t in &key_types.types {
        for level in 0..t.num_levels {
            let name = level_name_for(level);
            let atom = intern_atom(&name);
            r[off..off + 4].copy_from_slice(&atom.to_le_bytes());
            off += 4;
        }
    }
    // VirtualModNames: one ATOM per present vmod, ascending bit order.
    // `vmod.names` is already (index, name) in ascending index order.
    for (_idx, name) in &vmod.names {
        let atom = intern_atom(name);
        r[off..off + 4].copy_from_slice(&atom.to_le_bytes());
        off += 4;
    }
    // KeyNames: char[4] per key (NOT atoms) — the keymap's canonical
    // key names ("ESC", "AE01", …) zero-padded/truncated to 4 bytes.
    // Keys the keymap doesn't name stay all-zero (anonymous).
    for i in 0..nk {
        let kc = u32::from(min_kc) + u32::try_from(i).unwrap_or(u32::MAX);
        if let Some(name) = keymap.key_get_name(Keycode::new(kc)) {
            for (j, b) in name.bytes().take(4).enumerate() {
                r[off + i * 4 + j] = b;
            }
        }
    }
    off += key_names_bytes;
    debug_assert_eq!(off, total, "GetNames reply body length matches total");
    r
}

/// XKB GetCompatMap reply (minor=10). 32-byte `sz_xkbGetCompatMapReply`
/// header + the per-group `xkbModsWireDesc` compat records.
///
/// MUST NOT be empty: libX11's `_XkbReadGetCompatMapReply` (XKBCompat.c)
/// unconditionally calls `_XkbInitReadBuffer(dpy, &buf, rep->length * 4)`
/// with no `if (rep->length)` guard (unlike the Map/Indicator/Names/Geometry
/// readers), and `_XkbInitReadBuffer` returns FALSE for `size <= 0`
/// (XKBRdBuf.c:40) → the reader returns `BadAlloc` → `XkbGetKeyboardByName`
/// BAILOUTs to NULL → every libX11 client (e.g. `setxkbmap`) fails with
/// "Error loading new keyboard description". Confirmed by gdb on `setxkbmap`.
/// So we always emit a non-empty body: the group-compat block.
///
/// `groupsRtrn=0x0f` (all four keyboard groups, as Xorg reports) + four
/// `xkbModsWireDesc` (mask, realMods, vmods:u16) records. The values are the
/// `complete`-ruleset constant (golden-vector-verified against the captured
/// Xorg reply, see docs/superpowers/findings/2026-06-25-altgr-4level-golden-vector.md
/// and the request-coverage audit): group 1 → none, groups 2-4 → Mod5 (0x80).
/// `nSIRtrn=0`: the sym-interpretation list stays deferred — it's informational
/// (libX11 accepts `nSI=0`, skipping the SI loop; clients re-derive interps),
/// and a faithful 124-entry encoder is tracked separately.
pub(super) fn reply_get_compat_map() -> Vec<u8> {
    // group-compat: 4 × xkbModsWireDesc (4 bytes each) = 16-byte body.
    const GROUP_COMPAT: [u8; 16] = [
        0x00, 0x00, 0x00, 0x00, // group 1: mask=0 realMods=0 vmods=0
        0x80, 0x80, 0x00, 0x00, // group 2: mask=Mod5 realMods=Mod5 vmods=0
        0x80, 0x80, 0x00, 0x00, // group 3
        0x80, 0x80, 0x00, 0x00, // group 4
    ];
    let mut r = vec![0u8; 32 + GROUP_COMPAT.len()];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [4..8] length = body words = 16 / 4 = 4 (MUST be > 0; see doc-comment).
    r[4..8].copy_from_slice(&4u32.to_le_bytes());
    r[8] = 0x0f; // groupsRtrn = all four keyboard groups
    // [9] pad1
    // [10..12] firstSIRtrn = 0
    // [12..14] nSIRtrn = 0 (sym-interpret list deferred)
    // [14..16] nTotalSI = 0
    // [16..32] pad2[16] = 0
    r[32..32 + GROUP_COMPAT.len()].copy_from_slice(&GROUP_COMPAT);
    r
}

/// XKB GetDeviceInfo reply (minor=24). The wire-correct *empty*
/// reply is 36 bytes, not 32 — `sizeof(xcb_xkb_get_device_info_reply_t)`
/// (verified via gcc on `xcb/xkb.h`) is 36 because the C struct
/// places `nameLen: CARD16` at offset 32 with 2 bytes of trailing
/// pad. xcb-based clients (xkbcommon-x11 inside `vkgears`,
/// `wezterm`, …) cast the libxcb reply pointer straight to that
/// struct and access `reply->nameLen` plus
/// `xcb_xkb_get_device_info_name(reply) = (char*)(reply + 1)`
/// — both **read past a 32-byte allocation**, producing garbage
/// atoms that the client then fans out as GetAtomName requests
/// (we saw 0xAE4BAA70, 0xAE4B5808, 22057 in the log). xkbcommon-x11
/// then errors out and returns NULL, so `vkgears` segfaults on the
/// resulting `xkb_keymap_ref(NULL)`.
///
/// We publish an empty keyboard: no LED feedbacks, no buttons, no
/// name string, no actions. That's still a 36-byte body — fixed
/// header + `nameLen=0` (2B) + pad-to-4 (2B) — with `length = 1`.
pub(super) fn reply_get_device_info() -> Vec<u8> {
    let mut r = vec![0u8; 36];
    r[0] = 1; // reply
    r[1] = 1; // deviceID = 1
    // [4..8] extra length = (36 - 32) / 4 = 1
    r[4..8].copy_from_slice(&1u32.to_le_bytes());
    // [8..10] present, [10..12] supported, [12..14] unsupported = 0
    // [14..16] nDeviceLedFBs = 0
    // [16] firstBtnWanted, [17] nBtnsWanted
    // [18] firstBtnRtrn, [19] nBtnsRtrn
    // [20..22] totalBtns = 0
    // [22] hasOwnState
    // [23] (padding/alignment)
    // [24..26] dfltKbdFB, [26..28] dfltLedFB
    // [28..32] devType atom = 0
    // [32..34] nameLen = 0
    // [34..36] pad align(4)
    r
}

/// XKB PerClientFlags reply (minor=21). Fixed 32 bytes.
/// Mirrors Xorg's reply shape: advertise the standard per-client flag
/// mask and report the requested value for changed bits. This keeps
/// clients that enable detectable auto-repeat from seeing an all-zero
/// capability/value pair.
pub(super) fn reply_per_client_flags(body: &[u8]) -> Vec<u8> {
    const XKB_PCF_ALL_FLAGS_MASK: u32 = 0x1f;

    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID
    // [2..4] sequence: rewritten by caller
    // [4..8] extra length in 4-byte units = 0
    r[8..12].copy_from_slice(&XKB_PCF_ALL_FLAGS_MASK.to_le_bytes());

    if body.len() >= 12 {
        let change = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
        let value = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        let effective = value & change & XKB_PCF_ALL_FLAGS_MASK;
        r[12..16].copy_from_slice(&effective.to_le_bytes());
    }

    r
}

/// Minimal all-zero 32-byte reply for XKB minors that clients tolerate silently.
/// Only use for minors with no required reply content (e.g. SetControls has none).
pub(super) fn reply_minimal(minor: u8) -> Vec<u8> {
    log::debug!("xkb: unimplemented minor {minor}, returning minimal reply");
    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID — must match the value returned by reply_get_map
    // and reply_get_controls etc.; xkbcommon-x11 cross-validates the
    // deviceID across replies and tears down the keymap when it
    // doesn't agree. GTK3's startup path probes minors 4 (GetState)
    // and 21 (PerClientFlags) through here.
    r
}

/// Per-group layout list extracted from an XKB `symbols` KcCGST
/// component string by [`parse_symbols_layouts`].
///
/// Both fields are comma-joined, one entry per keyboard group, in
/// group-slot order (group 1 first). They feed straight into
/// xkbcommon `new_from_names(layout=…, variant=…)` (Task 1b-2's
/// `recompile_keymap`), so the shapes match RMLVO's `layout`/`variant`
/// convention: `layouts = "us,de,us"`, `variants = ",,"`.
// Consumed by the XkbGetKbdByName layout-switch path
// (`KmsBackend::load_keymap_by_components`).
pub(super) struct SymbolsLayouts {
    /// Comma-joined layout codes in group order (e.g. `"us,de,us"`).
    pub layouts: String,
    /// Comma-joined variants, one slot per layout (e.g. `",polytonic"`);
    /// empty string for a group with no variant.
    pub variants: String,
    /// Comma-joined RMLVO option group:variant entries extracted from the
    /// behaviour partials in the symbols string (e.g.
    /// `"caps:none,lv3:ralt_switch"`). Empty string if none. These map
    /// straight onto xkbcommon `new_from_names(options=…)`. The
    /// `level3(ralt_switch)` chooser is the load-bearing one: it binds
    /// RAlt→ISO_Level3_Shift→Mod5, which is what makes AltGr (level 2/3)
    /// reachable. Dropping it leaves RAlt as Mod1 and breaks `€`/Belgian.
    pub options: String,
}

/// Maps a behaviour-partial bare name (the head of a `name(variant)`
/// symbols segment) to its RMLVO option *group* prefix, or `None` if the
/// name is not a recognised option partial. A recognised partial with a
/// variant becomes `group:variant` (e.g. `level3(ralt_switch)` →
/// `lv3:ralt_switch`, `capslock(none)` → `caps:none`).
///
/// NB: `pc*` models and the `inet*` family are NOT options — they carry
/// no chooser and are skipped entirely (see [`is_extra`]). This table is
/// the option subset of `SYMBOLS_EXTRAS`.
fn option_group_for(name: &str) -> Option<&'static str> {
    match name {
        "level3" | "lv3" => Some("lv3"),
        "level5" | "lv5" => Some("lv5"),
        "capslock" | "caps" => Some("caps"),
        "group" | "grp" => Some("grp"),
        "compose" => Some("compose"),
        "ctrl" => Some("ctrl"),
        "eurosign" => Some("eurosign"),
        "nbsp" => Some("nbsp"),
        "kpdl" => Some("kpdl"),
        "keypad" => Some("keypad"),
        _ => None,
    }
}

/// Non-layout tokens an XKB `symbols` string carries alongside the
/// real layouts — keyboard model (`pc`/`pc104`/…) and the various
/// behaviour partials (`inet(evdev)`, `group(…)`, `compose(…)`, …).
/// Matched against the bare token before any `(`/`:` suffix; the
/// `inet`/`group`/… entries are prefix-matched (see [`is_extra`]).
const SYMBOLS_EXTRAS: &[&str] = &[
    "pc",
    "pc104",
    "pc105",
    "pc101",
    "pc102",
    "inet",
    "group",
    "grp",
    "compose",
    // NB: no `"lv"` — `lv` is the real Latvian layout
    // (/usr/share/X11/xkb/symbols/lv, in evdev rules), not a level
    // partial. The level partials are `level2`/`level3`/`level5`, all
    // covered by the `"level"` prefix entry above; a `"lv"` prefix
    // would silently swallow Latvian and break fail-closed.
    "level",
    "terminate",
    "capslock",
    "ctrl",
    "keypad",
    "kpdl",
    "eurosign",
    "srvr_ctrl",
    "nbsp",
];

/// True if `token` is a recognised non-layout extra (model / behaviour
/// partial) that should be skipped, not treated as a layout. The
/// `inet`/`group`/`grp`/`compose`/`level` families are matched by
/// prefix because they appear as `inet(evdev)`, `group(alts_toggle)`,
/// … and the parenthesised part is already stripped before this call,
/// but the bare head (`inet`) is what we compare.
fn is_extra(token: &str) -> bool {
    SYMBOLS_EXTRAS.iter().any(|&e| {
        // Prefix-matched families vs. exact model strings. `inet`,
        // `group`, `grp`, `compose`, `level` are the partial
        // namespaces; the rest (`pc*`, `capslock`, …) match exactly.
        matches!(e, "inet" | "group" | "grp" | "compose" | "level")
            .then(|| token.starts_with(e))
            .unwrap_or(token == e)
    })
}

/// True if `token` looks like a layout code: lowercase ASCII letters,
/// length 2..=8, optionally followed by ASCII digits (e.g. `us`, `de`,
/// `gr`, `latam`, `dvorak`). Deliberately conservative — anything that
/// doesn't fit this shape is treated as ambiguous and rejected by the
/// caller (fail-closed).
fn looks_like_layout(token: &str) -> bool {
    let len = token.len();
    if !(2..=8).contains(&len) {
        return false;
    }
    let mut chars = token.chars();
    // First char must be a lowercase ASCII letter.
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    // Remaining: lowercase letters, then optionally digits — but never
    // a letter after a digit (keeps it to `<alpha><digits>`).
    let mut seen_digit = false;
    for c in chars {
        if c.is_ascii_lowercase() {
            if seen_digit {
                return false;
            }
        } else if c.is_ascii_digit() {
            seen_digit = true;
        } else {
            return false;
        }
    }
    true
}

/// Parse an XKB `symbols` KcCGST component string into a per-group
/// layout list, or `None` if any segment is ambiguous.
///
/// When a client (Cinnamon) sends `XkbGetKbdByName`, the `symbols`
/// component encodes a multi-group layout as `+`-joined segments, e.g.
/// the captured `pc+us+de:2+us:3+inet(evdev)` (us=group 1, de=group 2,
/// us=group 3; the `:N` suffix is the 1-based group slot). This
/// extracts `layouts = "us,de,us"` / `variants = ",,"` so a later task
/// can recompile a multi-group keymap via xkbcommon
/// `new_from_names(layout=…, variant=…)`.
///
/// This is a NARROW heuristic for the desktop layout-switch path, NOT
/// general KcCGST→RMLVO inversion, and it MUST FAIL CLOSED: any segment
/// that is neither a recognised layout ([`looks_like_layout`]) nor a
/// known non-layout extra ([`is_extra`]) returns `None`, so the caller
/// keeps the current keymap rather than guessing wrong (a silently
/// wrong layout is worse than no switch).
///
/// Each segment is `<layout>[(<variant>)][:<N>]`. The `:N` places the
/// layout at group slot `N-1`; segments without `:N` fill sequentially
/// from slot 0. Sparse slots (gaps) are malformed → `None`. Zero
/// layouts found → `None`.
pub(super) fn parse_symbols_layouts(symbols: &str) -> Option<SymbolsLayouts> {
    // (slot_index, layout, variant) for each layout segment.
    let mut placed: Vec<(usize, String, String)> = Vec::new();
    // Next sequential slot for a segment without an explicit `:N`.
    let mut next_seq = 0usize;
    // RMLVO option `group:variant` entries from the behaviour partials.
    let mut options: Vec<String> = Vec::new();

    for segment in symbols.split('+') {
        if segment.is_empty() {
            continue;
        }
        // Strip a trailing `:N` group-slot suffix.
        let (head, explicit_slot) = match segment.rsplit_once(':') {
            Some((before, n)) => {
                let slot = n.parse::<usize>().ok()?;
                if slot == 0 {
                    return None; // 1-based; :0 is malformed
                }
                (before, Some(slot - 1))
            }
            None => (segment, None),
        };
        // Strip an optional `(variant)` suffix.
        let (token, variant) = match head.split_once('(') {
            Some((tok, rest)) => {
                let variant = rest.strip_suffix(')')?; // unbalanced paren → malformed
                (tok, variant)
            }
            None => (head, ""),
        };

        // A recognised behaviour partial with a `(variant)` is an RMLVO
        // option (`level3(ralt_switch)` → `lv3:ralt_switch`), not a
        // layout. Capture it and move on; a variant-less option partial
        // (e.g. bare `compose`) carries no chooser, so just skip it.
        if let Some(group) = option_group_for(token) {
            if !variant.is_empty() {
                options.push(format!("{group}:{variant}"));
            }
            continue;
        }
        if is_extra(token) {
            // Pure model / `inet` extra (no option) — skip. A `:N` on an
            // extra is unexpected but harmless; it doesn't claim a slot.
            continue;
        }
        if !looks_like_layout(token) {
            // Ambiguous (neither layout nor known extra) → fail closed.
            return None;
        }

        let slot = match explicit_slot {
            Some(s) => s,
            None => {
                let s = next_seq;
                next_seq += 1;
                s
            }
        };
        placed.push((slot, token.to_string(), variant.to_string()));
    }

    if placed.is_empty() {
        return None;
    }

    // Order by slot and require a dense 0..n range (no gaps, no dupes).
    placed.sort_by_key(|(slot, _, _)| *slot);
    for (expected, (slot, _, _)) in placed.iter().enumerate() {
        if *slot != expected {
            return None; // sparse / duplicate slot → malformed
        }
    }

    let layouts = placed
        .iter()
        .map(|(_, l, _)| l.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let variants = placed
        .iter()
        .map(|(_, _, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(",");
    Some(SymbolsLayouts {
        layouts,
        variants,
        options: options.join(","),
    })
}

// ── XkbGetKbdByName (minor 23) ───────────────────────────────────────
//
// XkbGBN_* component masks (XKB.h:723-732). These name the components a
// GetKbdByName reply can carry; the reply's `found`/`reported` fields are
// bitsets over them, and each set bit (in `reported`) MUST have a matching
// full nested component-reply block concatenated after the header.
const GBN_TYPES: u16 = 1 << 0;
const GBN_COMPAT_MAP: u16 = 1 << 1;
const GBN_CLIENT_SYMBOLS: u16 = 1 << 2;
const GBN_SERVER_SYMBOLS: u16 = 1 << 3;
const GBN_INDICATOR_MAP: u16 = 1 << 4;
const GBN_KEY_NAMES: u16 = 1 << 5;
const GBN_GEOMETRY: u16 = 1 << 6;
const GBN_OTHER_NAMES: u16 = 1 << 7;

/// Number of indicator slots in a full `xkbGetIndicatorMapReply`: XKB
/// fixes the indicator count at 32 (`XkbNumIndicators`), so the populated
/// reply always carries 32 `xkbIndicatorMapWireDesc` records.
const XKB_NUM_INDICATORS: usize = 32;

/// Decoded `xkbIndicatorMapWireDesc` (XKBproto.h:481, 12 bytes):
/// `flags:u8, whichGroups:u8, groups:u8, whichMods:u8, mods:u8,
/// realMods:u8, vmods:u16-le, ctrls:u32-le`.
#[derive(Default, Clone, Copy)]
struct IndicatorMapWire {
    flags: u8,
    which_groups: u8,
    groups: u8,
    which_mods: u8,
    mods: u8,
    real_mods: u8,
    vmods: u16,
    ctrls: u32,
}

impl IndicatorMapWire {
    fn write_into(&self, dst: &mut [u8]) {
        dst[0] = self.flags;
        dst[1] = self.which_groups;
        dst[2] = self.groups;
        dst[3] = self.which_mods;
        dst[4] = self.mods;
        dst[5] = self.real_mods;
        dst[6..8].copy_from_slice(&self.vmods.to_le_bytes());
        dst[8..12].copy_from_slice(&self.ctrls.to_le_bytes());
    }
}

/// `XkbIM_*` whichMods/whichGroups state-component bits (XKB.h).
const XKB_IM_USE_LOCKED: u8 = 4; // whichModState= locked
const XKB_IM_USE_EFFECTIVE: u8 = 8; // default whichGroups for a `groups=` def

/// `XkbIM_*` per-indicator behaviour flags (XKB.h). These are NOT serialised
/// by libxkbcommon — Xorg derives them per standard indicator NAME — so we
/// supply them from the XKB standard (golden-vector-verified).
const XKB_IM_NO_EXPLICIT: u8 = 0x80; // Caps/Num/Shift Lock, Group 2
const XKB_IM_LED_DRIVES_KB: u8 = 0x20; // Mouse Keys

/// `XkbMouseKeysMask` control bit (`controls= MouseKeys`).
const XKB_CTRL_MOUSE_KEYS: u32 = 0x10;

/// Per-indicator `flags` by standard indicator name (the XKB standard
/// numbering libxkbcommon omits from the text dump). Names not listed get
/// 0. Golden-vector source: cinnamon-xorg.xtrace:6202 (see
/// docs/superpowers/findings/2026-06-25-xkb-indicator-compat-golden-vector.md).
fn indicator_flags_by_name(name: &str) -> u8 {
    match name {
        "Caps Lock" | "Num Lock" | "Shift Lock" | "Group 2" => XKB_IM_NO_EXPLICIT,
        "Mouse Keys" => XKB_IM_LED_DRIVES_KB,
        _ => 0, // Scroll Lock and the named-but-mapless slots
    }
}

/// Resolve a modifier name appearing in an `indicator { modifiers= … }`
/// def to its `(mods, realMods, vmods)` contribution.
///
/// * A REAL-mod name (`Shift`=0x01, `Lock`=0x02, `Control`=0x04,
///   `Mod1`=0x08…`Mod5`=0x80) sets both `mods` and `realMods`.
/// * A VIRTUAL-mod name (`NumLock`, `ScrollLock`, …) sets the `vmods`
///   bit for that vmod AND ORs the real mask the vmod is bound to into
///   `mods` (e.g. NumLock→Mod2 0x10; ScrollLock bound to nothing real → 0).
///   The vmod bit index and binding come from `virtual_mods_from_keymap`
///   — the SAME assignment GetMap/GetNames publish, so the reply is
///   internally consistent (see the divergence note on the test).
fn resolve_indicator_modifier(name: &str, vmod: &VirtualModData) -> (u8, u8, u16) {
    const REAL_MODS: [(&str, u8); 8] = [
        ("Shift", 0x01),
        ("Lock", 0x02),
        ("Control", 0x04),
        ("Mod1", 0x08),
        ("Mod2", 0x10),
        ("Mod3", 0x20),
        ("Mod4", 0x40),
        ("Mod5", 0x80),
    ];
    if let Some((_, bit)) = REAL_MODS.iter().find(|(n, _)| *n == name) {
        return (*bit, *bit, 0);
    }
    // Virtual modifier: find its assigned vmod index + real binding.
    if let Some((idx, _)) = vmod.names.iter().find(|(_, n)| *n == name) {
        let vbit = 1u16 << idx;
        let real = vmod.bindings[usize::from(*idx)];
        return (real, 0, vbit);
    }
    (0, 0, 0)
}

/// Parse the `xkb_keycodes` `indicator N = "Name";` declarations into
/// `(slot, name)` pairs (slot = N − 1). Slots ≥ 32 (none in practice) are
/// dropped.
fn parse_indicator_names(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut in_keycodes = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("xkb_keycodes") {
            in_keycodes = true;
            continue;
        }
        if in_keycodes && t == "};" {
            break;
        }
        if !in_keycodes {
            continue;
        }
        // `indicator N = "Name";`
        let Some(rest) = t.strip_prefix("indicator") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(eq) = rest.find('=') else { continue };
        let Ok(n) = rest[..eq].trim().parse::<usize>() else {
            continue;
        };
        let Some(q1) = rest[eq..].find('"') else {
            continue;
        };
        let after = &rest[eq + q1 + 1..];
        let Some(q2) = after.find('"') else { continue };
        let name = after[..q2].to_owned();
        if n >= 1 && (n - 1) < XKB_NUM_INDICATORS {
            out.push((n - 1, name));
        }
    }
    out
}

/// Parse the `xkb_compatibility` `indicator "Name" { … };` blocks into a
/// name→`IndicatorMapWire` body map, deriving `whichMods`/`mods`/`realMods`/
/// `vmods`/`groups`/`whichGroups`/`ctrls` from the def's statements. The
/// per-indicator `flags` are filled separately (by name) — libxkbcommon
/// does not serialise them.
fn parse_compat_indicator_maps(
    text: &str,
    vmod: &VirtualModData,
) -> Vec<(String, IndicatorMapWire)> {
    let mut out: Vec<(String, IndicatorMapWire)> = Vec::new();
    let mut in_compat = false;
    let mut cur_name: Option<String> = None;
    let mut cur = IndicatorMapWire::default();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("xkb_compatibility") {
            in_compat = true;
            continue;
        }
        if !in_compat {
            continue;
        }
        if cur_name.is_none() {
            // Look for `indicator "Name" {` — but NOT inside an interpret.
            if let Some(rest) = t.strip_prefix("indicator ")
                && let Some(q1) = rest.find('"')
                && let Some(q2) = rest[q1 + 1..].find('"')
            {
                cur_name = Some(rest[q1 + 1..q1 + 1 + q2].to_owned());
                cur = IndicatorMapWire::default();
            }
            continue;
        }
        // Inside an indicator block: collect statements until `};`.
        if t == "};" {
            if let Some(name) = cur_name.take() {
                out.push((name, cur));
            }
            continue;
        }
        if let Some(v) = t.strip_prefix("whichModState=") {
            if v.trim().trim_end_matches(';').trim() == "locked" {
                cur.which_mods = XKB_IM_USE_LOCKED;
            }
        } else if let Some(v) = t.strip_prefix("modifiers=") {
            for part in v.trim().trim_end_matches(';').split('+') {
                let nm = part.trim();
                if nm.is_empty() {
                    continue;
                }
                let (m, rm, vm) = resolve_indicator_modifier(nm, vmod);
                cur.mods |= m;
                cur.real_mods |= rm;
                cur.vmods |= vm;
            }
        } else if let Some(v) = t.strip_prefix("groups=") {
            let raw = v.trim().trim_end_matches(';').trim();
            // `groups= 0xfffffffe;` (a group mask) — low byte → `groups`,
            // whichGroups defaults to UseEffective.
            let parsed = if let Some(hex) = raw.strip_prefix("0x") {
                u32::from_str_radix(hex, 16).ok()
            } else {
                raw.parse::<u32>().ok()
            };
            if let Some(g) = parsed {
                cur.groups = (g & 0xff) as u8;
                cur.which_groups = XKB_IM_USE_EFFECTIVE;
            }
        } else if let Some(v) = t.strip_prefix("controls=") {
            for part in v.trim().trim_end_matches(';').split('+') {
                if part.trim() == "MouseKeys" {
                    cur.ctrls |= XKB_CTRL_MOUSE_KEYS;
                }
            }
        }
    }
    out
}

/// XKB GetIndicatorMap reply (XKBproto.h:481-495,
/// `xkbGetIndicatorMapReply`): a 32-byte header plus
/// `nIndicators` (= 32) × 12-byte `xkbIndicatorMapWireDesc` records,
/// derived from the live keymap. Total = 32 + 32*12 = 416 bytes.
///
/// Derivation (libxkbcommon text dump via `get_as_string`):
/// * `xkb_keycodes` `indicator N = "Name";` → slot = N − 1 + the slot's name.
/// * `xkb_compatibility` `indicator "Name" { … };` → that slot's wire map
///   (whichMods/mods/realMods/vmods/groups/whichGroups/ctrls).
///
/// `flags` and `realIndicators` are NOT in the text (libxkbcommon omits the
/// per-indicator flags and the real/virtual indicator split). They are
/// supplied from the XKB standard, golden-vector-verified against a real Xorg
/// capture — see
/// docs/superpowers/findings/2026-06-25-xkb-indicator-compat-golden-vector.md.
/// Derive the 32 indicator slots from the live keymap, plus the
/// `(slot, name)` declarations. Shared by [`reply_get_indicator_map`]
/// and [`reply_get_named_indicator`] so the two replies agree on every
/// slot's map body, flags, and the slot→name pairing by construction.
///
/// Returns `(slots, names)` where `slots[i]` is the assembled
/// `IndicatorMapWire` for indicator index `i` (default/empty for slots
/// with no compat def) and `names` is the `(slot, name)` list from the
/// `xkb_keycodes` `indicator N = "Name";` declarations.
fn indicator_slots(
    keymap: &Keymap,
) -> ([IndicatorMapWire; XKB_NUM_INDICATORS], Vec<(usize, String)>) {
    let text = keymap.get_as_string(xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1);
    let vmod = virtual_mods_from_keymap(keymap);

    let names = parse_indicator_names(&text);
    let compat_maps = parse_compat_indicator_maps(&text, &vmod);

    let mut slots = [IndicatorMapWire::default(); XKB_NUM_INDICATORS];
    for (slot, name) in &names {
        let mut map = compat_maps
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, m)| *m)
            .unwrap_or_default();
        // Per-indicator flags are by NAME (not serialised by libxkbcommon).
        map.flags = indicator_flags_by_name(name);
        slots[*slot] = map;
    }
    (slots, names)
}

pub(super) fn reply_get_indicator_map(keymap: &Keymap) -> Vec<u8> {
    let (slots, _names) = indicator_slots(keymap);

    // -- Header (32 bytes) --------------------------------------------
    // `which`/`realIndicators`/`nIndicators` are fixed per the XKB standard
    // (libxkbcommon does not expose the real/virtual indicator split):
    //   which          = XkbAllIndicatorsMask (0xffffffff)
    //   realIndicators = 0x000007ff (evdev real-indicator block, 1–11)
    //   nIndicators    = 32 (XkbNumIndicators)
    // Golden-vector-verified — see the findings doc cited above.
    const WHICH: u32 = 0xffff_ffff;
    const REAL_INDICATORS: u32 = 0x0000_07ff;

    let body_len = XKB_NUM_INDICATORS * 12;
    let mut r = vec![0u8; 32 + body_len];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [2..4] sequence: rewritten by the caller
    let length_words = u32::try_from(body_len / 4).unwrap_or(0);
    r[4..8].copy_from_slice(&length_words.to_le_bytes());
    r[8..12].copy_from_slice(&WHICH.to_le_bytes());
    r[12..16].copy_from_slice(&REAL_INDICATORS.to_le_bytes());
    r[16] = u8::try_from(XKB_NUM_INDICATORS).unwrap_or(u8::MAX); // nIndicators (CARD8)
    // [17] pad1, [18..20] pad2, [20..32] pad3/4/5

    // -- Body: 32 × 12-byte indicator maps ---------------------------
    for (i, slot) in slots.iter().enumerate() {
        let off = 32 + i * 12;
        slot.write_into(&mut r[off..off + 12]);
    }
    r
}

/// XKB GetState reply (minor 4) — `xkbGetStateReply` (sz=32, length=0).
/// Layout (XKBproto.h `_xkbGetStateReply`):
///   `mods@8 baseMods@9 latchedMods@10 lockedMods@11 group@12
///    lockedGroup@13 baseGroup:INT16@14 latchedGroup:INT16@16
///    compatState@18 grabMods@19 compatGrabMods@20 lookupMods@21
///    compatLookupMods@22 pad1@23 ptrBtnState:CARD16@24 pad2@26 pad3@28`.
///
/// Derived from the live `xkb_state` plus the authoritative
/// `locked_group` yserver stamps into events. yserver has no base/latched
/// group, so effective group == locked group == `locked_group`. The
/// modifier masks come straight from xkbcommon (`serialize_mods`); only
/// the low 8 bits (real mods Shift/Lock/Control/Mod1..Mod5) are wire
/// CARD8s. compat/grab/lookup/ptrBtn state are all zero (yserver tracks
/// no passive grabs or compat-state). A steady group-0/no-lock state
/// therefore byte-matches the all-zero Xorg capture (trace 4271/10952).
pub(super) fn reply_get_state(state: &xkbcommon::xkb::State, locked_group: u8) -> Vec<u8> {
    // Real-mod masks are the low 8 bits of the serialized mask.
    let effective = state.serialize_mods(xkbcommon::xkb::STATE_MODS_EFFECTIVE) as u8;
    let base = state.serialize_mods(xkbcommon::xkb::STATE_MODS_DEPRESSED) as u8;
    let latched = state.serialize_mods(xkbcommon::xkb::STATE_MODS_LATCHED) as u8;
    let locked = state.serialize_mods(xkbcommon::xkb::STATE_MODS_LOCKED) as u8;

    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [2..4] sequence: rewritten by the caller
    // [4..8] length = 0
    r[8] = effective; // mods (effective real-mod mask)
    r[9] = base; // baseMods
    r[10] = latched; // latchedMods
    r[11] = locked; // lockedMods
    r[12] = locked_group; // group (effective == locked; no base/latched group)
    r[13] = locked_group; // lockedGroup
    // [14..16] baseGroup:INT16 = 0, [16..18] latchedGroup:INT16 = 0
    // [18] compatState, [19] grabMods, [20] compatGrabMods,
    // [21] lookupMods, [22] compatLookupMods, [23] pad1,
    // [24..26] ptrBtnState:CARD16 = 0, [26..28] pad2, [28..32] pad3 — all 0.
    r
}

/// XKB GetNamedIndicator reply (minor 15) — `xkbGetNamedIndicatorReply`
/// (sz=32, length=0). Layout (XKBproto.h `_xkbGetNamedIndicatorReply`):
///   `indicator:Atom@8 found@12 on@13 realIndicator@14 ndx@15 flags@16
///    whichGroups@17 groups@18 whichMods@19 mods@20 realMods@21
///    virtualMods:CARD16@22 ctrls:CARD32@24 supported@28`.
///
/// Request body (after the 4-byte XKB header the core loop strips):
/// `deviceSpec(2) ledClass(2) ledID(2) pad1(2) indicator:Atom(4)` — the
/// requested indicator atom is at `body[8..12]`
/// (`sz_xkbGetNamedIndicatorReq` = 16).
///
/// Reuses the SAME indicator derivation as [`reply_get_indicator_map`]
/// ([`indicator_slots`]) so the map fields agree by construction. The
/// requested atom is resolved by interning each indicator's name and
/// comparing: a match fills the slot's map body, `found=1`,
/// `realIndicator = (slot < 11)` (the evdev real block 0x7ff), `on =
/// state.led_name_is_active(name)`, `supported=1`. No match → `found=0`,
/// `supported=1`, rest 0. Golden: cinnamon-xorg.xtrace 87810/87812.
pub(super) fn reply_get_named_indicator(
    keymap: &Keymap,
    state: &xkbcommon::xkb::State,
    body: &[u8],
    intern_atom: &mut dyn FnMut(&str) -> u32,
) -> Vec<u8> {
    let requested = if body.len() >= 12 {
        u32::from_le_bytes([body[8], body[9], body[10], body[11]])
    } else {
        0
    };

    let (slots, names) = indicator_slots(keymap);

    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [2..4] sequence: rewritten by the caller; [4..8] length = 0
    r[8..12].copy_from_slice(&requested.to_le_bytes()); // indicator
    r[28] = 1; // supported = TRUE

    // Resolve the requested atom to one of the named indicator slots.
    for (slot, name) in &names {
        if intern_atom(name) != requested {
            continue;
        }
        let map = &slots[*slot];
        r[12] = 1; // found = TRUE
        r[13] = u8::from(state.led_name_is_active(name)); // on
        r[14] = u8::from(*slot < 11); // realIndicator (real block 0x7ff = idx 0..=10)
        r[15] = u8::try_from(*slot).unwrap_or(u8::MAX); // ndx
        r[16] = map.flags;
        r[17] = map.which_groups;
        r[18] = map.groups;
        r[19] = map.which_mods;
        r[20] = map.mods;
        r[21] = map.real_mods;
        r[22..24].copy_from_slice(&map.vmods.to_le_bytes()); // virtualMods
        r[24..28].copy_from_slice(&map.ctrls.to_le_bytes()); // ctrls
        break;
    }

    r
}

/// Minimal empty `xkbGetGeometryReply` (XKBproto.h:796-815,
/// `sz_xkbGetGeometryReply` = 32). `name`=0, all section counts 0 — a
/// structurally-valid empty geometry, the embedded block for
/// `XkbGBN_GeometryMask`.
///
/// `found`=FALSE: libxkbcommon dropped XKB geometry entirely (it never
/// compiles a `xkb_geometry` section), so we have no geometry to report.
/// Xorg only has geometry via xkbcomp, and no xkbcommon-x11/Wayland client
/// consumes XKB geometry — faithful geometry would need an xkbcomp-style
/// parser, which is deferred. Reporting found=FALSE (rather than TRUE over
/// an all-zero body) tells a client truthfully that no geometry is present.
fn reply_get_geometry() -> Vec<u8> {
    let mut r = vec![0u8; 32];
    r[0] = 1; // reply type
    r[1] = 1; // deviceID = 1
    // [4..8] length = 0 (no trailing geometry sections)
    // [8..12] name atom = 0
    r[12] = 0; // found = FALSE (no geometry; see doc-comment above)
    // [13] pad, [14..] widthMM/heightMM/nProperties/.../labelColorNdx = 0
    r
}

/// Convert the X-protocol XkbGBN_* component mask the client sends in
/// `want`/`need` into the set of components actually located/embeddable,
/// mirroring Xorg's `XkbConvertGetByNameComponents` round-trip
/// (xkbfmisc.c:397). Maps to XKM-space and back: `XkbGBN_SymbolsMask` (both
/// Client+Server symbol bits) collapses to one XKM symbols bit and expands
/// back to BOTH; any nonzero result implies `XkbGBN_OtherNamesMask`. The
/// `OtherNames` pseudo-component has no XKM bit, so it never survives the
/// round-trip unless re-added by the `orig != 0` clause.
fn convert_gbn_components(orig: u16) -> u16 {
    // toXkm: GBN bits -> XKM bits.
    let mut xkm: u16 = 0;
    if orig & GBN_TYPES != 0 {
        xkm |= 1 << 0; // XkmTypesMask
    }
    if orig & GBN_COMPAT_MAP != 0 {
        xkm |= 1 << 1; // XkmCompatMapMask
    }
    if orig & (GBN_CLIENT_SYMBOLS | GBN_SERVER_SYMBOLS) != 0 {
        xkm |= 1 << 2; // XkmSymbolsMask
    }
    if orig & GBN_INDICATOR_MAP != 0 {
        xkm |= 1 << 3; // XkmIndicatorsMask
    }
    if orig & GBN_KEY_NAMES != 0 {
        xkm |= 1 << 4; // XkmKeyNamesMask
    }
    if orig & GBN_GEOMETRY != 0 {
        xkm |= 1 << 5; // XkmGeometryMask
    }
    // fromXkm: XKM bits -> GBN bits.
    let mut gbn: u16 = 0;
    if xkm & (1 << 0) != 0 {
        gbn |= GBN_TYPES;
    }
    if xkm & (1 << 1) != 0 {
        gbn |= GBN_COMPAT_MAP;
    }
    if xkm & (1 << 2) != 0 {
        gbn |= GBN_CLIENT_SYMBOLS | GBN_SERVER_SYMBOLS;
    }
    if xkm & (1 << 3) != 0 {
        gbn |= GBN_INDICATOR_MAP;
    }
    if xkm & (1 << 4) != 0 {
        gbn |= GBN_KEY_NAMES;
    }
    if xkm & (1 << 5) != 0 {
        gbn |= GBN_GEOMETRY;
    }
    if xkm != 0 {
        gbn |= GBN_OTHER_NAMES;
    }
    gbn
}

/// Build the `XkbGetKbdByName` (minor 23) reply: a fixed 32-byte
/// `xkbGetKbdByNameReply` header (XKBproto.h:904-920) followed by full nested
/// component-reply blocks, one per bit set in `reported`, in XkbGBN bit order:
/// GetMap (Types|Symbols), CompatMap, IndicatorMap, GetNames
/// (KeyNames|OtherNames), Geometry. Each nested block is a COMPLETE reply
/// (its own header included) — the GetMap block carries the 40-byte
/// `xkbGetMapReply` header, the rest 32-byte headers — exactly as Xorg's
/// `XkbSendMap`/`XkbSendCompatMap`/… concatenate them (xkb.c:6258-6280).
///
/// `reported` = `convert_gbn_components(want | need)` (mirrors Xorg's
/// `rep.reported = XkbConvertGetByNameComponents(FALSE, fwant|fneed)`), and we
/// embed a block for every reported bit so the body matches the field.
/// `loaded` is the BOOL from the `KeymapLoad` (1 on a successful load). `found`
/// is the component MASK actually located: `reported & ~OtherNames` on success
/// (matching the captured Xorg reply's found=0x7f vs reported=0xff), 0 on
/// failure. `min`/`max` come from the (now-current) keymap.
///
/// Ground truth: cinnamon-xorg.xtrace:6202 (header found=0x7f reported=0xff
/// loaded=1, first embedded block = 40-byte-header GetMap). The embedded
/// CompatMap/IndicatorMap/Geometry blocks are STRUCTURALLY-VALID but EMPTY
/// (Xorg embeds populated ones); the client (Cinnamon/muffin) frees the
/// returned keymap and re-reads via GetMap after the NewKeyboardNotify, so the
/// reply is a success gate that must only parse cleanly in libX11's
/// XkbGetKeyboardByName, which it does for an empty-but-framed block.
pub(super) fn reply_get_kbd_by_name(
    keymap: &Keymap,
    rmlvo: &XkbRmlvo,
    want: u16,
    need: u16,
    loaded: bool,
    intern_atom: &mut dyn FnMut(&str) -> u32,
) -> Vec<u8> {
    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);

    // reported = round-trip of (want|need) — the components we will embed.
    let reported = convert_gbn_components(want | need);
    // found = located components. On a successful load we have every real
    // component; mirror Xorg's capture where found omits the OtherNames
    // pseudo-bit (found=0x7f, reported=0xff). On failure nothing was located.
    let found: u16 = if loaded {
        reported & !GBN_OTHER_NAMES
    } else {
        0
    };

    // Assemble the nested blocks in XkbGBN bit order, each a FULL reply.
    let mut body: Vec<u8> = Vec::new();
    if reported & (GBN_TYPES | GBN_CLIENT_SYMBOLS | GBN_SERVER_SYMBOLS) != 0 {
        body.extend_from_slice(&reply_get_map(keymap));
    }
    if reported & GBN_COMPAT_MAP != 0 {
        body.extend_from_slice(&reply_get_compat_map());
    }
    if reported & GBN_INDICATOR_MAP != 0 {
        body.extend_from_slice(&reply_get_indicator_map(keymap));
    }
    if reported & (GBN_KEY_NAMES | GBN_OTHER_NAMES) != 0 {
        body.extend_from_slice(&reply_get_names(keymap, rmlvo, intern_atom));
    }
    if reported & GBN_GEOMETRY != 0 {
        body.extend_from_slice(&reply_get_geometry());
    }

    // The nested blocks are each 4-byte aligned (every reply_* helper returns
    // a multiple-of-4 length), so the concatenation is too; length is in
    // 4-byte units of the trailing body.
    debug_assert_eq!(body.len() % 4, 0, "nested blocks must be 4-byte aligned");
    let length_words = u32::try_from(body.len() / 4).unwrap_or(u32::MAX);

    let mut r = vec![0u8; 32 + body.len()];
    r[0] = 1; // type = Reply
    r[1] = 1; // deviceID = 1 — must match the embedded blocks' deviceID
    // [2..4] sequenceNumber: rewritten by the caller
    r[4..8].copy_from_slice(&length_words.to_le_bytes());
    r[8] = min_kc; // minKeyCode
    r[9] = max_kc; // maxKeyCode
    r[10] = u8::from(loaded); // loaded (BOOL)
    r[11] = 0; // newKeyboard (BOOL) — the NKN is a separate broadcast event
    r[12..14].copy_from_slice(&found.to_le_bytes()); // found (XkbGBN_* mask)
    r[14..16].copy_from_slice(&reported.to_le_bytes()); // reported (XkbGBN_* mask)
    // [16..32] pad1..pad4 = 0
    r[32..].copy_from_slice(&body);
    r
}

/// One `{ realMods → level }` row of an XKB key-type's map. The wire
/// `xkbKTMapEntryWireDesc` carries `mask`/`realMods`/`vmods` plus the
/// resolved `level`; C1 captures the *real-modifier* mask that selects
/// the level (`key_get_mods_for_level` returns real-mod masks, with
/// vmod-bound bits already devirtualised — e.g. LevelThree shows up as
/// real Mod5 = 0x80, per the committed AltGr golden vector). C2 maps
/// `real_mods` back through the published VModMap to fill the wire
/// `vmods` field where appropriate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct KeyTypeMapEntry {
    pub real_mods: u8,
    pub level: u8,
}

/// A deduplicated XKB key-type descriptor. `num_levels` is the type's
/// shift-level count (1=ONE_LEVEL, 2=TWO_LEVEL/ALPHABETIC/KEYPAD,
/// 4=FOUR_LEVEL, …); `map_entries` are the modifier→level rows for
/// levels ≥ 1 (level 0 is the implicit no-modifier default and carries
/// no entry).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct KeyTypeDesc {
    pub num_levels: u8,
    pub map_entries: Vec<KeyTypeMapEntry>,
}

/// The derived key-type table plus the per-(keycode, group) index into
/// it. C2 serialises `types` into the GetMap `KeyTypes` section and
/// assigns each key's `ktIndex[group]` from `type_index_for`.
#[derive(Clone, Debug)]
pub(super) struct KeyTypeTable {
    /// Deduplicated descriptors. Indices 0..=3 are the XKB
    /// required-types seed (ONE_LEVEL / TWO_LEVEL / ALPHABETIC /
    /// KEYPAD); derived types follow.
    pub types: Vec<KeyTypeDesc>,
    /// `(keycode, group) → index into `types`. Only populated for
    /// (kc, g) pairs the key actually publishes.
    pub index_for: std::collections::HashMap<(u8, u8), u8>,
}

impl KeyTypeTable {
    /// Type index for a key's group, or 0 (ONE_LEVEL) when the pair
    /// wasn't published (matches the fallback `reply_get_map` uses for
    /// groups beyond a key's count).
    pub fn type_index_for(&self, kc: u8, group: u8) -> u8 {
        self.index_for.get(&(kc, group)).copied().unwrap_or(0)
    }
}

/// Canonical signature for dedup: `(num_levels, sorted entries)`.
fn type_signature(desc: &KeyTypeDesc) -> (u8, Vec<(u8, u8)>) {
    let mut entries: Vec<(u8, u8)> = desc
        .map_entries
        .iter()
        .map(|e| (e.real_mods, e.level))
        .collect();
    entries.sort_unstable();
    entries.dedup();
    (desc.num_levels, entries)
}

/// Derive the X11 XKB key-type table from the live xkbcommon keymap.
///
/// Seeds indices 0..=3 with the XKB required types (ONE_LEVEL,
/// TWO_LEVEL, ALPHABETIC, KEYPAD) — `XkbAllocClientMap` rejects
/// `nTypes < XkbNumRequiredTypes` (= 4), the same invariant
/// [`reply_get_map`] preserves with its `nTypes = 4`. Then, for every
/// published (keycode, group), it asks xkbcommon which real-modifier
/// masks select each level ≥ 1 (`key_get_mods_for_level`) and folds the
/// resulting descriptor into the table, deduplicating by
/// (num_levels, sorted entries). 2-level keys whose map matches the
/// seeded TWO_LEVEL collapse onto index 1; higher-level keys (notably
/// the AltGr FOUR_LEVEL letters/symbols) get fresh indices.
///
/// Golden vector (`docs/.../2026-06-25-altgr-4level-golden-vector.md`):
/// the German `e` key (keycode 26, AD03) must yield a 4-level type whose
/// entries include `{real_mods: 0x80, level: 2}` (LevelThree ⟷ Mod5) —
/// the € path — alongside Shift→1 and Shift+LevelThree→3.
pub(super) fn key_types_from_keymap(keymap: &Keymap) -> KeyTypeTable {
    // -- Seed the four XKB required types (indices 0..=3). ----------
    let mut types: Vec<KeyTypeDesc> = vec![
        // 0: ONE_LEVEL — single level, no modifier map.
        KeyTypeDesc {
            num_levels: 1,
            map_entries: Vec::new(),
        },
        // 1: TWO_LEVEL — Shift (0x01) → level 1.
        KeyTypeDesc {
            num_levels: 2,
            map_entries: vec![KeyTypeMapEntry {
                real_mods: 0x01,
                level: 1,
            }],
        },
        // 2: ALPHABETIC — Shift (0x01) → level 1 (Caps handled by the
        //    server's lock logic; same two-row shape as TWO_LEVEL).
        KeyTypeDesc {
            num_levels: 2,
            map_entries: vec![KeyTypeMapEntry {
                real_mods: 0x01,
                level: 1,
            }],
        },
        // 3: KEYPAD — two-level stub (NumLock-driven; published so the
        //    required-types count holds).
        KeyTypeDesc {
            num_levels: 2,
            map_entries: vec![KeyTypeMapEntry {
                real_mods: 0x01,
                level: 1,
            }],
        },
    ];

    // Signature → index. Seed signatures so matching derived types
    // collapse onto the canonical required indices. ALPHABETIC and
    // KEYPAD share TWO_LEVEL's signature; first-inserted (index 1)
    // wins the lookup, so a derived 2-level Shift→1 key reuses index 1.
    let mut sig_index: std::collections::HashMap<(u8, Vec<(u8, u8)>), u8> =
        std::collections::HashMap::new();
    for (i, desc) in types.iter().enumerate() {
        sig_index
            .entry(type_signature(desc))
            .or_insert_with(|| u8::try_from(i).unwrap_or(0));
    }

    let mut index_for: std::collections::HashMap<(u8, u8), u8> = std::collections::HashMap::new();

    // Same clamp idiom as reply_get_map: X11 keycodes are CARD8.
    let (min_kc, max_kc) = clamped_keycode_bounds(keymap);

    // Buffer for key_get_mods_for_level; 64 covers every mod combo a
    // 4-level type produces (the binding warns only on overflow).
    let mut masks = [0u32; 64];

    for kc_raw in min_kc..=max_kc {
        let kc = Keycode::new(u32::from(kc_raw));
        let layouts = keymap.num_layouts_for_key(kc);
        if layouts == 0 {
            continue;
        }
        let num_groups = layouts.min(u32::from(XKB_NUM_KBD_GROUPS));
        for group in 0..num_groups {
            let levels = keymap.num_levels_for_key(kc, group);
            let n: u8 = u8::try_from(levels).unwrap_or(u8::MAX);
            if n == 0 {
                continue;
            }

            // Level 0 is the implicit no-modifier default — no entry.
            let mut map_entries: Vec<KeyTypeMapEntry> = Vec::new();
            for level in 1..u32::from(n) {
                let count = keymap.key_get_mods_for_level(kc, group, level, &mut masks);
                for &m in &masks[..count] {
                    // key_get_mods_for_level yields real-mod masks
                    // (vmod-bound bits already resolved to their real
                    // modifier — LevelThree → Mod5 0x80). Truncate to
                    // the 8-bit X11 real-mod set. Skip the all-zero
                    // mask (that is the level-0 default leaking in).
                    let real_mods = u8::try_from(m & 0xFF).unwrap_or(0);
                    if real_mods == 0 {
                        continue;
                    }
                    let entry = KeyTypeMapEntry {
                        real_mods,
                        level: u8::try_from(level).unwrap_or(u8::MAX),
                    };
                    if !map_entries.contains(&entry) {
                        map_entries.push(entry);
                    }
                }
            }

            let desc = KeyTypeDesc {
                num_levels: n,
                map_entries,
            };
            let sig = type_signature(&desc);
            let idx = if let Some(&i) = sig_index.get(&sig) {
                i
            } else {
                let i = u8::try_from(types.len()).unwrap_or(u8::MAX);
                types.push(desc);
                sig_index.insert(sig, i);
                i
            };
            index_for.insert((kc_raw, u8::try_from(group).unwrap_or(0)), idx);
        }
    }

    KeyTypeTable { types, index_for }
}
