//! Hypothesis - a minimal Wayland/X11 terminal in pure Rust.
//!
//! Parses command line arguments (`args`) and hands off to `window::run` or
//! `x11::run` (see [`run_backend`]), which drive the window, PTY and terminal
//! core of the selected backend.

mod args;
#[cfg(feature = "box-drawing")]
mod box_drawing;
/// Compile-time defaults, optionally overridden by `config/user.rs` (wired by
/// `build.rs`). The built-in defaults live in `Args::default`/`Palette::default`;
/// a `Some` field here overrides one, `None` keeps it.
mod defaults {
    /// Override values from `config/user.rs` (each field `None` unless set there;
    /// `ansi_colors` is the whole 16-colour palette or `None`). The file is a
    /// `ConfigDefaults { .. }` literal returned by its `config()` fn; copy
    /// `config/user.rs.example` to create one.
    use crate::keybind::{Bind, Mods};
    use crate::terminal::{CursorStyle, UnderlineStyle};

    /// OSC 52 clipboard-access policy (foot's `security.osc52`). An OSC 52 set is
    /// a "copy" (the program writes the clipboard); an OSC 52 query is a "paste"
    /// (the program reads it). Gating both matters because any program on the
    /// PTY - including one over SSH - can issue them, so a remote or untrusted
    /// program could otherwise silently clobber or read the clipboard.
    //
    // The non-default variants are only ever constructed by a `config/user.rs`,
    // which the in-repo build (no such file) does not see - hence `allow(dead_code)`.
    #[allow(dead_code)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Osc52 {
        /// Ignore every OSC 52 (no program clipboard access at all).
        Disabled,
        /// Allow copy (set), deny paste (query).
        CopyEnabled,
        /// Allow paste (query), deny copy (set).
        PasteEnabled,
        /// Allow both - foot's default.
        Enabled,
    }

    /// Which selection a mouse-drag selection is copied to (foot's
    /// `selection-target`). The explicit copy binding always targets the clipboard
    /// regardless; this only governs the implicit copy when a drag completes.
    //
    // Only the default variant is constructed without a `config/user.rs`; see the
    // note on `Osc52` - hence `allow(dead_code)`.
    #[allow(dead_code)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum SelectionTarget {
        /// Do not auto-copy a completed selection anywhere.
        None,
        /// Copy to the primary selection - foot's default.
        Primary,
        /// Copy to the clipboard.
        Clipboard,
        /// Copy to both.
        Both,
    }

    /// How a bold cell's foreground is brightened (foot's `bold-text-in-bright`,
    /// values `no`/`yes`/`palette`). `Palette` remaps an ANSI 0-7 colour to its
    /// bright 8-15 variant; `Brighten` blends the colour toward white by the
    /// configured amount. foot's default is `Off`.
    //
    // Only the default variant is constructed without a `config/user.rs`; see the
    // note on `Osc52` - hence `allow(dead_code)`.
    #[allow(dead_code)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum BoldInBright {
        Off,
        Brighten,
        Palette,
    }

    #[derive(Clone, Copy, Default)]
    pub struct ConfigDefaults {
        pub title: Option<&'static str>,
        pub geometry: Option<(u32, u32)>,
        // Regular-style font list (foot's `font=` / `fonts[0]`): a flat list whose
        // first entry is the primary font and the rest are fallback fonts, tried in
        // order for glyphs the primary lacks (ahead of the fontconfig-sorted system
        // fallbacks; the only fallback tier without the `fontconfig` feature). Each
        // entry is a `--font` spec (family name or path, with an optional `:size`).
        // `None`/unset resolves the system default monospace (no fonts hardcoded).
        pub font: Option<&'static [&'static str]>,
        pub foreground: Option<u32>,
        pub background: Option<u32>,
        pub cursor: Option<u32>,
        pub selection_fg: Option<u32>,
        pub selection_bg: Option<u32>,
        pub ansi_colors: Option<[u32; 16]>,
        // Terminal-local bindings (see `keybind`). Each keyboard action is a list
        // of combos (`Some(&[])` disables it); the mouse modifiers are single
        // `Mods`. `None` keeps the built-in default. The action each performs:
        // Copy the selection to the clipboard.
        pub copy: Option<&'static [Bind]>,
        // Paste from the clipboard.
        pub paste: Option<&'static [Bind]>,
        // Paste from the primary selection.
        pub paste_primary: Option<&'static [Bind]>,
        // Increase the font size by one step.
        pub font_increase: Option<&'static [Bind]>,
        // Decrease the font size by one step.
        pub font_decrease: Option<&'static [Bind]>,
        // Reset the font size to the configured default.
        pub font_reset: Option<&'static [Bind]>,
        // Modifier held to force a block (rectangular) mouse selection.
        pub block_select_mod: Option<Mods>,
        // Modifier held to open the OSC-8 hyperlink under the pointer on click.
        pub open_url_mod: Option<Mods>,
        // Modifier held to override an application's mouse grab (drag selects).
        pub mouse_override_mod: Option<Mods>,
        pub multi_click_ms: Option<u64>,
        // Visual bell: flash the screen for 100 ms on BEL. `None` keeps the
        // built-in default, which (like foot's `bell.flash`) is off.
        pub visual_bell: Option<bool>,
        // Signal urgency to the compositor on BEL while the window does NOT have
        // keyboard focus (foot's `bell.urgent`), asking it to demand attention -
        // typically a taskbar highlight. `None` is foot's default (off).
        //
        // A compositor that does not implement xdg-activation cannot be asked, and
        // the request is dropped: foot instead paints its margins red, which Hypothesis
        // does not do (see `bell-urgent-no-red-margins` in `doc/port.rst`).
        pub bell_urgent: Option<bool>,
        // Raise a desktop notification on BEL (foot's `bell.notify`), reading
        // "Bell" / "Bell in terminal". Suppressed while the window has keyboard
        // focus, as foot's `notify_notify` is by its default
        // `desktop-notifications.inhibit-when-focused`. `None` is foot's default
        // (off).
        pub bell_notify: Option<bool>,
        // Underline OSC-8 hyperlinks. `Some(true)` underlines them always (foot's
        // `url.osc8-underline=always`); `None`/`Some(false)` is foot's default
        // (`url-mode`) - since Hypothesis has no URL mode, links are then not underlined
        // (but stay clickable via the open-url modifier).
        pub osc8_underline: Option<bool>,
        // Cursor shape (foot's `cursor.style`): block, underline, beam, or hollow
        // (an outline, like the unfocused cursor). `None` keeps the built-in
        // default (block). A program can still change it at run-time via DECSCUSR.
        pub cursor_style: Option<CursorStyle>,
        // Start the shell as a login shell (foot's `login-shell`): prepend `-` to
        // its arg0. `None`/`Some(false)` is the default (off); `-L` forces it on.
        pub login_shell: Option<bool>,
        // Double-click word-selection delimiters (foot's `word-delimiters`). A word
        // character is any printable scalar NOT in this set. `None` keeps foot's
        // default set.
        pub word_delimiters: Option<&'static str>,
        // Visual-bell flash colour (0xRRGGBB) and its 16-bit opacity (foot's
        // `colors.flash` / `flash-alpha`), from 0x0000 (transparent) to 0xffff
        // (opaque). `None` keeps foot's `0x7f_7f_00` at `0x7fff` (~50%).
        pub flash_color: Option<u32>,
        pub flash_alpha: Option<u16>,
        // Prevent programs from changing the window title via OSC 0/2 (foot's
        // `locked-title`): once a title has been set, later changes are ignored.
        // `None`/`Some(false)` is the default (off, programs may set the title).
        pub locked_title: Option<bool>,
        // Extra environment variables for the spawned child (foot's `[environment]`
        // section), applied after the built-in setup so they win. `None` adds none.
        pub environment: Option<&'static [(&'static str, &'static str)]>,
        // OSC 52 clipboard-access policy (foot's `security.osc52`). `None` keeps
        // foot's default (`Enabled`).
        pub osc52: Option<Osc52>,
        // Which selection a completed mouse drag is copied to (foot's
        // `selection-target`). `None` keeps foot's default (`Primary`).
        pub selection_target: Option<SelectionTarget>,
        // Colour (0xRRGGBB) of the glyph under a block cursor (foot's
        // `colors.cursor` text value). `None` is foot's default - the glyph takes
        // the cell background (reverse video). The block-fill colour is the
        // separate `cursor` field / OSC 12.
        pub cursor_text: Option<u32>,
        // Brighten a bold cell's foreground (foot's `bold-text-in-bright`). `None`
        // keeps foot's default (`Off` - bold keeps its own colour).
        pub bold_in_bright: Option<BoldInBright>,
        // Blend factor for `BoldInBright::Brighten` (foot's
        // `bold-text-in-bright-amount`). `None` keeps foot's default (1.3).
        pub bold_in_bright_amount: Option<f32>,
        // Underline style drawn under OSC-8 hyperlinks (foot's `url.style`).
        // `UnderlineStyle::None` draws none. `None` keeps foot's default
        // (`Dotted`). Only drawn when a link is underlined (see `osc8_underline`).
        pub url_style: Option<UnderlineStyle>,
        // Colour (0xRRGGBB) of the OSC-8 hyperlink underline (foot's
        // `colors.url`). `None` keeps foot's fallback (palette index 3).
        pub url_color: Option<u32>,
        // Sparse `(index, 0xRRGGBB)` overrides for individual palette entries
        // (foot's per-index `N=colour` in `[colors]`, any index 0-255). Applied
        // after the 256-colour cube/ramp and after `ansi_colors`, so they win and
        // can retheme the extended 16-255 colours `ansi_colors` does not reach.
        pub palette_overrides: Option<&'static [(u8, u32)]>,
        // Whether the cursor blinks by default (foot's `cursor.blink`). `None` is
        // foot's default (off); a program can still toggle blink at runtime via
        // DECSET 12 / DECSCUSR.
        pub cursor_blink: Option<bool>,
        // Cursor blink half-period in milliseconds (foot's `cursor.blink-rate`).
        // `None` keeps foot's default (500). Independent of the text-blink rate.
        pub cursor_blink_rate_ms: Option<u64>,
        // Font lists for the bold / italic / bold-italic cells (foot's `font-bold`
        // / `font-italic` / `font-bold-italic` / `fonts[1..3]`), each a flat list
        // like `font`: the styled primary followed by that style's own fallbacks.
        // `None` falls back to the regular `font` list (foot's `fonts[i] else
        // fonts[0]`), deriving the variant from the primary; a set-but-blank list
        // is a startup error, as foot fails config load. Each entry renders at
        // its own `:size` (default 24px, st's `pixelsize=24`) inside the cell,
        // whose geometry follows the regular primary.
        pub font_bold: Option<&'static [&'static str]>,
        pub font_italic: Option<&'static [&'static str]>,
        pub font_bold_italic: Option<&'static [&'static str]>,
        // Font-metric overrides, all in POINTS (foot's `pt_or_px`, pt path),
        // resolved at the current scale as `round(pt * scale * 96/72)`. `None`
        // keeps foot's font-derived metric (no adjustment for the offsets/spacing).
        // `line_height` overrides the cell height (foot's `line-height`);
        // `letter_spacing` widens the cell (`letter-spacing`); the two
        // letter-offsets shift the glyph within the cell
        // (`horizontal/vertical-letter-offset`); `underline_offset` /
        // `underline_thickness` reposition/resize the SGR underline
        // (`underline-offset` / `underline-thickness`); `strikeout_thickness`
        // resizes the SGR strikeout (`strikeout-thickness`), which stays centred
        // on the font's line as it grows.
        pub line_height: Option<f32>,
        pub letter_spacing: Option<f32>,
        pub horizontal_letter_offset: Option<f32>,
        pub vertical_letter_offset: Option<f32>,
        pub underline_offset: Option<f32>,
        pub underline_thickness: Option<f32>,
        pub strikeout_thickness: Option<f32>,
        // Cursor metrics in points (foot's `cursor.beam-thickness` default 1.5,
        // `cursor.underline-thickness` font-derived). `None` keeps foot's default.
        pub beam_thickness: Option<f32>,
        pub cursor_underline_thickness: Option<f32>,
        // Threads that paint the grid's rows (foot's `[main] workers=`). `None`
        // keeps foot's default, one per online CPU; `Some(0)` paints them on the
        // main thread, as foot's `workers=0` does. Pixels are the same either
        // way. See `render::Workers`.
        pub render_workers: Option<u16>,
        // Thickness of a light box-drawing line, in points, scaled by the cell
        // size (foot's `tweak.box-drawing-base-thickness`). `None` keeps foot's
        // default (0.04). Read only with the `box-drawing` feature, as is the
        // field below; a build without it takes these code points from the
        // font (foot's `box-drawings-uses-font-glyphs`).
        #[cfg_attr(not(feature = "box-drawing"), allow(dead_code))]
        pub box_drawing_base_thickness: Option<f32>,
        // Draw the shades U+2591..U+2593 as solid blocks of a lightened
        // foreground rather than as checker patterns of it (foot's
        // `tweak.box-drawing-solid-shades`). `None` keeps foot's default (on).
        #[cfg_attr(not(feature = "box-drawing"), allow(dead_code))]
        pub box_drawing_solid_shades: Option<bool>,
    }

    impl ConfigDefaults {
        /// All-`None` defaults, as a `const fn` so `config/user.rs`'s `config()`
        /// (a `const fn`) can spread `..ConfigDefaults::none()` and the no-file
        /// glue can build it in a `const` context. (The derived `Default` is the
        /// same value but isn't `const`.) `allow(dead_code)`: a populated
        /// `user.rs` that sets every field never calls it.
        #[allow(dead_code)]
        pub const fn none() -> Self {
            Self {
                title: None,
                geometry: None,
                font: None,
                foreground: None,
                background: None,
                cursor: None,
                selection_fg: None,
                selection_bg: None,
                ansi_colors: None,
                copy: None,
                paste: None,
                paste_primary: None,
                font_increase: None,
                font_decrease: None,
                font_reset: None,
                block_select_mod: None,
                open_url_mod: None,
                mouse_override_mod: None,
                multi_click_ms: None,
                visual_bell: None,
                bell_urgent: None,
                bell_notify: None,
                osc8_underline: None,
                cursor_style: None,
                login_shell: None,
                word_delimiters: None,
                flash_color: None,
                flash_alpha: None,
                locked_title: None,
                environment: None,
                osc52: None,
                selection_target: None,
                cursor_text: None,
                bold_in_bright: None,
                bold_in_bright_amount: None,
                url_style: None,
                url_color: None,
                palette_overrides: None,
                cursor_blink: None,
                cursor_blink_rate_ms: None,
                font_bold: None,
                font_italic: None,
                font_bold_italic: None,
                line_height: None,
                letter_spacing: None,
                horizontal_letter_offset: None,
                vertical_letter_offset: None,
                underline_offset: None,
                underline_thickness: None,
                strikeout_thickness: None,
                beam_thickness: None,
                cursor_underline_thickness: None,
                render_workers: None,
                box_drawing_base_thickness: None,
                box_drawing_solid_shades: None,
            }
        }
    }

    // Defines `resolve() -> ConfigDefaults`: `config/user.rs`'s `config()` if that
    // file exists, else an empty `ConfigDefaults` (so the source built-ins apply).
    include!(concat!(env!("OUT_DIR"), "/defaults_glue.rs"));
}
mod font;
mod input;
mod keybind;
mod notify;
mod pty;
mod region;
mod render;
mod runtime_config;
// Terminal-emulation core, lifted from foot.
mod terminal;
mod uri;
mod utf8proc;
mod window;
mod x11;

use std::ffi::OsString;
use std::process::ExitCode;

use argparse::Parsed;

fn main() -> ExitCode {
    // Read as `OsString`, `std::env::args` would panic on an argument that
    // isn't valid UTF-8.
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut parser = args::parser_new();
    // Runtime config file first (it only fills unset fields), then the command
    // line (which overrides it), then the file's default font size for any list
    // entry still lacking a size - including one from `--font`.
    let runtime = runtime_config::RuntimeConfig::load();
    let mut args = args::Args::default();
    runtime.apply(&mut args);
    match parser.parse(&mut args, &words) {
        Ok(Parsed::Done) => {}
        Ok(Parsed::Help(parser)) => {
            println!("{}", parser.help_format());
            return ExitCode::SUCCESS;
        }
        // The version was printed.
        Ok(Parsed::Exit) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", err.error_format());
            return ExitCode::FAILURE;
        }
    }

    runtime.apply_font_size(&mut args);

    // Exit with the child's status (foot propagates the slave's exit code).
    match run_backend(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("hypothesis: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Pick the windowing backend.
///
/// Both are compiled in; the environment decides at runtime. An explicit
/// `HYPOTHESIS_BACKEND=wayland|x11` wins, otherwise a session with `WAYLAND_DISPLAY`
/// gets the Wayland backend and one with only `DISPLAY` (an X11 session, or an
/// XWayland-only launch) gets X11. With neither variable set, Wayland is tried
/// so its error names the missing compositor.
fn run_backend(args: &args::Args) -> Result<u8, Box<dyn std::error::Error>> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    match std::env::var("HYPOTHESIS_BACKEND").as_deref() {
        Ok("wayland") => window::run(args),
        Ok("x11") => x11::run(args),
        Ok(other) => {
            Err(format!("unknown HYPOTHESIS_BACKEND '{other}' (use wayland or x11)").into())
        }
        Err(_) if set("WAYLAND_DISPLAY") => window::run(args),
        Err(_) if set("DISPLAY") => x11::run(args),
        Err(_) => window::run(args),
    }
}
