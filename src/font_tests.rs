use super::*;

/// A `Font` over one loaded family with no fallback tail, as [`Font::load`]
/// would build it for lists that carry nothing beyond a primary sized at `px`:
/// no style has a size offset, and a derived one requests its slot's emphasis.
fn font_from_family(family: LoadedFamily, derived: [bool; 4], px: f32) -> Font {
    let list = FontSpec {
        fonts: vec![FontEntry {
            size_px: Some(px),
            ..Default::default()
        }],
    };
    let mut faces = family.into_iter().zip(derived);
    let styles = std::array::from_fn(|slot| {
        let ((face, source), derived) = faces.next().expect("four faces");
        StyleLoad {
            slot,
            list: list.clone(),
            derived,
            face,
            source,
        }
    });
    let chains = std::array::from_fn(|_| FallbackChain::default());
    Font::from_faces(styles, chains, px)
}

/// A `Font` built through [`font_from_family`] over one loaded face repeated in
/// every style slot, for a test that has a single face to stand in for a family.
fn font_from_face(face: &Face, src: &FaceSource, derived: [bool; 4], px: f32) -> Font {
    let family = std::array::from_fn(|_| (face.clone(), src.clone()));
    font_from_family(family, derived, px)
}

/// The face fontconfig resolves `name` (a family or generic alias) to, opened,
/// with the source it was opened from. `None` when nothing resolves or the file
/// fails to open, for a test to self-skip on.
#[cfg(feature = "fontconfig")]
fn query_face(fc: &Fontconfig, name: &str) -> Option<(Face, FaceSource)> {
    let src = query_family(fc, name, (None, None))?;
    Some((load_face_at(&src.path, src.index)?, src))
}

// An all-zero cell box is not a cell and an all-zero decoration set draws
// nothing, so neither type has a `Default` in src; the render tests build one
// field at a time from these (`..Default::default()`), setting only what the
// primitive under test reads. Written out because a derive would have to sit on
// the type, in src.
#[allow(clippy::derivable_impls)]
impl Default for CellMetrics {
    fn default() -> Self {
        Self {
            cell_width: 0,
            cell_height: 0,
            baseline: 0,
            ascent: 0,
            descent: 0,
            font_x_ofs: 0,
        }
    }
}

#[allow(clippy::derivable_impls)]
impl Default for Decorations {
    fn default() -> Self {
        Self {
            underline_offset: 0,
            underline_thickness: 0,
            font_underline_thickness: 0,
            strikethrough_y: 0,
            strikethrough_thickness: 0,
        }
    }
}

#[test]
fn font_gated_tests_are_not_silently_skipped() {
    // Tests that need real glyphs cannot run without an installed font, and
    // libtest has no way to report a skip - failing outright would make the suite
    // depend on what fonts the machine happens to have. So they return early
    // instead, which means a green suite does not by itself say those paths ran.
    // The incremental reconcile is the sharp case: `run_incremental_frames`
    // (window_tests.rs) is its only comparison against a full render.
    //
    // They all load the same default spec, so one check covers the lot: set
    // HYPOTHESIS_REQUIRE_FONT=1 on a machine that is meant to have a font (`make
    // test_all` does) and the silent skip becomes a failure here.
    if std::env::var_os("HYPOTHESIS_REQUIRE_FONT").is_none() {
        eprintln!("skip: set HYPOTHESIS_REQUIRE_FONT=1 to require the font-backed tests to run");
        return;
    }
    Font::load(&crate::args::FontSpec::default(), 16.0)
        .expect("HYPOTHESIS_REQUIRE_FONT is set, but no usable font loaded");
}

#[test]
fn resolve_family_by_name() {
    // An unplaceable name: without fontconfig the directory scan finds nothing
    // (the caller then defaults); with fontconfig it resolves to the default font
    // (FcFontMatch always yields a best/fallback match), exactly as foot does.
    let unresolvable = load_family(&crate::args::FontEntry {
        family: Some("No Such Font Family 12345".into()),
        ..Default::default()
    });
    #[cfg(not(feature = "fontconfig"))]
    assert!(unresolvable.is_none());
    #[cfg(feature = "fontconfig")]
    assert!(unresolvable.is_some(), "fontconfig always yields a match");

    // Resolving a *real* family needs a known-installed font, which is
    // environment-specific - so it is supplied on the command line via
    // HYPOTHESIS_TEST_FONT (a --font spec: family name or path) rather than
    // hardcoded. Unset -> skip the positive case. Run e.g.:
    //   HYPOTHESIS_TEST_FONT='DejaVu Sans Mono' cargo test resolve_family_by_name
    let Ok(spec) = std::env::var("HYPOTHESIS_TEST_FONT") else {
        return;
    };
    let spec = crate::args::parse_font(&spec).expect("HYPOTHESIS_TEST_FONT should parse");
    let Some(entry) = spec.primary() else {
        return;
    };
    let family = load_family(entry);
    assert!(
        family.is_some(),
        "HYPOTHESIS_TEST_FONT should resolve: {entry:?}"
    );
    // The resolved regular face must rasterize a basic glyph.
    let font = font_from_family(family.unwrap(), [false; 4], 16.0);
    assert!(font.metrics.cell_width > 0 && font.metrics.cell_height > 0);
    assert!(font.glyph('M', false, false).raster.is_some());
}

#[test]
fn fallback_chain_renders_missing_codepoints() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    // ASCII always comes from the primary face: a non-colour glyph.
    let entry = font.glyph('A', false, false);
    let a = entry.raster.as_ref().expect("ASCII 'A' must rasterize");
    assert!(!a.color);

    // CJK is absent from a Latin primary; with a covering fallback (the
    // fontconfig-sorted chain) it resolves as a monochrome outline.
    if let Some(cjk) = &font.glyph('\u{65e5}', false, false).raster {
        assert!(!cjk.color, "CJK fallback is a monochrome outline");
    }

    // Emoji: no font is hardcoded, so resolution (and whether the glyph is
    // colour or monochrome) is entirely up to the fallback chain. Just exercise
    // the path - we make no guarantee about the result.
    let _ = font.glyph('\u{1f600}', false, false);
}

#[test]
fn chain_walk_keeps_only_the_matching_font() {
    // Searching the fallback chain must not leave every font it walked past
    // mapped: on a system with a few thousand fonts installed that pinned
    // hundreds of MB for the rest of the session. Only the font a lookup
    // resolves to is kept.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    if font.with_raster(|r| r.fallback[0].entries.len()) < 2 {
        return; // no system fallbacks configured; nothing to walk
    }
    // An unassigned plane-14 code point: no font covers it, so the lookup walks
    // the chain to the end and resolves to nothing (the glyph then renders as
    // the primary's `.notdef`). Entry 0 is the pre-loaded primary - resident by
    // definition - so only the walked-past tail must stay unmapped.
    let _ = font.glyph('\u{e0002}', false, false);
    let loaded: usize = font.with_raster(|r| {
        r.fallback
            .iter()
            .map(|chain| {
                chain
                    .entries
                    .iter()
                    .skip(1)
                    .filter(|e| e.face.is_some())
                    .count()
            })
            .sum()
    });
    assert_eq!(
        loaded, 0,
        "a search that matched nothing kept no font mapped"
    );
    // What the walk did leave behind is each candidate's coverage set, so the
    // next distinct miss decides from that rather than opening the file again.
    // Only the regular chain was walked (the lookup was unstyled).
    let unread = font.with_raster(|r| {
        r.fallback[0]
            .entries
            .iter()
            .filter(|e| e.coverage.get().is_none())
            .count()
    });
    assert_eq!(
        unread, 0,
        "every candidate the walk opened kept its coverage"
    );
}

#[test]
fn coverage_is_shared_across_the_style_chains() {
    // One set per font file: entries in different style chains naming the same
    // file and face index share one cell, so a file both chains walk past is
    // read once. With fontconfig the four sorted tails overlap heavily, so
    // sharing must actually occur; the user-list-only build may list a file
    // once.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    // Entries and distinct cells, counted inside the lock the chains live behind
    // (the cells are borrowed from it, so the counts come back out, not the map).
    let (total, cells) = font.with_raster(|raster| {
        let mut first: HashMap<(&Path, usize), &SharedCoverage> = HashMap::new();
        let mut total = 0usize;
        for entry in raster
            .fallback
            .iter()
            .flat_map(|chain| chain.entries.iter())
        {
            let seen = *first
                .entry((entry.source.path.as_path(), entry.source.index))
                .or_insert(&entry.coverage);
            assert!(
                Arc::ptr_eq(seen, &entry.coverage),
                "{}#{} has two coverage cells",
                entry.source.path.display(),
                entry.source.index
            );
            total += 1;
        }
        (total, first.len())
    });
    if cfg!(feature = "fontconfig") {
        assert!(total > cells, "the sorted tails list the same files");
    }
}

#[test]
fn coverage_coalesces_adjacent_points_into_ranges() {
    let mut coverage = Coverage::default();
    for cp in [3, 4, 5, 7, 9, char::MAX as u32] {
        coverage.push(cp);
    }
    assert_eq!(
        coverage.ranges,
        [(3, 5), (7, 7), (9, 9), (char::MAX as u32, char::MAX as u32)]
    );
    for (cp, want) in [
        (2, false),
        (3, true),
        (5, true),
        (6, false),
        (7, true),
        (8, false),
        (9, true),
        (10, false),
        (char::MAX as u32 - 1, false),
        (char::MAX as u32, true),
    ] {
        assert_eq!(
            coverage.contains(char::from_u32(cp).unwrap()),
            want,
            "U+{cp:04X}"
        );
    }
}

#[test]
fn coverage_agrees_with_the_charmap_for_every_chain_font() {
    // A search decides from the coverage set standing in for the open face's
    // charmap, so the two must agree on every font the chain can reach: a
    // disagreement would change which font a code point resolves to. Checked
    // at every range edge (where a coalescing slip would show), across the
    // whole low range the set reads through `map` (the symbol remap), and on a
    // stride through the rest of the code space.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    let mut checked = 0usize;
    font.with_raster(|raster| {
        for entry in &raster.fallback[0].entries {
            let Some(face) = load_face_at(&entry.source.path, entry.source.index) else {
                continue;
            };
            let charmap = face_ref(&face).charmap();
            let coverage = Coverage::of(&face);
            let probe = |cp: u32| {
                let Some(ch) = char::from_u32(cp) else { return };
                assert_eq!(
                    coverage.contains(ch),
                    charmap.map(ch) != 0,
                    "{}#{} U+{cp:04X}",
                    entry.source.path.display(),
                    entry.source.index
                );
            };
            for &(start, end) in &coverage.ranges {
                for cp in [start.wrapping_sub(1), start, end, end + 1] {
                    probe(cp);
                }
            }
            for cp in 0..=Coverage::SYMBOL_REMAP_MAX {
                probe(cp);
            }
            probe(Coverage::FORMAT4_SENTINEL);
            for cp in (0..=char::MAX as u32).step_by(97) {
                probe(cp);
            }
            checked += 1;
        }
    });
    assert!(checked > 0, "the chain head at least is loadable");
}

#[test]
fn font_list_tail_heads_the_chain() {
    // A font list's fallback tail (element 1..) must head every style's fallback
    // chain tail, ahead of the fontconfig-sorted system tier (the pre-loaded
    // primary itself is seeded as entry 0 later, in `from_faces`). Prove the
    // wiring with a
    // real font file as the fallback source (the default font's file, resolved
    // the same way in both backends; self-skips if none), placed after the primary
    // in each style list, and assert the chain's first entry resolves to it.
    let Some(source) = default_family_source((None, None)) else {
        return;
    };
    let path = source.path.clone();
    // A style list: an (empty) primary followed by the file-path fallback. A path
    // fills all four style slots via `classify_collection`, so it lands in every
    // style chain.
    let list = FontSpec {
        fonts: vec![
            FontEntry::default(),
            FontEntry {
                family: Some(path.to_string_lossy().into_owned()),
                size_px: None,
                ..Default::default()
            },
            FontEntry {
                family: Some(path.to_string_lossy().into_owned()),
                size_px: Some(20.0),
                ..Default::default()
            },
        ],
    };
    let Some(face) = load_face_at(&source.path, source.index) else {
        return;
    };
    let derived = [false, true, true, true];
    let styles: [StyleLoad; 4] = std::array::from_fn(|idx| StyleLoad {
        slot: idx,
        list: list.clone(),
        derived: derived[idx],
        face: face.clone(),
        source: source.clone(),
    });
    let chains = build_fallback_chains(&styles, DEFAULT_ENTRY_PX);
    for (idx, chain) in chains.iter().enumerate() {
        let first = chain.entries.first().expect("fallback must be present");
        assert_eq!(
            first.source.path, path,
            "the font-list tail must head the chain"
        );
        // Per-entry sizes (foot's fcft req_pt_size/req_px_size): an unsized
        // entry sits at the default 24px (offset 0 from a 24px primary), a sized
        // one carries its own offset.
        assert_eq!(first.px_offset, 0.0, "unsized fallback -> default size");
        assert_eq!(
            chain.entries[1].px_offset,
            20.0 - DEFAULT_ENTRY_PX,
            "sized fallback keeps its own size"
        );
        // Per-entry requested emphasis: a derived style's entries request the
        // slot's weight/slant (foot appends them to every name in the list); the
        // regular list requests nothing.
        let want = (
            (derived[idx] && idx & 1 != 0).then_some(true),
            (derived[idx] && idx & 2 != 0).then_some(true),
        );
        assert_eq!(first.req, want, "style {idx} entry emphasis");
    }

    // Seeding the primary in `from_faces` puts it ahead of that tail: entry 0
    // is the pre-loaded primary, entry 1 the still-lazy list head.
    let font = Font::from_faces(styles, chains, DEFAULT_ENTRY_PX);
    font.with_raster(|raster| {
        for chain in &raster.fallback {
            assert!(
                chain.entries[0].face.is_some(),
                "the primary heads the chain"
            );
            assert!(
                chain.entries[1].face.is_none(),
                "the list tail follows, lazy"
            );
            assert_eq!(chain.entries[1].source.path, path);
        }
    });
}

#[test]
fn synthetic_emphasis_alters_the_glyph() {
    // foot synthesizes bold/oblique when a styled slot has no real face (fcft's
    // FT_GlyphSlot_Embolden / FC_MATRIX shear). Prove the swash equivalent does
    // something: on a text face, emboldening adds ink and oblique reshapes the
    // raster. Uses the default font's regular face; self-skips if it is colour.
    let Some(FaceSource { path, index, .. }) = default_family_source((None, None)) else {
        return;
    };
    let Some(face) = load_face_at(&path, index) else {
        return;
    };
    let fref = face_ref(&face);
    let gid = fref.charmap().map('a');
    if gid == 0 {
        return;
    }
    let mut ctx = ScaleContext::new();
    let px = 48.0;
    let mut raster = |syn| rasterize_gid(&fref, &mut ctx, px, gid, syn);

    let Some(plain) = raster(Synthetic::default()) else {
        return;
    };
    if plain.color {
        return; // a colour face: synthetic emphasis is intentionally a no-op.
    }
    let ink = |g: &Glyph| g.data.iter().map(|&b| b as u64).sum::<u64>();

    // Synthetic bold dilates the outline, so total coverage grows.
    let bold = raster(Synthetic {
        embolden: true,
        oblique: false,
    })
    .expect("bold 'a' must rasterize");
    assert!(
        ink(&bold) > ink(&plain),
        "synthetic bold must add ink: {} vs {}",
        ink(&bold),
        ink(&plain)
    );

    // Synthetic oblique shears the outline so the glyph leans right: within the
    // bitmap (row 0 = top), the top rows' ink sits further right than the bottom
    // rows' - and more so than in the upright glyph. Catches a wrong-axis or
    // backwards shear, not just "the raster changed".
    let oblique = raster(Synthetic {
        embolden: false,
        oblique: true,
    })
    .expect("oblique 'a' must rasterize");
    // Mean ink column over rows [r0, r1); self-contained per bitmap, so the
    // differing widths/offsets of the two rasters do not matter.
    let band_mean_x = |g: &Glyph, r0: u32, r1: u32| -> f64 {
        let (mut wsum, mut xsum) = (0f64, 0f64);
        for row in r0..r1 {
            for col in 0..g.width {
                let a = g.data[(row * g.width + col) as usize] as f64;
                wsum += a;
                xsum = a.mul_add(col as f64, xsum);
            }
        }
        if wsum > 0.0 { xsum / wsum } else { 0.0 }
    };
    // Top-quarter mean-x minus bottom-quarter mean-x: a right lean makes it larger.
    let lean =
        |g: &Glyph| band_mean_x(g, 0, g.height / 4) - band_mean_x(g, 3 * g.height / 4, g.height);
    assert!(
        lean(&oblique) > lean(&plain) + 0.5,
        "synthetic oblique must lean the top rightward: {} vs {}",
        lean(&oblique),
        lean(&plain)
    );
}

#[test]
fn glyph_api_synthesizes_bold_for_a_regular_only_family() {
    // End-to-end through `Font::glyph`: model a family with no real bold face by
    // filling all four style slots with the regular face (what `build_faces` does
    // for an absent slot), all styles DERIVED (no custom font-*). A bold cell must
    // then come out heavier than regular - the synthetic-emphasis wiring, not just
    // the low-level rasterizer.
    let Some(src) = default_family_source((None, None)) else {
        return;
    };
    let Some(face) = load_face_at(&src.path, src.index) else {
        return;
    };
    // Derived styles request their slot's emphasis (foot's appended
    // `:weight=bold` / `:slant=italic`).
    let mut font = font_from_face(&face, &src, [false, true, true, true], 48.0);
    // Total ink of 'a' in a style; `None` if blank or a colour glyph (no synthesis).
    let ink = |font: &mut Font, bold, italic| -> Option<u64> {
        let entry = font.glyph('a', bold, italic);
        let g = entry.raster.as_ref()?;
        (!g.color).then(|| g.data.iter().map(|&b| b as u64).sum())
    };
    let Some(regular) = ink(&mut font, false, false) else {
        return;
    };
    let bold = ink(&mut font, true, false).expect("bold 'a' must rasterize");
    assert!(
        bold > regular,
        "a bold cell on a regular-only family must synthesize heavier ink: {bold} vs {regular}"
    );

    // Regression guard: a CUSTOM font-bold with no explicit attribute requests
    // nothing and is used verbatim, never synthesized - so the same regular face
    // in a custom bold slot must render identically to regular, matching foot's
    // `reload_fonts`.
    let mut custom = font_from_face(&face, &src, [false; 4], 48.0);
    let custom_bold = ink(&mut custom, true, false).expect("bold 'a' must rasterize");
    assert_eq!(
        custom_bold, regular,
        "a custom font-bold must not be synthetically emboldened"
    );
}

#[test]
fn failed_style_override_falls_back_to_derived() {
    // A custom font-* whose primary face cannot be loaded (here: an existing
    // file that is not a font) must make the whole style derive from the
    // regular list again - face, list AND derived flag - so the dead custom
    // list's size/attributes never apply to the kept regular face.
    let Some(src) = default_family_source((None, None)) else {
        return;
    };
    let Some(face) = load_face_at(&src.path, src.index) else {
        return;
    };
    let not_a_font = std::env::temp_dir().join(format!(
        "hypothesis-test-not-a-font-{}.ttf",
        std::process::id()
    ));
    std::fs::write(&not_a_font, b"definitely not a font").expect("temp file");

    let regular = FontSpec {
        fonts: vec![FontEntry::default()],
    };
    let custom = FontSpec {
        fonts: vec![FontEntry {
            family: Some(not_a_font.to_string_lossy().into_owned()),
            size_px: Some(20.0),
            ..Default::default()
        }],
    };
    let lists = [regular.clone(), custom, regular.clone(), regular];
    let derived = [false, false, true, true];
    let mut styles: [StyleLoad; 4] = std::array::from_fn(|idx| StyleLoad {
        slot: idx,
        list: lists[idx].clone(),
        derived: derived[idx],
        face: face.clone(),
        source: src.clone(),
    });
    apply_face_overrides(&mut styles);
    let _ = std::fs::remove_file(&not_a_font);

    assert!(
        styles[1].derived,
        "failed override must flip the style to derived"
    );
    assert_eq!(
        styles[1].list, styles[0].list,
        "failed override must re-derive the style list from the regular list"
    );
    assert!(
        Arc::ptr_eq(&styles[1].face.data, &face.data),
        "failed override must keep the regular face"
    );
    assert_eq!(
        (&styles[1].source.path, styles[1].source.index),
        (&src.path, src.index),
        "failed override must keep the regular face's source"
    );
}

#[test]
#[cfg(feature = "fontconfig")]
fn derived_style_sorts_around_the_regular_face_name() {
    // A font-file primary seeds the fontconfig sort with the loaded face's
    // family name. A derived style shares the regular list, so it must seed
    // with the *regular* face's name (foot sorts every derived slot around the
    // one names_regular[0] string), not its own slot's, whose family name can
    // differ; a custom font-* naming a file still seeds from its own face.
    // Stand in a face from another family for the styled slots, custom in the
    // bold slot and derived in the rest; self-skips when a face or its name is
    // missing, or the two names happen to agree.
    let Some(fc) = Fontconfig::new() else {
        return;
    };
    let (Some((mono_face, mono)), Some((sans_face, sans))) =
        (query_face(&fc, "monospace"), query_face(&fc, "sans-serif"))
    else {
        return;
    };
    let mono_name = family_name(&face_ref(&mono_face));
    let sans_name = family_name(&face_ref(&sans_face));
    if mono_name.is_none() || sans_name.is_none() || mono_name == sans_name {
        return;
    }
    let path_list = |src: &FaceSource| FontSpec {
        fonts: vec![FontEntry {
            family: Some(src.path.to_string_lossy().into_owned()),
            ..Default::default()
        }],
    };
    let (regular, custom) = (path_list(&mono), path_list(&sans));
    let styles: [StyleLoad; 4] = std::array::from_fn(|slot| {
        let (list, derived) = match slot {
            0 => (&regular, false),
            1 => (&custom, false),
            _ => (&regular, true),
        };
        let (face, source) = if slot == 0 {
            (mono_face.clone(), mono.clone())
        } else {
            (sans_face.clone(), sans.clone())
        };
        StyleLoad {
            slot,
            list: list.clone(),
            derived,
            face,
            source,
        }
    });
    assert_eq!(
        sort_seeds(&styles),
        [mono_name.clone(), sans_name, mono_name.clone(), mono_name],
        "derived styles seed from the regular face, a custom one from its own"
    );
}

#[test]
#[cfg(feature = "fontconfig")]
fn monospace_check_matches_font_spacing() {
    // foot's check_if_font_is_monospaced: equal a/i/l/M/W advances pass, a
    // proportional face trips the warning. Resolve both via fontconfig's
    // generic aliases; self-skips when a face is missing.
    let Some(fc) = Fontconfig::new() else {
        return;
    };
    let face_for = |name: &str| query_face(&fc, name).map(|(face, _)| face);
    if let Some(mono) = face_for("monospace") {
        assert!(
            check_if_font_is_monospaced(&mono),
            "the system monospace face must pass the check"
        );
    }
    if let Some(sans) = face_for("sans-serif") {
        // Guard against an exotic setup where the sans alias resolves to a
        // (near-)fixed-pitch face: only assert when 'i' and 'M' clearly differ
        // (> 10% of the 'M' advance, far above the check's whole-px rounding).
        let f = face_ref(&sans);
        let (i, m) = (f.charmap().map('i'), f.charmap().map('M'));
        let gm = f.glyph_metrics(&[]);
        if i != 0
            && m != 0
            && (gm.advance_width(i) - gm.advance_width(m)).abs() > gm.advance_width(m) * 0.1
        {
            assert!(
                !check_if_font_is_monospaced(&sans),
                "a proportional face must trip the warning"
            );
        }
    }
}

#[test]
fn cluster_over_a_color_base_keeps_every_subglyph() {
    // foot composites each glyph of a combining cluster on its own - a mono mark
    // tinted by the cell fg, a colour glyph by its own pixels (render.c).
    // Hypothesis used to pre-composite the cluster into ONE bitmap, which over a colour
    // base swallowed the mark. `cluster_glyph` returns the sub-glyphs separately
    // so each survives with its own placement and colour flag.
    //
    // Grinning face + COMBINING ENCLOSING KEYCAP, both of which a colour-emoji
    // font carries: the cluster resolves to that font, so the base is a colour
    // glyph - the case the merge lost the mark in - and the mark is a second
    // sub-glyph. Pre-compositing would return one. `wc` is an arbitrary cache key.
    //
    // NOTE: the mark cannot be a *mono* one here. A cluster is rasterised from a
    // single face (port.rst: cluster-single-face), and a colour base means that
    // face is a colour font, so every sub-glyph comes back colour. A mono mark
    // over a colour base needs per-mark fallback, which is that entry's subject.
    // Written the other way round - asserting a mono/colour mix - this test could
    // only ever skip.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    let chars = ['\u{1f600}', '\u{20e3}'];
    let Some(cluster) = font.cluster_glyph(0, &chars, false, false) else {
        return;
    };
    // No colour-emoji font installed: the cluster fell back to a text font and
    // says nothing about the regression.
    if !cluster.subs.iter().any(|g| g.color) {
        return;
    }
    // Counting the *inked* subs, not all of them: an inkless glyph is kept as an
    // empty sub carrying its advance (`rasterize_cluster`), so a bare length
    // could be met without either glyph surviving.
    let inked = cluster
        .subs
        .iter()
        .filter(|g| g.width > 0 && g.height > 0)
        .count();
    assert!(
        inked >= 2,
        "each glyph must stay its own sub-glyph, not merge into one bitmap ({inked} with a bitmap)"
    );
}

#[test]
fn cluster_guesses_script_and_direction_like_harfbuzz() {
    // foot leaves script/direction to HarfBuzz's hb_buffer_guess_segment_properties:
    // the first strong-script code point sets the run script (combining marks are
    // Inherited and joiners/selectors are Common, so they are skipped), and the
    // direction comes from that script. Hypothesis used to hardcode Latin/LTR.

    // A Latin base + combining acute (Inherited) stays Latin, LTR.
    assert_eq!(guess_script(&['e', '\u{0301}']), Script::Latin);
    assert!(!script_is_rtl(Script::Latin));

    // An Arabic base drives the run to Arabic, which is right-to-left.
    assert_eq!(guess_script(&['\u{0628}', '\u{064e}']), Script::Arabic);
    assert!(script_is_rtl(Script::Arabic));

    // A Devanagari base picks Devanagari (a complex but left-to-right script).
    assert_eq!(guess_script(&['\u{0915}', '\u{094d}']), Script::Devanagari);
    assert!(!script_is_rtl(Script::Devanagari));

    // Hebrew is RTL; Greek/Cyrillic are LTR.
    assert!(script_is_rtl(Script::Hebrew));
    assert!(!script_is_rtl(Script::Greek));
    assert!(!script_is_rtl(Script::Cyrillic));

    // With no strong-script code point, fall back to swash's Latin default.
    assert_eq!(guess_script(&['\u{0301}']), Script::Latin); // lone combining mark
    assert_eq!(guess_script(&['\u{200d}']), Script::Latin); // lone ZWJ

    // The ride-along code points foot's font_for_grapheme excludes from the
    // per-cluster coverage test (its `continue` branches).
    assert!(is_cluster_ignorable('\u{200d}')); // ZWJ
    assert!(is_cluster_ignorable('\u{fe0f}')); // emoji presentation selector
    assert!(is_cluster_ignorable('\u{fe0e}')); // text presentation selector
    assert!(!is_cluster_ignorable('a'));
    assert!(!is_cluster_ignorable('\u{0301}')); // a real mark must be covered
}

#[test]
fn emoji_presentation_from_the_vendored_table() {
    // The presentation each code point defaults to, straight out of fcft's
    // `emoji-data.txt`: a code point with `Emoji_Presentation` wants an emoji
    // font, a plain `Emoji` one wants a text font, and everything else - a mere
    // component, or nothing to do with emoji - imposes nothing.
    assert!(matches!(
        forced_presentation('\u{1f600}'), // grinning face: Emoji_Presentation
        Some(Presentation::Emoji)
    ));
    assert!(matches!(
        forced_presentation('\u{2764}'), // red heart: Emoji only
        Some(Presentation::Text)
    ));
    // fcft's own `test_emoji_compare` asserts this one is not emoji-presentation.
    assert!(matches!(
        forced_presentation('\u{263a}'), // white smiling face
        Some(Presentation::Text)
    ));
    assert!(forced_presentation('\u{1f3fb}').is_none()); // skin tone: component
    assert!(forced_presentation('#').is_none()); // Emoji, but also a component
    assert!(forced_presentation('a').is_none());

    // An emoji font is passed over for text presentation and vice versa.
    assert!(presentation_rejects(Presentation::Text, true));
    assert!(!presentation_rejects(Presentation::Text, false));
    assert!(presentation_rejects(Presentation::Emoji, false));
    assert!(!presentation_rejects(Presentation::Emoji, true));
}

#[test]
fn cluster_demand_steers_on_presentation() {
    // fcft's `font_for_grapheme` rejects a candidate whose emoji-ness disagrees
    // with the cluster's presentation. Only the candidate's langset decides that,
    // so the rule is testable without any font at all - which is the point of
    // reading the demand off the cluster rather than off each candidate.
    let demand_for = |chars: &[char]| ClusterDemand::of(chars);

    // A text-presentation code point turns away an emoji font, but only while the
    // filter is enforced - fcft's second pass takes what it can get.
    let text = demand_for(&['\u{263a}']); // white smiling face: text by default
    assert!(text.rejects(Some(true), true));
    assert!(!text.rejects(Some(false), true));
    assert!(!text.rejects(Some(true), false));

    // ...and an emoji-presentation one turns away a text font.
    let emoji = demand_for(&['\u{1f600}']);
    assert!(emoji.rejects(Some(false), true));
    assert!(!emoji.rejects(Some(true), true));
    assert!(!emoji.rejects(Some(false), false));

    // An explicit selector is honoured in BOTH passes: it asks for a presentation
    // outright rather than leaving the code point on its default.
    let as_emoji = demand_for(&['\u{263a}', '\u{fe0f}']);
    let as_text = demand_for(&['\u{1f600}', '\u{fe0e}']);
    assert!(as_emoji.rejects(Some(false), false));
    assert!(!as_emoji.rejects(Some(true), false));
    assert!(as_text.rejects(Some(true), false));
    assert!(!as_text.rejects(Some(false), false));

    // A selector overrides the code point's default rather than fighting it: the
    // pair above must not also carry the base's own (opposite) demand.
    assert!(!as_emoji.default.text);
    assert!(!as_text.default.emoji);

    // A cluster with no emoji code point demands nothing, so the enforced pass is
    // the only one worth running.
    let plain = demand_for(&['a', '\u{0301}']);
    assert!(!plain.default.any() && !plain.selector.any());
    assert!(!plain.rejects(Some(true), true) && !plain.rejects(None, true));

    // A component imposes nothing of its own; a null langset counts as a text
    // font, so an emoji demand rejects it.
    let skin_tone = demand_for(&['\u{1f3fb}']);
    assert!(!skin_tone.default.any());
    assert!(emoji.rejects(None, true));
}

#[test]
fn uncovered_code_point_renders_primary_notdef() {
    // fcft's tail when no font claims a code point: "use the primary font
    // anyway", which renders the primary's glyph 0 - the `.notdef` tofu box.
    // Hypothesis used to return `None` there, leaving the cell bare background.
    //
    // Built with an empty fallback tail so the chain is the primary alone - a
    // system font that happens to map the probe code point (to a possibly
    // blank glyph) can then never mask the tail under test.
    let Some(src) = default_family_source((None, None)) else {
        return;
    };
    let Some(face) = load_face_at(&src.path, src.index) else {
        return;
    };
    let fref = face_ref(&face);
    if fref.charmap().map('\u{e0002}') != 0 {
        return; // the primary itself covers the probe: nothing is uncovered.
    }
    // Self-skips when the primary's `.notdef` raster is empty (nothing to
    // observe then; foot draws the same empty bitmap).
    let mut ctx = ScaleContext::new();
    if rasterize_gid(&fref, &mut ctx, 24.0, 0, Synthetic::default()).is_none() {
        return;
    }
    let font = font_from_face(&face, &src, [false; 4], 24.0);
    assert!(
        font.glyph('\u{e0002}', false, false).raster.is_some(),
        "an uncovered code point must render the primary's .notdef, not blank"
    );
}

#[test]
#[cfg(feature = "fontconfig")]
fn path_loaded_colour_font_serves_vs16_cluster() {
    // A font configured by file PATH has no fontconfig pattern behind it, so
    // its emoji-font flag is derived by fontconfig's own und-zsye rule
    // (`covers_emoji_orthography`) - without that, the U+FE0F selector demand
    // folded the missing langset to "not an emoji font" and rejected the very
    // font the user configured, rendering the cluster mono from the text
    // primary.
    //
    // Locate the emoji font via fontconfig's generic "emoji" alias (self-skips
    // when none is installed). Fontconfig's own verdict for that file is the
    // ground truth the path classification must reproduce.
    let Some(fc) = Fontconfig::new() else {
        return;
    };
    let Some(src) = query_family(&fc, "emoji", (None, None)) else {
        return;
    };
    let Some(expected) = src.emoji_lang else {
        return; // a pattern with no FC_LANG at all: nothing to compare against.
    };
    let classified = classify_collection(&src.path);
    let Some(emoji_src) = classified[0].as_ref() else {
        return;
    };
    assert_eq!(
        emoji_src.emoji_lang,
        Some(expected),
        "path classification must match fontconfig's und-zsye verdict"
    );
    if !expected {
        return; // the alias resolved to a non-emoji font: no cluster to steer.
    }
    let Some(face) = load_face_at(&emoji_src.path, emoji_src.index) else {
        return;
    };
    // The assertion below observes the steering through glyph *colour*, so a
    // monochrome emoji font (correctly classified above) cannot serve it.
    let mut ctx = ScaleContext::new();
    let is_color = rasterize(
        &face_ref(&face),
        &mut ctx,
        24.0,
        '\u{2602}',
        Synthetic::default(),
    )
    .is_some_and(|g| g.color);
    if !is_color {
        return;
    }

    // UMBRELLA + VS-16: text presentation by default, emoji by selector - the
    // cluster must resolve to the path-loaded colour font, not the primary.
    let spec = FontSpec {
        fonts: vec![
            FontEntry::default(),
            FontEntry {
                family: Some(src.path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        ],
    };
    let Ok(font) = Font::load(&spec, 24.0) else {
        return;
    };
    let chars = ['\u{2602}', '\u{fe0f}'];
    let cluster = font
        .cluster_glyph(0, &chars, false, false)
        .expect("the VS16 cluster must rasterize");
    assert!(
        cluster.subs.iter().any(|g| g.color),
        "the VS16 cluster must render from the colour emoji font"
    );
}

#[test]
fn cluster_keeps_an_inkless_base_so_the_mark_lands_on_it() {
    // fcft hands foot a zero-sized glyph for a blank code point with its advance
    // intact (`glyph_for_index`), and foot's pen moves past it like any other.
    // Dropping it here would lose that advance and draw the mark a cell to the
    // left; a space carrying a combining accent is the case that shows it.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    // The premise is that the space is inkless in this font (`glyph` answers
    // `None` for a blank raster). A font that inks it has nothing to stand in for.
    if font.glyph(' ', false, false).raster.is_some() {
        return;
    }
    let Some(cluster) = font.cluster_glyph(0, &[' ', '\u{0301}'], false, false) else {
        return;
    };
    assert_eq!(
        cluster.subs.len(),
        2,
        "the inkless base must stay a sub-glyph, carrying its advance"
    );
    let base = &cluster.subs[0];
    assert_eq!(base.width, 0, "the space rasterizes to no bitmap");
    assert!(base.advance > 0, "the pen must still move past it");
}

#[test]
fn cluster_base_uses_fallback_chain() {
    // A combining cluster whose base character lives only in a fallback font (not
    // the primary family) must shape in that fallback font - the same one the
    // single-glyph path resolves - rather than rendering the primary's .notdef.
    // (cluster-path-no-system-fallback.) Self-skips without a covering fallback.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 24.0) else {
        return;
    };
    let base = '\u{65e5}'; // CJK 'day', absent from a Latin primary family.
    // The standalone glyph resolves through the fallback chain; capture its
    // exact bitmap. Skip if this environment has no covering CJK font.
    let (sw, sh, sdata) = {
        let Some(standalone) = &font.glyph(base, false, false).raster else {
            return;
        };
        (standalone.width, standalone.height, standalone.data.clone())
    };
    // The cluster: the CJK base + COMBINING ACUTE (a mark; keeps it a cluster).
    let chars = [base, '\u{0301}'];
    let Some(cluster) = font.cluster_glyph(0, &chars, false, false) else {
        return;
    };
    // `rasterize` and the cluster path share `rasterize_gid`, so a base resolved
    // via the fallback chain produces a bitmap identical to the standalone glyph.
    // A primary `.notdef` box (the pre-fix behaviour) would not match it.
    assert!(
        cluster
            .subs
            .iter()
            .any(|g| g.width == sw && g.height == sh && g.data == sdata),
        "cluster base must render via the fallback chain, not the primary .notdef"
    );
}

#[test]
fn set_pixel_size_scales_metrics() {
    // Skip gracefully if no system font is present (as the render tests do).
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let cell_size = |font: &Font| (font.metrics.cell_width, font.metrics.cell_height);
    let (w1, h1) = cell_size(&font);

    font.set_pixel_size(32.0, 1.0);
    let (w2, h2) = cell_size(&font);

    // Doubling the pixel size roughly doubles the cell box (+/-1px rounding).
    // The width only while it is the font's own: `letter-spacing` adds a fixed
    // width sized from the display scale rather than the pixel size
    // (`compute_metrics`), so it does not follow a font resized under it. A
    // configured `line-height` does follow, zoomed with the font as foot's
    // `term_line_height_update` zooms it, so the height doubles either way.
    let cfg = crate::defaults::resolve();
    if cfg.letter_spacing.is_none() {
        assert!((w2 - w1 * 2).abs() <= 1, "cell_width {w1} -> {w2}");
    }
    assert!((h2 - h1 * 2).abs() <= 1, "cell_height {h1} -> {h2}");

    // A no-op set (same size) leaves metrics untouched.
    font.set_pixel_size(32.0, 1.0);
    assert_eq!(cell_size(&font), (w2, h2));
}

#[test]
fn decoration_metrics_match_fcft_layout() {
    // The underline/strikeout metrics are ported from fcft's
    // underline_strikeout_metrics + foot's render offsets: distinct
    // underline vs strikeout thicknesses, the underline clamped into the cell at
    // the bottom only, and the strikeout sitting above the underline (through the
    // glyph middle). Exact values are font-specific; assert the structural
    // invariants that hold for any sane monospace face.
    //
    // Every face, not just the regular one: each carries its own metrics (foot
    // reads the cell face's), so each has to be laid out sanely against the one
    // shared baseline.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    // The emphasis faces only while they are derived from the regular list: a
    // configured `font-bold` (and friends) carries its own size, and a face sized
    // away from the cell box it draws in breaks these bounds *by design* - a
    // `config/user.rs` that sets one must not fail the suite.
    let cfg = crate::defaults::resolve();
    let derived_only =
        cfg.font_bold.is_none() && cfg.font_italic.is_none() && cfg.font_bold_italic.is_none();
    let faces: &[(bool, bool)] = if derived_only {
        &[(false, false), (true, false), (false, true), (true, true)]
    } else {
        &[(false, false)]
    };
    for &(bold, italic) in faces {
        let d = font.decorations(bold, italic);
        let face = format!("bold={bold} italic={italic}");
        assert!(
            d.font_underline_thickness >= 1 && d.underline_thickness >= 1,
            "underline thicknesses must be at least 1px on {face} (font_under={}, under={})",
            d.font_underline_thickness,
            d.underline_thickness
        );
        // `underline_offset` is foot's unclamped offset - the bottom clamp belongs
        // to each draw site, and is covered by `underline_is_clamped_into_the_cell`.
        // The underline sits at/below the baseline; the strikeout sits above it.
        assert!(
            d.underline_offset >= font.metrics.baseline,
            "underline (y={}) should be at or below the baseline ({}) on {face}",
            d.underline_offset,
            font.metrics.baseline
        );
        assert!(
            d.strikethrough_y < d.underline_offset,
            "strikeout (y={}) must sit above the underline (y={}) on {face}",
            d.strikethrough_y,
            d.underline_offset
        );
        // The band the strikeout paints, skipped when `strikeout-thickness` is set:
        // the override is neither floored nor capped (foot draws nothing for a
        // zero) and `strikeout_recentre` moves the row with the weight, so a set
        // one can round the band away or lift it off the cell top *by design* - a
        // `config/user.rs` that sets it must not fail the suite.
        //
        // That the whole band clears the baseline - the strikeout crosses the
        // glyph, not the text's foot - is what pins `os2_strikeout`'s `(position,
        // size)` order: reading the pair the other way round takes the strikeout's
        // row from its weight and vice versa, which the bounds above let past.
        // Verified to hold for every installed font at 8-48px.
        if STRIKEOUT_THICKNESS.is_none() {
            let band = d.strikethrough_y..d.strikethrough_y + d.strikethrough_thickness;
            assert!(
                !band.is_empty() && band.start > 0,
                "strikeout band ({band:?}) must be a line below the cell top on {face}"
            );
            assert!(
                band.end <= font.metrics.baseline,
                "strikeout band ({band:?}) must clear the baseline ({}) on {face}",
                font.metrics.baseline
            );
        }
    }
    // At the default line height with no vertical letter offset the descent hugs
    // the cell bottom, so the font descent and `cell_height - baseline` coincide.
    // Worth pinning: that coincidence is what let the beam cursor derive its
    // height from the cell box for so long without visibly diverging from foot,
    // which sizes it from the font (`draw_beam_cursor`). Guarded on the defaults
    // because either override breaks the equality *by design* - a `config/user.rs`
    // that sets one must not fail the suite.
    if LINE_HEIGHT.is_none() && V_LETTER_OFFSET.is_none() {
        assert_eq!(
            font.metrics.descent,
            font.metrics.cell_height - font.metrics.baseline,
            "the default cell box puts the descent flush with the cell bottom"
        );
    }
}

#[test]
fn line_metrics_matches_fcft_truncation_and_floor() {
    // `trunc` towards zero, not a floor. The underline position is *negative*
    // (fcft's own estimate is `-2 * thickness`, below the baseline), which is
    // exactly where the two disagree - a floor would drop the line a pixel
    // further, and a positive-only check would pass either way.
    assert_eq!(line_metrics(-2.0, 1.0), (-1, 1));
    // Half the thickness is *added*, moving the centre up to the line's top; a
    // subtraction would give 2 here.
    assert_eq!(line_metrics(3.0, 2.0), (4, 2));
    // A hairline still gets a whole pixel: fcft floors before rounding, so the
    // thickness cannot round away to nothing.
    assert_eq!(line_metrics(0.0, 0.2), (0, 1));
    // Rounding is half away from zero, as C's `round` is.
    assert_eq!(line_metrics(0.0, 2.5), (1, 3));
}

#[test]
fn ft_underline_position_shifts_to_the_stroke_centre() {
    // `post` values read out of FreeType itself, each against the
    // `face->underline_position` it derived from them. Skipping the shift leaves
    // the underline half a stroke high, which is a whole row once a stroke rounds
    // to a pixel.
    //
    // Helvetica's stroke is the odd one, where the halving truncates: a float
    // `/ 2.0` would put it at -305.5. An odd stroke is also the only case where
    // the shift does not simply cancel against the one `line_metrics` applies.
    for (name, position, thickness, centred) in [
        ("Noto Sans Mono", -100.0, 50.0, -125.0),
        ("Topaz NG Code", -75.0, 50.0, -100.0),
        ("DejaVu Sans Mono", -40.0, 90.0, -85.0),
        ("Liberation Mono", -393.0, 84.0, -435.0),
        ("Helvetica", -255.0, 101.0, -305.0),
    ] {
        assert_eq!(
            ft_underline_position(position, thickness),
            centred,
            "{name}"
        );
    }
}

#[test]
fn ft_scale_matches_freetypes_fixed_point() {
    // `y_scale` values read out of FreeType itself, for a upem-1000 face.
    //
    // `FT_Set_Char_Size` asks for px * 64, so 40 px is 2560 and
    // `FT_DivFix(2560, 1000)` gives 167772/65536 - a hair under the exact 2.56.
    assert_eq!(FtScale::at(40.0, 1000).0, 167_772);
    // `FT_DivFix` rounds rather than truncates: 25 px gives 104858, where
    // truncating would give 104857.
    assert_eq!(FtScale::at(25.0, 1000).0, 104_858);
    // The size reaches FreeType in 26.6, not whole pixels - which is why fcft
    // calls `FT_Set_Char_Size` at 72 dpi rather than `FT_Set_Pixel_Sizes` ("this
    // _does_ make a difference"). A 14 pt face at 96 dpi is 18.67 px, and
    // rounding it down to 18 first would scale everything about 4% small.
    assert_eq!(FtScale::at(14.0 * 96.0 / 72.0, 1000).0, 78_250);
}

#[test]
fn ft_scale_quantization_moves_the_line_a_whole_row() {
    // Topaz NG Code at 40 px: upem 1000, a 50-unit stroke, and a
    // `face->underline_position` of -100 (FreeType's value, already centred -
    // its `post` reads -75). The quantized scale drops the centre just short of
    // -3, and real FreeType does put the line at -2 for this face, thickness 2.
    let ft_scale = FtScale::at(40.0, 1000);
    assert_eq!(
        line_metrics(ft_scale.px(-100.0), ft_scale.px(50.0)),
        (-2, 2)
    );

    // Scaling by the exact ratio instead - what Hypothesis did before this was a port
    // of FreeType's fixed point - truncates a row lower. The two disagree only
    // where the exact centre is a whole number, so a font that happens to land
    // off the grid would pass either way.
    let exact = 40.0 / 1000.0;
    assert_eq!(line_metrics(-100.0 * exact, 50.0 * exact), (-3, 2));

    // The rounding in `FT_DivFix` is its own row: at 25 px, truncating `y_scale`
    // to 104857 puts a -260 / 40 underline at -5 instead of -6.
    let ft_scale = FtScale::at(25.0, 1000);
    assert_eq!(
        line_metrics(ft_scale.px(-260.0), ft_scale.px(40.0)),
        (-6, 1)
    );
}

#[test]
fn ft_ceil_px_matches_freetype_size_metrics() {
    // Values read out of FreeType itself (a C program sizing the face exactly as
    // fcft does, then printing `size->metrics`), for Topaz NG Code: upem 1000,
    // ascender 818, descender -182. Both come out a whole pixel, which is why
    // fcft's estimates never see a fraction. The descent goes in and comes out
    // positive - swash reports it positive-down, where FreeType prints -3.0.
    //
    // 32 px is the case that pins the rounding direction: the unrounded ascent
    // there is 26.17, so a `round` would give 26 where `FT_PIX_CEIL` gives 27.
    for (px, ascent, descent) in [(12.0, 10, 3), (32.0, 27, 6)] {
        let ft_scale = FtScale::at(px, 1000);
        assert_eq!(ft_scale.ceil_px(818.0), ascent);
        assert_eq!(ft_scale.ceil_px(182.0), descent);
    }

    // `FT_MulFix` rounds to a 26.6 pixel before the ceil, and dropping that would
    // cost a whole pixel wherever the two straddle a pixel edge: an 813-unit
    // ascender at 16 px is 13.008 px, which ceils to 14 - but truncating to 26.6
    // first lands it flat on 13.
    assert_eq!(FtScale::at(16.0, 1000).ceil_px(813.0), 14);
}

#[test]
fn strikeout_recentre_matches_foot_across_the_domain() {
    // foot's `draw_strikeout` expression, transcribed, then swept over both
    // thicknesses. The halving is float division rounded half away from zero: an
    // integer `/ 2` would agree on every even thickness and diverge on every odd
    // one (1 rounds to 1, not 0), which a single spot check could easily miss.
    let foot = |position: i32, font_thickness: i32, thickness: i32| {
        position - (f64::from(font_thickness) / 2.0).round() as i32
            + (f64::from(thickness) / 2.0).round() as i32
    };
    for position in [0, 7] {
        for font_thickness in 1..=16 {
            for thickness in 0..=16 {
                assert_eq!(
                    strikeout_recentre(position, font_thickness, thickness),
                    foot(position, font_thickness, thickness),
                    "pos={position} font={font_thickness} thickness={thickness}"
                );
            }
            // foot takes `font->strikeout.position` bare when the option is unset.
            // Hypothesis drops that branch, so the identity has to hold exactly.
            assert_eq!(
                strikeout_recentre(position, font_thickness, font_thickness),
                position,
                "the unset path must not move the line (font={font_thickness})"
            );
        }
    }
}

#[test]
fn ft_line_advance_includes_the_line_gap() {
    // Values read out of FreeType itself, against the `face->height` it derived
    // from them. Noto Sans Mono asks for no line gap; OCR-A Std asks for 200
    // units of one - and only a small minority of installed faces ask at all, so
    // a spot check on whatever font is to hand would very likely miss a dropped
    // gap. `ft_round_px_matches_freetype_size_metrics` carries what it costs.
    assert_eq!(ft_line_advance(1069.0, 293.0, 0.0), 1362.0);
    assert_eq!(ft_line_advance(778.0, 222.0, 200.0), 1200.0);
}

#[test]
fn ft_round_px_matches_freetype_size_metrics() {
    // `face->height` values read out of FreeType itself, against the whole pixels
    // it grid-fits them to. FreeType ROUNDS the height and the max advance, where
    // it ceils the ascender and floors the descender.
    //
    // The two Noto Sans Mono sizes are what pin that: 12 px separates the round
    // from a ceil (16 px against 17), 16 px from a floor (22 against 21).
    for (px, units, height) in [
        (12.0, 1362.0, 16),
        (16.0, 1362.0, 22),
        (40.0, 1362.0, 54),
        // OCR-A Std, whose 1200 units include 200 of line gap. Drop the gap and
        // this is 16, which `cell_box` then loses to the 17 of the ascent and
        // descent - a cell two pixels short.
        (16.0, 1200.0, 19),
    ] {
        assert_eq!(FtScale::at(px, 1000).round_px(units), height);
    }
    // The cell width's max-advance fallback takes the same path.
    assert_eq!(FtScale::at(16.0, 1000).round_px(1800.0), 29);
}

#[test]
fn compute_metrics_matches_freetypes_grid_fit_over_a_size_sweep() {
    // `face_cell_box_*` pins which grid-fit goes with which metric on synthetic
    // units; this pins that `compute_metrics` reaches it with the primary's own
    // size and the face's real metrics, at every size a scale change can pick.
    //
    // The expectation is FreeType's rules spelled out rather than the helpers
    // called back, since it is the wiring under test and not the arithmetic. It
    // has to sweep sizes: at any single size the ceil and the round often agree,
    // so `discriminating` fails the test rather than letting it pass on a font or
    // range where they never part.
    if LINE_HEIGHT.is_some() || V_LETTER_OFFSET.is_some() {
        return;
    }
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let m = font.with_raster(|r| face_ref(&r.fallback[0].at(0).face).metrics(&[]));
    let (upem, ascent, descent, advance) = (
        m.units_per_em,
        m.ascent,
        m.descent,
        ft_line_advance(m.ascent, m.descent, m.leading),
    );
    let mut discriminating = 0;
    for i in 0..81 {
        let px = (i as f32).mul_add(0.5, 8.0);
        font.set_pixel_size(px, 1.0);
        let upem = i64::from(upem);
        let y_scale = ((((px * 64.0) as i64) << 16) + upem / 2) / upem;
        let mul_fix = |units: f32| (units as i64 * y_scale + 0x8000) >> 16;
        // FreeType ceils the ascender and floors the descender - the same fit
        // away from zero on swash's positive one - and rounds the line advance.
        let ceil = |units: f32| (((mul_fix(units) + 63) & !63) / 64) as i32;
        let round = |units: f32| (((mul_fix(units) + 32) & !63) / 64) as i32;
        if ceil(ascent) != round(ascent) && ceil(advance) != round(advance) {
            discriminating += 1;
        }
        let (a, d, h) = (ceil(ascent), ceil(descent), round(advance));
        let got = font.metrics;
        assert_eq!((got.ascent, got.descent), (a, d), "at {px} px");
        assert_eq!(got.cell_height, h.max(a + d).max(1), "at {px} px");
        assert_eq!(got.baseline, got.cell_height - d, "at {px} px");
    }
    assert!(
        discriminating > 0,
        "no size in the sweep separates a ceil from a round, so a swapped pair \
         would have passed"
    );
}

#[test]
fn face_cell_box_rounds_the_line_advance_the_glyph_box_ceils() {
    // OCR-A Std at 16 px, from FreeType: upem 1000, 778 / 222, and 200 units of
    // line gap. The gap is what makes the advance win the reconciliation, and
    // that is the only way to see it wired to `round_px` - with no gap the
    // separately-ceiled glyph box covers the advance whichever fit it got.
    let ft = FtScale::at(16.0, 1000);
    assert_eq!(
        face_cell_box(ft, 778.0, 222.0, 200.0),
        CellBox {
            ascent: 13,
            descent: 4,
            cell_height: 19,
            baseline: 15
        }
    );
    // Ceiling the advance instead reaches 20, a pixel taller than foot's cell.
    assert_eq!(ft.round_px(1200.0), 19);
    assert_eq!(ft.ceil_px(1200.0), 20);

    // Without the gap the glyph box wins at 17 and both fits agree, which is the
    // case a real monospace face almost always presents.
    assert_eq!(
        face_cell_box(ft, 778.0, 222.0, 0.0),
        CellBox {
            ascent: 13,
            descent: 4,
            cell_height: 17,
            baseline: 13
        }
    );
}

#[test]
fn cell_box_composes_from_separately_rounded_metrics() {
    // foot's `term_set_fonts` / `term_font_baseline` at the default line height:
    // cell_height = max(height, ascent + descent), baseline = cell_height -
    // descent. FreeType grid-fits the three independently, so they can disagree
    // and the max is what reconciles them.

    // Nothing to reconcile: cell = ascent + descent, baseline = ascent.
    assert_eq!(cell_box(12, 4, 16), (16, 12));

    // The glyph box wins. FreeType ceils an 11.3 ascent to 12 and a 2.5 descent
    // to 3, but *rounds* their 13.8 sum to 14 - so `height` alone would leave the
    // cell a pixel short of the box it has to hold. baseline = 15 - 3, descent
    // hugging the bottom.
    assert_eq!(cell_box(12, 3, 14), (15, 12));

    // A line gap makes `height` win instead, and it sits ABOVE the glyph: the
    // descent still hugs the cell bottom, so the gap lands over the ascent.
    let (h, b) = cell_box(12, 3, 17);
    assert_eq!((h, b), (17, 14));
    assert_eq!(h - b, 3);

    // Degenerate metrics still yield a positive cell.
    assert_eq!(cell_box(0, 0, 0), (1, 1));

    // A crafted font's positive descender (swash negates it) makes `descent`
    // negative; the baseline subtraction must saturate rather than panic.
    assert_eq!(cell_box(1, i32::MIN + 1, 0).0, 1);
}

#[test]
fn set_pixel_size_fractional_yields_integer_cell_metrics() {
    // Fractional scaling rasterises at a non-integer device px size (e.g.
    // 17 x 1.5 = 25.5px). The cell box must still be whole device pixels (the
    // grid math is integer) and well-formed (baseline within the cell). The
    // metric fields are `i32`, so "integer" is by construction; assert they stay
    // positive and consistent at a fractional input size.
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    font.set_pixel_size(25.5, 1.0);
    let got = font.metrics;
    assert!(got.cell_width >= 1, "cell_width must be a positive integer");
    assert!(
        got.cell_height >= 1,
        "cell_height must be a positive integer"
    );
    // The baseline sits inside the cell only while the cell is the font's own
    // height. foot's `term_font_baseline` centres the glyph box in a configured
    // `line-height` with no clamp, so a line height shorter than the font puts
    // the baseline past the cell bottom and crops the glyphs - by design, and
    // Hypothesis matches it.
    if crate::defaults::resolve().line_height.is_none() {
        assert!(
            got.baseline >= 0 && got.baseline <= got.cell_height,
            "baseline {} must lie within the cell height {}",
            got.baseline,
            got.cell_height
        );
    }
}

#[test]
fn classify_collection_absolutizes_path() {
    // A file-path font is stored absolute, so a lazily loaded fallback still
    // opens after Pty::spawn chdir's the process to "/". Symlinks must *not*
    // be resolved: the stored path re-resolves per open, so retargeting a
    // symlinked font mid-session keeps working.
    let dir = Path::new("target").join(format!("strs_font_abs_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join("f.ttf");
    if std::fs::write(&file, b"not-a-real-font").is_err() {
        return; // unwritable dir (cwd is the crate root under cargo test)
    }
    let canonical = std::fs::canonicalize(&file).expect("canonicalize");
    // `file` is relative to the cwd; classification must store it absolute.
    let sources = classify_collection(&file);
    let stored = sources[0]
        .as_ref()
        .expect("regular slot filled")
        .path
        .clone();
    let stored_resolved = std::fs::canonicalize(&stored);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(stored.is_absolute(), "stored font path must be absolute");
    assert_eq!(
        stored_resolved.expect("stored path resolves"),
        canonical,
        "stored path must still point at the same file"
    );
}

#[cfg(not(feature = "fontconfig"))]
#[test]
fn font_dir_scan_skips_symlink_cycles() {
    // A directory-symlink cycle under the scan root must not recurse forever.
    let root = std::env::temp_dir().join(format!("strs_font_cycle_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("real.ttf"), b"x").expect("write font");
    // A symlink pointing back at the root: descending it would loop forever.
    if std::os::unix::fs::symlink(&root, root.join("loop")).is_err() {
        let _ = std::fs::remove_dir_all(&root);
        return; // no symlink support
    }
    let mut out = Vec::new();
    collect_font_files(&root, &mut out); // must return, not stack-overflow
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        out.iter().any(|p| p.ends_with("real.ttf")),
        "the real font is still collected"
    );
}

#[cfg(not(feature = "fontconfig"))]
#[test]
fn font_dir_scan_follows_dir_symlinks() {
    // A plain (acyclic) directory symlink is followed, matching fontconfig;
    // only revisiting an already-scanned directory is skipped.
    let base = std::env::temp_dir().join(format!("strs_font_dirlink_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let target = base.join("target");
    std::fs::create_dir_all(&root).expect("mkdir root");
    std::fs::create_dir_all(&target).expect("mkdir target");
    std::fs::write(target.join("linked.ttf"), b"x").expect("write font");
    if std::os::unix::fs::symlink(&target, root.join("link")).is_err() {
        let _ = std::fs::remove_dir_all(&base);
        return; // no symlink support
    }
    let mut out = Vec::new();
    collect_font_files(&root, &mut out);
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        out.iter().any(|p| p.ends_with("linked.ttf")),
        "a font behind a directory symlink is collected"
    );
}

/// A [`GlyphView`] answers what the font answers, and lets go of what it holds
/// when the font's caches are emptied under it.
///
/// The second half is what makes the view safe to keep across a zoom: the pool's
/// views live as long as the window, where `set_pixel_size` re-fills the font's
/// caches at the new size (`Font::cache_generation`).
#[test]
fn glyph_view_answers_as_the_font_does() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let mut view = GlyphView::new();
    // The size of 'M' as the font gives it, and as the view gives it.
    let measure = |glyph: &CachedGlyph| {
        (
            glyph.cols,
            glyph
                .raster
                .as_ref()
                .map(|g| (g.width, g.height, g.left, g.top)),
        )
    };
    let small = measure(&font.glyph('M', false, false));
    assert_eq!(
        measure(view.glyph(&font, 'M', false, false)),
        small,
        "the view must answer what the font answers"
    );
    // A second lookup comes from the view itself; same answer.
    assert_eq!(measure(view.glyph(&font, 'M', false, false)), small);

    // Double the pixel size: the font empties its caches, so the view must drop
    // the 16 px glyph rather than hand it back at 32 px.
    font.set_pixel_size(32.0, 1.0);
    let large = measure(&font.glyph('M', false, false));
    assert!(
        small.1.is_some(),
        "'M' must rasterize for this to test anything"
    );
    assert_ne!(small, large, "the two sizes must differ");
    assert_eq!(
        measure(view.glyph(&font, 'M', false, false)),
        large,
        "the view must drop entries the font has emptied"
    );

    // A cluster, through the other cache. `\u{0301}` is COMBINING ACUTE ACCENT;
    // the key is arbitrary, since a view keys clusters exactly as the font does.
    let chars = ['e', '\u{0301}'];
    // The sub-glyph rasters, not their count, which is the same at every size.
    let subs = |cluster: Option<&ClusterGlyph>| {
        cluster.map(|c| {
            c.subs
                .iter()
                .map(|g| (g.width, g.height, g.left, g.top))
                .collect::<Vec<_>>()
        })
    };
    // Asked of the font *first*. The view's own lookup fills the font's cache on
    // its way through, so a font lookup after it would answer out of what the
    // view just put there - the assertion would hold however wrong the view was.
    let at_32 = subs(font.cluster_glyph(0, &chars, false, false).as_deref());
    assert_eq!(
        subs(view.cluster_glyph(&font, 0, &chars, false, false)),
        at_32,
        "the view must answer clusters as the font does"
    );
    // A second lookup comes from the view itself; same answer.
    assert_eq!(
        subs(view.cluster_glyph(&font, 0, &chars, false, false)),
        at_32
    );

    // And a cluster held across a re-fill goes the way a glyph does. Back to
    // 16 px, where the view is holding the 32 px shaping under the same key.
    font.set_pixel_size(16.0, 1.0);
    let at_16 = subs(font.cluster_glyph(0, &chars, false, false).as_deref());
    if at_32.as_ref().is_some_and(|s| !s.is_empty()) {
        assert_ne!(at_16, at_32, "the two sizes must differ");
    }
    assert_eq!(
        subs(view.cluster_glyph(&font, 0, &chars, false, false)),
        at_16,
        "the view must drop clusters the font has emptied"
    );
}

// Cache policy measurements: what the wholesale clear (`Font::glyph`) costs.
// `#[ignore]`d - the numbers are the point, and they need a release build.
//
//   cargo test --release glyph_cache_ -- --ignored --nocapture --test-threads=1

/// Every distinct entry a measurement was handed. One rasterization allocates
/// one `Arc`, so distinct pointers count rasterizations exactly. Held rather than
/// just addressed: a dropped entry would let the allocator reuse its address.
#[derive(Default)]
struct Rasterized {
    held: Vec<Arc<CachedGlyph>>,
    seen: std::collections::HashSet<usize>,
}

impl Rasterized {
    fn record(&mut self, entry: &Arc<CachedGlyph>) {
        if self.seen.insert(Arc::as_ptr(entry) as usize) {
            self.held.push(Arc::clone(entry));
        }
    }

    /// What several threads were handed between them, still held.
    fn merge(records: Vec<Self>) -> Self {
        let mut all = Self::default();
        for one in records {
            for entry in one.held {
                all.record(&entry);
            }
        }
        all
    }

    fn count(&self) -> usize {
        self.seen.len()
    }

    fn bytes(&self) -> usize {
        self.held
            .iter()
            .map(|entry| entry.raster.as_ref().map_or(0, |raster| raster.data.len()))
            .sum()
    }
}

/// `count` code points from `start`, skipping non-scalar values.
fn keys_from(start: u32, count: usize) -> Vec<char> {
    (start..).filter_map(char::from_u32).take(count).collect()
}

/// CJK ideographs from U+4E00: covered whole here, so up to twenty thousand
/// keys without a repeat or a `.notdef`.
fn cjk_keys(count: usize) -> Vec<char> {
    keys_from(0x4e00, count)
}

/// One render thread: `passes` over `keys` through its own view, holding every
/// distinct entry it is handed.
fn view_passes(font: &Font, keys: &[char], passes: usize) -> Rasterized {
    let mut view = GlyphView::new();
    let mut seen = Rasterized::default();
    for _ in 0..passes {
        for &ch in keys {
            view.glyph(font, ch, false, false);
            seen.record(&view.cache[&(ch, face_index(false, false) as u8)]);
        }
    }
    seen
}

#[test]
fn the_glyph_caches_clear_at_a_cap_the_grid_sets() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    // Junk the table to `n`, take one miss, report what is left. Junk keys are
    // ones the miss never asks for, so what it leaves shows the policy alone;
    // rasterizing this many for real would take a second.
    let after_glyph_miss = |font: &Font, n: usize| {
        {
            let cache = &mut *cache_write(&font.cache);
            cache.clear();
            for ch in cjk_keys(n) {
                let glyph = Arc::new(CachedGlyph {
                    cols: 1,
                    raster: None,
                });
                cache.insert((ch, 0), glyph);
            }
        }
        font.glyph('A', false, false);
        cache_read(&font.cache).len()
    };
    let after_cluster_miss = |font: &Font, n: usize| {
        {
            let cache = &mut *cache_write(&font.cluster_cache);
            cache.clear();
            for wc in 0..n as u32 {
                cache.insert((wc, 0), None);
            }
        }
        font.cluster_glyph(u32::MAX, &['a', '\u{0301}'], false, false);
        cache_read(&font.cluster_cache).len()
    };

    let (floor, cluster_floor) = (Font::GLYPH_CACHE_FLOOR, Font::CLUSTER_CACHE_FLOOR);
    // Doubled, 1500 is still under the glyph floor but past the cluster one, so
    // one grid leaves the two tables on different numbers.
    font.set_grid_cells(1500);
    assert_eq!(font.glyph_cap, floor);
    assert_eq!(font.cluster_cap, 3000);

    // Each table past its own cap, under a grid neither is sized by yet.
    font.set_grid_cells(0);
    assert_eq!(after_glyph_miss(&font, floor + 1), 1, "past the cap, clear");
    assert_eq!(
        after_cluster_miss(&font, cluster_floor + 1),
        1,
        "on its own cap"
    );

    // Under a grid that could show either table whole: no clear, so each miss
    // leaves what was there plus itself.
    font.set_grid_cells(floor);
    assert_eq!(font.glyph_cap, floor * 2);
    assert_eq!(
        after_glyph_miss(&font, floor + 1),
        floor + 2,
        "a grid-sized cap holds what the floor cannot"
    );
    assert_eq!(
        after_cluster_miss(&font, cluster_floor + 1),
        cluster_floor + 2,
        "clusters follow the grid as glyphs do"
    );
}
#[test]
#[ignore = "measurement: bytes per entry, printed rather than asserted"]
fn glyph_cache_bytes_grow_with_size_and_colour() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let sets = [
        ("latin", keys_from(0x21, 94)),
        ("cjk", cjk_keys(128)),
        ("emoji", keys_from(0x1f600, 80)),
    ];
    // Only the latin means are asserted on, so only those are kept.
    let mut latin = Vec::new();
    println!("  px  set    drawn colour  bytes/glyph  4096 of them");
    for (px, scale) in [(16.0_f32, 1.0_f32), (32.0, 2.0)] {
        font.set_pixel_size(px, scale);
        for (name, keys) in &sets {
            let (mut drawn, mut colour, mut bytes) = (0usize, 0usize, 0usize);
            for &ch in keys {
                if let Some(raster) = &font.glyph(ch, false, false).raster {
                    drawn += 1;
                    colour += usize::from(raster.color);
                    bytes += raster.data.len();
                }
            }
            let mean = bytes.checked_div(drawn).unwrap_or(0);
            let full = (mean * Font::GLYPH_CACHE_FLOOR) as f64 / 1e6;
            println!("{px:4.0}  {name:6} {drawn:5} {colour:6}  {mean:11}  {full:9.1} MB");
            if *name == "latin" {
                latin.push(mean);
            }
        }
    }
    // A 32 px face draws more coverage than a 16 px one, whatever the font.
    assert!(latin[1] > latin[0], "32 px latin must outweigh 16 px latin");
}

#[test]
#[ignore = "measurement: what a wholesale clear costs, printed rather than asserted"]
fn glyph_cache_overflow_rasterizes_the_working_set_again() {
    const PASSES: u32 = 4;
    let floor = Font::GLYPH_CACHE_FLOOR;
    // The floor with a set that fits, the floor with one that does not, and that
    // set under a grid sized to show it.
    for (count, cells) in [
        (floor - 128, 0),
        (floor + 128, 0),
        (floor + 128, floor + 128),
    ] {
        let keys = cjk_keys(count);
        // A font per case, so the passes start from a filled cache and nothing
        // else.
        let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
            return;
        };
        font.set_grid_cells(cells);
        for &ch in &keys {
            font.glyph(ch, false, false);
        }
        let start = std::time::Instant::now();
        for _ in 0..PASSES {
            for &ch in &keys {
                font.glyph(ch, false, false);
            }
        }
        let each = start.elapsed() / PASSES;
        // Counted separately: recording is a hash probe per key, the whole cost
        // of a pass that only hits.
        let mut seen = Rasterized::default();
        for _ in 0..PASSES {
            for &ch in &keys {
                seen.record(&font.glyph(ch, false, false));
            }
        }
        let (rasterized, over) = (seen.count(), count > font.glyph_cap);
        let side = if over { "over" } else { "under" };
        println!(
            "{count} keys, {side} a cap of {}: {each:?}/pass, {rasterized} rasterizations over {PASSES} passes",
            font.glyph_cap,
        );
        if over {
            assert!(rasterized > count, "a clear must cost a re-rasterization");
        } else {
            assert_eq!(
                rasterized, count,
                "under the cap nothing is rasterized twice"
            );
        }
    }
}

#[test]
#[ignore = "measurement: what a clear costs a screen that is holding still"]
fn glyph_cache_overflow_costs_a_stable_screen_its_whole_working_set() {
    // The case a terminal meets: a still screen with new code points trickling
    // past it. Every clear takes the stable set with it.
    const PASSES: usize = 20;
    // Cost per new key is stable / (cap - stable), which runs away as the two
    // meet. First three: the floor alone. Last two: one stable screen against a
    // cap of one screen and of two - `cells` is halved for the first, the rule
    // being unable to produce a one-screen cap, so that row is its counterfactual.
    for (stable, new_per_pass, cells) in [
        (3000, 200, 0),
        (3900, 50, 0),
        (1000, 200, 0),
        (8000, 50, 4000),
        (8000, 50, 8000),
    ] {
        let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
            return;
        };
        font.set_grid_cells(cells);
        let keys = cjk_keys(stable + new_per_pass * PASSES);
        let (stable_keys, trickle) = keys.split_at(stable);
        let start = std::time::Instant::now();
        let mut seen = Rasterized::default();
        for new in trickle.chunks_exact(new_per_pass) {
            for &ch in stable_keys.iter().chain(new) {
                seen.record(&font.glyph(ch, false, false));
            }
        }
        let each = start.elapsed() / PASSES as u32;
        let least = stable + new_per_pass * PASSES;
        println!(
            "{stable} stable + {new_per_pass} new/pass, cap {}: {each:?}/pass, {} rasterizations against {least} unavoidable",
            font.glyph_cap,
            seen.count(),
        );
    }
}

#[test]
#[ignore = "measurement: what a clear costs once every render thread holds a view"]
fn glyph_cache_overflow_rasterizes_a_code_point_once_per_view() {
    // A view holding an entry across a clear strands it, so other threads
    // rasterize that code point again (`GlyphView`). What it comes to at pool size.
    const PASSES: usize = 2;
    // At least two: one view strands nothing, so a single-CPU run measures
    // nothing.
    let pool = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .max(2);
    let cap = Font::GLYPH_CACHE_FLOOR;
    for keys in [cap - 128, cap + 128].map(cjk_keys) {
        let mut alone = 0;
        for threads in [1, pool] {
            let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
                return;
            };
            let start = std::time::Instant::now();
            let records: Vec<_> = std::thread::scope(|scope| {
                let running: Vec<_> = (0..threads)
                    .map(|_| scope.spawn(|| view_passes(&font, &keys, PASSES)))
                    .collect();
                running.into_iter().map(|t| t.join().unwrap()).collect()
            });
            // Wall clock includes the recording: most of a hitting pass, none of
            // a rasterizing one.
            let elapsed = start.elapsed();
            let all = Rasterized::merge(records);
            let (count, mb) = (all.count(), all.bytes() as f64 / 1e6);
            let side = if keys.len() > cap { "over" } else { "under" };
            println!(
                "{} keys, {side} the cap, {threads:2} threads: {elapsed:?}, {count} rasterizations, {mb:.1} MB held",
                keys.len(),
            );
            if keys.len() < cap {
                assert_eq!(count, keys.len(), "under the cap the views share one entry");
            } else if threads == 1 {
                alone = count;
            } else {
                assert!(count > alone, "more views must cost more rasterizations");
            }
        }
    }
}

/// A slot for the code points `box_drawing` draws and no others (foot's
/// `render_cell` ranges): both ends of each range, and either side of them.
#[cfg(feature = "box-drawing")]
#[test]
fn custom_glyph_slots_cover_the_ranges_drawn() {
    let custom = CustomGlyphs::new();
    for wc in [
        0x2500, 0x259f, 0x2800, 0x28ff, 0x1cd00, 0x1cde5, 0x1fb00, 0x1fb9b,
    ] {
        assert!(custom.slot(wc).is_some(), "U+{wc:04X}");
    }
    for wc in [
        0x24ff, 0x25a0, 0x27ff, 0x2900, 0x1ccff, 0x1cde6, 0x1faff, 0x1fb9c, 'a' as u32,
    ] {
        assert!(custom.slot(wc).is_none(), "U+{wc:04X}");
    }
}

/// The code points `box_drawing` draws come from it, not the font: a glyph the
/// cell's size, one column wide, built again at a new size. A letter does not.
#[cfg(feature = "box-drawing")]
#[test]
fn custom_glyphs_are_the_cell_and_follow_its_size() {
    let Ok(mut font) = Font::load(&FontSpec::default(), 16.0) else {
        return;
    };
    let cell = |font: &Font| {
        (
            font.metrics.cell_width as u32,
            font.metrics.cell_height as u32,
        )
    };
    let entry = font.custom_glyph(0x2500).expect("drawn by box_drawing");
    let raster = entry
        .raster
        .as_ref()
        .expect("box_drawing always rasterizes");
    assert_eq!(entry.cols, 1);
    assert_eq!((raster.width, raster.height), cell(&font));
    assert!(font.custom_glyph(u32::from('a')).is_none());

    font.set_pixel_size(32.0, 2.0);
    let entry = font.custom_glyph(0x2500).expect("drawn by box_drawing");
    let raster = entry
        .raster
        .as_ref()
        .expect("box_drawing always rasterizes");
    assert_eq!((raster.width, raster.height), cell(&font));
}
