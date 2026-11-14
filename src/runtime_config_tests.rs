use super::*;

fn entry(family: &str) -> FontEntry {
    FontEntry {
        family: Some(family.to_string()),
        ..FontEntry::default()
    }
}

#[test]
fn parses_comment_lines_and_blank_lines() {
    let text = "# a comment\n\n  font = JetBrains Mono  \n";
    let cfg = RuntimeConfig::parse(Path::new("config"), text);
    let font = cfg.font.expect("font set");
    assert_eq!(font.fonts, vec![entry("JetBrains Mono")]);
    assert!(cfg.font_size_pt.is_none());
}

#[test]
fn strip_comment_keeps_hashes_inside_words() {
    assert_eq!(strip_comment("font = Foo#Bar"), "font = Foo#Bar");
    assert_eq!(strip_comment("font = Foo # comment"), "font = Foo ");
    assert_eq!(strip_comment("  # whole line"), "  ");
}

#[test]
fn parses_font_size_and_styled_lists() {
    let text = "\
font = JetBrains Mono:size=12
font-size = 14
font-bold = JetBrains Mono:bold
font_italic = JetBrains Mono:italic
font-bold-italic = JetBrains Mono:bold:italic
";
    let cfg = RuntimeConfig::parse(Path::new("config"), text);
    assert_eq!(cfg.font_size_pt, Some(14.0));
    assert!(cfg.font_bold.is_some());
    assert!(cfg.font_italic.is_some());
    assert!(cfg.font_bold_italic.is_some());
}

#[test]
fn rejects_bad_values_per_line() {
    let cfg = RuntimeConfig::parse(Path::new("config"), "font-size = nope\nfont = Drafting\n");
    assert!(cfg.font_size_pt.is_none());
    // A bad size does not stop the next line from applying.
    assert!(cfg.font.is_some());
}

#[test]
fn apply_overrides_only_the_fields_it_has() {
    let cfg = RuntimeConfig::parse(
        Path::new("config"),
        "font = JetBrains Mono\nfont-italic = JetBrains Mono:italic\n",
    );
    let mut args = Args::default();
    let built_in_bold = args.font_bold.clone();
    cfg.apply(&mut args);
    assert_eq!(args.font, cfg.font.clone().unwrap());
    assert_eq!(args.font_italic, cfg.font_italic);
    assert_eq!(args.font_bold, built_in_bold);
}

#[test]
fn font_size_fills_only_entries_without_an_explicit_size() {
    let cfg = RuntimeConfig::parse(Path::new("config"), "font-size = 14\n");
    let mut args = Args {
        font: parse_font("JetBrains Mono, Foo:size=10").unwrap(),
        ..Args::default()
    };
    cfg.apply_font_size(&mut args);
    assert_eq!(args.font.fonts[0].size_pt, Some(14.0));
    assert_eq!(args.font.fonts[1].size_pt, Some(10.0));
}

#[test]
fn font_size_alone_sizes_the_default_family() {
    let cfg = RuntimeConfig::parse(Path::new("config"), "font-size = 13.5\n");
    let mut args = Args {
        font: FontSpec::default(),
        ..Args::default()
    };
    cfg.apply_font_size(&mut args);
    assert_eq!(
        args.font.fonts,
        vec![FontEntry {
            size_pt: Some(13.5),
            ..FontEntry::default()
        }]
    );
    assert_eq!(args.font.size_px(), Some(13.5 * 96.0 / 72.0));
}

#[test]
fn font_size_from_runtime_wins_over_implicit_compile_time_size() {
    // CLI fonts are parsed after `apply`, so the size is applied afterwards and
    // still reaches a bare `--font` list.
    let cfg = RuntimeConfig::parse(Path::new("config"), "font-size = 16\n");
    let mut args = Args {
        font: parse_font("CLI Font").unwrap(),
        ..Args::default()
    };
    cfg.apply_font_size(&mut args);
    assert_eq!(args.font.fonts[0].size_pt, Some(16.0));
}

#[test]
fn cli_font_is_sized_after_parsing() {
    // The real order in `main`: config lists first, CLI parsing second, size
    // fill last. A `--font` with no size gets the runtime `font-size`, while a
    // `--font` that names `font` overrides the file's list.
    let cfg = RuntimeConfig::parse(Path::new("config"), "font = Config Font\nfont-size = 16\n");
    let mut args = Args::default();
    cfg.apply(&mut args);
    let mut parser = crate::args::parser_new();
    let words = [
        std::ffi::OsString::from("--font"),
        std::ffi::OsString::from("CLI Font"),
    ];
    assert!(matches!(
        parser.parse(&mut args, &words),
        Ok(argparse::Parsed::Done)
    ));
    cfg.apply_font_size(&mut args);
    assert_eq!(
        args.font.fonts,
        vec![FontEntry {
            family: Some("CLI Font".to_string()),
            size_pt: Some(16.0),
            ..FontEntry::default()
        }]
    );
}

#[test]
fn explicit_pixel_size_is_not_overwritten() {
    let cfg = RuntimeConfig::parse(Path::new("config"), "font-size = 16\n");
    let mut args = Args {
        font: parse_font("Foo:pixelsize=20").unwrap(),
        ..Args::default()
    };
    cfg.apply_font_size(&mut args);
    assert_eq!(args.font.fonts[0].size_px, Some(20.0));
    assert_eq!(args.font.fonts[0].size_pt, None);
}
