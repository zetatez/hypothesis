use super::*;

#[test]
fn mods_or_and_contains() {
    let cs = Mods::CTRL.or(Mods::SHIFT);
    assert!(cs.contains(Mods::CTRL));
    assert!(cs.contains(Mods::SHIFT));
    assert!(cs.contains(Mods::CTRL.or(Mods::SHIFT)));
    assert!(!cs.contains(Mods::ALT));
    // Subset semantics: extra modifiers held are ignored.
    assert!(cs.contains(Mods::CTRL));
    // NONE is contained by everything (no modifier requirement).
    assert!(Mods::NONE.contains(Mods::NONE));
    assert!(cs.contains(Mods::NONE));
    // Runtime `|` agrees with the const `or`.
    assert_eq!(Mods::CTRL | Mods::SHIFT, cs);
}

/// The built-in bindings, with no `config/user.rs` layered over them.
///
/// The tests below pin what Hypothesis ships, so they have to name the built-ins
/// rather than take whatever [`Bindings::resolve`] hands back: `resolve` folds
/// in the compile-time overrides, and a tree holding a `config/user.rs` that
/// rebinds an action (`config/user.rs.example` drops the media keys from copy
/// and paste) would fail an assertion about that action's *default* binding on
/// a correct build.
fn builtin_bindings() -> Bindings {
    Bindings::from_config(&crate::defaults::ConfigDefaults::none())
}

#[test]
fn defaults_resolve_to_builtins() {
    // An all-`None` config is the no-`config/user.rs` build: every list resolves
    // to the built-in.
    let b = builtin_bindings();
    assert_eq!(b.copy.len(), 2); // Ctrl+Shift+c + XF86Copy
    assert_eq!(b.paste.len(), 2); // Ctrl+Shift+v + XF86Paste
    assert_eq!(b.font_increase.len(), 5); // Ctrl+= / Ctrl++ / Ctrl+KP_Add + st Ctrl+Shift+Page_Up / K
    assert_eq!(b.font_decrease.len(), 5); // Ctrl+- / Ctrl+_ / Ctrl+KP_Subtract + st Ctrl+Shift+Page_Down / J
    assert_eq!(b.font_reset.len(), 4); // Ctrl+0 / Ctrl+KP_0 + st Ctrl+Shift+Home / O
    assert_eq!(b.block_select_mod, Mods::CTRL);
    assert_eq!(b.open_url_mod, Mods::CTRL);
    assert_eq!(b.mouse_override_mod, Mods::SHIFT);
}

#[test]
fn st_zoom_shortcuts_resolve() {
    // st's TERMMOD (Ctrl+Shift) zoom set: Page_Up/K in, Page_Down/J out,
    // Home/O reset. They are additive to foot's Ctrl+=/-/0, so both styles work.
    let b = builtin_bindings();
    let cs = Mods::CTRL.or(Mods::SHIFT);
    for key in [keysyms::KEY_Prior, keysyms::KEY_k, keysyms::KEY_K] {
        assert!(list_matches(b.font_increase, cs, key), "zoom-in {key:#x}");
    }
    for key in [keysyms::KEY_Next, keysyms::KEY_j, keysyms::KEY_J] {
        assert!(list_matches(b.font_decrease, cs, key), "zoom-out {key:#x}");
    }
    for key in [keysyms::KEY_Home, keysyms::KEY_o, keysyms::KEY_O] {
        assert!(list_matches(b.font_reset, cs, key), "zoom-reset {key:#x}");
    }
    // Ctrl+Shift+K no longer reaches the application as a plain byte sequence.
    assert!(!list_matches(b.font_increase, Mods::CTRL, keysyms::KEY_k));
}

#[test]
fn disjoint_is_an_overlap_test_not_inequality() {
    // foot's `modifiers_disjoint` once tested for inequality, so Ctrl+Shift
    // passed against Ctrl though the binding could never fire.
    let cs = Mods::CTRL.or(Mods::SHIFT);
    assert!(!cs.disjoint(Mods::CTRL));
    assert!(!cs.disjoint(Mods::SHIFT));
    assert!(!cs.disjoint(cs));
    assert!(cs.disjoint(Mods::ALT));
    assert!(Mods::NONE.disjoint(Mods::NONE));
    assert!(Mods::NONE.disjoint(cs));
}

#[test]
fn media_keys_copy_and_paste() {
    // foot binds the XF86Copy/XF86Paste media keys (no modifier) to copy/paste.
    let b = builtin_bindings();
    assert!(list_matches(b.copy, Mods::NONE, keysyms::KEY_XF86Copy));
    assert!(list_matches(b.paste, Mods::NONE, keysyms::KEY_XF86Paste));
}

#[test]
fn copy_matches_ctrl_shift_c_either_case() {
    let b = builtin_bindings();
    let cs = Mods::CTRL.or(Mods::SHIFT);
    // xkb reports uppercase C when Shift is held; lowercase also matches.
    assert!(list_matches(b.copy, cs, keysyms::KEY_C));
    assert!(list_matches(b.copy, cs, keysyms::KEY_c));
    // Wrong modifiers / wrong key do not match.
    assert!(!list_matches(b.copy, Mods::CTRL, keysyms::KEY_C));
    assert!(!list_matches(b.copy, cs, keysyms::KEY_v));
}

#[test]
fn zoom_matches_all_default_combos() {
    let b = builtin_bindings();
    for key in [keysyms::KEY_equal, keysyms::KEY_plus, keysyms::KEY_KP_Add] {
        assert!(list_matches(b.font_increase, Mods::CTRL, key));
        // Extra Shift (as in Ctrl+Shift+= producing KEY_plus) still matches.
        assert!(list_matches(
            b.font_increase,
            Mods::CTRL.or(Mods::SHIFT),
            key
        ));
    }
    for key in [
        keysyms::KEY_minus,
        keysyms::KEY_underscore,
        keysyms::KEY_KP_Subtract,
    ] {
        assert!(list_matches(b.font_decrease, Mods::CTRL, key));
    }
    // foot's font-reset: Ctrl+0 / Ctrl+KP_0.
    for key in [keysyms::KEY_0, keysyms::KEY_KP_0] {
        assert!(list_matches(b.font_reset, Mods::CTRL, key));
        // A bare 0 (no Ctrl) is ordinary input, not a reset.
        assert!(!list_matches(b.font_reset, Mods::NONE, key));
    }
}

#[test]
fn empty_list_disables_action() {
    // The runtime form of foot's `none`: nothing matches.
    assert!(!list_matches(
        &[],
        Mods::CTRL.or(Mods::SHIFT),
        keysyms::KEY_c
    ));
}

// Compile and run `config/user.rs.example` exactly as `build.rs`'s glue does
// (same `use` imports, same `include!`). This is the only test that exercises
// the real `config/user.rs` code path - the live override file is git-ignored
// and absent from CI, so without this a schema change (a renamed/added
// `ConfigDefaults` field, a changed binding type) would still pass every test
// here while silently breaking anyone who copied the template to `user.rs`.
mod user_example {
    use crate::defaults::ConfigDefaults;
    #[allow(unused_imports)]
    use crate::defaults::{BoldInBright, Osc52, SelectionTarget};
    use crate::keybind::keysyms::*;
    use crate::keybind::{Bind, Mods};
    use crate::terminal::{CursorStyle, UnderlineStyle};
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/config/user.rs.example"
    ));
}

#[test]
fn user_rs_example_template_resolves() {
    let cfg = user_example::config();
    // Non-binding fields the template sets still round-trip (type + value).
    assert_eq!(cfg.title, Some("hypothesis"));
    assert_eq!(cfg.geometry, Some((700, 500)));
    assert!(cfg.ansi_colors.is_some());
    assert_eq!(cfg.visual_bell, Some(false)); // template mirrors foot's default (off)
    assert_eq!(cfg.osc8_underline, Some(false)); // foot's `url-mode` default (no underline)
    // foot's default cursor shape.
    assert_eq!(cfg.cursor_style, Some(crate::terminal::CursorStyle::Block));
    assert_eq!(cfg.login_shell, Some(false)); // foot's default (not a login shell)
    // Newly-exposed scalar fields the template sets, mirroring foot's defaults.
    assert_eq!(cfg.word_delimiters, Some(",\u{2502}`|:\"'()[]{}<>"));
    assert_eq!(cfg.flash_color, Some(0x7f_7f_00));
    assert_eq!(cfg.flash_alpha, Some(0x7fff));
    assert_eq!(cfg.locked_title, Some(false));
    assert!(cfg.environment.is_none());
    assert!(matches!(cfg.osc52, Some(crate::defaults::Osc52::Enabled)));
    assert!(matches!(
        cfg.selection_target,
        Some(crate::defaults::SelectionTarget::Primary)
    ));
    assert!(cfg.cursor_text.is_none()); // foot default (reverse-video glyph)
    assert!(matches!(
        cfg.bold_in_bright,
        Some(crate::defaults::BoldInBright::Off)
    ));
    assert_eq!(cfg.bold_in_bright_amount, Some(1.3));
    // foot's url.style default.
    assert_eq!(cfg.url_style, Some(crate::terminal::UnderlineStyle::Dotted));
    assert!(cfg.url_color.is_none()); // foot fallback (palette index 3)
    assert!(cfg.palette_overrides.is_none()); // no per-index overrides by default
    assert_eq!(cfg.cursor_blink, Some(false)); // foot default (no blink)
    assert_eq!(cfg.cursor_blink_rate_ms, Some(500)); // foot default rate
    // Font metrics: unset (font-derived) except the cursor/zoom foot defaults.
    assert!(cfg.line_height.is_none());
    assert!(cfg.letter_spacing.is_none());
    assert!(cfg.horizontal_letter_offset.is_none());
    assert!(cfg.vertical_letter_offset.is_none());
    assert!(cfg.underline_offset.is_none());
    assert!(cfg.underline_thickness.is_none());
    assert_eq!(cfg.beam_thickness, Some(1.5)); // foot's cursor.beam-thickness
    assert!(cfg.cursor_underline_thickness.is_none());
    // Zoom steps by one device pixel (st's `zoom`), not a configurable point step.
    // Explicit per-style font faces: unset by default (auto-derived from `font`).
    assert!(cfg.font_bold.is_none());
    assert!(cfg.font_italic.is_none());
    assert!(cfg.font_bold_italic.is_none());
    // Every binding field flows through the override (`Some`) branch of
    // `from_config` - the branch the default (no-file) build never takes.
    let b = Bindings::from_config(&cfg);
    assert!(list_matches(
        b.copy,
        Mods::CTRL.or(Mods::SHIFT),
        keysyms::KEY_c
    ));
    assert!(list_matches(
        b.paste,
        Mods::CTRL.or(Mods::SHIFT),
        keysyms::KEY_v
    ));
    assert_eq!(b.paste_primary.len(), 2);
    assert_eq!(b.font_increase.len(), 5);
    assert_eq!(b.font_decrease.len(), 5);
    assert_eq!(b.font_reset.len(), 4);
    assert_eq!(b.block_select_mod, Mods::CTRL);
    assert_eq!(b.open_url_mod, Mods::CTRL);
    assert_eq!(b.mouse_override_mod, Mods::SHIFT);
}

#[test]
fn from_config_overrides_and_keeps_defaults() {
    use crate::defaults::ConfigDefaults;
    // A synthetic override exercising all three field outcomes at once.
    const CUSTOM_COPY: &[Bind] = &[Bind {
        mods: Mods::ALT,
        key: keysyms::KEY_y,
    }];
    let cfg = ConfigDefaults {
        copy: Some(CUSTOM_COPY),  // Some -> replaced
        paste_primary: Some(&[]), // Some(&[]) -> disabled
        mouse_override_mod: Some(Mods::ALT),
        ..ConfigDefaults::none() // everything else None -> built-in default
    };
    let b = Bindings::from_config(&cfg);
    // Override applied, old default gone.
    assert!(list_matches(b.copy, Mods::ALT, keysyms::KEY_y));
    assert!(!list_matches(
        b.copy,
        Mods::CTRL.or(Mods::SHIFT),
        keysyms::KEY_c
    ));
    // Disabled: matches nothing.
    assert!(b.paste_primary.is_empty());
    assert!(!list_matches(
        b.paste_primary,
        Mods::SHIFT,
        keysyms::KEY_Insert
    ));
    // Untouched fields keep the built-in defaults.
    assert_eq!(b.paste.len(), DEFAULT_PASTE.len());
    assert_eq!(b.font_increase.len(), DEFAULT_FONT_INCREASE.len());
    assert_eq!(b.block_select_mod, Mods::CTRL);
    // The one mouse override took effect.
    assert_eq!(b.mouse_override_mod, Mods::ALT);
}
