// Drive 1.2a: keysym/keycode helpers shared between the emergency monitor
// (`emergency.rs`, which only ever looks up Escape) and the keyboard-combo actuation
// backend (`capture/x11.rs`, which looks up a small closed set of named keys). Design
// informed by the public X11 keyboard-mapping protocol (the same technique any X11
// client uses to turn a keysym into the keycode that currently produces it — keymaps
// are per-session and can change at runtime via layout switches or remapping) — not
// ported from Freefall or any other third-party source line-for-line.
use std::collections::HashSet;

use x11rb::{
    connection::Connection,
    protocol::{
        xkb::{self, ConnectionExt as _},
        xproto::ConnectionExt as _,
    },
};

// Standard X11 keysym values (X11/keysymdef.h) for the closed set of keys Drive 1.2a
// admits. Deliberately excludes anything that would require implicit Shift synthesis to
// type (uppercase letters, shifted symbols) — out of scope until text typing (1.2b).
const KEYSYM_CONTROL_L: u32 = 0xffe3;
const KEYSYM_ALT_L: u32 = 0xffe9;
const KEYSYM_SHIFT_L: u32 = 0xffe1;
const KEYSYM_SUPER_L: u32 = 0xffeb;
const KEYSYM_TAB: u32 = 0xff09;
const KEYSYM_ESCAPE: u32 = 0xff1b;
const KEYSYM_RETURN: u32 = 0xff0d;
const KEYSYM_SPACE: u32 = 0x0020;
const KEYSYM_BACKSPACE: u32 = 0xff08;
const KEYSYM_DELETE: u32 = 0xffff;
const KEYSYM_INSERT: u32 = 0xff63;
const KEYSYM_HOME: u32 = 0xff50;
const KEYSYM_END: u32 = 0xff57;
const KEYSYM_PAGE_UP: u32 = 0xff55;
const KEYSYM_PAGE_DOWN: u32 = 0xff56;
const KEYSYM_LEFT: u32 = 0xff51;
const KEYSYM_UP: u32 = 0xff52;
const KEYSYM_RIGHT: u32 = 0xff53;
const KEYSYM_DOWN: u32 = 0xff54;
const KEYSYM_F1: u32 = 0xffbe;

/// Case-insensitive name → keysym, the ONLY names `act_key` ever accepts. Modifier
/// names are listed first and checked separately by `is_modifier_name` — everything
/// else here is a valid "final key" for a combination.
pub const MODIFIER_NAMES: &[&str] = &["ctrl", "alt", "shift", "super"];

pub fn is_modifier_name(name: &str) -> bool {
    MODIFIER_NAMES.contains(&name)
}

pub fn keysym_for_name(name: &str) -> Option<u32> {
    match name {
        "ctrl" => Some(KEYSYM_CONTROL_L),
        "alt" => Some(KEYSYM_ALT_L),
        "shift" => Some(KEYSYM_SHIFT_L),
        "super" => Some(KEYSYM_SUPER_L),
        "tab" => Some(KEYSYM_TAB),
        "escape" => Some(KEYSYM_ESCAPE),
        "return" | "enter" => Some(KEYSYM_RETURN),
        "space" => Some(KEYSYM_SPACE),
        "backspace" => Some(KEYSYM_BACKSPACE),
        "delete" => Some(KEYSYM_DELETE),
        "insert" => Some(KEYSYM_INSERT),
        "home" => Some(KEYSYM_HOME),
        "end" => Some(KEYSYM_END),
        "pageup" => Some(KEYSYM_PAGE_UP),
        "pagedown" => Some(KEYSYM_PAGE_DOWN),
        "left" => Some(KEYSYM_LEFT),
        "up" => Some(KEYSYM_UP),
        "right" => Some(KEYSYM_RIGHT),
        "down" => Some(KEYSYM_DOWN),
        // X11 keysyms for lowercase latin letters and digits match their ASCII code.
        _ if name.len() == 1 && name.as_bytes()[0].is_ascii_lowercase() => {
            Some(u32::from(name.as_bytes()[0]))
        }
        _ if name.len() == 1 && name.as_bytes()[0].is_ascii_digit() => {
            Some(u32::from(name.as_bytes()[0]))
        }
        _ if name.len() >= 2 && name.len() <= 3 && name.starts_with('f') => {
            let n: u32 = name[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                Some(KEYSYM_F1 + (n - 1))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Known XFCE/common-WM global shortcuts, deliberately excluded from Drive 1.2a's
/// admitted combinations (review condition 5) — verifying input focus never proves
/// X11/the window manager will deliver a global shortcut exclusively to the authorized
/// window, so these are refused outright rather than silently possibly acting outside
/// it. Non-exhaustive by design; documented honestly in `docs/DRIVE-1-2.md`. Each entry
/// is (modifier names, final key name), both already lowercased.
const KNOWN_GLOBAL_SHORTCUTS: &[(&[&str], &str)] = &[
    (&["alt"], "tab"),
    (&["alt"], "f4"),
    (&["ctrl", "alt"], "t"),
    (&["ctrl", "alt"], "delete"),
    (&["ctrl", "alt"], "escape"),
    (&["ctrl", "alt"], "l"),
    (&["super"], "l"),
];

fn is_known_global_shortcut(modifiers: &HashSet<String>, final_key: &str) -> bool {
    if KNOWN_GLOBAL_SHORTCUTS.iter().any(|(mods, key)| {
        *key == final_key
            && mods.len() == modifiers.len()
            && mods.iter().all(|m| modifiers.contains(*m))
    }) {
        return true;
    }
    // Review fix (round 2, finding 4): Ctrl+Alt+F1..F12 is the classic Linux VT-switch
    // combo — excluded as a whole range rather than as 12 literal table entries.
    if modifiers.len() == 2
        && modifiers.contains("ctrl")
        && modifiers.contains("alt")
        && let Some(n) = final_key
            .strip_prefix('f')
            .and_then(|rest| rest.parse::<u32>().ok())
        && (1..=12).contains(&n)
    {
        return true;
    }
    false
}

pub const MAX_COMBO_LEN: usize = 4;

/// Review fix (round 3, finding 1): normalizes a function-key name to its canonical
/// spelling (`"f04"` → `"f4"`) so duplicate-detection and the global-shortcut denylist
/// compare on the SAME representation `keysym_for_name` already treats as equivalent —
/// without this, "f04" and "f4" would be silently treated as two different names
/// everywhere except final keysym resolution. Anything that isn't a valid function-key
/// spelling (including an out-of-range one like `"f13"`, left for `keysym_for_name` to
/// reject later) passes through unchanged.
fn canonical_key_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix('f')
        && let Ok(n) = rest.parse::<u32>()
        && (1..=12).contains(&n)
    {
        return format!("f{n}");
    }
    name.to_string()
}

/// The shape/name-level half of `resolve_combo`'s validation — everything that needs
/// NO connection to check: length, duplicate names, "modifiers then exactly one
/// non-modifier final key", and the known-global-shortcut denylist. Extracted
/// separately so it's directly unit-testable without an X server (review condition 4's
/// "rechazar... antes de emitir el primer evento físico" is proven here independent of
/// keymap availability); `resolve_combo` calls this first, then does the
/// connection-dependent keycode resolution.
fn validate_combo_shape(keys: &[String]) -> Result<Vec<String>, &'static str> {
    if keys.is_empty() || keys.len() > MAX_COMBO_LEN {
        return Err("COMBINATION_UNSUPPORTED");
    }
    let mut seen_names = HashSet::new();
    let mut lowered = Vec::with_capacity(keys.len());
    for key in keys {
        // Review fix (round 3, finding 1): canonicalized BEFORE duplicate-checking and
        // the denylist comparison below — "f04" and "f4" name the exact same key, but a
        // literal string compare (as the denylist table and the duplicate-name check
        // both do) would treat them as different, letting a non-canonical spelling
        // silently evade a denylisted entry like `alt+f4`.
        let name = canonical_key_name(&key.to_ascii_lowercase());
        if !seen_names.insert(name.clone()) {
            return Err("COMBINATION_UNSUPPORTED");
        }
        lowered.push(name);
    }
    let (modifiers, final_key) = lowered.split_at(lowered.len() - 1);
    let final_name = &final_key[0];
    if is_modifier_name(final_name) {
        // The combination's shape requires a non-modifier final key — modifiers alone
        // (or a modifier last) are malformed, not a valid combo.
        return Err("COMBINATION_UNSUPPORTED");
    }
    if modifiers.iter().any(|m| !is_modifier_name(m)) {
        // Every element before the final key must itself be a modifier.
        return Err("COMBINATION_UNSUPPORTED");
    }
    let modifier_set: HashSet<String> = modifiers.iter().cloned().collect();
    if is_known_global_shortcut(&modifier_set, final_name) {
        return Err("COMBINATION_UNSUPPORTED");
    }
    Ok(lowered)
}

/// Resolves and validates an ENTIRE key combination before any physical event may be
/// sent for it (review condition 4) — malformed shape, duplicate names, duplicate
/// resolved keycodes, unknown names, keys the current keymap cannot produce, and known
/// global shortcuts are all rejected here, up front, as `COMBINATION_UNSUPPORTED`.
/// Resolution reads the CURRENT keymap fresh (via `keycode_for_unshifted_keysym`), never
/// cached — the same reasoning `emergency.rs`'s own keycode lookup documents. Returns
/// the resolved keycodes in the SAME order as `keys`.
///
/// Review fix (round 2, finding 1): uses the CONSERVATIVE, Drive-specific lookup —
/// `keycode_for_keysym` (shared with `emergency.rs`) accepts a match at ANY position in
/// the keycode's row, including one that would only actually be produced with a
/// modifier or keyboard group already active (e.g. Shift, AltGr, a layout group
/// switch). `act_key` never synthesizes any of those (out of scope until text typing,
/// 1.2b), so a match that isn't at the base (unshifted, group 1, level 0) position
/// would silently send the WRONG symbol. Rejected here as `COMBINATION_UNSUPPORTED`
/// rather than ever guessing.
pub fn resolve_combo<C: Connection>(conn: &C, keys: &[String]) -> Result<Vec<u8>, &'static str> {
    let lowered = validate_combo_shape(keys)?;
    let mut resolved = Vec::with_capacity(lowered.len());
    let mut seen_codes = HashSet::new();
    for name in &lowered {
        let keysym = keysym_for_name(name).ok_or("COMBINATION_UNSUPPORTED")?;
        let code = keycode_for_unshifted_keysym(conn, keysym).ok_or("COMBINATION_UNSUPPORTED")?;
        if !seen_codes.insert(code) {
            // Two different accepted names resolved to the SAME physical key under the
            // current keymap — treat as ambiguous rather than silently deduping.
            return Err("COMBINATION_UNSUPPORTED");
        }
        resolved.push(code);
    }
    Ok(resolved)
}

/// Finds the keycode that CURRENTLY produces `keysym` under the live keymap. Shared by
/// `emergency.rs::discover_escape_keycode` (unchanged behavior — this is purely an
/// extraction, the scan logic itself is identical) and `resolve_combo` above.
pub fn keycode_for_keysym<C: Connection>(conn: &C, keysym: u32) -> Option<u8> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    reply
        .keysyms
        .chunks(per)
        .position(|row| row.contains(&keysym))
        .map(|offset| min + offset as u8)
}

/// Drive-only, conservative counterpart to `keycode_for_keysym` (review fix, round 2,
/// finding 1): only accepts a match at the FIRST position of its row — the base,
/// unshifted, group-1 level-0 symbol a bare press of that key actually produces. A
/// keysym appearing only at a later position in the row would need Shift, AltGr, or a
/// keyboard group switch already active to be produced for real; `act_key` never
/// synthesizes any of those, so accepting such a match would silently send the WRONG
/// character. `emergency.rs`'s own `discover_escape_keycode` deliberately keeps using
/// the lenient `keycode_for_keysym` above, unchanged — Escape is never shift-dependent
/// in any real layout, so this stricter variant exists solely for Drive's keyboard
/// actuation path, not as a replacement for the monitor's own lookup.
pub fn keycode_for_unshifted_keysym<C: Connection>(conn: &C, keysym: u32) -> Option<u8> {
    // Review fix (round 3, finding 2): row[0] of `GetKeyboardMapping` is always the
    // BASE group's level-0 symbol for that keycode — it is NOT necessarily what the
    // CURRENTLY ACTIVE XKB group produces. A second layout (e.g. a different language)
    // selected via a group switch is separate runtime state that `GetKeyboardMapping`
    // itself never reflects; trusting row[0] while a non-base group is active could
    // silently resolve to the WRONG physical key. Full multi-layout/group synthesis is
    // out of scope for Drive 1.2a — if the active group can't be confirmed to be the
    // base one, this fails closed rather than guess.
    if active_group_is_base(conn) != Some(true) {
        return None;
    }
    let setup = conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    reply
        .keysyms
        .chunks(per)
        .position(|row| row.first() == Some(&keysym))
        .map(|offset| min + offset as u8)
}

/// Confirms, via the XKB extension, that the CURRENTLY ACTIVE keyboard group is the
/// base group (`Group::M1`) — the only group `keycode_for_unshifted_keysym`'s row[0]
/// check is valid for. Returns `None` (never a guess) if the extension can't be
/// negotiated or the state can't be queried — e.g. a server without XKB support — same
/// fail-closed posture as every other ambiguity this module refuses to resolve.
fn active_group_is_base<C: Connection>(conn: &C) -> Option<bool> {
    conn.xkb_use_extension(1, 0).ok()?.reply().ok()?;
    let state = conn
        .xkb_get_state(u16::from(xkb::ID::USE_CORE_KBD))
        .ok()?
        .reply()
        .ok()?;
    Some(state.group == xkb::Group::M1)
}

// Drive 1.2b: text typing (`act_type`). Builds on the group-base precondition above by
// adding exactly one more level (Shift) and a fixed, closed character range — no
// dead-key composition, no AltGr/level 3, no layout/group synthesis, no clipboard, no
// keymap modification.

/// X11 keysyms for printable ASCII (`0x20..=0x7e`) and the Latin-1 Supplement
/// (`0xa0..=0xff`) are numerically IDENTICAL to the character's own Unicode scalar
/// value (X11/keysymdef.h) — this covers the Spanish/Catalan alphabet (`ñ`, `Ñ`, `ç`,
/// `Ç`, `¡`, `¿`, and more) without any per-language table, by asking the live keymap
/// whether a direct key exists, never by assuming a layout. Anything outside that range
/// (ASCII control characters, and Unicode beyond Latin-1) is out of scope for this
/// increment and returns `None`.
fn keysym_for_char(c: char) -> Option<u32> {
    match u32::from(c) {
        cp @ 0x20..=0x7e => Some(cp),
        cp @ 0xa0..=0xff => Some(cp),
        _ => None,
    }
}

pub const MAX_TYPE_LEN: usize = 64;

/// The shape-only half of `resolve_text`'s validation — length bounds, checkable with
/// no connection at all. Mirrors `validate_combo_shape`'s separation for the same
/// reason: proving the rejection is possible before any X server round trip.
fn validate_text_length(text: &str) -> Result<(), &'static str> {
    if text.is_empty() || text.chars().count() > MAX_TYPE_LEN {
        Err("TEXT_UNSUPPORTED")
    } else {
        Ok(())
    }
}

/// One coherent reading of the live keymap AND modifier mapping (review condition 3,
/// extended by review round 3): `resolve_text` takes this snapshot ONCE and resolves
/// every character — and verifies Shift_L's own modifier status — against it, rather
/// than re-querying per character, and rather than letting the modifier mapping be a
/// second, independently-fresh read outside the snapshot's own coherence. Kept around
/// for the rest of `act_type`'s own lifetime (see `ResolvedText`) so every subsequent
/// Press can confirm the live keymap AND modifier mapping both still match what
/// resolution actually used — a `SetModifierMapping` mid-string (reassigning which
/// keycode is Shift, with the keysyms themselves untouched) is exactly as invisible to a
/// keysym-only comparison as a `ChangeKeyboardMapping` would be to group/lock state
/// alone. `pub(crate)` and `PartialEq` for exactly that comparison, never read
/// field-by-field outside this module.
#[derive(PartialEq)]
pub(crate) struct KeymapSnapshot {
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
    modifier_keycodes: Vec<u8>,
}

impl KeymapSnapshot {
    /// Confirms `keycode` is wired as the `Shift` modifier within THIS snapshot's own
    /// modifier mapping (review finding: resolving `Shift_L`'s KEYSYM alone is not
    /// enough — a keymap could, in principle, label a key `Shift_L` without the
    /// server's own modifier mapping ever treating it as Shift). `GetModifierMapping`
    /// groups keycodes into 8 fixed-size blocks (`Shift`, `Lock`, `Control`,
    /// `Mod1`..`Mod5`, in that order); `Shift`'s block is always the first
    /// `len / 8` entries.
    fn keycode_is_shift_modifier(&self, keycode: u8) -> bool {
        let shift_group_len = self.modifier_keycodes.len() / 8;
        self.modifier_keycodes
            .get(..shift_group_len)
            .is_some_and(|group| group.contains(&keycode))
    }
}

fn read_keymap_snapshot<C: Connection>(conn: &C) -> Option<KeymapSnapshot> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    let modifiers = conn.get_modifier_mapping().ok()?.reply().ok()?;
    Some(KeymapSnapshot {
        min_keycode: min,
        keysyms_per_keycode: per,
        keysyms: reply.keysyms,
        modifier_keycodes: modifiers.keycodes,
    })
}

/// Looks up `keysym` within an already-captured snapshot, returning the keycode and
/// whether Shift must be held to produce it. Only level 0 (row position 0, unshifted)
/// and level 1 (row position 1, Shift) of the BASE group are ever considered — the same
/// position-0-only discipline `keycode_for_unshifted_keysym` applies to combos, extended
/// by exactly one level since typed text (unlike a combo) must be able to produce
/// uppercase letters and shifted punctuation. Never looks past level 1: AltGr/level 3
/// and any other group are out of scope.
fn lookup_in_snapshot(snapshot: &KeymapSnapshot, keysym: u32) -> Option<(u8, bool)> {
    snapshot
        .keysyms
        .chunks(snapshot.keysyms_per_keycode)
        .enumerate()
        .find_map(|(offset, row)| {
            if row.first() == Some(&keysym) {
                Some((snapshot.min_keycode + offset as u8, false))
            } else if row.get(1) == Some(&keysym) {
                Some((snapshot.min_keycode + offset as u8, true))
            } else {
                None
            }
        })
}

/// Confirms the keyboard state is one `lookup_in_snapshot`'s level-0/level-1 reading can
/// trust: the active XKB group is the base group (the same precondition
/// `keycode_for_unshifted_keysym` already requires), AND no modifier is currently
/// latched or locked (review condition 3) — Caps Lock, for instance, silently swaps
/// which level a bare keypress produces without any Shift held, which would make
/// `act_type` type the wrong case without ever knowing it. A latched/locked state is
/// refused outright (`KEYBOARD_STATE_UNSUPPORTED`), never cleared or compensated for —
/// this module has no business turning a user's Caps Lock off. `pub(crate)` so
/// `capture::x11::act_type` can repeat this exact check immediately before every
/// physical Press, not only once up front.
///
/// Known, accepted limitation: `locked_mods != 0` also catches Num Lock (a real keyboard
/// commonly boots with it ON), which has no bearing on anything `act_type` resolves —
/// but it is itself locked via a standard XKB "Lock" compat action exactly like Caps
/// Lock, with no reliable protocol-level way to distinguish "a lock that matters for
/// text resolution" from "a lock that doesn't" without hcoding in assumptions about
/// specific modifier names, which this module deliberately avoids elsewhere (see, e.g.,
/// `keysym_for_char`'s own no-per-layout-assumptions stance). The conservative behavior
/// is kept for now — `act_type` simply refuses with `KEYBOARD_STATE_UNSUPPORTED` while
/// Num Lock is on, never touching the user's Num Lock state to work around it — rather
/// than risk a locked modifier this module failed to recognize silently changing what a
/// bare keypress produces.
pub(crate) fn keyboard_state_is_supported<C: Connection>(conn: &C) -> Option<bool> {
    conn.xkb_use_extension(1, 0).ok()?.reply().ok()?;
    let state = conn
        .xkb_get_state(u16::from(xkb::ID::USE_CORE_KBD))
        .ok()?
        .reply()
        .ok()?;
    Some(
        state.group == xkb::Group::M1
            && u16::from(state.latched_mods) == 0
            && u16::from(state.locked_mods) == 0,
    )
}

/// Re-reads the live keymap AND modifier mapping and compares both against `snapshot`
/// field by field (review finding: `resolve_text` only ever captured them ONCE, but
/// nothing previously re-checked them — only the XKB group/lock state — before each
/// subsequent Press; a keymap change via `ChangeKeyboardMapping`, OR a modifier
/// reassignment via `SetModifierMapping`, mid-string, even with the active group and
/// lock state both unchanged, would silently invalidate what `resolve_text` already
/// resolved — the former for every character, the latter specifically for Shift).
/// `pub(crate)` so `capture::x11::act_type` can call this immediately before every
/// physical Press, exactly like `keyboard_state_is_supported`.
pub(crate) fn keymap_matches_live<C: Connection>(
    conn: &C,
    snapshot: &KeymapSnapshot,
) -> Option<bool> {
    Some(read_keymap_snapshot(conn)? == *snapshot)
}

/// Resolves an ENTIRE text string before any physical event may be sent for it (same
/// whole-request-first discipline `resolve_combo` already applies to combinations):
/// length bounds, the keyboard-state precondition, and every character's keysym→keycode
/// lookup against a SINGLE keymap snapshot (review condition 3). Any one unresolvable
/// character rejects the whole string as `TEXT_UNSUPPORTED` — nothing is ever partially
/// typed because resolution itself failed partway through.
///
/// Returns `(snapshot, shift_keycode, chars)`: `chars` is `(keycode, needs_shift)`
/// pairs in the same order as the string's characters; `shift_keycode` is the keycode
/// that currently produces `Shift_L` under this SAME snapshot, resolved once and shared
/// by every character that needs it — `None` only when no character in the string needs
/// Shift at all. `snapshot` is kept and returned so the caller (`capture::x11::act_type`)
/// can confirm, immediately before every subsequent Press, that the live keymap still
/// matches what resolution actually used (review finding: the XKB group/lock-state
/// precondition alone does not catch a keymap CONTENT change via
/// `ChangeKeyboardMapping`).
///
/// `shift_keycode` resolution requires BOTH: `Shift_L` resolves directly, at level 0 —
/// if it only appears at level 1, producing it would itself require holding Shift,
/// which is circular and treated as unsupported rather than guessed around; AND the
/// resolved keycode is confirmed, via `GetModifierMapping`, to actually be wired as the
/// `Shift` modifier at the protocol level — a keysym LABEL of `Shift_L` alone is not
/// proof the server treats that key as Shift (review finding). Either failing rejects
/// the whole string if any character needs Shift, same as any other unresolvable
/// character.
pub type ResolvedText = (KeymapSnapshot, Option<u8>, Vec<(u8, bool)>);

pub fn resolve_text<C: Connection>(conn: &C, text: &str) -> Result<ResolvedText, &'static str> {
    validate_text_length(text)?;
    if keyboard_state_is_supported(conn) != Some(true) {
        return Err("KEYBOARD_STATE_UNSUPPORTED");
    }
    let snapshot = read_keymap_snapshot(conn).ok_or("TEXT_UNSUPPORTED")?;
    let chars: Vec<(u8, bool)> = text
        .chars()
        .map(|c| {
            let keysym = keysym_for_char(c).ok_or("TEXT_UNSUPPORTED")?;
            lookup_in_snapshot(&snapshot, keysym).ok_or("TEXT_UNSUPPORTED")
        })
        .collect::<Result<_, &'static str>>()?;
    let shift_keycode = if chars.iter().any(|(_, needs_shift)| *needs_shift) {
        match lookup_in_snapshot(&snapshot, KEYSYM_SHIFT_L) {
            Some((code, false)) if snapshot.keycode_is_shift_modifier(code) => Some(code),
            _ => return Err("TEXT_UNSUPPORTED"),
        }
    } else {
        None
    };
    Ok((snapshot, shift_keycode, chars))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_names_are_recognized_and_only_those() {
        for name in MODIFIER_NAMES {
            assert!(is_modifier_name(name));
        }
        assert!(!is_modifier_name("c"));
        assert!(!is_modifier_name("tab"));
    }

    #[test]
    fn letters_and_digits_map_to_their_ascii_keysym() {
        assert_eq!(keysym_for_name("c"), Some(u32::from(b'c')));
        assert_eq!(keysym_for_name("5"), Some(u32::from(b'5')));
        assert_eq!(
            keysym_for_name("C"),
            None,
            "only lowercase names are accepted"
        );
    }

    #[test]
    fn function_keys_resolve_within_range_and_reject_out_of_range() {
        assert_eq!(keysym_for_name("f1"), Some(KEYSYM_F1));
        assert_eq!(keysym_for_name("f12"), Some(KEYSYM_F1 + 11));
        assert_eq!(keysym_for_name("f13"), None);
        assert_eq!(keysym_for_name("f0"), None);
    }

    #[test]
    fn unknown_names_resolve_to_none() {
        assert_eq!(keysym_for_name("printscreen"), None);
        assert_eq!(keysym_for_name("!"), None);
        assert_eq!(keysym_for_name(""), None);
    }

    #[test]
    fn known_global_shortcuts_are_recognized_regardless_of_modifier_order() {
        let mods: HashSet<String> = ["alt".to_string(), "ctrl".to_string()]
            .into_iter()
            .collect();
        assert!(is_known_global_shortcut(&mods, "t"));
        let mods2: HashSet<String> = ["ctrl".to_string(), "alt".to_string()]
            .into_iter()
            .collect();
        assert!(is_known_global_shortcut(&mods2, "t"));
        let mods3: HashSet<String> = ["ctrl".to_string()].into_iter().collect();
        assert!(!is_known_global_shortcut(&mods3, "t"));
    }

    fn names(strs: &[&str]) -> Vec<String> {
        strs.iter().map(|s| s.to_string()).collect()
    }

    // Review condition 4: every one of these must be rejected on SHAPE/name grounds
    // alone, with no connection to an X server ever needed — proving the rejection
    // happens before any physical event could possibly be sent.
    #[test]
    fn malformed_and_duplicate_combinations_are_rejected_without_any_connection() {
        assert_eq!(
            validate_combo_shape(&names(&[])),
            Err("COMBINATION_UNSUPPORTED")
        );
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "alt", "shift", "super", "c"])),
            Err("COMBINATION_UNSUPPORTED"),
            "more than MAX_COMBO_LEN keys must be rejected"
        );
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "alt"])),
            Err("COMBINATION_UNSUPPORTED"),
            "modifiers alone, with no non-modifier final key, are malformed"
        );
        assert_eq!(
            validate_combo_shape(&names(&["c", "ctrl"])),
            Err("COMBINATION_UNSUPPORTED"),
            "a modifier appearing AFTER the final key is malformed"
        );
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "ctrl", "c"])),
            Err("COMBINATION_UNSUPPORTED"),
            "a duplicated name must be rejected"
        );
        assert_eq!(
            validate_combo_shape(&names(&["CTRL", "C"])),
            Ok(names(&["ctrl", "c"])),
            "names are matched case-insensitively"
        );
    }

    // Review condition 5: a non-exhaustive but real denylist of known XFCE/common-WM
    // global shortcuts must be rejected regardless of modifier order in the request.
    #[test]
    fn known_global_shortcuts_are_rejected_as_unsupported_combinations() {
        assert_eq!(
            validate_combo_shape(&names(&["alt", "tab"])),
            Err("COMBINATION_UNSUPPORTED")
        );
        assert_eq!(
            validate_combo_shape(&names(&["alt", "f4"])),
            Err("COMBINATION_UNSUPPORTED")
        );
        assert_eq!(
            validate_combo_shape(&names(&["alt", "ctrl", "t"])),
            Err("COMBINATION_UNSUPPORTED"),
            "order of modifiers must not matter"
        );
        // A combo that is NOT on the denylist must still pass shape validation.
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "k"])),
            Ok(names(&["ctrl", "k"]))
        );
    }

    // Review fix (round 2, finding 4): the classic Linux VT-switch range, excluded as a
    // whole rather than as 12 literal table entries.
    #[test]
    fn ctrl_alt_fn_range_is_rejected_as_a_known_global_shortcut() {
        for n in 1..=12 {
            assert_eq!(
                validate_combo_shape(&names(&["ctrl", "alt", &format!("f{n}")])),
                Err("COMBINATION_UNSUPPORTED"),
                "ctrl+alt+f{n} must be rejected"
            );
        }
        // Out of range must NOT be caught by this rule (f13 isn't even a valid key name
        // at all, but that's a different rejection reason — shape validation alone
        // can't distinguish the two without a connection, so this just confirms the
        // VT-switch check doesn't accidentally swallow unrelated modifiers).
        assert_eq!(
            validate_combo_shape(&names(&["alt", "f1"])),
            Ok(names(&["alt", "f1"])),
            "alt+f1 alone (no ctrl) is not the VT-switch combo"
        );
    }

    // Review fix (round 3, finding 1): a non-canonical spelling of a denylisted
    // function key must not evade the denylist — "f04" and "f4" name the same key.
    #[test]
    fn a_non_canonical_function_key_spelling_cannot_evade_the_global_shortcut_denylist() {
        assert_eq!(
            validate_combo_shape(&names(&["alt", "f04"])),
            Err("COMBINATION_UNSUPPORTED"),
            "alt+f04 must be rejected exactly like alt+f4"
        );
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "alt", "f004"])),
            Err("COMBINATION_UNSUPPORTED"),
            "ctrl+alt+f004 must be rejected exactly like ctrl+alt+f4 (VT-switch range)"
        );
        // A non-canonical spelling of a key that ISN'T denylisted must still resolve to
        // its canonical form, not be rejected outright.
        assert_eq!(
            validate_combo_shape(&names(&["ctrl", "f04"])),
            Ok(names(&["ctrl", "f4"])),
            "ctrl+f04 is not denylisted and must canonicalize to ctrl+f4"
        );
        assert_eq!(
            canonical_key_name("f04"),
            "f4",
            "canonicalization must strip leading zeros"
        );
        assert_eq!(
            canonical_key_name("f13"),
            "f13",
            "an out-of-range function-key-shaped name passes through unchanged, left for \
             keysym_for_name to reject"
        );
    }

    // Drive 1.2b: exact boundaries of the two admitted Unicode ranges (printable ASCII
    // and Latin-1 Supplement) — everything else, including the C0/C1 control ranges
    // sitting right next to them, must be rejected.
    #[test]
    fn keysym_for_char_covers_exactly_printable_ascii_and_latin1_supplement() {
        assert_eq!(
            keysym_for_char('\u{1f}'),
            None,
            "C0 control, just below space"
        );
        assert_eq!(keysym_for_char(' '), Some(0x20));
        assert_eq!(keysym_for_char('~'), Some(0x7e));
        assert_eq!(keysym_for_char('\u{7f}'), None, "DEL, just above '~'");
        assert_eq!(
            keysym_for_char('\u{9f}'),
            None,
            "C1 control, just below NBSP"
        );
        assert_eq!(
            keysym_for_char('\u{a0}'),
            Some(0xa0),
            "NBSP, start of Latin-1 Supplement"
        );
        assert_eq!(keysym_for_char('ñ'), Some(0xf1));
        assert_eq!(keysym_for_char('Ñ'), Some(0xd1));
        assert_eq!(keysym_for_char('ç'), Some(0xe7));
        assert_eq!(keysym_for_char('¡'), Some(0xa1));
        assert_eq!(keysym_for_char('¿'), Some(0xbf));
        assert_eq!(keysym_for_char('\u{ff}'), Some(0xff));
        assert_eq!(
            keysym_for_char('\u{100}'),
            None,
            "just past Latin-1 Supplement"
        );
        assert_eq!(
            keysym_for_char('á'),
            Some(0xe1),
            "resolvable as a keysym — whether the live keymap can actually produce it without a dead key is a separate, connection-dependent question"
        );
        assert_eq!(
            keysym_for_char('€'),
            None,
            "outside Latin-1 entirely, not just unmapped on a given layout"
        );
    }

    #[test]
    fn text_length_is_rejected_without_any_connection() {
        assert_eq!(
            validate_text_length(""),
            Err("TEXT_UNSUPPORTED"),
            "empty text"
        );
        assert_eq!(
            validate_text_length(&"a".repeat(MAX_TYPE_LEN)),
            Ok(()),
            "exactly at the limit must be accepted"
        );
        assert_eq!(
            validate_text_length(&"a".repeat(MAX_TYPE_LEN + 1)),
            Err("TEXT_UNSUPPORTED"),
            "one over the limit must be rejected"
        );
    }

    fn snapshot(per: usize, rows: &[&[u32]]) -> KeymapSnapshot {
        let mut keysyms = Vec::with_capacity(rows.len() * per);
        for row in rows {
            let mut padded = row.to_vec();
            padded.resize(per, 0);
            keysyms.extend(padded);
        }
        KeymapSnapshot {
            min_keycode: 8,
            keysyms_per_keycode: per,
            keysyms,
            modifier_keycodes: Vec::new(),
        }
    }

    #[test]
    fn lookup_in_snapshot_finds_level_0_and_level_1_and_nothing_past_them() {
        let snap = snapshot(
            4,
            &[
                &[u32::from(b'a'), u32::from(b'A'), 0, 0],
                &[u32::from(b'1'), u32::from(b'!'), u32::from(b'1'), 0],
            ],
        );
        assert_eq!(
            lookup_in_snapshot(&snap, u32::from(b'a')),
            Some((8, false)),
            "level 0 of the first row"
        );
        assert_eq!(
            lookup_in_snapshot(&snap, u32::from(b'A')),
            Some((8, true)),
            "level 1 of the first row needs Shift"
        );
        assert_eq!(
            lookup_in_snapshot(&snap, u32::from(b'1')),
            Some((9, false)),
            "level 0 of the second row, even though the same keysym repeats at level 2"
        );
        assert_eq!(
            lookup_in_snapshot(&snap, u32::from(b'!')),
            Some((9, true)),
            "level 1 of the second row"
        );
        assert_eq!(
            lookup_in_snapshot(&snap, u32::from(b'z')),
            None,
            "absent from every row"
        );
    }
}

// Review fix (round 2, finding 1): real Xvfb regression proving `resolve_combo` rejects
// a keysym that the live keymap can only produce at a non-base position (requiring an
// implicit modifier/group this module never synthesizes) — the exact ambiguity
// `keycode_for_unshifted_keysym` exists to refuse, rather than silently resolving to a
// keycode that would send the WRONG symbol. Mirrors the Xvfb convention used elsewhere
// in this project (only runs under AIVOR_TEST_XVFB=1).
#[cfg(test)]
mod xvfb_tests {
    use super::*;
    use x11rb::rust_connection::RustConnection;

    fn xvfb_ready() -> Option<String> {
        if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
            return None;
        }
        std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
    }

    // Review fix (round 3): captures a single keycode's EXACT original row — its width
    // (`keysyms_per_keycode`) AND every one of its keysyms, never assumed to be 1 —
    // and restores it on `Drop`, which Rust runs during an unwinding panic from a failed
    // `assert!`/`assert_eq!` just as reliably as on a normal return. Without this, a
    // test that remaps a keycode and then panics on its own assertion would leave the
    // live keymap permanently corrupted for every Xvfb test that runs afterward in the
    // same process.
    struct RestoreKeycodeRow<'c> {
        conn: &'c RustConnection,
        keycode: u8,
        original_per: u8,
        original_keysyms: Vec<u32>,
    }

    impl<'c> RestoreKeycodeRow<'c> {
        fn capture(conn: &'c RustConnection, keycode: u8) -> Self {
            let reply = conn
                .get_keyboard_mapping(keycode, 1)
                .unwrap()
                .reply()
                .unwrap();
            Self {
                conn,
                keycode,
                original_per: reply.keysyms_per_keycode,
                original_keysyms: reply.keysyms,
            }
        }
    }

    impl Drop for RestoreKeycodeRow<'_> {
        fn drop(&mut self) {
            let Ok(cookie) = self.conn.change_keyboard_mapping(
                1,
                self.keycode,
                self.original_per,
                &self.original_keysyms,
            ) else {
                return;
            };
            let _ = cookie.check();
        }
    }

    #[test]
    fn a_keysym_available_only_at_a_non_base_keymap_position_is_rejected() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();

        // Pick a real keycode (originally mapping 'z', never used by any other Drive
        // 1.2a test) and remap it so its target keysym sits ONLY at the second
        // (shifted) position of its row, with an unrelated symbol at the base position
        // — exactly what a bare, unmodified press of that key would actually produce.
        let target_keysym = u32::from(b'z');
        let keycode = keycode_for_keysym(&conn, target_keysym)
            .expect("the real keymap must be able to produce 'z' before remapping it");
        let unrelated_base = u32::from(b'y');
        conn.change_keyboard_mapping(1, keycode, 2, &[unrelated_base, target_keysym])
            .unwrap()
            .check()
            .unwrap();

        // The lenient, shared lookup (still used unchanged by emergency.rs) finds it
        // anywhere in the row — proving this really is the ambiguous case, not simply
        // an absent one.
        assert_eq!(
            keycode_for_keysym(&conn, target_keysym),
            Some(keycode),
            "sanity: the lenient lookup must still find it at the non-base position"
        );

        // The conservative, Drive-only lookup must refuse it.
        assert_eq!(
            keycode_for_unshifted_keysym(&conn, target_keysym),
            None,
            "a keysym only available at a non-base position must never resolve"
        );
        assert_eq!(
            resolve_combo(&conn, &["z".to_string()]),
            Err("COMBINATION_UNSUPPORTED"),
            "resolve_combo must reject a combo that would require an implicit modifier"
        );

        // Restore the original mapping so no other test sharing this Xvfb display is
        // affected.
        conn.change_keyboard_mapping(1, keycode, 1, &[target_keysym])
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            resolve_combo(&conn, &["z".to_string()]),
            Ok(vec![keycode]),
            "sanity: restored, 'z' resolves normally again"
        );
    }

    // Review fix (round 3, finding 2): `keycode_for_unshifted_keysym` now refuses to
    // resolve anything unless the XKB extension confirms the BASE group is the one
    // currently active — row[0] of `get_keyboard_mapping` is only guaranteed to be the
    // base group's symbol, not necessarily what a bare keypress produces right now.
    // Xvfb's default session never activates a non-base group, so this is a sanity
    // check that the new precondition doesn't break the happy path every other
    // `act_key` Xvfb test already depends on. Reliably forcing a non-base active group
    // (e.g. a second XKB layout actually switched in) isn't reproducible under Xvfb in
    // this environment, so the negative path is covered only by unit reasoning plus the
    // existing non-base-keymap-position regression above, not a dedicated Xvfb test.
    #[test]
    fn active_group_is_base_under_xvfb_s_default_single_layout_session() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();

        assert_eq!(
            active_group_is_base(&conn),
            Some(true),
            "Xvfb's default session has no layout switch active, so the base group must \
             report as active"
        );
    }

    // Review fix (round 2, finding 2; round 3: now part of the snapshot itself) confirms
    // `KeymapSnapshot::keycode_is_shift_modifier` against the REAL protocol-level
    // modifier mapping, not just a keysym label — the real Shift_L key must report
    // `true`, and an ordinary letter key (never assigned to any modifier) must report
    // `false`.
    #[test]
    fn keycode_is_shift_modifier_confirms_the_real_shift_key_and_rejects_an_ordinary_one() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
        let snap = read_keymap_snapshot(&conn).unwrap();

        let shift_code = keycode_for_keysym(&conn, KEYSYM_SHIFT_L)
            .expect("the real keymap must have a Shift_L key");
        assert!(
            snap.keycode_is_shift_modifier(shift_code),
            "the real Shift_L keycode must be confirmed as the Shift modifier"
        );

        let a_code = keycode_for_keysym(&conn, u32::from(b'a'))
            .expect("the real keymap must be able to produce 'a'");
        assert!(
            !snap.keycode_is_shift_modifier(a_code),
            "an ordinary letter key must never be confirmed as a modifier"
        );
    }

    // Review fix (round 2, finding 2): if Shift_L is only available at level 1 of its
    // OWN keycode — producing it would itself require holding Shift, which is circular —
    // `resolve_text` must reject the whole string rather than guess around it, even
    // though the server's modifier mapping still treats that keycode as Shift.
    #[test]
    fn resolve_text_rejects_an_ambiguous_shift_l_mapping_before_sending_anything() {
        let Some(display) = xvfb_ready() else {
            eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
            return;
        };
        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();

        let shift_code = keycode_for_keysym(&conn, KEYSYM_SHIFT_L)
            .expect("the real keymap must have a Shift_L key");
        // Captures the EXACT original row (width and every keysym) and restores it on
        // `Drop` — including if the assertion below panics — rather than a manual
        // restore that a panic would skip entirely.
        let restore = RestoreKeycodeRow::capture(&conn, shift_code);
        conn.change_keyboard_mapping(1, shift_code, 2, &[u32::from(b'q'), KEYSYM_SHIFT_L])
            .unwrap()
            .check()
            .unwrap();

        assert_eq!(
            resolve_text(&conn, "A").map(|_| ()),
            Err("TEXT_UNSUPPORTED"),
            "Shift_L only available at level 1 of its own key must be rejected, not \
             guessed around"
        );

        // Explicit, deterministic restore before the sanity check below (rather than
        // waiting for scope exit) — `Drop` still covers the case where the assertion
        // above panics instead of reaching here.
        drop(restore);
        assert!(
            resolve_text(&conn, "A").is_ok(),
            "sanity: restored, Shift resolves again"
        );
    }
}
