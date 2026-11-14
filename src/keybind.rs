//! Configurable terminal-local key/mouse bindings.
//!
//! Hypothesis's app-level shortcuts (copy, paste, paste-primary, font zoom in/out/
//! reset, and the mouse modifiers for block-select / open-URL / mouse-grab
//! override) default to
//! foot-modeled bindings but can be overridden at *build time* through
//! `config/user.rs`
//! (the compile-time-only configurability exception).
//! There is deliberately no CLI / runtime surface for these.
//!
//! Bindings are *structured Rust* (no string parser): a [`Bind`] is a modifier
//! set plus an xkb keysym. The keysym constants are re-exported here as
//! [`keysyms`] so `config/user.rs` can name keys directly (`key: KEY_c`).

pub use xkbcommon::xkb::keysyms;

/// A set of keyboard modifiers, as a small bit set. Combine with [`Mods::or`]
/// (a `const fn`, so it works inside the `&'static [Bind]` literals that
/// `config/user.rs` returns) or the runtime `|` operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mods(u8);

impl Mods {
    pub const NONE: Self = Self(0);
    pub const CTRL: Self = Self(1);
    pub const SHIFT: Self = Self(2);
    pub const ALT: Self = Self(4);
    pub const LOGO: Self = Self(8);

    /// Union of two modifier sets. `const` so combinations like
    /// `Mods::CTRL.or(Mods::SHIFT)` are promotable inside `&'static` binding
    /// lists (static promotion forbids non-`const` calls such as `BitOr`).
    pub const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Remove all modifiers in `other` from this set.
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Whether every modifier in `m` is also active in `self` (subset test).
    /// Extra modifiers are ignored, matching the original hardcoded checks
    /// (`if ctrl { .. }` fired regardless of Shift/Alt).
    pub fn contains(self, mods: Self) -> bool {
        self.0 & mods.0 == mods.0
    }

    /// Whether the two sets share no modifier (foot's `modifiers_disjoint`).
    /// An empty set is disjoint from everything, itself included.
    pub const fn disjoint(self, other: Self) -> bool {
        self.0 & other.0 == 0
    }
}

impl std::ops::BitOr for Mods {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        self.or(other)
    }
}

/// One key combination: modifiers plus an xkb keysym (see [`keysyms`]).
#[derive(Clone, Copy, Debug)]
pub struct Bind {
    pub mods: Mods,
    pub key: u32,
}

impl Bind {
    /// Whether a pressed `(mods, sym)` triggers this binding. The keysym match
    /// is case-insensitive for ASCII letters, so a `Ctrl+Shift+C` press (which
    /// xkb reports as the uppercase `KEY_C`) still matches a `KEY_c` binding and
    /// vice-versa.
    pub fn matches(&self, mods: Mods, sym: u32) -> bool {
        mods.contains(self.mods) && keysym_eq(sym, self.key)
    }
}

/// Whether `present` in the list matches the pressed `(mods, sym)`.
pub fn list_matches(list: &[Bind], mods: Mods, sym: u32) -> bool {
    list.iter().any(|b| b.matches(mods, sym))
}

/// Case-insensitive keysym comparison for ASCII letters (`A`-`Z` keysyms map
/// onto `a`-`z`); all other keysyms compare exactly.
fn keysym_eq(a: u32, b: u32) -> bool {
    keysym_lower(a) == keysym_lower(b)
}

fn keysym_lower(sym: u32) -> u32 {
    if (keysyms::KEY_A..=keysyms::KEY_Z).contains(&sym) {
        sym + (keysyms::KEY_a - keysyms::KEY_A)
    } else {
        sym
    }
}

// Built-in defaults: these reproduce Hypothesis's previously-hardcoded combos exactly.
// Modeled on foot's `clipboard-copy`/`clipboard-paste`/`primary-paste`/
// `font-increase`/`font-decrease`/`font-reset` defaults (config.c add_default_key_bindings),
// including foot's XF86Copy/XF86Paste media-key binds on copy/paste, plus
// Hypothesis additions: `primary-paste` also binds Shift+KP_Insert (foot is
// Shift+Insert only), `font-decrease` also binds Ctrl+underscore (foot is
// Ctrl+minus / Ctrl+KP_Subtract only), and the zoom actions additionally carry
// suckless st's TERMMOD (Ctrl+Shift) shortcuts: Page_Up/K, Page_Down/J and
// Home/O. Every zoom press moves the font by one device pixel, as st's `zoom`
// does.
// A `config/user.rs` field of `None` keeps the matching list.
// `const` (not `static`) so they're readable from the `const fn` resolver below.
const DEFAULT_COPY: &[Bind] = &[
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_c,
    },
    // The XF86Copy media key (foot binds it to clipboard-copy with no modifier).
    Bind {
        mods: Mods::NONE,
        key: keysyms::KEY_XF86Copy,
    },
];
const DEFAULT_PASTE: &[Bind] = &[
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_v,
    },
    // The XF86Paste media key (foot binds it to clipboard-paste with no modifier).
    Bind {
        mods: Mods::NONE,
        key: keysyms::KEY_XF86Paste,
    },
];
const DEFAULT_PASTE_PRIMARY: &[Bind] = &[
    Bind {
        mods: Mods::SHIFT,
        key: keysyms::KEY_Insert,
    },
    Bind {
        mods: Mods::SHIFT,
        key: keysyms::KEY_KP_Insert,
    },
];
const DEFAULT_FONT_INCREASE: &[Bind] = &[
    // foot's `font-increase` defaults.
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_equal,
    },
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_plus,
    },
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_KP_Add,
    },
    // st's zoom shortcuts (TERMMOD = Ctrl+Shift): Page_Up and K.
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_Prior,
    },
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_k,
    },
];
const DEFAULT_FONT_DECREASE: &[Bind] = &[
    // foot's `font-decrease` defaults.
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_minus,
    },
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_underscore,
    },
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_KP_Subtract,
    },
    // st's zoom shortcuts: Page_Down and J.
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_Next,
    },
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_j,
    },
];
const DEFAULT_FONT_RESET: &[Bind] = &[
    // foot's `font-reset` defaults.
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_0,
    },
    Bind {
        mods: Mods::CTRL,
        key: keysyms::KEY_KP_0,
    },
    // st's zoom-reset shortcuts: Home and O.
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_Home,
    },
    Bind {
        mods: Mods::CTRL.or(Mods::SHIFT),
        key: keysyms::KEY_o,
    },
];

const fn or_list(user: Option<&'static [Bind]>, default: &'static [Bind]) -> &'static [Bind] {
    match user {
        Some(binds) => binds,
        None => default,
    }
}

const fn or_mods(user: Option<Mods>, default: Mods) -> Mods {
    match user {
        Some(mods) => mods,
        None => default,
    }
}

/// The effective bindings. Resolved entirely at **compile time** (see [`BINDINGS`])
/// from the `config/user.rs` overrides layered over the built-in defaults above,
/// so the `Option` defaulting costs nothing at runtime and the matcher sees
/// const-known lists (a single-combo action folds to one comparison). An empty
/// keyboard list disables that action; the mouse modifiers are always-on
/// modifiers (changeable, with `Mods::NONE` meaning "no modifier required").
#[derive(Clone, Copy)]
pub struct Bindings {
    /// Copy the selection to the clipboard (foot's `clipboard-copy`).
    pub copy: &'static [Bind],
    /// Paste from the clipboard (foot's `clipboard-paste`).
    pub paste: &'static [Bind],
    /// Paste from the primary selection (foot's `primary-paste`).
    pub paste_primary: &'static [Bind],
    /// Increase the font size by one step (foot's `font-increase`).
    pub font_increase: &'static [Bind],
    /// Decrease the font size by one step (foot's `font-decrease`).
    pub font_decrease: &'static [Bind],
    /// Reset the font size to the configured default (foot's `font-reset`).
    pub font_reset: &'static [Bind],
    /// Modifier held to force a block (rectangular) mouse selection; matches
    /// foot's mouse handling (Ctrl).
    pub block_select_mod: Mods,
    /// Modifier held to open the OSC-8 hyperlink under the pointer on click. An
    /// Hypothesis addition: foot has no click-to-open-URL modifier and instead opens
    /// URLs via keyboard URL mode (`show-urls-launch`, default Ctrl+Shift+o;
    /// config.c `add_default_key_bindings`).
    pub open_url_mod: Mods,
    /// Modifier held to override an application's mouse grab, so the terminal
    /// handles the drag as a selection; matches foot's mouse handling (Shift).
    pub mouse_override_mod: Mods,
}

impl Bindings {
    /// Resolve the effective bindings from the compile-time `config/user.rs`
    /// overrides (or the built-ins when there's no such file). `const` so the
    /// result is a compile-time constant (see [`BINDINGS`]).
    pub const fn resolve() -> Self {
        Self::from_config(&crate::defaults::resolve())
    }

    /// Layer one [`ConfigDefaults`](crate::defaults::ConfigDefaults) over the
    /// built-in defaults: each `Some` overrides the matching default, each `None`
    /// keeps it. Split out from [`resolve`](Self::resolve) so tests can name the
    /// config they mean: the override (`Some`) path with an arbitrary config, or
    /// the built-ins via [`ConfigDefaults::none`](crate::defaults::ConfigDefaults::none).
    /// [`resolve`](Self::resolve) can give them neither - it reads whatever
    /// `config/user.rs` the tree happens to hold, the test build included.
    pub const fn from_config(c: &crate::defaults::ConfigDefaults) -> Self {
        Self {
            copy: or_list(c.copy, DEFAULT_COPY),
            paste: or_list(c.paste, DEFAULT_PASTE),
            paste_primary: or_list(c.paste_primary, DEFAULT_PASTE_PRIMARY),
            font_increase: or_list(c.font_increase, DEFAULT_FONT_INCREASE),
            font_decrease: or_list(c.font_decrease, DEFAULT_FONT_DECREASE),
            font_reset: or_list(c.font_reset, DEFAULT_FONT_RESET),
            block_select_mod: or_mods(c.block_select_mod, Mods::CTRL),
            open_url_mod: or_mods(c.open_url_mod, Mods::CTRL),
            mouse_override_mod: or_mods(c.mouse_override_mod, Mods::SHIFT),
        }
    }
}

/// The single, compile-time-resolved binding set used throughout Hypothesis. Because
/// it's a `const`, every `BINDINGS.<field>` use site sees the concrete list (its
/// length and contents known), so `list_matches` over a one-element action
/// optimizes to a single comparison and a multi-combo action to an unrolled
/// chain - no runtime loop or `Option` defaulting.
pub const BINDINGS: Bindings = Bindings::resolve();

// A mouse binding's modifiers must share none with the selection override: a
// click's modifiers have the override stripped before a binding is matched
// (foot's `match_mouse_binding`), so a binding holding one of them could never
// fire. foot refuses such a config at load (`resolve_key_binding_collisions`);
// with compile-time config that is a build error.
const _: () = {
    assert!(
        BINDINGS
            .block_select_mod
            .disjoint(BINDINGS.mouse_override_mod),
        "block_select_mod shares a modifier with mouse_override_mod"
    );
    assert!(
        BINDINGS.open_url_mod.disjoint(BINDINGS.mouse_override_mod),
        "open_url_mod shares a modifier with mouse_override_mod"
    );
};

#[cfg(test)]
#[path = "keybind_tests.rs"]
mod tests;
