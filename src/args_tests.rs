use super::*;

/// Parse `words` as the command line, a failure returns its message.
fn parse(words: &[&str]) -> Result<Args, String> {
    let words: Vec<OsString> = words.iter().map(OsString::from).collect();
    let mut parser = parser_new();
    let mut args = Args::default();
    match parser.parse(&mut args, &words) {
        Ok(argparse::Parsed::Done) => Ok(args),
        Ok(parsed) => panic!("unexpected {parsed:?}"),
        Err(e) => Err(e.message),
    }
}

fn px(pt: f32) -> f32 {
    pt * (96.0_f32 / 72.0) // same association as `parse_font`'s PT_TO_PX
}

/// `parse_font` for inputs the test knows are valid.
fn pf(s: &str) -> FontSpec {
    parse_font(s).expect("font spec should parse")
}

/// The families of a spec's fallback entries, for terse assertions.
fn fallbacks(s: &FontSpec) -> Vec<&str> {
    s.fallbacks()
        .iter()
        .map(|e| e.family.as_deref().unwrap_or(""))
        .collect()
}

#[test]
fn font_spec_family_and_size() {
    let s = pf("Topaz NG Code:size=14");
    assert_eq!(s.family(), Some("Topaz NG Code"));
    assert_eq!(s.size_px(), Some(px(14.0)));
    assert!(s.fallbacks().is_empty());
}

#[test]
fn font_spec_size_resolves_at_dpi() {
    // A point size follows the display DPI, an explicit pixel size never does -
    // exactly how Xft resolves `:size=` against `Xft.dpi` while `:pixelsize=` is
    // already device pixels. `size_px()` keeps the 96 dpi base.
    let s = pf("Mono:size=14, Fallback:size=10, /usr/share/fonts/x.ttf:pixelsize=20");
    let at = s.at_dpi(148.0);
    assert_eq!(at.size_px(), Some(14.0 * 148.0 / 72.0));
    assert_eq!(at.fonts[1].size_px, Some(10.0 * 148.0 / 72.0));
    assert_eq!(at.fonts[2].size_px, Some(20.0));
    // The base spec is untouched, so the Wayland backend still sees 96 dpi.
    assert_eq!(s.size_px(), Some(px(14.0)));
    assert_eq!(s.fonts[0].size_pt, Some(14.0));
    // An unsized entry takes the default 24 device pixels, independent of the
    // display DPI (st's `pixelsize=24`), rather than a point size converted
    // there.
    assert_eq!(pf("Mono").at_dpi(148.0).size_px(), Some(24.0));
    assert_eq!(pf("Mono").at_dpi(96.0).size_px(), Some(24.0));
}

#[test]
fn font_spec_rejects_non_finite_size() {
    // `:size=inf` / `:pixelsize=inf` parse to `+inf`, which must not become a size:
    // infinite metrics saturate to `i32::MAX` and overflow the cell box. NaN is
    // dropped too (it is not `> 0.0`). A finite size still resolves normally.
    assert_eq!(pf(":size=inf").size_px(), None);
    assert_eq!(pf(":pixelsize=inf").size_px(), None);
    assert_eq!(pf(":size=nan").size_px(), None);
    assert_eq!(pf(":pixelsize=20").size_px(), Some(20.0));
}

#[test]
fn font_spec_xft_short_form() {
    // `Family-size` splits at the FIRST unescaped `-` (fontconfig's family/size
    // separator), the remainder being the point size.
    let s = pf("DejaVu Sans Mono-16");
    assert_eq!(s.family(), Some("DejaVu Sans Mono"));
    assert_eq!(s.size_px(), Some(px(16.0)));
    // Fractional point size.
    assert_eq!(pf("Iosevka-13.5").size_px(), Some(px(13.5)));
    // A non-numeric size list is silently dropped but the family is still cut at
    // the dash: `FcNameParse("Fira-Code")` is family "Fira" with no size.
    let s = pf("Fira-Code");
    assert_eq!(s.family(), Some("Fira"));
    assert_eq!(s.size_px(), None);
    // strtod semantics: a numeric prefix converts, trailing garbage is dropped.
    assert_eq!(pf("Mono-14abc").family(), Some("Mono"));
    assert_eq!(pf("Mono-14abc").size_px(), Some(px(14.0)));
    // A family-less `-14` is a size for the default family (fontconfig keeps no
    // family element).
    let s = pf("-14");
    assert_eq!(s.family(), None);
    assert_eq!(s.size_px(), Some(px(14.0)));
    // A path with a trailing `-<number>` is NOT split (treated as a path), nor
    // is a slash-less relative path named by its font extension.
    assert_eq!(
        pf("/usr/share/fonts/My-16").family(),
        Some("/usr/share/fonts/My-16")
    );
    assert_eq!(pf("my-font.ttf").family(), Some("my-font.ttf"));
    assert_eq!(pf("My-Font.OTC").family(), Some("My-Font.OTC"));
    // The short form composes with explicit attrs; `:pixelsize=` wins.
    assert_eq!(pf("Mono-16:pixelsize=20").size_px(), Some(20.0));
    // pixelsize always wins over size, regardless of order (foot's
    // `use_px_size = px_size > 0`).
    assert_eq!(pf("Mono:pixelsize=20:size=14").size_px(), Some(20.0));
    assert_eq!(pf("Mono:size=14:pixelsize=20").size_px(), Some(20.0));
}

#[test]
fn font_spec_escaped_special_chars() {
    // fontconfig name escaping (foot's `FcNameParse`): a backslash makes the
    // next character literal, so an escaped separator stays in the family and
    // the right font resolves.
    //
    // Escaped colon: part of the family, not an attribute separator.
    let s = pf(r"Foo\:Bar:size=14");
    assert_eq!(s.family(), Some("Foo:Bar"));
    assert_eq!(s.size_px(), Some(px(14.0)));
    // Escaped dash: part of the family, not the size separator; the trailing
    // unescaped `-16` is still the size.
    let s = pf(r"Some\-Family-16");
    assert_eq!(s.family(), Some("Some-Family"));
    assert_eq!(s.size_px(), Some(px(16.0)));
    // Escaped backslash is literal; a comma always splits (foot's `strtok` has no
    // escape awareness), so `\,` does not join a family - the backslash is dropped
    // and the comma starts a fallback entry.
    let s = pf(r"A\\B\,C");
    assert_eq!(s.family(), Some(r"A\B"));
    assert_eq!(fallbacks(&s), ["C"]);
}

#[test]
fn font_spec_variants() {
    // pixelsize is taken verbatim; family only.
    let s = pf(":pixelsize=20");
    assert_eq!(s.family(), None);
    assert_eq!(s.size_px(), Some(20.0));
    let s = pf("Iosevka");
    assert_eq!(s.family(), Some("Iosevka"));
    assert_eq!(s.size_px(), None);
    // A bare number is a family NAME, not a size (foot's `FcNameParse`): only the
    // `-<n>` size list sets a size.
    let s = pf("16");
    assert_eq!(s.family(), Some("16"));
    assert_eq!(s.size_px(), None);
    // A path is treated as the family field (resolved as a file later).
    assert_eq!(
        pf("/usr/share/fonts/x.ttf").family(),
        Some("/usr/share/fonts/x.ttf")
    );
    // A non-blank token is kept even when it yields no family and no size (foot
    // keeps `:` etc. as a family-less font resolving to the default family); the
    // non-positive size is ignored.
    let s = pf(":size=0");
    assert_eq!(s.fonts.len(), 1);
    assert_eq!(s.family(), None);
    assert_eq!(s.size_px(), None);
    // The LEADING segment is always the family, even when it contains `=`
    // (FcNameParse consumes the family before any attribute parsing): `size=14`
    // is a family called "size=14", and an odd name never errors as an unknown
    // key.
    let s = pf("size=14");
    assert_eq!(s.family(), Some("size=14"));
    assert_eq!(s.size_px(), None);
    let s = pf("A=B:size=10");
    assert_eq!(s.family(), Some("A=B"));
    assert_eq!(s.size_px(), Some(px(10.0)));
    // The attribute form of the family; a leading family wins (the pattern's
    // first value).
    assert_eq!(pf(":family=Foo Bar:size=10").family(), Some("Foo Bar"));
    assert_eq!(pf("Mono:family=Other").family(), Some("Mono"));
}

#[test]
fn font_spec_weight_slant() {
    // Explicit `:weight=`/`:slant=`/`:style=` are kept (foot's FcNameParse) and
    // override the style slot at resolution time; `None` leaves it to the slot.
    let bold_italic = |s: &str| {
        let spec = pf(s);
        let e = spec.primary().cloned().unwrap_or_default();
        (e.bold, e.italic)
    };
    assert_eq!(bold_italic("Mono:weight=bold"), (Some(true), None));
    assert_eq!(bold_italic("Mono:slant=italic"), (None, Some(true)));
    assert_eq!(bold_italic("Mono"), (None, None));
    // `:style=` can only ADD emphasis: fontconfig keeps `style` a separate
    // pattern element, so a style naming neither axis must stay `None` (a
    // derived bold slot still emboldens "Fira Code:style=Retina") and must not
    // block a later explicit `:slant=`.
    assert_eq!(
        bold_italic("Mono:style=Bold Italic"),
        (Some(true), Some(true))
    );
    assert_eq!(bold_italic("Fira Code:style=Retina"), (None, None));
    assert_eq!(
        bold_italic("Mono:style=Bold:slant=italic"),
        (Some(true), Some(true))
    );
    // Numeric weight on FONTCONFIG's scale (bold = 200, demibold = 180 - not
    // OS/2's 700); symbolic non-bold names are not bold, and constants are
    // case-insensitive.
    assert_eq!(bold_italic("Mono:weight=200"), (Some(true), None));
    assert_eq!(bold_italic("Mono:weight=100"), (Some(false), None));
    assert_eq!(bold_italic("Mono:weight=regular"), (Some(false), None));
    assert_eq!(bold_italic("Mono:weight=DemiBold"), (Some(true), None));
    // A valueless constant segment sets its object (`FcNameParse`'s
    // `Mono:bold:italic`).
    assert_eq!(bold_italic("Mono:bold:italic"), (Some(true), Some(true)));
    // ... and an unknown valueless word is silently dropped, as FcNameParse
    // drops an unrecognized constant.
    assert_eq!(bold_italic("Mono:notaconstant"), (None, None));
    // `:slant=` is integer-typed: atoi semantics, garbage is 0 = roman and a
    // decimal truncates (`0.5` -> 0) - never an error (unlike `weight`, below).
    assert_eq!(bold_italic("Mono:slant=abc"), (None, Some(false)));
    assert_eq!(bold_italic("Mono:slant=0.5"), (None, Some(false)));
    assert_eq!(bold_italic("Mono:slant=1.5"), (None, Some(true)));
    // A weight-only entry (no family) is kept, not dropped.
    assert_eq!(pf("Mono, :weight=bold").fonts.len(), 2);
}

#[test]
fn font_spec_invalid_entries_error() {
    // Values `FcNameParse` fails on are errors carrying the failing token (foot
    // then rejects the value: "invalid font specification"): a malformed
    // range-typed `size`/`weight` value, or an unknown `key=value`.
    for (list, bad) in [
        ("Mono:size=abc", "Mono:size=abc"),
        ("Mono:size=14 ", "Mono:size=14 "), // trailing garbage, range-typed
        ("Mono:weight=notaweight", "Mono:weight=notaweight"),
        ("Mono:foo=bar", "Mono:foo=bar"),
        ("Good, Bad:size=abc", "Bad:size=abc"), // the failing token, not the value
    ] {
        assert_eq!(
            parse_font(list),
            Err(bad.to_string()),
            "'{list}' should fail to parse"
        );
    }
    // `pixelsize` is double-typed: strtod semantics, garbage converts to 0 and
    // is dropped - never an error.
    assert_eq!(pf("Mono:pixelsize=abc").size_px(), None);
    // Recognized-but-unused fontconfig keys parse (foot honours some of these
    // via fontconfig/fcft; port.rst: font-attrs-unused).
    assert_eq!(pf("Mono:hinting=false:dpi=96").family(), Some("Mono"));
}

#[test]
fn double_dash_introduces_command() {
    // `--` ends options; the rest is the command, even if it starts with `-`.
    let args = parse(&[
        "-f",
        "Mono:size=14",
        "--",
        "tmux",
        "new-session",
        "-t",
        "default",
        "-h",
    ])
    .expect("-- command should parse");
    assert_eq!(
        args.command.as_deref(),
        Some(
            ["tmux", "new-session", "-t", "default", "-h"]
                .map(OsString::from)
                .as_slice()
        )
    );
    // `--` with nothing after -> default shell.
    let args = parse(&["--"]).unwrap();
    assert!(args.command.is_none());
}

#[test]
fn command_needn_t_be_utf8() {
    // The command is passed to `exec` as is.
    use std::os::unix::ffi::OsStrExt as _;
    let word = OsStr::from_bytes(b"caf\xe9");
    let words = [OsString::from("--"), word.to_owned()];
    let mut args = Args::default();
    assert!(matches!(
        parser_new().parse(&mut args, &words),
        Ok(argparse::Parsed::Done)
    ));
    assert_eq!(args.command, Some(vec![word.to_owned()]));
}

#[test]
fn trailing_command_without_dash_dash_errors() {
    // `--` is mandatory: a bare trailing arg is an unknown argument, never a
    // silently-run program (so a typo'd option doesn't exec something).
    assert_eq!(
        parse(&["tmux", "new-session"]).err().unwrap(),
        "unknown argument 'tmux'"
    );
    assert_eq!(
        parse(&["--nope"]).err().unwrap(),
        "unknown argument '--nope'"
    );
}

#[test]
fn value_is_taken_as_is() {
    // A value is the next word whatever it looks like (as foot's `getopt`), and
    // a long flag also takes it attached.
    assert_eq!(parse(&["-T", "-foo"]).unwrap().title, "-foo");
    assert_eq!(parse(&["-t", "--"]).unwrap().term, "--");
    assert_eq!(parse(&["--title=a=b"]).unwrap().title, "a=b");
}

#[test]
fn help_and_version_stop_parsing() {
    let mut parser = parser_new();
    let mut args = Args::default();
    let words = ["-L", "-h", "--nope"].map(OsString::from);
    assert!(matches!(
        parser.parse(&mut args, &words),
        Ok(argparse::Parsed::Help(_))
    ));
    // Every flag is listed in the help text.
    let help = parser.help_format();
    for flag in [
        "--title",
        "--font",
        "--window-state",
        "--version",
        "-- <COMMAND>",
    ] {
        assert!(help.contains(flag), "'{flag}' missing from the help");
    }
    // The defaults this build uses are named.
    let defaults = Args::default();
    assert!(help.contains(&format!("(default '{}')", defaults.title)));
    if let InitialSize::Pixels(w, h) = defaults.size {
        assert!(help.contains(&format!("(default {w}x{h})")));
    }
    let palette = crate::render::Palette::default();
    assert!(help.contains(&format!("(default {:06x})", palette.fg)));
    assert!(help.contains(&format!("(default {:06x})", palette.bg)));

    // The version stops parsing too, nothing after it is checked.
    let words = ["-v", "--nope"].map(OsString::from);
    assert!(matches!(
        parser.parse(&mut args, &words),
        Ok(argparse::Parsed::Exit)
    ));
}

#[test]
fn login_shell_flag() {
    // Off by default; both spellings turn it on (an on-only flag, like foot's -L).
    // The built-in default only where the build configures none - the flag
    // assertions below, not the default, are what this test is for.
    if crate::defaults::resolve().login_shell.is_none() {
        assert!(!Args::default().login_shell);
    }
    assert!(parse(&["-L"]).unwrap().login_shell);
    assert!(parse(&["--login-shell"]).unwrap().login_shell);
}

#[test]
fn window_state_option() {
    // Default is a normal window.
    assert_eq!(Args::default().window_mode, WindowMode::Normal);
    let mode = |val: &str| {
        parse(&["--window-state", val])
            .expect("--window-state should parse")
            .window_mode
    };
    assert_eq!(mode("normal"), WindowMode::Normal);
    assert_eq!(mode("maximize"), WindowMode::Maximized);
    assert_eq!(mode("fullscreen"), WindowMode::Fullscreen);
    // The last one wins.
    let args = parse(&["--window-state", "maximize", "--window-state", "fullscreen"]).unwrap();
    assert_eq!(args.window_mode, WindowMode::Fullscreen);
    // An unknown state is rejected; a missing value too.
    assert_eq!(
        parse(&["--window-state", "minimized"]).err().unwrap(),
        "'--window-state': invalid choice 'minimized' \
         (choose from 'normal', 'maximize', 'fullscreen')"
    );
    assert_eq!(
        parse(&["--window-state"]).err().unwrap(),
        "'--window-state' requires 1 value, 0 given"
    );
}

#[test]
fn size_pixels_and_cells() {
    // Default is a pixel size, and the built-in fallback is foot's own default
    // (`config.c` `config_load`) - a no-config hypothesis opens the size a no-config
    // foot does. A build that sets `geometry` replaces that fallback, leaving
    // the flag parsing below as what this test checks.
    if crate::defaults::resolve().geometry.is_none() {
        assert_eq!(Args::default().size, InitialSize::Pixels(700, 500));
    }
    // -g is pixels, -W is cells.
    let size = |a: &[&str]| parse(a).expect("size should parse").size;
    assert_eq!(size(&["-g", "800x600"]), InitialSize::Pixels(800, 600));
    assert_eq!(size(&["-W", "80x24"]), InitialSize::Cells(80, 24));
    // The two flags set the same field: the last one on the line wins.
    assert_eq!(
        size(&["-g", "800x600", "-W", "80x24"]),
        InitialSize::Cells(80, 24)
    );
    assert_eq!(
        size(&["-W", "80x24", "-g", "800x600"]),
        InitialSize::Pixels(800, 600)
    );
    // Zero / malformed sizes are rejected.
    assert_eq!(
        parse(&["-W", "0x24"]).err().unwrap(),
        "'-W': invalid window size '0x24' (expected CxR, in cells)"
    );
    assert!(parse(&["-W", "junk"]).is_err());
    assert_eq!(
        parse(&["--geometry", "0x1"]).err().unwrap(),
        "'--geometry': invalid geometry '0x1' (expected WxH)"
    );
}

#[test]
fn color_args_parse() {
    let colors = |a: &[&str]| {
        let args = parse(a).expect("colour should parse");
        (args.foreground, args.background)
    };
    // No override by default.
    assert_eq!((None, None), colors(&[]));
    // Bare hex, and the 0x / # prefixes, all parse to the packed value.
    assert_eq!(colors(&["--foreground", "dcdcdc"]).0, Some(0xdc_dc_dc));
    assert_eq!(colors(&["--background", "0x102030"]).1, Some(0x10_20_30));
    assert_eq!(colors(&["--foreground", "#ABCDEF"]).0, Some(0xab_cd_ef));
    // Wrong length / non-hex are rejected.
    assert_eq!(
        parse(&["--foreground", "fff"]).err().unwrap(),
        "'--foreground': invalid colour 'fff' (expected RRGGBB hex)"
    );
    assert!(parse(&["--background", "gggggg"]).is_err());
}

#[test]
fn app_id_term_working_dir_and_hold() {
    // Defaults: no app-id, DEFAULT_TERM, no working dir, hold off.
    let d = Args::default();
    assert_eq!(d.app_id, None);
    assert_eq!(d.term, DEFAULT_TERM);
    assert_eq!(d.working_directory, None);
    assert!(!d.hold);

    let args = parse(&["-a", "myterm", "-t", "xterm-256color", "-D", "/tmp", "-H"])
        .expect("options should parse");
    assert_eq!(args.app_id.as_deref(), Some("myterm"));
    assert_eq!(args.term, "xterm-256color");
    assert_eq!(
        args.working_directory.as_deref(),
        Some(std::path::Path::new("/tmp"))
    );
    assert!(args.hold);

    // Long spellings, and missing-value errors.
    assert!(parse(&["--hold"]).unwrap().hold);
    assert_eq!(
        parse(&["-a"]).err().unwrap(),
        "'-a' requires 1 value, 0 given"
    );
    assert_eq!(
        parse(&["--working-directory"]).err().unwrap(),
        "'--working-directory' requires 1 value, 0 given"
    );
}

#[test]
fn working_directory_accepts_a_local_file_uri() {
    // A `file://` URI of this host decodes to its path (percent-encoded or
    // not), as xdg-open hands a directory over; anything else is refused, and
    // so is a path that is not a directory (foot stats it).
    let dir = |args: &[&str]| parse(args).expect("options should parse").working_directory;
    let base = std::env::temp_dir().join(format!("strs_args_cwd_{}", std::process::id()));
    let sub = base.join("a b");
    std::fs::create_dir_all(&sub).unwrap();
    let file = base.join("file");
    std::fs::write(&file, b"").unwrap();

    let sub_str = sub.to_str().unwrap();
    let encoded = format!("file://{}", sub_str.replace(' ', "%20"));
    assert_eq!(dir(&["-D", &encoded]), Some(sub.clone()));
    assert_eq!(
        dir(&["-D", &format!("file://localhost{sub_str}")]),
        Some(sub.clone())
    );
    assert_eq!(dir(&["-D", sub_str]), Some(sub.clone()));
    for bad in [
        format!("file://elsewhere{sub_str}"),
        "https://example.com/tmp".into(),
    ] {
        assert_eq!(
            parse(&["-D", &bad]).err().unwrap(),
            format!("'-D': '{bad}' is not a local path")
        );
    }
    let missing = base.join("missing");
    for bad in [file.to_str().unwrap(), missing.to_str().unwrap()] {
        assert_eq!(
            parse(&["-D", bad]).err().unwrap(),
            format!("'-D': '{bad}' is not a directory")
        );
    }
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn font_arg_parses() {
    let args = parse(&["-f", "DejaVu Sans Mono:size=12"]).expect("font arg should parse");
    assert_eq!(args.font.family(), Some("DejaVu Sans Mono"));
    assert_eq!(args.font.size_px(), Some(px(12.0)));
    // No fallbacks when the list has a single entry.
    assert!(args.font.fallbacks().is_empty());

    // An empty value (or one with only blank / comma tokens) is a fatal error,
    // matching foot's `value_to_fonts` NULL return - never a silent default.
    for bad in ["", ",", " ", ",,"] {
        assert_eq!(
            parse(&["-f", bad]).err().unwrap(),
            format!("'-f': invalid font specification '{bad}'"),
            "-f '{bad}' should be rejected"
        );
    }
    // An invalid entry names the failing token, not the whole value.
    assert_eq!(
        parse(&["-f", "Good, Bad:size=abc"]).err().unwrap(),
        "'-f': invalid font specification 'Bad:size=abc'"
    );
    // But a non-blank `:` token is a valid family-less font (foot keeps it and
    // resolves it to the default family), so it is NOT rejected.
    for ok in [":", ":,:", "Mono, :"] {
        assert!(
            parse(&["-f", ok]).is_ok(),
            "-f '{ok}' should parse (family-less default font)"
        );
    }
    // `Mono, :` is a primary plus a family-less fallback (kept, not dropped).
    let args = parse(&["-f", "Mono, :"]).unwrap();
    assert_eq!(args.font.fonts.len(), 2);
    assert_eq!(args.font.family(), Some("Mono"));
    assert_eq!(args.font.fallbacks()[0].family, None);
}

#[test]
fn font_spec_fallback_list() {
    // The comma-separated list is one flat list (foot's `font=`): element 0 is the
    // primary, the rest are fallbacks. The primary keeps its size.
    let s = pf("Topaz NG Code:size=14, Noto Sans CJK JP, Noto Color Emoji");
    assert_eq!(s.family(), Some("Topaz NG Code"));
    assert_eq!(s.size_px(), Some(px(14.0)));
    assert_eq!(fallbacks(&s), ["Noto Sans CJK JP", "Noto Color Emoji"]);

    // Each entry keeps its own size (foot's per-`config_font` size; the primary's
    // fixes the cell, a fallback renders at its own); a font-file path keeps its
    // whole path.
    let s = pf("Mono, Fallback:size=10, /usr/share/fonts/x.ttf");
    assert_eq!(s.family(), Some("Mono"));
    assert_eq!(fallbacks(&s), ["Fallback", "/usr/share/fonts/x.ttf"]);
    assert_eq!(s.fonts[1].size_px_96(), Some(px(10.0)));

    // A comma always separates (foot's `strtok`): `\,` does NOT join a family -
    // the backslash is dropped and the comma splits.
    let s = pf(r"Foo\,Bar, Baz");
    assert_eq!(s.family(), Some("Foo"));
    assert_eq!(fallbacks(&s), ["Bar", "Baz"]);

    // Blank entries (a stray `,,`) are dropped, so the primary is never displaced;
    // a bare-size fallback keeps its (empty) family (resolved to fontconfig's
    // default family when the chain is built).
    let s = pf("Mono, , :size=10");
    assert_eq!(s.family(), Some("Mono"));
    assert_eq!(fallbacks(&s), [""]); // the `:size=10` entry (no family)

    // A config-list form: several single-font elements flatten to one list.
    let s = parse_font_list(&["Primary:size=14", "Fallback A", "Fallback B"])
        .expect("config font list should parse");
    assert_eq!(s.family(), Some("Primary"));
    assert_eq!(fallbacks(&s), ["Fallback A", "Fallback B"]);
}
