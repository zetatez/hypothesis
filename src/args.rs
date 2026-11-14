//! Command line argument parsing.
//!
//! Every option is passed as an argument; the optional runtime config file
//! (`runtime_config`) only supplies default font settings before the command
//! line is parsed.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use argparse::{ArgGroup, Argument, ArgumentParser, Params, Step, value_to_str};

use crate::uri::{host_is_localhost, uri_parse};

/// The `TERM` value handed to the child when `-t`/`--term` is not given (foot's
/// `FOOT_DEFAULT_TERM`). Its terminfo entry must be installed for full-feature
/// operation - see [`crate::pty`].
pub const DEFAULT_TERM: &str = "hypothesis";

/// How the window is mapped initially. `Normal` lets the compositor place a
/// plain toplevel; `Maximized`/`Fullscreen` request the corresponding xdg-shell
/// state at startup (`xdg_toplevel.set_maximized`/`set_fullscreen`). The window
/// still resizes to follow whatever size the compositor configures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowMode {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
}

/// One entry of a font list (foot's `struct config_font`). `family` is a family
/// *name* to resolve, or a path to a font file; `None` keeps the built-in probe
/// order. `size_px` is an explicit `:pixelsize=` in device pixels; `size_pt` is
/// a `-size`/`:size=` in points, resolved against the display DPI by
/// [`FontSpec::at_dpi`] (`None` for the default, 24 device pixels - st's
/// `pixelsize=24`). An explicit pixel
/// size always wins over a point size. The primary entry's size sets the cell
/// geometry and every entry renders at its own (see [`FontSpec`]). `bold` /
/// `italic` carry an explicit `:weight=` / `:slant=` / `:style=` request (foot's
/// `FcNameParse` keeps these in the pattern); `None` leaves the weight/slant to
/// the style slot, `Some` forces it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FontEntry {
    pub family: Option<String>,
    pub size_px: Option<f32>,
    pub size_pt: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
}

impl FontEntry {
    /// The entry's pixel size at the 96 dpi base resolution, which is what a
    /// spec carries after parsing and what the Wayland backend uses (logical
    /// pixels). An explicit `:pixelsize=` is returned unchanged; a point size
    /// converts at 96 dpi. `None` leaves the caller's default to apply.
    pub fn size_px_96(&self) -> Option<f32> {
        self.size_px
            .or_else(|| self.size_pt.map(|pt| pt * (96.0 / 72.0)))
    }

    /// The entry's pixel size at `dpi`, with a point size converted there and
    /// an explicit pixel size passed through. This is how the X11 backend
    /// matches Xft, which resolves `:size=` at `Xft.dpi`.
    pub fn size_px_at(&self, dpi: f32) -> Option<f32> {
        self.size_px
            .or_else(|| self.size_pt.map(|pt| pt * dpi / 72.0))
    }

    /// The same entry with its sizes resolved at `dpi`: `size_px` carries the
    /// effective pixel size and `size_pt` is cleared, so the font loader - which
    /// only ever needs pixels - sees one consistent size per entry. An entry
    /// with neither size gets the default 24 device pixels ([`DEFAULT_ENTRY_PX`]).
    /// That default is in *pixels*, so unlike a point size it does not change
    /// with `dpi`.
    fn at_dpi(&self, dpi: f32) -> Self {
        Self {
            size_px: self.size_px_at(dpi).or(Some(crate::font::DEFAULT_ENTRY_PX)),
            size_pt: None,
            ..self.clone()
        }
    }
}

/// A parsed font list (`--font`, or a configured `font`/`font-*`). Mirrors foot's
/// `struct config_font_list`: a flat list whose first entry is the primary font
/// and the rest are fallback fonts, tried in order for glyphs the primary lacks.
/// Primary and fallbacks share one list, distinguished only by position (element
/// 0 is the primary) - foot's own representation, at both its config and fcft
/// layers. Empty means unset (the built-in probe order applies).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FontSpec {
    pub fonts: Vec<FontEntry>,
}

impl FontSpec {
    /// The primary entry (element 0), or `None` when the list is empty.
    pub fn primary(&self) -> Option<&FontEntry> {
        self.fonts.first()
    }

    /// The primary family *name* or path, or `None`. (A test convenience;
    /// resolution reads the primary [`FontEntry`] directly.)
    #[cfg(test)]
    pub fn family(&self) -> Option<&str> {
        self.primary().and_then(|e| e.family.as_deref())
    }

    /// The primary entry's pixel size at the 96 dpi base resolution, or `None`.
    /// This fixes the cell geometry; every other entry renders at its own size
    /// inside that cell (foot instantiates each list entry at its own size).
    pub fn size_px(&self) -> Option<f32> {
        self.primary().and_then(FontEntry::size_px_96)
    }

    /// This list re-resolved at `dpi`: every point size becomes the matching
    /// pixel size, explicit pixel sizes stay put. Backends that know their
    /// display DPI call this before loading, so a `:size=` entry renders at the
    /// same physical size as an Xft client would.
    pub fn at_dpi(&self, dpi: f32) -> Self {
        Self {
            fonts: self.fonts.iter().map(|e| e.at_dpi(dpi)).collect(),
        }
    }

    /// The fallback entries: everything after the primary.
    pub fn fallbacks(&self) -> &[FontEntry] {
        self.fonts.get(1..).unwrap_or(&[])
    }
}

/// The requested initial window size (foot's tagged `conf->size`): either device
/// pixels (`-g`/`--geometry`) or a character-cell grid (`-W`/`--window-size-chars`).
/// The two flags set the same field, so the last one on the command line wins.
/// Cells are resolved to pixels once the cell size is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialSize {
    /// `(width, height)` in device pixels; snapped down to a whole cell count.
    Pixels(u32, u32),
    /// `(cols, rows)` in character cells.
    Cells(u16, u16),
}

/// Parsed command line arguments.
#[derive(Debug, Clone)]
pub struct Args {
    /// Window title.
    pub title: String,
    /// Wayland app-id / window class (`-a`/`--app-id`), or `None` for the
    /// built-in default. foot's `conf->app_id`; also the app-name for
    /// notifications and the revert target for an empty OSC 176.
    ///
    /// NOTE: sent to `set_app_id` unchecked, unlike a runtime OSC 176 - foot too
    /// validates only the untrusted OSC path (`term_set_app_id`), not the trusted
    /// `conf->app_id`.
    pub app_id: Option<String>,
    /// Initial window size, in pixels (`-g`) or cells (`-W`).
    pub size: InitialSize,
    /// Regular-style font list (foot's `fonts[0]`): the primary font followed by
    /// its fallbacks, from `--font` (or the configured `font`). The bold / italic
    /// / bold-italic lists live in the config (foot's `fonts[1..3]`); the CLI, like
    /// foot's, sets only the regular list.
    pub font: FontSpec,
    /// Bold-cell font list (foot's `font-bold`), or `None` to derive the style
    /// from `font`. Set by `config/user.rs` or the runtime config file, never by
    /// the CLI.
    pub font_bold: Option<FontSpec>,
    /// Italic-cell font list (foot's `font-italic`), or `None` to derive.
    pub font_italic: Option<FontSpec>,
    /// Bold-italic-cell font list (foot's `font-bold-italic`), or `None`.
    pub font_bold_italic: Option<FontSpec>,
    /// Default text colour override (`--foreground`, 0xRRGGBB), or `None` to keep
    /// the configured/built-in default. Layered over the palette at startup.
    pub foreground: Option<u32>,
    /// Default background colour override (`--background`, 0xRRGGBB), or `None`.
    pub background: Option<u32>,
    /// Initial window state (`--window-state`), default normal.
    pub window_mode: WindowMode,
    /// Directory to start the child in (`-D`/`--working-directory`), or `None` to
    /// use the current directory. foot's `-D` / `custom_cwd`.
    pub working_directory: Option<PathBuf>,
    /// `TERM` value for the child (`-t`/`--term`); [`DEFAULT_TERM`] by default.
    /// Kept as `OsString`, it's only set in the environment, so it needn't be
    /// UTF-8.
    /// foot's `conf->term`.
    pub term: OsString,
    /// Start the shell as a login shell (`-L`/`--login-shell`, or the
    /// `login_shell` config default): foot's `login_shell`, which prepends `-` to
    /// the spawned program's `argv[0]`.
    pub login_shell: bool,
    /// Keep the window open after the child exits (`-H`/`--hold`): foot's
    /// `hold-at-exit`. Off by default, so the window closes with the child.
    pub hold: bool,
    /// Command (with arguments) to execute, or `None` for the default shell.
    /// Kept as `OsString`, it's passed to `exec` as is, so it needn't be UTF-8.
    pub command: Option<Vec<OsString>>,
}

impl Default for Args {
    fn default() -> Self {
        // Fall back to any compile-time defaults from `config/*.rs` (see
        // `build.rs`); the literals here are the built-in defaults.
        let cfg = crate::defaults::resolve();
        // foot's default (`config.c` `config_load`: `.size = { CONF_SIZE_PX, 700, 500 }`).
        let (w, h) = cfg.geometry.unwrap_or((700, 500));
        Self {
            title: cfg
                .title
                .unwrap_or(crate::terminal::DEFAULT_TITLE)
                .to_string(),
            app_id: None,
            size: InitialSize::Pixels(w, h),
            font: cfg.font.map(config_font_list).unwrap_or_default(),
            font_bold: cfg.font_bold.map(config_font_list),
            font_italic: cfg.font_italic.map(config_font_list),
            font_bold_italic: cfg.font_bold_italic.map(config_font_list),
            // `None`: keep the palette's configured/built-in default; `--foreground`
            // / `--background` layer a per-invocation override on top.
            foreground: None,
            background: None,
            window_mode: WindowMode::default(),
            working_directory: None,
            term: OsString::from(DEFAULT_TERM),
            login_shell: cfg.login_shell.unwrap_or(false),
            hold: false,
            command: None,
        }
    }
}

/// Help text of `-f`/`--font`, broken by hand to fit the description column.
const FONT_DESCR: &str = "\
Set the font: a comma-separated list whose
first entry is the primary font and the rest
are fallback fonts, tried in order for glyphs
the primary lacks. Each entry is a family name
and/or size, e.g. 'DejaVu Sans Mono:size=14',
'DejaVu Sans Mono-14', ':pixelsize=20', or a
path to a .ttf/.otf/.ttc file. 'size' is points
(resolved at the X11 display DPI, 96dpi on
Wayland); 'pixelsize' is px; the cell follows
the primary entry's size and every other entry
renders at its own (default 24px). A comma
always separates entries (a bare number is a
family name), and an unescaped '-' starts the
size ('\\-' keeps a literal dash in a family
name)";

/// The directory `-D` names: a plain path, or a `file://` URI of this host
/// (foot's `-D` in `main.c`), so a file manager can hand a directory over the
/// way `xdg-open` does - some pass a path, others a `file://` URI, percent-encoded
/// or not. A URI of any other scheme or host is refused, as is anything that
/// is not a directory at parse time (foot's `stat` of it), so a typo is reported
/// before a window opens rather than as a spawn failure.
fn parse_working_directory(val: &OsStr) -> Result<PathBuf, String> {
    let path = match uri_parse(val.as_bytes()) {
        None => PathBuf::from(val),
        Some(uri) if uri.scheme == b"file" && host_is_localhost(uri.host) => {
            PathBuf::from(OsString::from_vec(uri.path))
        }
        Some(_) => return Err(format!("'{}' is not a local path", val.display())),
    };
    // foot's test is a bit test, `st_mode & S_IFDIR`, not a type test: kept
    // as is, so the two accept the same paths.
    if !std::fs::metadata(&path).is_ok_and(|m| m.mode() & libc::S_IFDIR != 0) {
        return Err(format!("'{}' is not a directory", val.display()));
    }
    Ok(path)
}

/// Create a flag taking one value, which `store` sets in the [`Args`].
fn flag_value(
    group: ArgGroup,
    id_short: &'static str,
    id_long: &'static str,
    metavar: &'static str,
    descr: impl Into<Cow<'static, str>>,
    store: impl Fn(&mut Args, &OsStr) -> Result<(), String> + 'static,
) -> Argument<Args> {
    Argument {
        metavar,
        group: Some(group),
        ..Argument::flag(
            id_short,
            id_long,
            descr,
            Params::Count(1),
            move |args, values| {
                store(args, &values[0])?;
                Ok(Step::Continue(1))
            },
        )
    }
}

/// Create a flag taking no value, which `store` applies to the [`Args`].
fn flag_switch(
    group: ArgGroup,
    id_short: &'static str,
    id_long: &'static str,
    descr: impl Into<Cow<'static, str>>,
    store: impl Fn(&mut Args) + 'static,
) -> Argument<Args> {
    Argument {
        group: Some(group),
        ..Argument::flag(
            id_short,
            id_long,
            descr,
            Params::Count(0),
            move |args, _| {
                store(args);
                Ok(Step::Continue(0))
            },
        )
    }
}

/// Create the parser of the command line, which parses into an [`Args`]
/// (starting from [`Args::default`]).
///
/// A flag given more than once takes its last value.
#[must_use]
pub fn parser_new() -> ArgumentParser<Args> {
    let mut parser = ArgumentParser::new("hypothesis");
    parser.descr_set(env!("CARGO_PKG_DESCRIPTION"));
    let window = parser.group_add("Window", "");
    let appearance = parser.group_add("Appearance", "");
    let command = parser.group_add("Command", "");

    // Name the defaults in the help text, a `config/user.rs` may have changed
    // them from the built-in ones.
    let defaults = Args::default();
    // The colours `--foreground` / `--background` override.
    let palette = crate::render::Palette::default();
    let (geometry_default, size_chars_default) = match defaults.size {
        InitialSize::Pixels(w, h) => (format!("\n(default {w}x{h})"), String::new()),
        InitialSize::Cells(cols, rows) => (String::new(), format!("\n(default {cols}x{rows})")),
    };
    // Without a configured font, the built-in probe order applies, which has
    // no spec to name.
    let font_descr = crate::defaults::resolve()
        .font
        .map_or(Cow::Borrowed(FONT_DESCR), |list| {
            Cow::Owned(format!("{FONT_DESCR}\n(default '{}')", list.join(", ")))
        });

    parser.argument_add(flag_value(
        window,
        "-T",
        "--title",
        "<TITLE>",
        format!("Set the window title (default '{}')", defaults.title),
        |args, value| {
            args.title = value_to_str(value)?.to_string();
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        window,
        "-a",
        "--app-id",
        "<ID>",
        "Set the Wayland app-id (window class)",
        |args, value| {
            args.app_id = Some(value_to_str(value)?.to_string());
            Ok(())
        },
    ));
    // `-g` and `-W` set the same field, so the last one on the line wins.
    parser.argument_add(flag_value(
        window,
        "-g",
        "--geometry",
        "<WxH>",
        format!("Set the initial window size in pixels{geometry_default}"),
        |args, value| {
            let (w, h) = parse_geometry(value_to_str(value)?)?;
            args.size = InitialSize::Pixels(w, h);
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        window,
        "-W",
        "--window-size-chars",
        "<CxR>",
        format!(
            "Set the initial window size in character\n\
             cells (columns x rows, e.g. 80x24){size_chars_default}"
        ),
        |args, value| {
            let (cols, rows) = parse_size_chars(value_to_str(value)?)?;
            args.size = InitialSize::Cells(cols, rows);
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        appearance,
        "-f",
        "--font",
        "<LIST>",
        font_descr,
        |args, value| {
            let value = value_to_str(value)?;
            let font = parse_font(value)
                .map_err(|token| format!("invalid font specification '{token}'"))?;
            // foot's `value_to_fonts` returns NULL for a value with no usable
            // entry (empty, or only blank/comma tokens), which aborts config
            // load; reject it here too rather than silently falling back to
            // the default font.
            if font.fonts.is_empty() {
                return Err(format!("invalid font specification '{value}'"));
            }
            args.font = font;
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        appearance,
        "",
        "--foreground",
        "<RGB>",
        format!(
            "Default text colour, as RRGGBB hex\n(default {:06x})",
            palette.fg
        ),
        |args, value| {
            args.foreground = Some(parse_color(value_to_str(value)?)?);
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        appearance,
        "",
        "--background",
        "<RGB>",
        format!(
            "Default background colour, as RRGGBB hex\n(default {:06x})",
            palette.bg
        ),
        |args, value| {
            args.background = Some(parse_color(value_to_str(value)?)?);
            Ok(())
        },
    ));
    parser.argument_add(Argument {
        choices: &["normal", "maximize", "fullscreen"],
        ..flag_value(
            window,
            "",
            "--window-state",
            "<STATE>",
            "Initial window state: 'normal' (default),\n'maximize', or 'fullscreen'",
            |args, value| {
                args.window_mode = match value_to_str(value)? {
                    "normal" => WindowMode::Normal,
                    "maximize" => WindowMode::Maximized,
                    "fullscreen" => WindowMode::Fullscreen,
                    _ => unreachable!("Checked by the choices"),
                };
                Ok(())
            },
        )
    });
    parser.argument_add(flag_value(
        command,
        "-D",
        "--working-directory",
        "<DIR>",
        "Directory to start the command in, as a\npath or a file:// URI of this host",
        |args, value| {
            args.working_directory = Some(parse_working_directory(value)?);
            Ok(())
        },
    ));
    parser.argument_add(flag_value(
        command,
        "-t",
        "--term",
        "<NAME>",
        format!("Value for the child's TERM\n(default '{DEFAULT_TERM}')"),
        |args, value| {
            value.clone_into(&mut args.term);
            Ok(())
        },
    ));
    // Like foot's `-L`/`--login-shell`: an on-only flag (no value). It can
    // only turn the mode on; a `login_shell` config default of `true` is
    // otherwise the base, matching foot.
    parser.argument_add(flag_switch(
        command,
        "-L",
        "--login-shell",
        if defaults.login_shell {
            "Start the shell as a login shell\n(a '-' arg0 prefix, on by default)"
        } else {
            "Start the shell as a login shell\n(a '-' arg0 prefix)"
        },
        |args| args.login_shell = true,
    ));
    // Like foot's `-H`/`--hold`: keep the window open after the child exits,
    // so its final output stays visible.
    parser.argument_add(flag_switch(
        command,
        "-H",
        "--hold",
        "Keep the window open after the command exits",
        |args| args.hold = true,
    ));
    parser.argument_add(Argument::flag(
        "-v",
        "--version",
        "Print version information and exit",
        Params::Count(0),
        |_, _| {
            println!("hypothesis {}", env!("CARGO_PKG_VERSION"));
            Ok(Step::Exit)
        },
    ));
    // `--` is the *only* way to introduce a command: it ends option parsing
    // and takes the rest of the line as the command (or the default shell if
    // nothing follows). A trailing positional without `--` is rejected, so a
    // typo'd option is never silently run as a program. foot instead accepts
    // a bare command and an xterm-style `-e`
    // (port.rst: cli-command-requires-dashdash).
    parser.argument_add(Argument {
        metavar: "<COMMAND> [<ARG> ...]",
        group: Some(command),
        ..Argument::flag(
            "",
            "--",
            "Run COMMAND (with its args) instead of the\ndefault shell",
            Params::Rest,
            |args: &mut Args, values| {
                if !values.is_empty() {
                    args.command = Some(values.to_vec());
                }
                Ok(Step::Continue(values.len()))
            },
        )
    });
    parser
}

/// Parse a `--font` value into a [`FontSpec`] (foot's `value_to_fonts`). The
/// value is a comma-separated list: the first entry is the primary font, each
/// following entry a fallback font tried, in order, for glyphs the primary lacks.
/// foot splits with `strtok(value, ",")`, which breaks at *every* comma with no
/// escape awareness (a `\,` never survives - the comma is consumed before the
/// family reaches `FcNameParse`), so split the same way. Empty entries are
/// dropped (foot skips blank tokens), so leading/trailing/duplicate commas are
/// harmless. Each entry keeps its own `:size` (foot's per-`config_font` size);
/// the primary's fixes the cell geometry, every other entry renders at its own.
/// An entry `FcNameParse` would reject is an error carrying the failing token
/// (foot's "invalid font specification"), and a value with no usable entry
/// yields an empty list, which the CLI rejects too (foot's `value_to_fonts`
/// returns `NULL`); see [`parser_new`]. See [`parse_font_segment`] for one
/// entry's syntax.
pub fn parse_font(s: &str) -> Result<FontSpec, String> {
    let mut fonts = Vec::new();
    for seg in s.split(',') {
        // foot's `value_to_fonts` skips a token only when it is empty after
        // trimming leading whitespace (`font[0] == '\0'`) - so `` / ` ` /
        // `,,` are dropped, but a non-blank token like `:` or `:pixelsize=20`
        // is kept as a family-less font (resolving to fontconfig's default
        // family). Filter on the raw token, not the parsed entry.
        let token = seg.trim_start();
        if token.is_empty() {
            continue;
        }
        match parse_font_segment(seg) {
            Ok(entry) => fonts.push(entry),
            Err(()) => return Err(token.to_string()),
        }
    }
    Ok(FontSpec { fonts })
}

/// Build a [`FontSpec`] from a configured font list (foot's `fonts[style]`): each
/// element is a `--font` entry, and commas *inside* an element are honoured too,
/// so both `&["A", "B"]` and `&["A, B"]` yield the same primary + fallback list.
/// `Err` carries the first token `FcNameParse` would reject.
pub fn parse_font_list(specs: &[&str]) -> Result<FontSpec, String> {
    let mut fonts = Vec::new();
    for s in specs {
        fonts.extend(parse_font(s)?.fonts);
    }
    Ok(FontSpec { fonts })
}

/// Parse a compile-time config font list (`font` / `font-*`), exiting on an
/// invalid or all-blank value: foot aborts config load the same way (an invalid
/// entry, or `value_to_fonts` returning NULL for a blank value, fails the key).
pub fn config_font_list(specs: &[&str]) -> FontSpec {
    let die = |what: String| -> ! {
        eprintln!("hypothesis: invalid font specification '{what}' in config");
        std::process::exit(1);
    };
    match parse_font_list(specs) {
        Ok(spec) if !spec.fonts.is_empty() => spec,
        Ok(_) => die(specs.join(", ")),
        Err(token) => die(token),
    }
}

/// Parse one font-list entry into a [`FontEntry`], following fontconfig's
/// `FcNameParse` (which foot's `config_font_parse` calls):
/// `family[-size][:attr[=value]...]`. The leading segment up to the first
/// unescaped `-`/`:` is always the family (even one containing `=`) - or a path
/// to a font file, an Hypothesis extension - and a `-` always starts the point-size
/// list (see [`split_family_size`]). `size` is points (resolved at the display
/// DPI by [`FontSpec::at_dpi`]), `pixelsize`
/// device pixels; `weight`/`slant`/`style` set the entry's explicit emphasis,
/// as does a valueless constant segment (`:bold`, `:italic`). Other fontconfig
/// attributes parse but are unused (port.rst: font-attrs-unused). An unknown
/// `key=value`, or a malformed `size`/`weight` value, is an error - exactly the
/// values `FcNameParse` fails on, making foot reject the font.
///
/// A backslash escapes the next character (fontconfig name syntax, which foot
/// gets from `FcNameParse`), so `\:`, `\-`, `\\` and `\,` stay literal in the
/// family rather than acting as separators - a family name containing one of
/// those then resolves to the right font.
fn parse_font_segment(s: &str) -> Result<FontEntry, ()> {
    let mut spec = FontEntry::default();
    // Track point and pixel sizes separately: foot resolves `use_px_size =
    // px_size > 0`, so a pixelsize always wins over a size regardless of order,
    // and `.or` keeps the first value per key (fontconfig's `FcPatternGet*` index
    // 0). Non-positive values are ignored at the end, once first-wins has played
    // out.
    let mut pt: Option<f32> = None;
    let mut px: Option<f32> = None;
    for (i, part) in split_unescaped(s, b':').into_iter().enumerate() {
        // Only LEADING whitespace is insignificant (fontconfig skips it around
        // names and values); a value's trailing whitespace is garbage to the
        // range-typed keys, exactly as `FcNameParse` treats it.
        let part = part.trim_start();
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            // The leading segment is ALWAYS the family (with an optional
            // `-size`): FcNameParse consumes the family before any attribute
            // parsing, so even a `=` stays in the name - `size=14` is a family
            // called "size=14", not a size.
            let (family, size) = split_family_size(part);
            if !family.is_empty() {
                spec.family = Some(unescape_name(family));
            }
            pt = pt.or(size);
        } else if let Some((key, val)) = part.split_once('=') {
            let val = val.trim_start();
            match key.trim() {
                // The attribute form of the family (`:family=Name`); the leading
                // segment's family wins, being the pattern's first value.
                "family" => {
                    if spec.family.is_none() {
                        spec.family = Some(unescape_name(val));
                    }
                }
                // `size` is range-typed in fontconfig: FcNameParse rejects a
                // value that is not fully numeric ("14abc", "14 ").
                "size" => pt = pt.or(Some(parse_number_strict(val)?)),
                // `pixelsize` is double-typed: strtod semantics, garbage
                // converts to 0 (dropped below as non-positive), never an error.
                "pixelsize" => px = px.or_else(|| Some(parse_number_prefix(val))),
                "weight" => spec.bold = spec.bold.or(Some(weight_value_is_bold(val)?)),
                "slant" => spec.italic = spec.italic.or_else(|| Some(slant_value_is_italic(val))),
                // `style` is a free-form face-style string ("Bold Italic",
                // "Retina"); it can only ADD emphasis here. fontconfig keeps it
                // a separate pattern element, so a style naming neither axis
                // must not override a derived slot's weight/slant or a later
                // explicit `:slant=` - foot still emboldens the bold cells of
                // "Fira Code:style=Retina". The style string itself is not
                // matched (port.rst: font-attrs-unused).
                "style" => {
                    if style_names_bold(val) {
                        spec.bold = spec.bold.or(Some(true));
                    }
                    if style_names_italic(val) {
                        spec.italic = spec.italic.or(Some(true));
                    }
                }
                key => {
                    if !is_known_attr_key(key) {
                        return Err(());
                    }
                }
            }
        } else {
            // A valueless segment names a fontconfig constant (`Mono:bold`,
            // `:italic` - FcNameParse sets the constant's own object); apply the
            // weight/slant ones. Anything else - width constants, unknown words -
            // is silently dropped, exactly as FcNameParse does.
            if let Some(bold) = weight_constant(part) {
                spec.bold = spec.bold.or(Some(bold));
            } else if let Some(italic) = slant_constant(part) {
                spec.italic = spec.italic.or(Some(italic));
            }
        }
    }
    // Sizes must also be finite: `:size=inf` passes `> 0.0` (NaN already fails it)
    // and overflows the cell-box arithmetic. The pt->px multiply can itself reach
    // `+inf`, so filter after it. The two units are kept apart so the X11 backend
    // can resolve the point size at `Xft.dpi`; `FontSpec::size_px` applies the
    // 96 dpi base for callers that do not know a DPI.
    let positive = |v: Option<f32>| v.filter(|v| v.is_finite() && *v > 0.0);
    spec.size_px = positive(px);
    spec.size_pt = positive(pt);
    Ok(spec)
}

/// The bold half of fontconfig's symbolic weight constants (`FcNameParse`,
/// fcname.c), reduced to a boolean: demibold (180 on fontconfig's scale) and up
/// is bold. `None` for a name that is no weight constant at all.
fn weight_constant(name: &str) -> Option<bool> {
    const BOLD: &[&str] = &[
        "demibold",
        "semibold",
        "bold",
        "extrabold",
        "ultrabold",
        "black",
        "heavy",
        "extrablack",
        "ultrablack",
    ];
    const NOT_BOLD: &[&str] = &[
        "thin",
        "extralight",
        "ultralight",
        "demilight",
        "semilight",
        "light",
        "book",
        "regular",
        "normal",
        "medium",
    ];
    let named = |names: &[&str]| names.iter().any(|n| name.eq_ignore_ascii_case(n));
    if named(BOLD) {
        Some(true)
    } else if named(NOT_BOLD) {
        Some(false)
    } else {
        None
    }
}

/// A `:weight=` value: a symbolic constant, or a number on FONTCONFIG's weight
/// scale (regular 80, medium 100, demibold 180, bold 200 - not OS/2's 400/700),
/// bold from demibold up - the same cut as the symbolic names. Anything else is
/// an error: weight is range-typed, and `FcNameParse` fails on a value that is
/// neither a constant nor fully numeric (foot then rejects the whole font).
fn weight_value_is_bold(val: &str) -> Result<bool, ()> {
    if let Some(bold) = weight_constant(val) {
        return Ok(bold);
    }
    Ok(parse_number_strict(val)? >= 180.0)
}

/// The italic half of fontconfig's slant constants; `None` for a non-constant.
fn slant_constant(name: &str) -> Option<bool> {
    if name.eq_ignore_ascii_case("roman") {
        Some(false)
    } else if name.eq_ignore_ascii_case("italic") || name.eq_ignore_ascii_case("oblique") {
        Some(true)
    } else {
        None
    }
}

/// A `:slant=` value: a constant, else `atoi` semantics (slant is integer-typed
/// in fontconfig: an INTEGER prefix converts - `0.5` truncates to 0 - and
/// garbage is 0 = roman; unlike `weight`, never an error). Positive is
/// italic/oblique (fontconfig roman=0, italic=100, oblique=110).
fn slant_value_is_italic(val: &str) -> bool {
    slant_constant(val).unwrap_or_else(|| parse_number_prefix(val).trunc() > 0.0)
}

/// Whether a free-form `:style=` string names a bold face. fontconfig matches
/// the string against face style names; reduce it to the bold axis by the words
/// that imply it (`semibold`/`extrabold` contain "bold" and count).
fn style_names_bold(val: &str) -> bool {
    let v = val.to_ascii_lowercase();
    v.contains("bold") || v.contains("black") || v.contains("heavy")
}

/// Whether a free-form `:style=` string names an italic/oblique face.
fn style_names_italic(val: &str) -> bool {
    let v = val.to_ascii_lowercase();
    v.contains("italic") || v.contains("oblique")
}

/// fontconfig's pattern-object names (fcobjs.h): `FcNameParse` accepts these as
/// `key=value` keys, so an entry carrying one still parses. Only the keys
/// handled in [`parse_font_segment`] are used; foot honours several of the rest
/// (`dpi`, `hinting`, ...) via fontconfig/fcft (port.rst: font-attrs-unused).
/// An unknown key makes `FcNameParse` fail, so it is an error here too.
fn is_known_attr_key(key: &str) -> bool {
    const KEYS: &[&str] = &[
        "family",
        "familylang",
        "style",
        "stylelang",
        "fullname",
        "fullnamelang",
        "slant",
        "weight",
        "width",
        "size",
        "aspect",
        "pixelsize",
        "spacing",
        "foundry",
        "antialias",
        "hintstyle",
        "hinting",
        "verticallayout",
        "autohint",
        "globaladvance",
        "file",
        "index",
        "rasterizer",
        "outline",
        "scalable",
        "dpi",
        "rgba",
        "scale",
        "minspace",
        "charwidth",
        "charheight",
        "matrix",
        "charset",
        "lang",
        "fontversion",
        "capability",
        "fontformat",
        "embolden",
        "embeddedbitmap",
        "decorative",
        "lcdfilter",
        "namelang",
        "fontfeatures",
        "fontvariations",
        "prgname",
        "postscriptname",
        "color",
        "symbol",
        "variable",
        "fonthashint",
        "order",
        "desktop",
        "namedinstance",
    ];
    KEYS.contains(&key)
}

/// Whether a `--font` segment names a font file by its extension. This is what
/// lets the font-file extension accept a slash-less relative path like
/// `my-font.ttf` without it being split at the dash as a family + size.
fn is_font_file_name(s: &str) -> bool {
    let ext = s.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("ttf" | "otf" | "ttc" | "otc"))
}

/// Number parse with C `strtod` prefix semantics: the longest leading numeric
/// prefix converts, trailing garbage is ignored, and no digits at all yield 0.
/// (Exponent and hex forms are not recognized - unheard-of in a font size.)
fn parse_number_prefix(s: &str) -> f32 {
    let bytes = s.as_bytes();
    let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let mut seen_dot = false;
    while end < bytes.len() {
        match bytes[end] {
            b'0'..=b'9' => end += 1,
            b'.' if !seen_dot => {
                seen_dot = true;
                end += 1;
            }
            _ => break,
        }
    }
    s[..end].parse().unwrap_or(0.0)
}

/// Full-string number parse: fontconfig's range-typed values (`size`, `weight`)
/// reject trailing garbage, unlike its strtod/atoi-based double/integer types.
fn parse_number_strict(s: &str) -> Result<f32, ()> {
    s.parse().map_err(|_| ())
}

/// Split the leading `family[-sizes]` segment at its FIRST unescaped `-` -
/// fontconfig's family/size-list separator - into the (possibly empty, still-
/// escaped) family and the point size. The size is `strtod`-parsed and silently
/// dropped when non-positive or not numeric: `Fira-Code` is family "Fira" with
/// no size, exactly as `FcNameParse` (write `Fira\-Code` for a literal dash).
/// A bare number has no dash and so is a family *name*, not a size. Segments
/// that are font-file paths (an Hypothesis extension; foot has none) never split:
/// one containing `/`, or a slash-less relative path named by its font
/// extension (`my-font.ttf`).
fn split_family_size(part: &str) -> (&str, Option<f32>) {
    if part.contains('/') || is_font_file_name(part) {
        return (part, None);
    }
    let dash = escape_scan(part).find_map(|(i, b, escaped)| (b == b'-' && !escaped).then_some(i));
    let Some(dash) = dash else {
        return (part, None);
    };
    let size = parse_number_prefix(part[dash + 1..].trim_start());
    (&part[..dash], (size > 0.0).then_some(size))
}

/// Walk `s`'s bytes for fontconfig name escaping, tagging each byte with whether
/// a preceding unescaped backslash made it a literal: the escaping `\` is yielded
/// as `(i, b'\\', false)`, the byte it escapes as `(i, b, true)`. The single home
/// of the `\`-escape rule - the splitters skip escaped delimiters,
/// [`unescape_name`] drops the escaping backslashes. Byte-level is safe because
/// `\`, `:` and `-` are ASCII and never collide with a UTF-8 continuation byte.
fn escape_scan(s: &str) -> impl Iterator<Item = (usize, u8, bool)> + '_ {
    let mut escaped = false;
    s.bytes().enumerate().map(move |(i, b)| {
        let was_escaped = escaped;
        escaped = !was_escaped && b == b'\\';
        (i, b, was_escaped)
    })
}

/// Split `s` on unescaped `delim` bytes, honouring fontconfig name escaping: an
/// escaped `\<delim>` is part of the family, not a separator. The backslashes are
/// left in place for [`unescape_name`] to strip once each segment's role is
/// known. Used for the attribute-separating `:` within one font entry - the
/// entry-separating `,` is split raw (foot's `strtok`), so it is not escape-aware.
fn split_unescaped(s: &str, delim: u8) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, b, escaped) in escape_scan(s) {
        if b == delim && !escaped {
            parts.push(&s[start..i]);
            start = i + 1;
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Strip fontconfig name escaping from a resolved family: a backslash makes the
/// next character literal (`\:` -> `:`, `\-` -> `-`, `\\` -> `\`), and a trailing
/// backslash is dropped. foot never reaches this code - it hands the raw pattern
/// to `FcNameParse`, which un-escapes - so Hypothesis does it here to load the same
/// font foot would for a family name containing `\ - :`. A comma is not
/// escapable: foot's `strtok` split consumes every comma before the family is
/// parsed, so a `\,` cannot reach a family name (see [`parse_font`]).
fn unescape_name(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    // Drop the escaping backslashes (an unescaped `\`), keep every other byte -
    // including a `\` made literal by `\\`. Only standalone ASCII `\` bytes are
    // removed, so the remaining bytes stay valid UTF-8.
    let bytes: Vec<u8> = escape_scan(s)
        .filter(|&(_, b, escaped)| escaped || b != b'\\')
        .map(|(_, b, _)| b)
        .collect();
    String::from_utf8(bytes).unwrap_or_default()
}

/// Parse a `WxH` geometry string into `(width, height)`.
fn parse_geometry(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("invalid geometry '{s}' (expected WxH)");
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let w = w.parse().map_err(|_| bad())?;
    let h = h.parse().map_err(|_| bad())?;
    if w == 0 || h == 0 {
        return Err(bad());
    }
    Ok((w, h))
}

/// Parse a `CxR` cell-grid string into `(cols, rows)` (foot's `-W`). Same `WxH`
/// shape as the pixel geometry, but the values are character cells.
///
/// NOTE: no upper bound (only zero is rejected), like foot's `-W`; an extreme grid
/// aborts at allocation as foot's `xcalloc` does, rather than being capped. The
/// values are trusted CLI, not untrusted PTY (a resize goes through the compositor).
fn parse_size_chars(s: &str) -> Result<(u16, u16), String> {
    let bad = || format!("invalid window size '{s}' (expected CxR, in cells)");
    let (c, r) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let cols = c.parse().map_err(|_| bad())?;
    let rows = r.parse().map_err(|_| bad())?;
    if cols == 0 || rows == 0 {
        return Err(bad());
    }
    Ok((cols, rows))
}

/// Parse an `RRGGBB` colour into a packed `0x00RRGGBB`. Accepts an optional `0x`
/// or `#` prefix; requires exactly six hex digits (foot's `colors.*` take bare
/// `RRGGBB`, the leading forms are a convenience).
fn parse_color(s: &str) -> Result<u32, String> {
    let bad = || format!("invalid colour '{s}' (expected RRGGBB hex)");
    let hex = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .or_else(|| s.strip_prefix('#'))
        .unwrap_or(s);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    u32::from_str_radix(hex, 16).map_err(|_| bad())
}

#[cfg(test)]
#[path = "args_tests.rs"]
mod tests;
