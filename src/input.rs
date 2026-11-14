//! Keyboard input: translate key events into the bytes a terminal sends.
//!
//! Uses the `xkbcommon` crate (libxkbcommon) to compile the compositor's keymap
//! and resolve keysyms + UTF-8, then maps them to terminal input following the
//! same conventions as foot's `input.c` (a much-reduced subset): special keys,
//! cursor-key application mode, Ctrl chords, and Alt/Meta ESC-prefixing.

use std::os::fd::{AsRawFd, BorrowedFd};

use xkbcommon::xkb;
use xkbcommon::xkb::keysyms as ks;

use crate::keybind::{BINDINGS, Mods, list_matches};

/// What a key press should do: send bytes to the shell, or trigger a
/// clipboard action handled by `window.rs`.
pub enum KeyAction {
    /// Ordinary input - write these bytes to the PTY.
    Bytes(KeySeq),
    /// Ctrl+Shift+C - copy the selection to the clipboard.
    Copy,
    /// Ctrl+Shift+V - paste the clipboard.
    Paste,
    /// Shift+Insert - paste the primary selection.
    PastePrimary,
    /// Ctrl+= / Ctrl++ - increase the font size (zoom in).
    FontIncrease,
    /// Ctrl+- - decrease the font size (zoom out).
    FontDecrease,
    /// Ctrl+0 / `Ctrl+KP_0` - reset the font size to the configured default.
    FontReset,
}

/// The terminal modes that shape a key press's byte sequence, snapshotted from
/// the [`Terminal`](crate::terminal::Terminal) at the press.
///
/// foot hands its key path the `struct terminal` itself and reads these fields
/// straight off it (`keymap_lookup` and `key_press_release`, `input.c`). Hypothesis
/// cannot: the [`Keyboard`] is borrowed mutably out of the same `State` that
/// owns the terminal, so a `Copy` snapshot stands in for foot's pointer. Keeping
/// them one named bundle also means a row of same-typed `bool` arguments cannot
/// be silently transposed at a call site.
#[derive(Debug, Clone, Copy)]
pub struct KeyModes {
    /// DECCKM (mode 1): cursor keys emit SS3 (`ESC O`) instead of CSI.
    pub app_cursor: bool,
    /// DECKPAM (mode 66): the keypad emits its application sequences.
    pub app_keypad: bool,
    /// Mode 1035 (`numLock` as a modifier): forces the numeric keypad, so it
    /// overrides `app_keypad`.
    pub num_lock: bool,
    /// Mode 1036 (`metaSendsEscape`): Alt prefixes the key with ESC.
    pub meta_esc_prefix: bool,
    /// Mode 1034 (`eightBitMeta`): Alt sets the 8th bit of a single byte.
    pub meta_eight_bit: bool,
    /// XTMODKEYS level 2: modified keys report as `ESC [ 27 ; N ; <sym> ~`.
    pub modify_other_keys_2: bool,
}

/// A key's output byte sequence, built without a per-keystroke heap allocation.
/// Short sequences - every keymapped key, plus single-character text input -
/// live in the inline buffer, the way foot formats into a stack `buf[32]`
/// (`input.c`). The rare over-long case (a multi-codepoint Compose commit)
/// spills to the heap, mirroring foot's `xmalloc` fallback (`input.c`).
pub enum KeySeq {
    Inline {
        buf: [u8; KEYSEQ_INLINE],
        len: usize,
    },
    Heap(Vec<u8>),
}

/// Inline capacity of [`KeySeq`]; foot uses `buf[32]` for the same purpose. Every
/// keymapped sequence is far shorter; only an unusually long Compose commit (the
/// only unbounded input) can exceed it, and that spills to the heap.
const KEYSEQ_INLINE: usize = 32;

impl KeySeq {
    fn new() -> Self {
        Self::Inline {
            buf: [0; KEYSEQ_INLINE],
            len: 0,
        }
    }

    /// A sequence holding exactly `bytes` (inline when it fits).
    fn from_bytes(bytes: &[u8]) -> Self {
        let mut s = Self::new();
        s.extend(bytes);
        s
    }

    /// A sequence formatted from `args`, e.g.
    /// `KeySeq::format(format_args!("\x1b[1;{n}A"))`. Replaces the
    /// `let mut out = KeySeq::new(); let _ = write!(out, ...); out` boilerplate.
    fn format(args: std::fmt::Arguments) -> Self {
        let mut s = Self::new();
        let _ = std::fmt::Write::write_fmt(&mut s, args);
        s
    }

    /// Append `bytes`, spilling the inline buffer to the heap on overflow.
    fn extend(&mut self, bytes: &[u8]) {
        match self {
            Self::Inline { buf, len } if *len + bytes.len() <= KEYSEQ_INLINE => {
                buf[*len..*len + bytes.len()].copy_from_slice(bytes);
                *len += bytes.len();
            }
            Self::Inline { buf, len } => {
                let mut v = Vec::with_capacity(*len + bytes.len());
                v.extend_from_slice(&buf[..*len]);
                v.extend_from_slice(bytes);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.extend_from_slice(bytes),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v,
        }
    }
}

impl std::fmt::Write for KeySeq {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.extend(s.as_bytes());
        Ok(())
    }
}

/// The outcome of feeding a press keysym to the xkb Compose state machine,
/// passed from `key_action` (which feeds Compose) to `key()` (which generates
/// bytes) so the feed happens before the binding match, as in foot.
enum Composed {
    /// A sequence is in progress or was cancelled: emit no bytes.
    Pending,
    /// A sequence completed; this composed UTF-8 replaces the key's own.
    Text(String),
    /// No active composition; use the key's own UTF-8.
    None,
}

/// Keyboard state: the compiled keymap and current modifier state. The effective
/// key/mouse bindings are the compile-time [`BINDINGS`] const (overridable via
/// `config/user.rs`), not per-instance state.
pub struct Keyboard {
    context: xkb::Context,
    state: Option<xkb::State>,
    /// xkb Compose state machine for dead keys / the Compose key (foot's
    /// `xkb_compose_state`). `None` when the locale ships no Compose table, in
    /// which case composition is simply inactive (as in foot when the state is
    /// NULL).
    compose: Option<xkb::compose::State>,
    /// Mask of the keymap's "virtual" modifiers, stripped from every modifier
    /// update (see [`virtual_modifier_mask`] and [`Keyboard::update_modifiers`]).
    /// Recomputed when a keymap is compiled; `0` until then.
    virtual_modifiers: u32,
}

impl Keyboard {
    pub fn new() -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let compose = compose_state(&context);
        Self {
            context,
            state: None,
            compose,
            virtual_modifiers: 0,
        }
    }

    /// Compile the keymap the compositor sent over a (memfd) file descriptor.
    pub fn set_keymap_from_fd(&mut self, fd: BorrowedFd, size: usize) {
        // The keymap is a NUL-terminated string in an mmap-only buffer.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return;
        }

        let bytes = unsafe { std::slice::from_raw_parts(map as *const u8, size) };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(size);
        let string = String::from_utf8_lossy(&bytes[..end]).into_owned();
        unsafe { libc::munmap(map, size) };

        if let Some(keymap) = xkb::Keymap::new_from_string(
            &self.context,
            string,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) {
            self.set_keymap(&keymap);
        }
    }

    /// The xkb context this keyboard compiles keymaps in. The X11 backend uses
    /// it to build the server's keymap through `libxkbcommon-x11`.
    pub fn context(&self) -> &xkb::Context {
        &self.context
    }

    /// Adopt an already-compiled keymap (the X11 backend's server keymap, or a
    /// Wayland one built elsewhere) and start a fresh state on it.
    pub fn set_keymap(&mut self, keymap: &xkb::Keymap) {
        self.virtual_modifiers = virtual_modifier_mask(keymap);
        self.state = Some(xkb::State::new(keymap));
    }

    /// Whether the keymap flags `wl_keycode` as auto-repeating
    /// (`xkb_keymap_key_repeats`). foot gates key auto-repeat on this
    /// (`key_press_release`), so a key the layout marks non-repeating does not
    /// repeat even if it produces output. With no keymap compiled yet, default to
    /// repeating - most keys do, and it preserves the pre-keymap behaviour.
    pub fn key_repeats(&self, wl_keycode: u32) -> bool {
        self.state
            .as_ref()
            .is_none_or(|state| state.get_keymap().key_repeats(xkb_keycode(wl_keycode)))
    }

    /// Update the active modifiers from a `wl_keyboard::modifiers` event. The
    /// keymap's "virtual" modifiers are stripped first (foot's
    /// `keyboard_modifiers`): some compositors report them in ADDITION to the real
    /// modifiers, which would otherwise corrupt the modifier set (see
    /// [`virtual_modifier_mask`]).
    pub fn update_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        let v = self.virtual_modifiers;
        if let Some(state) = &mut self.state {
            state.update_mask(depressed & !v, latched & !v, locked & !v, 0, 0, group);
        }
    }

    /// Reset any in-progress Compose / dead-key sequence. foot's `keyboard_leave`
    /// calls `xkb_compose_state_reset` on focus-out so a half-entered sequence
    /// (e.g. a dead key with no following key) does not survive the focus change
    /// and corrupt the next window's first keystroke.
    pub fn reset_compose(&mut self) {
        if let Some(compose) = &mut self.compose {
            compose.reset();
        }
    }

    /// The currently active modifiers as a [`Mods`] set (ctrl/shift/alt/logo),
    /// for matching configurable bindings.
    pub fn mods(&self) -> Mods {
        let Some(state) = &self.state else {
            return Mods::NONE;
        };
        let mut mods = Mods::NONE;
        let active = |name| state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE);
        if active(xkb::MOD_NAME_CTRL) {
            mods = mods.or(Mods::CTRL);
        }
        if active(xkb::MOD_NAME_SHIFT) {
            mods = mods.or(Mods::SHIFT);
        }
        if active(xkb::MOD_NAME_ALT) {
            mods = mods.or(Mods::ALT);
        }
        if active(xkb::MOD_NAME_LOGO) {
            mods = mods.or(Mods::LOGO);
        }
        mods
    }

    /// Translate a pressed key into a terminal action. App-level chords
    /// (copy / paste / paste-primary / font zoom) take priority and are matched
    /// against the configurable [`Bindings`](crate::keybind::Bindings); everything
    /// else falls through to
    /// `key()` and is sent to the shell as bytes. Defaults mirror foot's
    /// `clipboard-copy`/`clipboard-paste`/`primary-paste`/`font-increase`/
    /// `font-decrease` bindings, but `config/user.rs` can override them.
    pub fn key_action(&mut self, wl_keycode: u32, modes: KeyModes) -> Option<KeyAction> {
        let state = self.state.as_ref()?;
        let keycode = xkb_keycode(wl_keycode);
        let sym_obj = state.key_get_one_sym(keycode);
        let sym = sym_obj.raw();

        // Feed the Compose state machine *first* - foot feeds every press
        // (`input.c`) before matching key bindings (`input.c`), so a
        // chord pressed mid-sequence advances/cancels Compose exactly as in foot.
        // The outcome drives the byte generation in `key()` below.
        let composed = self.feed_compose(sym_obj);

        let mods = self.mods();
        let b = &BINDINGS;

        // Bindings are matched regardless of Compose status (foot matches them
        // whether or not a sequence is composing). Order is only tie-breaking;
        // the default combos don't overlap.
        if list_matches(b.copy, mods, sym) {
            return Some(KeyAction::Copy);
        }
        if list_matches(b.paste, mods, sym) {
            return Some(KeyAction::Paste);
        }
        if list_matches(b.paste_primary, mods, sym) {
            return Some(KeyAction::PastePrimary);
        }
        if list_matches(b.font_increase, mods, sym) {
            return Some(KeyAction::FontIncrease);
        }
        if list_matches(b.font_decrease, mods, sym) {
            return Some(KeyAction::FontDecrease);
        }
        if list_matches(b.font_reset, mods, sym) {
            return Some(KeyAction::FontReset);
        }

        self.key(wl_keycode, modes, mods, composed)
            .map(KeyAction::Bytes)
    }

    /// Feed a press keysym to the xkb Compose state machine (foot's
    /// `xkb_compose_state_feed`, `input.c`) and report the outcome. Called
    /// by `key_action` before the binding match so the ordering matches foot.
    fn feed_compose(&mut self, sym: xkb::Keysym) -> Composed {
        let Some(compose) = self.compose.as_mut() else {
            return Composed::None;
        };
        compose.feed(sym);
        match compose.status() {
            // A sequence is in progress or was just cancelled: emit nothing
            // (foot early-returns from `legacy_kbd_protocol` on COMPOSING, and
            // `goto maybe_repeat` on CANCELLED).
            xkb::compose::Status::Composing | xkb::compose::Status::Cancelled => Composed::Pending,
            // Completed: the composed UTF-8 replaces the key's own. An empty
            // result (foot's `count == 0`) emits nothing.
            xkb::compose::Status::Composed => match compose.utf8() {
                Some(text) if !text.is_empty() => Composed::Text(text),
                _ => Composed::Pending,
            },
            xkb::compose::Status::Nothing => Composed::None,
        }
    }

    /// Translate a pressed key (Wayland keycode) into bytes for the PTY, under
    /// the terminal modes `modes` was snapshotted from and the modifiers `mods`
    /// held at the press. foot passes its lookup the modifier set the same way
    /// (`keymap_lookup(term, sym, mods)`, `input.c`).
    fn key(
        &self,
        wl_keycode: u32,
        modes: KeyModes,
        mods: Mods,
        composed: Composed,
    ) -> Option<KeySeq> {
        let state = self.state.as_ref()?;
        let keycode = xkb_keycode(wl_keycode);
        let sym = state.key_get_one_sym(keycode).raw();

        // The two modifiers the paths below test on their own; the encoders
        // take the whole set.
        let ctrl = mods.contains(Mods::CTRL);
        let alt = mods.contains(Mods::ALT);

        // Compose outcome - the state machine was fed by `key_action` before the
        // binding match (foot's order). A sequence still in progress or just
        // cancelled emits nothing; a completed one replaces the key's UTF-8 but
        // still runs through the keymap lookup and Ctrl/Alt encoding below (foot's
        // `count = composed ? compose_utf8 : key_utf8`, `input.c`).
        // libxkbcommon auto-resets the machine on the next feed after a
        // COMPOSED/CANCELLED result (see xkbcommon-compose.h), so the output
        // matches foot without plumbing an explicit reset-on-release.
        let composed = match composed {
            Composed::Pending => return None,
            Composed::Text(text) => Some(text),
            Composed::None => None,
        };

        // Application-keypad sequences (ESC O x) take priority when enabled.
        // foot's `keymap_lookup` (input.c) forces KEYPAD_NUMERICAL whenever
        // `num_lock_modifier` (DEC mode 1035) is on - and the keypad digit/
        // operator keys have only KEYPAD_APPLICATION table entries, so the
        // lookup falls through to the literal keysym (`1`, `.`, `+`, ...). This
        // is what lets the numpad type digits under readline (gdb/python),
        // which enables DECKPAM via `smkx`. The KP_0..KP_9/KP_Decimal keysyms
        // only appear when NumLock is physically on, so gating on the mode flag
        // matches xterm's `numLock` resource (default on). With NumLock off the
        // keypad emits navigation keysyms, handled by `special_key` below.
        if modes.app_keypad
            && !modes.num_lock
            && let Some(bytes) = keypad_app_key(sym, mods)
        {
            return Some(bytes);
        }

        // Special keys (cursor/nav/function, incl. keypad navigation). These
        // encode modifiers themselves (the `;N` parameter), so no `maybe_meta`.
        if let Some(bytes) = special_key(sym, modes, mods) {
            return Some(bytes);
        }

        // Generic keys (letters/digits/punctuation, numeric keypad), ported from
        // foot's `legacy_kbd_protocol` (`input.c`). libxkbcommon already
        // applies the Control transform (Ctrl+a -> 0x01, Ctrl+2 -> NUL, ...), so
        // the produced UTF-8 is used directly - there is no separate control-byte
        // table (foot has none either). On a completed Compose sequence the
        // composed string replaces the key's UTF-8 here (foot's `count = composed
        // ? ...`), running through the same Ctrl/Alt encoding.
        let text = composed.unwrap_or_else(|| state.key_get_utf8(keycode));
        let bytes = text.as_bytes();
        let count = bytes.len();
        if count == 0 {
            return None;
        }

        // foot: `is_control_key(sym)` = sym in [0x40, 0x7f]; `IS_CTRL(x)` =
        // x < 0x20 || 0x7f <= x <= 0x9f. A key is a "ctrl sequence" when it
        // already yields a control byte, so it is emitted as-is rather than as a
        // modifyOtherKeys CSI escape.
        let ctrl_seq = (0x40..=0x7f).contains(&sym)
            || (count == 1 && (bytes[0] < 0x20 || (0x7f..=0x9f).contains(&bytes[0])));

        // modifyOtherKeys `ESC [ 27 ; N ; <sym> ~`. foot (`input.c`) emits
        // this when `modify_other_keys2_in_effect || (ctrl && !ctrl_seq)`:
        // - level 1 (default): only the Ctrl path - Ctrl held but the key does
        //   not naturally produce a control byte (Ctrl+1/9/0, Ctrl+. , numeric
        //   keypad keys); keys that xkb control-transforms stay as that byte.
        // - level 2 (`modify_other_keys_2`, `input.c`): also any key
        //   with a non-Shift modifier (Alt/Ctrl/Super - so even Ctrl+a, which
        //   level 1 would send as 0x01), and Shift+<letter> (base symbol a-z).
        let mok2_in_effect = modes.modify_other_keys_2
            && (mods.without(Mods::SHIFT) != Mods::NONE
                || (mods.contains(Mods::SHIFT) && base_sym_is_az(state, keycode, sym)));
        if mok2_in_effect || (ctrl && !ctrl_seq) {
            let n = modifier_param(mods).unwrap_or(1);
            return Some(KeySeq::format(format_args!("\x1b[27;{n};{sym}~")));
        }

        // Alt: foot's three-way (`input.c`). 1: ESC-prefix (mode 1036,
        // `meta_esc_prefix`); 2: set the 8th bit and UTF-8 re-encode for a single
        // byte (mode 1034, `meta_eight_bit`); 3: ignore Alt. Both modes default on,
        // so the default is the familiar ESC-prefix.
        if alt {
            if modes.meta_esc_prefix {
                let mut out = KeySeq::new();
                out.extend(&[0x1b]);
                out.extend(bytes);
                return Some(out);
            }
            if modes.meta_eight_bit
                && count == 1
                && let Some(c) = char::from_u32(0x80 | bytes[0] as u32)
            {
                return Some(KeySeq::format(format_args!("{c}")));
            }
            return Some(KeySeq::from_bytes(bytes));
        }

        Some(KeySeq::from_bytes(bytes))
    }
}

/// The xkb keycode for a Wayland one: Wayland reports evdev codes, xkb expects
/// an offset of 8.
fn xkb_keycode(wl_keycode: u32) -> xkb::Keycode {
    xkb::Keycode::new(wl_keycode + 8)
}

/// Mask of the keymap's "virtual" modifiers (named modifiers, distinct from the
/// real `Mod1`-`Mod5`), ported from foot's `keyboard_keymap`. Some compositors -
/// notably Mutter/GNOME (foot issue #2009) - report these in ADDITION to the real
/// modifiers in the `wl_keyboard.modifiers` mask, which breaks shortcut matching
/// and corrupts the modifier set sent to the shell (an `Alt+b` chord would arrive
/// as `Alt+Mod1+b`). Stripping them before the xkb state update keeps matching and
/// the modifier encoding robust. Each name maps to a modifier index via the
/// keymap, or `MOD_INVALID` when the keymap does not define it.
fn virtual_modifier_mask(keymap: &xkb::Keymap) -> u32 {
    // foot's `XKB_VMOD_NAME_*` set (xkbcommon-names.h).
    const VMODS: [&str; 8] = [
        "Alt",
        "Meta",
        "Super",
        "Hyper",
        "NumLock",
        "ScrollLock",
        "LevelThree",
        "LevelFive",
    ];
    let mut mask = 0u32;
    for name in VMODS {
        let idx = keymap.mod_get_index(name);
        if idx != xkb::MOD_INVALID && idx < u32::BITS {
            mask |= 1 << idx;
        }
    }
    mask
}

/// Build an xkb Compose state from the user's locale (dead keys / the Compose
/// key), mirroring foot's `xkb_compose_table_new_from_locale` +
/// `xkb_compose_state_new`. Returns `None` when the locale ships no Compose
/// table - composition is then inactive, exactly as in foot when the state is
/// NULL.
fn compose_state(context: &xkb::Context) -> Option<xkb::compose::State> {
    let locale = compose_locale();
    let table =
        xkb::compose::Table::new_from_locale(context, &locale, xkb::compose::COMPILE_NO_FLAGS)
            .ok()?;
    Some(xkb::compose::State::new(
        &table,
        xkb::compose::STATE_NO_FLAGS,
    ))
}

/// The locale selecting the Compose table: `LC_ALL`, then `LC_CTYPE`, then
/// `LANG`, falling back to `C` - the same precedence libc's `setlocale` applies
/// for `LC_CTYPE`, which is what foot relies on.
fn compose_locale() -> std::ffi::OsString {
    for var in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Some(v) = std::env::var_os(var)
            && !v.is_empty()
        {
            return v;
        }
    }
    std::ffi::OsString::from("C")
}

/// Prefix with ESC when Alt/Meta is held (the common "meta sends escape").
fn maybe_meta(seq: KeySeq, alt: bool) -> KeySeq {
    if alt {
        let mut out = KeySeq::new();
        out.extend(&[0x1b]);
        out.extend(seq.as_bytes());
        out
    } else {
        seq
    }
}

/// The xterm modifier parameter `N` for the `;N` suffix, or `None` when no
/// modifier is active. `N = 1 + shift + 2*alt + 4*ctrl + 8*meta`, matching
/// foot's `mod_param_map` (`input.c`): Shift=2, Alt=3, Ctrl=5, Shift+Ctrl=6,
/// Meta/Super=9, ... up to 16 for all four held. Meta/Super is [`Mods::LOGO`].
fn modifier_param(mods: Mods) -> Option<u8> {
    // xterm's bit order is not `Mods`'s own (which is Ctrl=1, Shift=2, Alt=4,
    // Logo=8), so the weights are spelled out - this is the one place the
    // mapping between the two lives.
    let bit = |m: Mods| u8::from(mods.contains(m));
    let n = 1 + bit(Mods::SHIFT) + 2 * bit(Mods::ALT) + 4 * bit(Mods::CTRL) + 8 * bit(Mods::LOGO);
    (n > 1).then_some(n)
}

/// Encode a control key (Return/Tab) with modifiers as foot's `key_return` /
/// `key_tab` tables do (`keymap.h`): the bare byte (`bare`) with no modifier,
/// the modifyOtherKeys `ESC [ 27 ; N ; <code> ~` form for any combination
/// involving more than one modifier, and - for *plain Alt only* - `ESC` + bare
/// in level 1 (the `MOD_ALT | STATE1` entry) but the CSI-27 form in level 2
/// (`mok2`, the `MOD_ALT | STATE2` entry). `code` is the character code (CR=13,
/// HT=9, ESC=27). Escape passes `mok2 = false`: its `key_escape` table has no
/// STATE entries, so plain Alt is always `ESC ESC` regardless of the level.
fn control_key(bare: u8, code: u32, mods: Mods, mok2: bool) -> KeySeq {
    match modifier_param(mods) {
        Some(3) if mods == Mods::ALT && !mok2 => KeySeq::from_bytes(&[0x1b, bare]),
        Some(n) => KeySeq::format(format_args!("\x1b[27;{n};{code}~")),
        None => KeySeq::from_bytes(&[bare]),
    }
}

/// Encode Backspace with modifiers, foot's `key_backspace` table. Level 1
/// (default): `BS` (0x08) when Ctrl is held, else `DEL` (0x7f), ESC-prefixed
/// under Alt. Level 2 (`mok2`): no modifier -> `DEL`; plain Ctrl -> `BS` (the
/// unconditional `MOD_CTRL` entry); any other combination -> the modifyOtherKeys
/// `ESC [ 27 ; N ; <code> ~` form with `code` = 8 when Ctrl is held, else 127.
fn backspace_key(mods: Mods, mok2: bool) -> KeySeq {
    let ctrl = mods.contains(Mods::CTRL);
    if !mok2 {
        let bare = KeySeq::from_bytes(&[if ctrl { 0x08 } else { 0x7f }]);
        return maybe_meta(bare, mods.contains(Mods::ALT));
    }
    match modifier_param(mods) {
        None => KeySeq::from_bytes(&[0x7f]),
        Some(_) if mods == Mods::CTRL => KeySeq::from_bytes(&[0x08]),
        Some(n) => {
            let code = if ctrl { 8 } else { 127 };
            KeySeq::format(format_args!("\x1b[27;{n};{code}~"))
        }
    }
}

/// Whether the key's *base* (level-0, unshifted) symbol is an ASCII letter that
/// matches the lower-cased current symbol - foot's `modify_other_keys_2`
/// letter test (`input.c`), used to send `Shift+<letter>` as a
/// modifyOtherKeys escape under level 2 while leaving `Shift+<punctuation>`
/// (e.g. `Shift+;` -> `:`) alone.
fn base_sym_is_az(state: &xkb::State, keycode: xkb::Keycode, sym: u32) -> bool {
    let lower = if (0x41..=0x5a).contains(&sym) {
        sym + 0x20
    } else {
        sym
    };
    if !(ks::KEY_a..=ks::KEY_z).contains(&lower) {
        return false;
    }
    let keymap = state.get_keymap();
    let layout = state.key_get_layout(keycode);
    keymap
        .key_get_syms_by_level(keycode, layout, 0)
        .iter()
        .any(|s| s.raw() == lower)
}

/// A cursor/function/navigation key's byte sequence, or `None`. Modifiers are
/// encoded as foot's keymap does (`keymap.h`): with any modifier held the
/// cursor/edit/F1-F4 keys use `ESC [ 1 ; N <final>` and the `~`-style keys use
/// `ESC [ <num> ; N ~`; with none held they fall back to the bare sequences
/// (DECCKM-dependent for cursor keys, SS3 for F1-F4).
fn special_key(sym: u32, modes: KeyModes, mods: Mods) -> Option<KeySeq> {
    let modp = modifier_param(mods);
    let mok2 = modes.modify_other_keys_2;

    // Cursor/edit keys with a final letter, base depending on DECCKM:
    // ESC O <c> in application mode, else ESC [ <c>; modified -> ESC [ 1 ; N <c>.
    let cursor = |c: u8| -> KeySeq {
        match modp {
            Some(n) => KeySeq::format(format_args!("\x1b[1;{n}{}", c as char)),
            None if modes.app_cursor => KeySeq::from_bytes(&[0x1b, b'O', c]),
            None => KeySeq::from_bytes(&[0x1b, b'[', c]),
        }
    };
    // F1-F4: SS3 (ESC O <c>) unmodified, CSI (ESC [ 1 ; N <c>) when modified.
    let ss3 = |c: u8| -> KeySeq {
        modp.map_or_else(
            || KeySeq::from_bytes(&[0x1b, b'O', c]),
            |n| KeySeq::format(format_args!("\x1b[1;{n}{}", c as char)),
        )
    };
    // `~`-style keys: ESC [ <num> ~, modified -> ESC [ <num> ; N ~.
    let tilde = |num: u32| -> KeySeq {
        modp.map_or_else(
            || KeySeq::format(format_args!("\x1b[{num}~")),
            |n| KeySeq::format(format_args!("\x1b[{num};{n}~")),
        )
    };

    let bytes = match sym {
        // Return/Tab/Escape: foot's `key_return`/`key_tab`/`key_escape` tables
        // (`keymap.h`) - the bare byte unmodified, ESC + bare for plain Alt, and
        // the modifyOtherKeys `ESC [ 27 ; N ; <code> ~` form for every other
        // modifier combo (Shift, Ctrl, Meta, ...). `control_key` encodes that.
        // (KP_Enter is a *keypad* key in foot - `key_kp_enter` is
        // `DEFAULT_MODS_FOR_KP(M)`, application-only - so it is not handled here;
        // in numeric mode it falls through to the generic UTF-8 path below, which
        // yields CR like foot's.)
        ks::KEY_Return => control_key(b'\r', 13, mods, mok2),
        // key_tab: plain Shift -> ESC[Z (level 1) / CSI-27 (level 2). Shift+Tab
        // is normally ISO_Left_Tab, so the Shift case only fires on odd layouts.
        ks::KEY_Tab if mods == Mods::SHIFT && !mok2 => KeySeq::from_bytes(b"\x1b[Z"),
        ks::KEY_Tab => control_key(b'\t', 9, mods, mok2),
        // Escape's `key_escape` table has no STATE entries, so it is level-
        // independent: plain Alt is always `ESC ESC` (pass `mok2 = false`).
        ks::KEY_Escape => control_key(0x1b, 27, mods, false),
        // foot's `key_backspace`: Ctrl -> BS (0x08) else DEL (0x7f), Alt
        // ESC-prefixes (level 1); CSI-27 under level 2.
        ks::KEY_BackSpace => backspace_key(mods, mok2),
        // ISO_Left_Tab (Shift+Tab), foot's `key_iso_left_tab` table: it "acts as
        // if mods+Shift+Tab" - Shift combined with another modifier emits the
        // modifyOtherKeys form `ESC [ 27 ; N ; 9 ~` (N as if Shift+mods, so
        // Shift+Alt->4, Shift+Ctrl->6, Shift+Meta->10, ...). Plain Shift+Tab (or
        // any case without a second modifier) hits the `MOD_ANY` fallback
        // `ESC [ Z`. (Shift is inherent to the ISO_Left_Tab keysym.)
        ks::KEY_ISO_Left_Tab if mods.contains(Mods::SHIFT) && mods != Mods::SHIFT => {
            let n = modifier_param(mods).unwrap_or(1);
            KeySeq::format(format_args!("\x1b[27;{n};9~"))
        }
        ks::KEY_ISO_Left_Tab => KeySeq::from_bytes(b"\x1b[Z"),

        // Cursor keys (and their keypad equivalents when NumLock is off).
        ks::KEY_Up | ks::KEY_KP_Up => cursor(b'A'),
        ks::KEY_Down | ks::KEY_KP_Down => cursor(b'B'),
        ks::KEY_Right | ks::KEY_KP_Right => cursor(b'C'),
        ks::KEY_Left | ks::KEY_KP_Left => cursor(b'D'),
        ks::KEY_Home | ks::KEY_KP_Home => cursor(b'H'),
        ks::KEY_End | ks::KEY_KP_End => cursor(b'F'),
        ks::KEY_KP_Begin => cursor(b'E'),

        ks::KEY_Prior | ks::KEY_KP_Page_Up => tilde(5),
        ks::KEY_Next | ks::KEY_KP_Page_Down => tilde(6),
        ks::KEY_Insert | ks::KEY_KP_Insert => tilde(2),
        ks::KEY_Delete | ks::KEY_KP_Delete => tilde(3),

        ks::KEY_F1 => ss3(b'P'),
        ks::KEY_F2 => ss3(b'Q'),
        ks::KEY_F3 => ss3(b'R'),
        ks::KEY_F4 => ss3(b'S'),
        ks::KEY_F5 => tilde(15),
        ks::KEY_F6 => tilde(17),
        ks::KEY_F7 => tilde(18),
        ks::KEY_F8 => tilde(19),
        ks::KEY_F9 => tilde(20),
        ks::KEY_F10 => tilde(21),
        ks::KEY_F11 => tilde(23),
        ks::KEY_F12 => tilde(24),

        // F13-F35: foot's keymap.h tags these `MOD_NONE` only - the literal
        // sequences below are emitted unmodified, and `keymap_lookup` returns no
        // match when any modifier is held (so nothing is sent). The `modp.is_none()`
        // guard reproduces that: with a modifier, the arm is skipped and we fall
        // through to `_ => return None`. These are fixed strings, not run through
        // `ss3`/`tilde`.
        ks::KEY_F13 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;2P"),
        ks::KEY_F14 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;2Q"),
        ks::KEY_F15 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;2R"),
        ks::KEY_F16 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;2S"),
        ks::KEY_F17 if modp.is_none() => KeySeq::from_bytes(b"\x1b[15;2~"),
        ks::KEY_F18 if modp.is_none() => KeySeq::from_bytes(b"\x1b[17;2~"),
        ks::KEY_F19 if modp.is_none() => KeySeq::from_bytes(b"\x1b[18;2~"),
        ks::KEY_F20 if modp.is_none() => KeySeq::from_bytes(b"\x1b[19;2~"),
        ks::KEY_F21 if modp.is_none() => KeySeq::from_bytes(b"\x1b[20;2~"),
        ks::KEY_F22 if modp.is_none() => KeySeq::from_bytes(b"\x1b[21;2~"),
        ks::KEY_F23 if modp.is_none() => KeySeq::from_bytes(b"\x1b[23;2~"),
        ks::KEY_F24 if modp.is_none() => KeySeq::from_bytes(b"\x1b[24;2~"),
        ks::KEY_F25 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;5P"),
        ks::KEY_F26 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;5Q"),
        ks::KEY_F27 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;5R"),
        ks::KEY_F28 if modp.is_none() => KeySeq::from_bytes(b"\x1b[1;5S"),
        ks::KEY_F29 if modp.is_none() => KeySeq::from_bytes(b"\x1b[15;5~"),
        ks::KEY_F30 if modp.is_none() => KeySeq::from_bytes(b"\x1b[17;5~"),
        ks::KEY_F31 if modp.is_none() => KeySeq::from_bytes(b"\x1b[18;5~"),
        ks::KEY_F32 if modp.is_none() => KeySeq::from_bytes(b"\x1b[19;5~"),
        ks::KEY_F33 if modp.is_none() => KeySeq::from_bytes(b"\x1b[20;5~"),
        ks::KEY_F34 if modp.is_none() => KeySeq::from_bytes(b"\x1b[21;5~"),
        ks::KEY_F35 if modp.is_none() => KeySeq::from_bytes(b"\x1b[23;5~"),

        _ => return None,
    };
    Some(bytes)
}

/// In application-keypad mode, the final byte of a keypad key's `ESC O x`
/// sequence, or `None` if `sym` is not an application-keypad key. The keypad
/// navigation keys are handled by `special_key` instead. From foot's keymap.
/// Full application-keypad (DECKPAM) sequence for `sym`: `ESC O <c>` with no
/// modifier, or `ESC O <N> <c>` with the xterm modifier parameter inserted
/// between the `O` and the final byte - mirroring foot's `DEFAULT_MODS_FOR_KP`
/// (so Alt is a `;3` parameter, not a meta ESC-prefix). `None` if `sym` is not a
/// keypad key.
fn keypad_app_key(sym: u32, mods: Mods) -> Option<KeySeq> {
    let c = keypad_app_final(sym)?;
    Some(modifier_param(mods).map_or_else(
        || KeySeq::from_bytes(&[0x1b, b'O', c]),
        |n| KeySeq::format(format_args!("\x1bO{n}{}", c as char)),
    ))
}

fn keypad_app_final(sym: u32) -> Option<u8> {
    let c = match sym {
        ks::KEY_KP_Enter => b'M',
        ks::KEY_KP_Multiply => b'j',
        ks::KEY_KP_Add => b'k',
        ks::KEY_KP_Separator => b'l',
        ks::KEY_KP_Subtract => b'm',
        ks::KEY_KP_Decimal => b'n',
        ks::KEY_KP_Divide => b'o',
        ks::KEY_KP_0 => b'p',
        ks::KEY_KP_1 => b'q',
        ks::KEY_KP_2 => b'r',
        ks::KEY_KP_3 => b's',
        ks::KEY_KP_4 => b't',
        ks::KEY_KP_5 => b'u',
        ks::KEY_KP_6 => b'v',
        ks::KEY_KP_7 => b'w',
        ks::KEY_KP_8 => b'x',
        ks::KEY_KP_9 => b'y',
        _ => return None,
    };
    Some(c)
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
