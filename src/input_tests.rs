// SPDX-License-Identifier: MIT

use super::*;

/// Collect a key sequence into a `Vec` for byte-exact assertions.
// Kept as an `Option -> Option` map: every call site feeds an
// `Option`-returning key encoder, so mapping at each caller is just noise.
#[allow(clippy::single_option_map)]
fn vbytes(seq: Option<KeySeq>) -> Option<Vec<u8>> {
    seq.map(|s| s.as_bytes().to_vec())
}

/// Every mode off - the base the tests below spell their one or two relevant
/// modes against. Not a `Default` impl on `KeyModes`: the terminal powers on
/// with 1034/1035/1036 *on*, so an all-off default would misrepresent it.
const MODES_OFF: KeyModes = KeyModes {
    app_cursor: false,
    app_keypad: false,
    num_lock: false,
    meta_esc_prefix: false,
    meta_eight_bit: false,
    modify_other_keys_2: false,
};

/// [`MODES_OFF`] with modifyOtherKeys at level 2 (`CSI > 4 ; 2 m`).
const MODES_LEVEL2: KeyModes = KeyModes {
    modify_other_keys_2: true,
    ..MODES_OFF
};

/// `special_key` with modifyOtherKeys level 1 (the default) - the common case
/// for the bulk of the tests. Level-2 behaviour is covered separately.
fn sk(sym: u32, app_cursor: bool, mods: Mods) -> Option<Vec<u8>> {
    let modes = KeyModes {
        app_cursor,
        ..MODES_OFF
    };
    vbytes(special_key(sym, modes, mods))
}

// The held modifier set -> the `;N` parameter foot uses.
#[test]
fn modifier_param_matches_xterm() {
    assert_eq!(modifier_param(Mods::NONE), None);
    assert_eq!(modifier_param(Mods::SHIFT), Some(2));
    assert_eq!(modifier_param(Mods::ALT), Some(3));
    assert_eq!(modifier_param(Mods::SHIFT | Mods::ALT), Some(4));
    assert_eq!(modifier_param(Mods::CTRL), Some(5));
    assert_eq!(modifier_param(Mods::SHIFT | Mods::CTRL), Some(6));
    assert_eq!(modifier_param(Mods::ALT | Mods::CTRL), Some(7));
    assert_eq!(
        modifier_param(Mods::SHIFT | Mods::ALT | Mods::CTRL),
        Some(8)
    );
    // Meta/Super occupies the 9-16 range (foot's mod_param_map).
    assert_eq!(modifier_param(Mods::LOGO), Some(9));
    assert_eq!(modifier_param(Mods::SHIFT | Mods::LOGO), Some(10));
    assert_eq!(modifier_param(Mods::CTRL | Mods::LOGO), Some(13));
    assert_eq!(
        modifier_param(Mods::SHIFT | Mods::ALT | Mods::CTRL | Mods::LOGO),
        Some(16)
    );
}

#[test]
fn arrows_encode_modifiers() {
    // No modifier: bare CSI, or SS3 in application-cursor mode.
    assert_eq!(
        sk(ks::KEY_Left, false, Mods::NONE),
        Some(b"\x1b[D".to_vec())
    );
    assert_eq!(sk(ks::KEY_Left, true, Mods::NONE), Some(b"\x1bOD".to_vec()));
    // Ctrl+Right -> word-jump (ESC[1;5C), even in application-cursor mode.
    assert_eq!(
        sk(ks::KEY_Right, false, Mods::CTRL),
        Some(b"\x1b[1;5C".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_Right, true, Mods::CTRL),
        Some(b"\x1b[1;5C".to_vec())
    );
    // Shift+Up -> ESC[1;2A (shift-select in editors).
    assert_eq!(
        sk(ks::KEY_Up, false, Mods::SHIFT),
        Some(b"\x1b[1;2A".to_vec())
    );
    // Ctrl+Home -> ESC[1;5H.
    assert_eq!(
        sk(ks::KEY_Home, false, Mods::CTRL),
        Some(b"\x1b[1;5H".to_vec())
    );
    // Super/Meta+Up -> ESC[1;9A (foot's MOD_META, params 9-16).
    assert_eq!(
        sk(ks::KEY_Up, false, Mods::LOGO),
        Some(b"\x1b[1;9A".to_vec())
    );
}

#[test]
fn tilde_keys_encode_modifiers() {
    // Ctrl+Delete -> ESC[3;5~; bare Delete -> ESC[3~.
    assert_eq!(
        sk(ks::KEY_Delete, false, Mods::NONE),
        Some(b"\x1b[3~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_Delete, false, Mods::CTRL),
        Some(b"\x1b[3;5~".to_vec())
    );
    // Shift+PageUp -> ESC[5;2~.
    assert_eq!(
        sk(ks::KEY_Prior, false, Mods::SHIFT),
        Some(b"\x1b[5;2~".to_vec())
    );
}

#[test]
fn function_keys_encode_modifiers() {
    // F1 is SS3 unmodified, CSI when modified: Shift+F1 -> ESC[1;2P.
    assert_eq!(sk(ks::KEY_F1, false, Mods::NONE), Some(b"\x1bOP".to_vec()));
    assert_eq!(
        sk(ks::KEY_F1, false, Mods::SHIFT),
        Some(b"\x1b[1;2P".to_vec())
    );
    // Ctrl+F5 -> ESC[15;5~.
    assert_eq!(
        sk(ks::KEY_F5, false, Mods::CTRL),
        Some(b"\x1b[15;5~".to_vec())
    );
}

#[test]
fn high_function_keys_fixed_sequences() {
    // F13-F35 are MOD_NONE-only in foot's keymap.h: fixed sequences when
    // unmodified, nothing when any modifier is held (no match -> fall through).
    assert_eq!(
        sk(ks::KEY_F13, false, Mods::NONE),
        Some(b"\x1b[1;2P".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_F16, false, Mods::NONE),
        Some(b"\x1b[1;2S".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_F17, false, Mods::NONE),
        Some(b"\x1b[15;2~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_F25, false, Mods::NONE),
        Some(b"\x1b[1;5P".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_F35, false, Mods::NONE),
        Some(b"\x1b[23;5~".to_vec())
    );
    // Any modifier (incl. Meta) -> no match (foot emits nothing for modified F13+).
    assert_eq!(sk(ks::KEY_F13, false, Mods::SHIFT), None);
    assert_eq!(sk(ks::KEY_F13, false, Mods::ALT), None);
    assert_eq!(sk(ks::KEY_F13, false, Mods::CTRL), None);
    assert_eq!(sk(ks::KEY_F13, false, Mods::LOGO), None);
}

#[test]
fn keypad_app_encodes_modifiers() {
    // Unmodified: ESC O <c> (KP_5 -> u, KP_Enter -> M).
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_5, Mods::NONE)),
        Some(b"\x1bOu".to_vec())
    );
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_Enter, Mods::NONE)),
        Some(b"\x1bOM".to_vec())
    );
    // Modified: the xterm ;N param goes between O and the final byte.
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_5, Mods::CTRL)),
        Some(b"\x1bO5u".to_vec())
    );
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_Enter, Mods::SHIFT)),
        Some(b"\x1bO2M".to_vec())
    );
    // Alt is a ;3 parameter, not a meta ESC-prefix.
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_Add, Mods::ALT)),
        Some(b"\x1bO3k".to_vec())
    );
    // Super/Meta -> ;9 parameter.
    assert_eq!(
        vbytes(keypad_app_key(ks::KEY_KP_5, Mods::LOGO)),
        Some(b"\x1bO9u".to_vec())
    );
    // Not a keypad key.
    assert_eq!(vbytes(keypad_app_key(ks::KEY_Left, Mods::NONE)), None);
}

#[test]
fn control_keys_csi27_for_modifiers() {
    // Return/Tab/Escape (foot's key_return/key_tab/key_escape): bare byte
    // unmodified, ESC + bare for plain Alt, and modifyOtherKeys CSI 27 for every
    // other modifier combo.
    assert_eq!(sk(ks::KEY_Return, false, Mods::NONE), Some(b"\r".to_vec()));
    // Plain Alt -> ESC-prefix the bare byte.
    assert_eq!(
        sk(ks::KEY_Return, false, Mods::ALT),
        Some(b"\x1b\r".to_vec())
    );
    assert_eq!(sk(ks::KEY_Tab, false, Mods::ALT), Some(b"\x1b\t".to_vec()));
    assert_eq!(
        sk(ks::KEY_Escape, false, Mods::ALT),
        Some(b"\x1b\x1b".to_vec())
    );
    // Shift/Ctrl/Meta -> CSI 27 with the key's character code (CR=13, HT=9,
    // ESC=27) - foot's modifyOtherKeys entries.
    assert_eq!(
        sk(ks::KEY_Return, false, Mods::SHIFT),
        Some(b"\x1b[27;2;13~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_Return, false, Mods::CTRL),
        Some(b"\x1b[27;5;13~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_Tab, false, Mods::CTRL),
        Some(b"\x1b[27;5;9~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_Escape, false, Mods::CTRL),
        Some(b"\x1b[27;5;27~".to_vec())
    );
    // Shift+Ctrl -> ;6 param.
    assert_eq!(
        sk(ks::KEY_Return, false, Mods::SHIFT | Mods::CTRL),
        Some(b"\x1b[27;6;13~".to_vec())
    );
}

#[test]
fn iso_left_tab_table() {
    // foot's key_iso_left_tab: plain Shift+Tab (or no second modifier) is
    // ESC[Z; Shift + another modifier emits CSI 27 with the param computed as if
    // Shift+mods were held. Shift is inherent to the ISO_Left_Tab keysym.
    assert_eq!(
        sk(ks::KEY_ISO_Left_Tab, false, Mods::SHIFT),
        Some(b"\x1b[Z".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_ISO_Left_Tab, false, Mods::SHIFT | Mods::ALT),
        Some(b"\x1b[27;4;9~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_ISO_Left_Tab, false, Mods::SHIFT | Mods::CTRL),
        Some(b"\x1b[27;6;9~".to_vec())
    );
    assert_eq!(
        sk(
            ks::KEY_ISO_Left_Tab,
            false,
            Mods::SHIFT | Mods::ALT | Mods::CTRL
        ),
        Some(b"\x1b[27;8;9~".to_vec())
    );
    assert_eq!(
        sk(ks::KEY_ISO_Left_Tab, false, Mods::SHIFT | Mods::LOGO),
        Some(b"\x1b[27;10;9~".to_vec())
    );
    assert_eq!(
        sk(
            ks::KEY_ISO_Left_Tab,
            false,
            Mods::SHIFT | Mods::ALT | Mods::CTRL | Mods::LOGO
        ),
        Some(b"\x1b[27;16;9~".to_vec())
    );
    // No second modifier (Shift alone, or none) -> ESC[Z fallback, no ESC-prefix.
    assert_eq!(
        sk(ks::KEY_ISO_Left_Tab, false, Mods::NONE),
        Some(b"\x1b[Z".to_vec())
    );
}

#[test]
fn backspace_ctrl_sends_bs() {
    // Plain Backspace -> DEL (0x7f); Ctrl+Backspace -> BS (0x08); Alt prefixes.
    assert_eq!(sk(ks::KEY_BackSpace, false, Mods::NONE), Some(vec![0x7f]));
    assert_eq!(sk(ks::KEY_BackSpace, false, Mods::CTRL), Some(vec![0x08]));
    assert_eq!(
        sk(ks::KEY_BackSpace, false, Mods::ALT | Mods::CTRL),
        Some(vec![0x1b, 0x08])
    );
}

#[test]
fn compose_locale_never_empty() {
    // The Compose locale falls back to "C" so the table build always gets a
    // valid locale (foot relies on libc resolving LC_CTYPE the same way).
    assert!(!compose_locale().is_empty());
}

#[test]
fn compose_sequence_produces_string() {
    // Drive the exact xkb Compose API sequence `key()` ports from foot (feed ->
    // status -> utf8) against a tiny in-memory Compose table: the sequence
    // advances through Composing and yields the composed string on completion.
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let table = xkb::compose::Table::new_from_buffer(
        &context,
        "<Multi_key> <a> <b> : \"X\"\n",
        "C",
        xkb::compose::FORMAT_TEXT_V1,
        xkb::compose::COMPILE_NO_FLAGS,
    )
    .expect("compose table");
    let mut cs = xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS);

    let feed = |cs: &mut xkb::compose::State, sym: u32| {
        cs.feed(xkb::Keysym::new(sym));
        cs.status()
    };

    assert_eq!(
        feed(&mut cs, ks::KEY_Multi_key),
        xkb::compose::Status::Composing
    );
    assert_eq!(feed(&mut cs, ks::KEY_a), xkb::compose::Status::Composing);
    assert_eq!(feed(&mut cs, ks::KEY_b), xkb::compose::Status::Composed);
    assert_eq!(cs.utf8().as_deref(), Some("X"));

    // A following non-sequence key auto-resets the machine (xkbcommon-compose.h),
    // so `key()` needs no explicit reset-on-release to match foot's output.
    assert_eq!(feed(&mut cs, ks::KEY_a), xkb::compose::Status::Nothing);
}

#[test]
fn reset_compose_clears_in_progress_sequence() {
    // foot resets the Compose state on focus-out (keyboard_leave ->
    // xkb_compose_state_reset) so a half-entered dead-key sequence does not
    // survive the focus change.
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let table = xkb::compose::Table::new_from_buffer(
        &context,
        "<Multi_key> <a> <b> : \"X\"\n",
        "C",
        xkb::compose::FORMAT_TEXT_V1,
        xkb::compose::COMPILE_NO_FLAGS,
    )
    .expect("compose table");
    let mut kbd = Keyboard::new();
    kbd.compose = Some(xkb::compose::State::new(
        &table,
        xkb::compose::STATE_NO_FLAGS,
    ));

    // Begin a sequence: the machine is now Composing.
    let cs = kbd.compose.as_mut().unwrap();
    cs.feed(xkb::Keysym::new(ks::KEY_Multi_key));
    assert_eq!(cs.status(), xkb::compose::Status::Composing);

    // Focus-out resets it. The next key ('a' alone) is then Nothing - it is NOT
    // treated as a continuation of the abandoned Multi_key sequence (which would
    // report Composing).
    kbd.reset_compose();
    let cs = kbd.compose.as_mut().unwrap();
    cs.feed(xkb::Keysym::new(ks::KEY_a));
    assert_eq!(cs.status(), xkb::compose::Status::Nothing);
}

#[test]
fn keyboard_new_builds_compose() {
    // Smoke test: constructing a Keyboard builds the Compose state machine
    // without panicking, regardless of whether the locale ships a Compose
    // table (a missing table just yields `None`).
    let _kbd = Keyboard::new();
}

// --- key() integration tests, driven by a real (compiled) US keymap ---
//
// These exercise the generic legacy_kbd_protocol path (CSI 27 for Ctrl+key, the
// Alt three-way for modes 1034/1036) that needs a compiled xkb state - covering
// B1/B2/B4 deterministically without a Wayland session.

/// Modifier-mask bits for the compiled keymap (NUL when xkb data is missing).
struct Us {
    kbd: Keyboard,
    ctrl: u32,
    shift: u32,
    alt: u32,
    logo: u32,
}

/// Build a Keyboard on the standard US keymap, or `None` when no xkb data is
/// installed (the test then skips). Compose is disabled so plain keys take the
/// generic path deterministically.
fn us_keyboard() -> Option<Us> {
    let mut kbd = Keyboard::new();
    kbd.compose = None;
    let keymap = xkb::Keymap::new_from_names(
        &kbd.context,
        "",
        "",
        "us",
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )?;
    let mask = |name| 1u32 << keymap.mod_get_index(name);
    let us = Us {
        ctrl: mask(xkb::MOD_NAME_CTRL),
        shift: mask(xkb::MOD_NAME_SHIFT),
        alt: mask(xkb::MOD_NAME_ALT),
        logo: mask(xkb::MOD_NAME_LOGO),
        kbd: {
            kbd.state = Some(xkb::State::new(&keymap));
            kbd
        },
    };
    Some(us)
}

impl Us {
    /// Press evdev `code` with `mods` held, returning the emitted bytes. Modes
    /// 1036/1034 default on (`esc_prefix` / `eight_bit`), matching foot's defaults.
    fn press(&mut self, code: u32, mods: u32) -> Option<Vec<u8>> {
        self.press_meta(code, mods, true, true)
    }

    fn press_meta(
        &mut self,
        code: u32,
        mods: u32,
        esc_prefix: bool,
        eight_bit: bool,
    ) -> Option<Vec<u8>> {
        self.press_full(code, mods, esc_prefix, eight_bit, false)
    }

    /// Press with an explicit modifyOtherKeys level (`mok2`).
    fn press_full(
        &mut self,
        code: u32,
        mods: u32,
        esc_prefix: bool,
        eight_bit: bool,
        mok2: bool,
    ) -> Option<Vec<u8>> {
        self.kbd.update_modifiers(mods, 0, 0, 0);
        let modes = KeyModes {
            meta_esc_prefix: esc_prefix,
            meta_eight_bit: eight_bit,
            modify_other_keys_2: mok2,
            ..MODES_OFF
        };
        // Compose is disabled in `us_keyboard`, so the outcome is always None.
        vbytes(self.kbd.key(code, modes, self.kbd.mods(), Composed::None))
    }
}

// evdev keycodes (wl_keycode; key() adds the +8 xkb offset).
const EV_1: u32 = 2;
const EV_2: u32 = 3;
const EV_9: u32 = 10;
const EV_0: u32 = 11;
const EV_A: u32 = 30;
const EV_DOT: u32 = 52;
const EV_RETURN: u32 = 28;
const EV_SEMICOLON: u32 = 39;
const EV_LEFTCTRL: u32 = 29;

#[test]
fn virtual_modifiers_are_stripped() {
    // foot strips the keymap's virtual modifiers before updating the xkb state
    // (keyboard_modifiers), so a compositor that reports them in addition to the
    // real modifiers (Mutter/GNOME, foot #2009) cannot corrupt the modifier set.
    let Some(mut us) = us_keyboard() else {
        return;
    };
    let vmask = {
        let keymap = us.kbd.state.as_ref().unwrap().get_keymap();
        virtual_modifier_mask(&keymap)
    };
    assert_ne!(vmask, 0, "a real keymap defines virtual modifiers");
    // us_keyboard builds the state directly; mirror set_keymap_from_fd.
    us.kbd.virtual_modifiers = vmask;

    // Feeding ONLY the virtual-modifier bits leaves no effective modifier - they
    // are all stripped (depressed & !vmask == 0).
    us.kbd.update_modifiers(vmask, 0, 0, 0);
    assert_eq!(
        us.kbd.mods(),
        Mods::NONE,
        "virtual modifiers must be stripped"
    );

    // A real modifier (Control) is not in the mask, so it still registers.
    let ctrl_bit = {
        let keymap = us.kbd.state.as_ref().unwrap().get_keymap();
        1u32 << keymap.mod_get_index(xkb::MOD_NAME_CTRL)
    };
    us.kbd.update_modifiers(ctrl_bit, 0, 0, 0);
    assert!(
        us.kbd.mods().contains(Mods::CTRL),
        "a real modifier still registers"
    );
}

#[test]
fn key_repeats_consults_keymap() {
    // foot gates auto-repeat on xkb_keymap_key_repeats. With no keymap compiled,
    // ST/RS allows repeat (the pre-keymap default).
    assert!(Keyboard::new().key_repeats(EV_A));

    let Some(us) = us_keyboard() else {
        return;
    };
    // An ordinary letter auto-repeats; a modifier key is flagged non-repeating in
    // the standard keymap, so key_repeats reports false - the gate foot applies.
    assert!(us.kbd.key_repeats(EV_A), "a letter key auto-repeats");
    assert!(
        !us.kbd.key_repeats(EV_LEFTCTRL),
        "a modifier key must not auto-repeat (keymap repeat flag)"
    );
}

#[test]
fn ctrl_digit_emits_csi27() {
    // B1: Ctrl+1/9/0 do not control-transform in xkb, so the key layer emits CSI 27
    // with the digit's keysym (49/57/48). (Ctrl+2 *does* transform -> NUL, so it
    // stays a control byte.) `press` exercises `key()` directly, i.e. the
    // fallthrough after binding matching - end-to-end, Ctrl+0 is the font-reset
    // binding (in both foot and ST/RS) and never reaches this layer unless that
    // binding is disabled (see port.rst ``ctrl-digit-csi27``).
    let Some(mut us) = us_keyboard() else {
        return;
    };
    let c = us.ctrl;
    assert_eq!(us.press(EV_1, c), Some(b"\x1b[27;5;49~".to_vec()));
    assert_eq!(us.press(EV_9, c), Some(b"\x1b[27;5;57~".to_vec()));
    assert_eq!(us.press(EV_0, c), Some(b"\x1b[27;5;48~".to_vec()));
    // Ctrl+2 -> NUL (xkb control transform), not CSI 27.
    assert_eq!(us.press(EV_2, c), Some(vec![0x00]));
}

#[test]
fn ctrl_letter_stays_control_byte() {
    // Ctrl+a -> 0x01: xkb applies the control transform, so it is a "ctrl
    // sequence" and emitted as-is (no CSI 27).
    let Some(mut us) = us_keyboard() else {
        return;
    };
    assert_eq!(us.press(EV_A, us.ctrl), Some(vec![0x01]));
}

#[test]
fn ctrl_punctuation_emits_csi27() {
    // B2: Ctrl+. yields ".", not a control byte, so foot emits CSI 27 with sym
    // 46 ('.').
    let Some(mut us) = us_keyboard() else {
        return;
    };
    assert_eq!(us.press(EV_DOT, us.ctrl), Some(b"\x1b[27;5;46~".to_vec()));
}

#[test]
fn alt_three_way_honours_meta_modes() {
    // B4: Alt handling depends on modes 1036 (esc_prefix) and 1034 (eight_bit).
    let Some(mut us) = us_keyboard() else {
        return;
    };
    let a = us.alt;
    // Default (both on): ESC-prefix.
    assert_eq!(us.press(EV_A, a), Some(b"\x1ba".to_vec()));
    // 1036 off, 1034 on: set the 8th bit and UTF-8 re-encode (0x61|0x80 = 0xe1).
    assert_eq!(
        us.press_meta(EV_A, a, false, true),
        Some("\u{e1}".as_bytes().to_vec())
    );
    // Both off: Alt ignored.
    assert_eq!(us.press_meta(EV_A, a, false, false), Some(b"a".to_vec()));
}

#[test]
fn key_return_modifiers_via_compiled_keymap() {
    // B5 end-to-end through key(): Shift/Ctrl on Return -> CSI 27; plain Alt ->
    // ESC CR; bare -> CR.
    let Some(mut us) = us_keyboard() else {
        return;
    };
    assert_eq!(us.press(EV_RETURN, 0), Some(b"\r".to_vec()));
    assert_eq!(
        us.press(EV_RETURN, us.shift),
        Some(b"\x1b[27;2;13~".to_vec())
    );
    assert_eq!(
        us.press(EV_RETURN, us.ctrl),
        Some(b"\x1b[27;5;13~".to_vec())
    );
    assert_eq!(us.press(EV_RETURN, us.alt), Some(b"\x1b\r".to_vec()));
}

#[test]
fn super_modifier_on_cursor_key() {
    // B3 end-to-end: Super+Up -> ESC[1;9A (the MOD_META param range).
    let Some(mut us) = us_keyboard() else {
        return;
    };
    // evdev Up = 103.
    assert_eq!(us.press(103, us.logo), Some(b"\x1b[1;9A".to_vec()));
}

#[test]
fn us_keyboard_is_available_in_this_env() {
    // Guard: ensure the key() integration tests above are not silently skipping.
    assert!(
        us_keyboard().is_some(),
        "US keymap unavailable - integration tests skipped"
    );
}

// --- modifyOtherKeys level 2 (CSI > 4 ; 2 m) ---

#[test]
fn level2_control_keys_csi27() {
    // foot's STATE2 entries: plain Alt on Return/Tab becomes CSI 27 (vs ESC+bare
    // at level 1); plain Shift+Tab becomes CSI 27 (vs ESC[Z). Other combos are
    // already CSI 27 at level 1.
    let mok2 = |sym, mods| vbytes(special_key(sym, MODES_LEVEL2, mods));
    assert_eq!(
        mok2(ks::KEY_Return, Mods::ALT),
        Some(b"\x1b[27;3;13~".to_vec())
    );
    assert_eq!(mok2(ks::KEY_Tab, Mods::ALT), Some(b"\x1b[27;3;9~".to_vec()));
    assert_eq!(
        mok2(ks::KEY_Tab, Mods::SHIFT),
        Some(b"\x1b[27;2;9~".to_vec())
    );
    // Escape's table has no STATE entries: plain Alt is ESC ESC at both levels.
    assert_eq!(mok2(ks::KEY_Escape, Mods::ALT), Some(b"\x1b\x1b".to_vec()));
    // Unmodified keys are unchanged by the level.
    assert_eq!(mok2(ks::KEY_Return, Mods::NONE), Some(b"\r".to_vec()));
}

#[test]
fn level2_backspace_csi27() {
    // foot's key_backspace STATE2: DEL/BS become CSI 27 (code 127, or 8 when
    // Ctrl), except no-mods (DEL) and plain Ctrl (BS), which stay literal.
    let bs = |mods| vbytes(special_key(ks::KEY_BackSpace, MODES_LEVEL2, mods));
    assert_eq!(bs(Mods::NONE), Some(vec![0x7f])); // no mods -> DEL
    assert_eq!(bs(Mods::CTRL), Some(vec![0x08])); // pure Ctrl -> BS
    assert_eq!(bs(Mods::SHIFT), Some(b"\x1b[27;2;127~".to_vec()));
    assert_eq!(bs(Mods::ALT), Some(b"\x1b[27;3;127~".to_vec()));
    assert_eq!(bs(Mods::SHIFT | Mods::CTRL), Some(b"\x1b[27;6;8~".to_vec())); // Shift+Ctrl, code 8
    // Level 1 is unchanged (Ctrl -> BS, Alt prefixes).
    assert_eq!(
        vbytes(special_key(
            ks::KEY_BackSpace,
            MODES_OFF,
            Mods::ALT | Mods::CTRL
        )),
        Some(vec![0x1b, 0x08])
    );
}

#[test]
fn level2_generic_csi27() {
    // foot's modify_other_keys2_in_effect: under level 2, Ctrl+letter (which
    // level 1 sends as a control byte), Shift+letter, and Alt+anything all become
    // CSI 27; Shift+punctuation and unmodified keys stay literal.
    let Some(mut us) = us_keyboard() else {
        return;
    };
    let (c, s, a) = (us.ctrl, us.shift, us.alt);
    // Ctrl+a -> CSI 27 (sym 'a' = 97), not 0x01.
    assert_eq!(
        us.press_full(EV_A, c, true, true, true),
        Some(b"\x1b[27;5;97~".to_vec())
    );
    // Shift+a -> CSI 27 (sym 'A' = 65).
    assert_eq!(
        us.press_full(EV_A, s, true, true, true),
        Some(b"\x1b[27;2;65~".to_vec())
    );
    // Alt+a -> CSI 27 (sym 'a' = 97), not ESC a.
    assert_eq!(
        us.press_full(EV_A, a, true, true, true),
        Some(b"\x1b[27;3;97~".to_vec())
    );
    // Shift+; -> ':' literal (base ';' is not a-z).
    assert_eq!(
        us.press_full(EV_SEMICOLON, s, true, true, true),
        Some(b":".to_vec())
    );
    // Unmodified 'a' -> 'a' (no modifier, so no CSI 27 even at level 2).
    assert_eq!(
        us.press_full(EV_A, 0, true, true, true),
        Some(b"a".to_vec())
    );
}
