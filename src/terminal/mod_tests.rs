use super::*;

/// A mouse event at cell (`row`, `col`) with no pixel offset or modifiers.
fn mev(row: i32, col: i32) -> MouseEvent {
    MouseEvent {
        pos: Coord { col, row },
        pos_px: Coord::default(),
        mods: Modifiers::default(),
    }
}

/// Feed bytes and read back the plain text of a row.
fn row_text(term: &Terminal, row: i32) -> String {
    term.grid
        .row(row)
        .cells
        .iter()
        .map(|c| char::from_u32(c.wc).filter(|&c| c != '\0').unwrap_or(' '))
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Whether a styled/coloured underline range covers `col` of row 0.
fn underline_range_at(term: &Terminal, col: i32) -> bool {
    term.grid.row(0).underline_at(col).is_some()
}

#[test]
fn prints_plain_text() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"hello");
    assert_eq!(row_text(&term, 0), "hello");
    assert_eq!(term.cursor().col, 5);
}

#[test]
fn decawm_toggle_clears_deferred_wrap() {
    // foot's DECAWM (CSI ?7h/?7l) clears the last-column flag, cancelling a
    // pending wrap. Fill a 4-wide grid so the cursor parks at the last column
    // with lcf set, then toggle auto-wrap off and print one char: it must
    // overwrite the last column rather than wrap to the next row.
    let mut term = Terminal::new(24, 4);
    term.feed(b"abcd");
    assert!(term.grid.cursor.lcf, "last char should arm deferred wrap");
    term.feed(b"\x1b[?7l"); // DECAWM off
    assert!(
        !term.grid.cursor.lcf,
        "toggling DECAWM clears the wrap flag"
    );
    term.feed(b"X");
    assert_eq!(row_text(&term, 0), "abcX");
    assert_eq!(row_text(&term, 1), "");
}

#[test]
fn soft_reset_keeps_origin_and_sync_like_foot() {
    // DECSTR (CSI ! p) does NOT reset origin mode (DECOM) or synchronized output
    // (2026): foot resets origin only on a hard reset (terminal.c) and never
    // resets app-sync at all. Hypothesis follows foot here (over DEC STD 070 / VTE,
    // which would reset both on DECSTR); see soft_reset's doc comment.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?6h"); // DECSET origin mode (relative)
    term.feed(b"\x1b[?2026h"); // DECSET synchronized output
    assert_eq!(term.origin, CursorOrigin::Relative);
    assert!(term.sync_updates);

    term.feed(b"\x1b[!p"); // DECSTR soft reset
    assert_eq!(
        term.origin,
        CursorOrigin::Relative,
        "DECSTR must leave DECOM"
    );
    assert!(term.sync_updates, "DECSTR must leave mode 2026");
}

#[test]
fn soft_reset_clears_modify_other_keys_2_like_foot() {
    // foot clears modify_other_keys_2 in the COMMON term_reset path
    // (terminal.c, before its `if (!hard) return`), so DECSTR drops
    // XTMODKEYS level 2 on a soft reset too. Hypothesis matches this in soft_reset.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[>4;2m"); // XTMODKEYS: modifyOtherKeys level 2
    assert!(term.modify_other_keys_2);
    term.feed(b"\x1b[!p"); // DECSTR soft reset
    assert!(
        !term.modify_other_keys_2,
        "DECSTR must drop modifyOtherKeys L2"
    );
}

#[test]
fn soft_reset_clears_osc22_cursor_like_foot() {
    // foot's common term_reset path calls term_set_user_mouse_cursor(term, NULL)
    // (terminal.c), clearing the OSC-22 user cursor on a soft reset too. So
    // DECSTR drops a program-set pointer shape; Hypothesis matches this.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]22;pointer\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::Pointer));
    term.feed(b"\x1b[!p"); // DECSTR soft reset
    assert_eq!(
        term.pointer_shape, None,
        "DECSTR must clear the OSC-22 user cursor (matches foot)"
    );
}

#[test]
fn overlong_and_invalid_utf8_become_replacement_char() {
    // Hypothesis rejects overlong UTF-8 (RFC 3629 / W3 Encoding Standard, a
    // security measure) and substitutes U+FFFD, matching VTE
    // (vte 0.81.0-84-gf2f37d86) and diverging from foot (which decodes
    // overlong forms). Hypothesis emits a *single* U+FFFD per rejected sequence,
    // not the W3 one-per-subpart split (port.rst: overlong-utf8). See
    // vt.rs state_utf8_32 / state_utf8_43.
    const FFFD: u32 = 0xfffd;
    let first = |bytes: &[u8]| {
        let mut term = Terminal::new(4, 10);
        term.feed(bytes);
        term.grid.row(0).cells[0].wc
    };

    // 3-byte overlong (wc < 0x800).
    assert_eq!(first(b"\xe0\x80\x80"), FFFD);
    // 4-byte overlong (wc < 0x10000).
    assert_eq!(first(b"\xf0\x80\x80\x80"), FFFD);
    // UTF-16 surrogate (U+D800).
    assert_eq!(first(b"\xed\xa0\x80"), FFFD);
    // Beyond U+10FFFF.
    assert_eq!(first(b"\xf4\x90\x80\x80"), FFFD);
    // A single U+FFFD is emitted (not one per byte): the next cell is blank.
    let mut term = Terminal::new(4, 10);
    term.feed(b"\xe0\x80\x80");
    assert_eq!(term.grid.row(0).cells[1].wc, 0);
    assert_eq!(term.cursor().col, 1);

    // Well-formed 2-/3-/4-byte sequences still decode (sanity).
    let mut term = Terminal::new(4, 10);
    term.feed("\u{00e9}\u{20ac}\u{1f4a9}".as_bytes()); // e-acute, euro, wide emoji
    assert_eq!(term.grid.row(0).cells[0].wc, 0x00e9);
    assert_eq!(term.grid.row(0).cells[1].wc, 0x20ac);
    assert_eq!(term.grid.row(0).cells[2].wc, 0x1f4a9);
}

#[test]
fn combining_mark_precomposes_into_base_cell() {
    let mut term = Terminal::new(24, 80);
    // "e" + COMBINING ACUTE ACCENT (U+0301): foot pre-composes this to the
    // single code point U+00E9 ('e'-acute), not a cluster - one cell, and the
    // cursor advanced by exactly one column (the mark consumed no cell).
    term.feed("e\u{0301}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{00e9}' as u32);
    // The next cell is untouched.
    assert_eq!(term.grid.row(0).cells[1].wc, 0);
}

#[test]
fn precompose_font_aware_keeps_cluster_when_glyph_absent() {
    // foot keeps the decomposed cluster when the regular primary face has the
    // base and the mark but NOT the pre-composed glyph (so the shaper draws the
    // mark over the base via GPOS instead of pulling the pre-composed glyph from
    // a fallback font). Model such a font: covers 'e' and U+0301, not U+00E9.
    let mut term = Terminal::new(24, 80);
    term.set_font_coverage(|c| c == 'e' || c == '\u{0301}');
    term.feed("e\u{0301}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    let wc = term.grid.row(0).cells[0].wc;
    assert!((CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&wc));
    assert_eq!(term.composed.lookup(wc), Some(&['e', '\u{0301}'][..]));
}

#[test]
fn precompose_font_aware_uses_glyph_when_present() {
    // When the primary face has the pre-composed glyph, foot pre-composes.
    let mut term = Terminal::new(24, 80);
    term.set_font_coverage(|c| matches!(c, 'e' | '\u{0301}' | '\u{00e9}'));
    term.feed("e\u{0301}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{00e9}' as u32);
}

#[test]
fn precompose_font_aware_composes_when_base_absent() {
    // If the base (or mark) is missing from the primary face, foot pre-composes
    // regardless of the pre-composed glyph's coverage, so a single code point
    // can be resolved (possibly via a fallback font). Here the font covers only
    // the mark; the base 'e' still prints normally, then folds to U+00E9.
    let mut term = Terminal::new(24, 80);
    term.set_font_coverage(|c| c == '\u{0301}');
    term.feed("e\u{0301}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{00e9}' as u32);
}

#[test]
fn ris_preserves_font_coverage() {
    // `reset` writes the fields RIS clears and nothing else, so window-installed
    // state survives by not being named there. The font coverage is installed
    // once at startup and never re-synced, so clearing it would silently revert
    // the pre-composition decision to "assume the primary covers everything" for
    // the rest of the session.
    let mut term = Terminal::new(24, 80);
    term.set_font_coverage(|c| c == 'e' || c == '\u{0301}');
    term.feed(b"\x1bc"); // RIS
    term.feed("e\u{0301}".as_bytes());
    // The font has the base and the mark but not U+00E9, so the cluster stands.
    let wc = term.grid.row(0).cells[0].wc;
    assert!(
        (CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&wc),
        "RIS dropped the font coverage: pre-composed to {wc:#x}"
    );
}

#[test]
fn non_composable_mark_builds_a_cluster() {
    let mut term = Terminal::new(24, 80);
    // A mark with no precomposed form falls back to a cluster (foot's
    // `composed` table). COMBINING ANNUATION ABOVE (U+20DB, "triple dot")
    // does not pre-compose with 'x'.
    term.feed("x\u{20db}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    let wc = term.grid.row(0).cells[0].wc;
    assert!((CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&wc));
    assert_eq!(term.composed.lookup(wc), Some(&['x', '\u{20db}'][..]));
}

/// A cluster interned after RIS gets a key no earlier cluster was given.
///
/// The key *is* the cell's `wc`, which is what the font's cluster cache files
/// shaped clusters under. Nothing tells it a hard reset happened, so a registry
/// that started numbering from zero again would have the first cluster after a
/// RIS painted with the marks of whatever cluster held that key before. foot
/// cannot get here: `term_reset` leaves `term->composed` alone, and fcft keys
/// its grapheme cache on the code points rather than the cell value. Clearing
/// the registry and flushing the glyph caches to match - the other way to keep
/// the two in step - would break what `Composed`'s accessors assume instead:
/// they index `entries` unchecked because it only ever grows (`Composed::slot`).
#[test]
fn ris_keeps_cluster_keys_apart() {
    let mut term = Terminal::new(24, 80);
    // Two clusters that share a base and differ in their mark, so a reused key
    // is the only way they can come out equal. Neither mark pre-composes with
    // 'x' (U+20DB is COMBINING THREE DOTS ABOVE, U+20DD an enclosing circle).
    term.feed("x\u{20db}".as_bytes());
    let before = term.grid.row(0).cells[0].wc;
    term.feed(b"\x1bc"); // RIS
    term.feed("x\u{20dd}".as_bytes());
    let after = term.grid.row(0).cells[0].wc;
    assert!((CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&after));
    assert_ne!(
        before, after,
        "RIS handed a new cluster an old cluster's key"
    );
    assert_eq!(term.composed.lookup(after), Some(&['x', '\u{20dd}'][..]));
    // And the cluster from before the reset is still readable under its own key,
    // which is what a glyph cache holding it is entitled to assume.
    assert_eq!(term.composed.lookup(before), Some(&['x', '\u{20db}'][..]));
}

/// RIS calls off the flash, and only the flash.
///
/// foot rings and flashes together in `term_bell`, then `term_reset` clears
/// `flash.active`: the flash stops, while the urgency hint, the system bell and
/// the notification stand, having already happened. Both halves travel to the
/// window layer here, and only one of them can still be taken back on the way -
/// the ringing as `bells_pending`, which RIS leaves alone, the calling-off as
/// [`FlashOp::Cancel`], the last thing written to the flash slot.
///
/// The ringing is the half that could be lost. `printf '\a\ec'` arrives as one
/// batch, so where foot has already rung by the time `term_reset` runs, here the
/// bell is still a flag a reset could clear.
#[test]
fn ris_calls_off_the_flash_but_not_the_bell() {
    let mut term = Terminal::new(24, 80);
    term.visual_bell = true; // foot's `bell.flash`, off in a stock build

    term.feed(b"\x07\x1bc"); // BEL then RIS, one write

    assert_eq!(term.bells_pending, 1, "the bell still rings");
    assert_eq!(
        term.flash_pending,
        Some(FlashOp::Cancel),
        "the flash it arms does not"
    );
}

/// The bell's notification keeps its place among the program's own.
///
/// foot runs `osc_dispatch`'s `notify_notify` and then `term_bell`'s, each as
/// its sequence is parsed. Both are `notification_ops` entries here for that
/// reason: one spawned window-side off the bell count would come out ahead of
/// every notification the batch had queued, however early the program raised it.
#[test]
fn the_bells_notification_queues_behind_an_earlier_one() {
    let mut term = Terminal::new(24, 80);
    term.bell_notify = true; // foot's `bell.notify`, off in a stock build

    term.feed(b"\x1b]99;i=1;deploy done\x1b\\\x07"); // OSC 99, then BEL

    let shown: Vec<&str> = term
        .notification_ops
        .iter()
        .filter_map(|op| match op {
            NotificationOp::Show(note) => Some(note.title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["deploy done", "Bell"]);
}

/// A reset drops the terminal's interest in the notifications on screen.
///
/// foot's `term_reset` frees every entry of `active_notifications` and the icon
/// cache behind it, in its common path - so DECSTR does this as well as RIS.
/// Both lists are the window layer's here, hence a request; it queues behind a
/// notification raised earlier in the same batch, so that one is forgotten too.
#[test]
fn a_reset_forgets_the_notifications_it_finds() {
    let mut term = Terminal::new(24, 80);

    term.feed(b"\x1b]99;i=1;deploy done\x1b\\\x1bc"); // OSC 99, then RIS

    assert!(matches!(
        term.notification_ops.as_slice(),
        [NotificationOp::Show(_), NotificationOp::Reset]
    ));

    term.notification_ops.clear();
    term.feed(b"\x1b[!p"); // DECSTR
    assert_eq!(term.notification_ops.as_slice(), [NotificationOp::Reset]);
}

/// RIS restarts both blinks, like foot's hard tail.
///
/// The phases and the timers are the window layer's, and the screen RIS erases
/// carries no blinking cell, so a tick would stop the text timer by itself.
/// What asking for it buys is the phase: blinking text printed straight after
/// the reset starts visible rather than wherever the blink had got to. The
/// cursor's half is the `term_cursor_blink_update` call that follows the two
/// enables the tail puts back.
#[test]
fn ris_restarts_the_blinks() {
    let mut term = Terminal::new(24, 80);

    term.feed(b"\x1bc"); // RIS

    assert!(term.blink_reset_pending);
    assert!(term.cursor_blink_update_pending);
}

/// A BEL behind a RIS in the same batch still flashes.
///
/// foot cannot get this order wrong: `term_reset` clears `flash.active` and the
/// `term_bell` behind it sets it again, each as its sequence is parsed. Here the
/// two meet in one slot, which is why the BEL raises the flash from the terminal
/// rather than the window layer - a window-side arm could only ever run before
/// the cancel, whichever order the two arrived in.
#[test]
fn a_bell_behind_a_ris_still_flashes() {
    let mut term = Terminal::new(24, 80);
    term.visual_bell = true; // foot's `bell.flash`, off in a stock build

    term.feed(b"\x1bc\x07"); // RIS then BEL, one write

    assert_eq!(term.flash_pending, Some(FlashOp::Start(BELL_FLASH_MS)));

    // With `term_bell`'s `conf->bell.flash` gate shut the BEL raises no flash
    // at all, and what stands is the cancel the RIS in front of it left.
    term.visual_bell = false;
    term.flash_pending = None;
    term.feed(b"\x1bc\x07");
    assert_eq!(term.flash_pending, Some(FlashOp::Cancel));
}

/// A synchronized update begun just before RIS keeps its safety timer armed.
///
/// `sync_updates` outlives RIS (foot's `term_reset` never touches
/// `render.app_sync_updates`), so the hold stands and something must still
/// release it if the program never sends the end. That something is the window
/// layer's timeout, armed only off this one-shot flag - so clearing the flag
/// while leaving the hold parks rendering until the program ends the update
/// itself. foot cannot get here: `term_enable_app_sync_updates` arms its timer
/// on the spot rather than flagging the loop.
#[test]
fn ris_keeps_a_synchronized_update_releasable() {
    let mut term = Terminal::new(24, 80);

    term.feed(b"\x1b[?2026h\x1bc"); // begin synchronized update, then RIS

    assert!(term.sync_updates, "the hold outlives RIS, like foot");
    assert!(
        term.sync_begin_pending,
        "nothing left to arm the timeout that releases it"
    );
}

/// RIS clears the state foot's `term_reset` clears in its hard-only tail.
///
/// `reset` used to rebuild the whole `Terminal`, so everything here fell out of
/// construction and no test had to name it. It now transcribes the tail field by
/// field (like foot), which is what these assertions guard - the preserved side
/// is covered by the `ris_preserves_*` tests and `ris_resets_tab_stops`.
#[test]
fn ris_clears_the_hard_reset_state() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"normal text\r\n");
    term.feed(b"\x1b[?1049h"); // alt screen, so both grids carry content
    term.feed(b"alt text\r\n");
    term.feed(b"\x1b[?6h"); // DECOM -> origin relative
    term.feed(b"\x1b[#P\x1b[#P"); // push the colour stack
    term.feed(b"\x1b]4;1;rgb:12/34/56\x07"); // repaint palette entry 1
    term.feed(b"\x1b[5 q\x1b[?12h"); // blinking bar cursor, DECSET blink on
    term.feed(b"\x1b]555\x07"); // flash
    term.feed(b"\x1b]176;an-app-id\x07"); // OSC 176 -> app id
    term.feed(b"\x1b[10;5H");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 5);
    term.feed(b"\x1b[12;"); // last, so the parser is still mid-sequence at RIS

    term.feed(b"\x1bc"); // RIS

    assert_eq!(term.origin, CursorOrigin::Absolute, "DECOM");
    let fresh = Palette::default();
    assert_eq!(term.colors.table, fresh.table, "palette");
    assert_eq!(
        (term.colors.fg, term.colors.bg),
        (fresh.fg, fresh.bg),
        "fg/bg"
    );
    assert!(
        term.color_stack.is_empty() && term.color_stack_idx == 0,
        "colour stack"
    );
    assert_eq!(term.cursor_style, CURSOR_STYLE, "DECSCUSR style");
    assert!(!term.cursor_blink_decset, "DECSET 12");
    assert_eq!(term.cursor_blink_deccsusr, CURSOR_BLINK, "DECSCUSR blink");
    assert_eq!(
        term.flash_pending,
        Some(FlashOp::Cancel),
        "flash called off, not merely dropped"
    );
    assert_eq!(term.selection.kind, SelectionKind::None, "selection");
    assert_eq!(term.cursor(), Coord { row: 0, col: 0 }, "cursor");
    // The window layer must re-read the app id, which RIS put back to the
    // launch default.
    assert!(term.app_id_dirty, "app id");
    // Both grids are erased, not just the one that was active: foot erases
    // `normal` and `alt` alike, and RIS also leaves the alt screen.
    assert!(!term.alt_screen, "back to the normal screen");
    for grid in [&term.grid, &term.inactive_grid] {
        for row in 0..term.rows {
            assert!(
                grid.row(row).cells.iter().all(|c| c.wc == 0),
                "row {row} still has content"
            );
        }
    }
    // Last, since it writes to the grid: the parser is back in ground, so the
    // half-finished CSI above is gone and the next byte prints instead of being
    // eaten as a parameter. RIS arrives as bytes here rather than through a
    // direct `reset` call, because only that way does the assertion cover what
    // ships: ground comes from `state_escape` returning it for the `c`, and
    // `feed` writes that return over the clear `soft_reset` made. foot's
    // `vt_from_slave` carries the state in a local the same way, so the clear
    // is unreachable on both sides.
    term.feed(b"Z");
    assert_eq!(term.grid.row(0).cells[0].wc, u32::from('Z'), "parser state");
}

/// The same, for a RIS arriving on the normal screen.
///
/// The selection is the one `reset`'s tail is alone in clearing here: the soft
/// path cancels it only on the arm that leaves the alt screen, which this is
/// the path around. The scroll damage and the last painted cursor go with the
/// repaint `soft_reset` opens with, whichever path it took; they are asserted
/// because the tail repeats that call and both must still be clear behind it.
#[test]
fn ris_from_the_normal_screen_clears_render_state() {
    let mut term = Terminal::new(24, 80);
    for _ in 0..40 {
        term.feed(b"scrolling\r\n"); // fills the scroll damage
    }
    term.selection_start(2, 3, SelectionKind::Char, false);
    term.selection_update(4, 20);
    term.render.last_cursor = Some(LastCursor {
        row: term.grid.row_identity(0),
        col: 7,
    });
    assert!(!term.render.scroll_damage.is_empty(), "no damage to clear");
    term.take_render_full(); // a frame goes by

    term.reset();

    assert_eq!(term.selection.kind, SelectionKind::None, "selection");
    assert!(term.render.scroll_damage.is_empty(), "scroll damage");
    assert!(term.render.last_cursor.is_none(), "last cursor");
    // `term_damage_all`, which RIS reaches whichever screen it arrives on
    // (port.rst: decstr-repaints-nothing).
    assert!(term.take_render_full(), "full repaint");
    // Nothing here set an app id, so `soft_reset`'s `set_app_id(None)` did not
    // move it and nothing is dirty: `term_set_app_id` returns early on an
    // unchanged value, so foot makes no `set_app_id` request either. A reset
    // per shell prompt would otherwise send one to the compositor each time.
    assert!(!term.app_id_dirty, "app id unchanged");
}

#[test]
fn multiple_combining_marks_chain() {
    let mut term = Terminal::new(24, 80);
    // Base + two marks: 'a'+U+0301 pre-composes to U+00E1 ('a'-acute); then
    // U+0323 (dot below) has no precomposed form with it, so a cluster of the
    // precomposed base + the trailing mark forms - matching foot's greedy
    // pairwise composition (it pre-composes the base, then appends).
    term.feed("a\u{0301}\u{0323}".as_bytes());
    assert_eq!(term.cursor().col, 1);
    let wc = term.grid.row(0).cells[0].wc;
    assert_eq!(
        term.composed.lookup(wc),
        Some(&['\u{00e1}', '\u{0323}'][..])
    );
}

#[test]
fn leading_combining_mark_is_dropped() {
    let mut term = Terminal::new(24, 80);
    // A combining mark with no preceding base (cursor at col 0) is dropped,
    // matching foot's `cursor.point.col > 0` guard.
    term.feed("\u{0301}".as_bytes());
    assert_eq!(term.cursor().col, 0);
    assert_eq!(term.grid.row(0).cells[0].wc, 0);
}

#[test]
fn combining_cluster_round_trips_on_copy() {
    let mut term = Terminal::new(24, 80);
    // A non-composable mark keeps a cluster cell; extraction must return its
    // base + marks (not the opaque key or a replacement char).
    term.feed("x\u{20db}f".as_bytes());
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 1);
    assert_eq!(term.selection_to_text().as_deref(), Some("x\u{20db}f"));
}

#[test]
fn zwj_emoji_folds_into_one_wide_cluster() {
    let mut term = Terminal::new(24, 80);
    // Family: MAN + ZWJ + WOMAN + ZWJ + GIRL + ZWJ + BOY. UAX #29 keeps the
    // whole ZWJ sequence one grapheme, so it occupies a single (2-cell-wide)
    // cluster cell: the lead holds the cluster key, the next is its spacer, and
    // the cursor advanced by two columns.
    term.feed("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}".as_bytes());
    assert_eq!(term.cursor().col, 2);
    let wc = term.grid.row(0).cells[0].wc;
    assert!((CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&wc));
    assert_eq!(
        term.composed.lookup(wc),
        Some(
            &[
                '\u{1f468}',
                '\u{200d}',
                '\u{1f469}',
                '\u{200d}',
                '\u{1f467}',
                '\u{200d}',
                '\u{1f466}'
            ][..]
        )
    );
    assert!(term.grid.row(0).cells[1].wc >= CELL_SPACER);
}

#[test]
fn regional_indicators_pair_into_one_flag() {
    let mut term = Terminal::new(24, 80);
    // Two regional indicators (S, E) form one flag = a single 2-cell cluster.
    // A third regional indicator (D) starts a *new* flag, so it breaks to its
    // own cell rather than joining (UAX #29 pairs them two-at-a-time).
    term.feed("\u{1f1f8}\u{1f1ea}\u{1f1e9}".as_bytes());
    let flag = term.grid.row(0).cells[0].wc;
    assert_eq!(
        term.composed.lookup(flag),
        Some(&['\u{1f1f8}', '\u{1f1ea}'][..])
    );
    assert!(term.grid.row(0).cells[1].wc >= CELL_SPACER);
    // The lone third RI sits in its own cell at column 2.
    assert_eq!(term.grid.row(0).cells[2].wc, 0x1f1e9);
    assert_eq!(term.cursor().col, 3);
}

#[test]
fn cursor_move_breaks_grapheme_cluster_state() {
    let mut term = Terminal::new(24, 80);
    // FOOT only allows grapheme clustering for contiguous printed codepoints.
    // After the cursor-left, the second regional indicator overwrites the next
    // cell instead of merging backward with the first into a flag cluster.
    term.feed("\u{1f1f8}x\x1b[D\u{1f1ea}".as_bytes());
    assert_eq!(term.grid.row(0).cells[0].wc, 0x1f1f8);
    assert_eq!(term.grid.row(0).cells[1].wc, 0x1f1ea);
    assert_eq!(term.cursor().col, 2);
}

#[test]
fn soft_reset_breaks_grapheme_cluster_state() {
    let mut term = Terminal::new(24, 80);
    // DECSTR (CSI ! p) clears grapheme state, like foot zeroing the whole vt
    // struct in term_reset before its `if (!hard) return`. The regional
    // indicator after the soft reset must not merge backward with the first
    // into a flag cluster.
    term.feed("\u{1f1f8}\x1b[!p\u{1f1ea}".as_bytes());
    assert_eq!(term.grid.row(0).cells[0].wc, 0x1f1f8);
    assert_eq!(term.grid.row(0).cells[1].wc, 0x1f1ea);
    assert_eq!(term.cursor().col, 2);
}

#[test]
fn grapheme_cluster_caps_at_255_chars_like_foot() {
    let mut term = Terminal::new(24, 80);
    // foot caps a cluster at 255 code points (terminal.c): once full, a further
    // combining mark replaces the cluster's last slot rather than being dropped.
    // Base U+4E2D has no precomposed form, so every mark takes the extend path.
    let mut s = String::from("\u{4e2d}");
    for _ in 0..300 {
        s.push('\u{0301}'); // COMBINING ACUTE ACCENT (zero width)
    }
    s.push('\u{0302}'); // a distinct final mark must land in the last slot
    term.feed(s.as_bytes());
    let wc = term.grid.row(0).cells[0].wc;
    let cluster = term.composed.lookup(wc).expect("composed cluster key");
    assert_eq!(cluster.len(), 255);
    assert_eq!(cluster[0], '\u{4e2d}');
    assert_eq!(cluster[254], '\u{0302}');
}

#[test]
fn mode_2027_toggles_grapheme_clustering() {
    let mut term = Terminal::new(24, 80);
    // Default: clustering on, DECRQM (CSI ? 2027 $ p) reports "set" (1).
    term.feed(b"\x1b[?2027$p");
    assert_eq!(term.reply, b"\x1b[?2027;1$y");
    term.reply.clear();

    // CSI ? 2027 l turns grapheme shaping off (foot's grapheme_shaping); DECRQM
    // now reports "reset" (2) and the two regional indicators occupy separate
    // cells instead of folding into one flag.
    term.feed(b"\x1b[?2027l\x1b[?2027$p");
    assert_eq!(term.reply, b"\x1b[?2027;2$y");
    term.reply.clear();
    term.feed("\u{1f1f8}\u{1f1ea}".as_bytes());
    assert_eq!(term.grid.row(0).cells[0].wc, 0x1f1f8);
    assert_eq!(term.grid.row(0).cells[1].wc, 0x1f1ea);
    assert_eq!(term.cursor().col, 2);

    // CSI ? 2027 h turns it back on: a fresh flag pair folds again.
    term.feed(b"\x1b[H\x1b[2J\x1b[?2027h");
    term.feed("\u{1f1f8}\u{1f1ea}".as_bytes());
    let flag = term.grid.row(0).cells[0].wc;
    assert_eq!(
        term.composed.lookup(flag),
        Some(&['\u{1f1f8}', '\u{1f1ea}'][..])
    );
}

#[test]
fn vs16_widens_base_to_two_cells() {
    let mut term = Terminal::new(24, 80);
    // UMBRELLA (U+2602) is width 1, but with VARIATION SELECTOR-16 (U+FE0F) it
    // takes emoji presentation = width 2. The cluster widens the cell: lead key
    // + spacer, cursor at column 2 (the VS-16 emoji_vs override drives the width).
    term.feed("\u{2602}\u{fe0f}".as_bytes());
    let wc = term.grid.row(0).cells[0].wc;
    assert_eq!(
        term.composed.lookup(wc),
        Some(&['\u{2602}', '\u{fe0f}'][..])
    );
    assert_eq!(term.composed.width(wc), Some(2));
    assert!(term.grid.row(0).cells[1].wc >= CELL_SPACER);
    assert_eq!(term.cursor().col, 2);
}

#[test]
fn rep_preserves_composed_cluster_width() {
    let mut term = Terminal::new(24, 80);
    // Print a 2-wide composed cluster (UMBRELLA + VS-16). last_printed is the
    // CELL_COMB_CHARS key, whose scalar form is U+FFFD (width 1). REP must use
    // the composed node's stored width (2), not char_width, so the repeat lands
    // a continuation spacer and advances two columns (foot's csi.c).
    term.feed("\u{2602}\u{fe0f}".as_bytes());
    assert_eq!(term.cursor().col, 2);
    let wc = term.grid.row(0).cells[0].wc;

    term.feed(b"\x1b[1b"); // REP once
    assert_eq!(term.cursor().col, 4);
    assert_eq!(term.grid.row(0).cells[2].wc, wc);
    assert!(term.grid.row(0).cells[3].wc >= CELL_SPACER);
}

#[test]
fn vs15_shrinks_cluster_to_one_cell() {
    let mut term = Terminal::new(24, 80);
    // MAHJONG TILE RED DRAGON (U+1F004) is width 2, but VARIATION SELECTOR-15
    // (U+FE0E) forces text presentation = width 1. The cluster's stored width
    // (foot's `composed->width`, which the renderer sizes the cell by) becomes
    // 1. The base's old continuation spacer at col 1 is left in place - the
    // renderer paints it blank rather than stretching the glyph (foot tolerates
    // strays the same way). Cursor ends at column 1.
    term.feed("\u{1f004}\u{fe0e}".as_bytes());
    let wc = term.grid.row(0).cells[0].wc;
    assert_eq!(
        term.composed.lookup(wc),
        Some(&['\u{1f004}', '\u{fe0e}'][..])
    );
    assert_eq!(term.composed.width(wc), Some(1));
    assert_eq!(term.cursor().col, 1);
}

#[test]
fn adjacent_emoji_do_not_merge() {
    let mut term = Terminal::new(24, 80);
    // Two emoji with no joiner are separate graphemes: each is its own wide cell
    // (cols 0 and 2), neither folded into the other.
    term.feed("\u{1f600}\u{1f601}".as_bytes());
    assert_eq!(term.grid.row(0).cells[0].wc, 0x1f600);
    assert!(term.grid.row(0).cells[1].wc >= CELL_SPACER);
    assert_eq!(term.grid.row(0).cells[2].wc, 0x1f601);
    assert_eq!(term.cursor().col, 4);
}

#[test]
fn carriage_return_and_linefeed() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"abc\r\ndef");
    assert_eq!(row_text(&term, 0), "abc");
    assert_eq!(row_text(&term, 1), "def");
    assert_eq!(term.cursor().row, 1);
}

#[test]
fn cursor_position_and_erase() {
    let mut term = Terminal::new(24, 80);
    // CUP to row 2 col 3 (1-based), print X, then erase whole line.
    term.feed(b"\x1b[2;3HX");
    assert_eq!(term.grid.row(1).cells[2].wc, b'X' as u32);
    term.feed(b"\x1b[2K");
    assert_eq!(term.grid.row(1).cells[2].wc, 0);
}

#[test]
fn sgr_styled_and_colored_underline() {
    use cell::{UnderlineRangeData, UnderlineStyle};
    let mut term = Terminal::new(4, 20);

    // The non-trivial style/colour of an underlined cell lives in the row's
    // underline ranges, not the cell (foot's model); the cell carries only a bit.
    let range_at = |term: &Terminal, col: i32| -> Option<UnderlineRangeData> {
        term.grid.row(0).underline_at(col).copied()
    };

    // 4:3 = curly underline with an RGB underline colour (58:2).
    term.feed(b"\x1b[4:3;58:2::10:20:30mX");
    assert!(term.grid.row(0).cells[0].attrs.underline());
    let a = range_at(&term, 0).expect("styled underline records a range");
    assert_eq!(a.style, UnderlineStyle::Curly);
    assert_eq!(a.color_src, ColorSource::Rgb);
    assert_eq!(a.color, 0x0a_14_1e);

    // 4:0 turns the underline style off; 59 resets the colour pen too, so
    // the pen is fully trivial and the printed cell gets neither a bit nor a
    // covering range. (4:0 alone would leave the 58 colour on the pen, which
    // - like foot - still records a styleless run; harmless, since the bit is
    // clear so the renderer never reads it.)
    term.feed(b"\x1b[4:0;59mY");
    assert!(!term.grid.row(0).cells[1].attrs.underline());
    assert_eq!(range_at(&term, 1), None);

    // SGR 21 = double underline; 59 resets the underline colour to default.
    term.feed(b"\x1b[21;59mZ");
    assert!(term.grid.row(0).cells[2].attrs.underline());
    let c = range_at(&term, 2).expect("double underline records a range");
    assert_eq!(c.style, UnderlineStyle::Double);
    assert_eq!(c.color_src, ColorSource::Default);

    // Bare SGR 4 = plain single default-coloured underline: the cell bit is
    // set but it needs no range (the trivial case).
    term.feed(b"\x1b[0;4mW");
    assert!(term.grid.row(0).cells[3].attrs.underline());
    assert_eq!(range_at(&term, 3), None);
}

#[test]
fn fill_stamps_styled_underline_only_at_start_col() {
    use cell::UnderlineRangeData;
    let mut term = Terminal::new(4, 20);
    let range_at = |term: &Terminal, col: i32| -> Option<UnderlineRangeData> {
        term.grid.row(0).underline_at(col).copied()
    };

    // Activate a styled (curly) underline pen, then DECFRA-style fill cols 2..=5.
    term.feed(b"\x1b[4:3m");
    term.fill(0, 2, b'X', 4, true);

    // foot's term_fill stamps the styled-underline row range only at the start
    // column `c` (its per-cell loop passes the fixed `c`), so only col 2 is curly.
    assert!(
        range_at(&term, 2).is_some(),
        "the start column carries the styled underline"
    );
    for col in 3..=5 {
        assert_eq!(
            range_at(&term, col),
            None,
            "col {col} must NOT carry the styled-underline range"
        );
    }
    // Every filled cell still gets the plain underline BIT (a single underline),
    // exactly as foot (cell->attrs = attrs for the whole run).
    for col in 2..=5 {
        assert!(
            term.grid.row(0).cells[col as usize].attrs.underline(),
            "all filled cells keep the underline bit"
        );
    }
}

#[test]
fn decaln_scrubs_styled_underline_ranges() {
    let mut term = Terminal::new(4, 20);
    // Active styled-underline pen, then a styled fill leaves a row range at col 2.
    term.feed(b"\x1b[4:3m");
    term.fill(0, 2, b'X', 4, true);
    assert!(
        !term.grid.row(0).underline_ranges().is_empty(),
        "the styled fill leaves a row range to scrub"
    );
    // DECALN (ESC # 8) fills the screen with 'E' while the pen is still active.
    // foot gates its underline erase on the live pen (non-trivial here), so it
    // strands the stale range over the 'E' cells; hypothesis derives the fill's
    // underline from use_sgr_attrs (false -> trivial) and scrubs it - a clean
    // alignment screen. port.rst: decaln-styled-underline-keep.
    term.feed(b"\x1b#8");
    assert!(
        term.grid.row(0).underline_ranges().is_empty(),
        "DECALN must scrub stale styled-underline ranges"
    );
}

#[test]
fn sgr_underline_styled_only_with_one_subparam() {
    use cell::UnderlineStyle;
    let mut term = Terminal::new(4, 20);
    let style_at = |term: &Terminal, col: i32| -> Option<UnderlineStyle> {
        term.grid.row(0).underline_at(col).map(|d| d.style)
    };

    // 4:2 (exactly one sub-param) = double underline, recorded as a range.
    term.feed(b"\x1b[4:2mA");
    assert!(term.grid.row(0).cells[0].attrs.underline());
    assert_eq!(style_at(&term, 0), Some(UnderlineStyle::Double));

    // 4:2:7 (>=2 sub-params) is NOT a styled underline: foot only enters the
    // styled branch when sub.idx == 1, so this stays a plain single
    // underline (cell bit, no range). Hypothesis used to read just the first
    // sub-param and wrongly produce a double underline. C1.
    term.feed(b"\x1b[0;4:2:7mB");
    assert!(term.grid.row(0).cells[1].attrs.underline());
    assert_eq!(style_at(&term, 1), None); // trivial single -> no range

    // 4:7 (one sub-param, value > 5) turns underline off (foot's NONE
    // default for unknown styles), not on.
    term.feed(b"\x1b[0;4:7mC");
    assert!(!term.grid.row(0).cells[2].attrs.underline());
}

#[test]
fn osc8_hyperlink_marks_printed_cells() {
    let mut term = Terminal::new(4, 20);

    let uri_at = |term: &Terminal, col: i32| -> Option<(u64, Vec<u8>)> {
        term.grid.row(0).extra.as_ref().and_then(|e| {
            e.uri_ranges
                .iter()
                .find(|r| r.start <= col && col <= r.end)
                .map(|r| (r.data.id, r.data.uri.clone()))
        })
    };

    // Open a link (explicit id), print "AB", close it, print "C".
    term.feed(b"\x1b]8;id=abc;https://example.com\x1b\\AB\x1b]8;;\x1b\\C");

    // The two linked cells carry the URI and coalesce into one run, sharing
    // the id derived from `id=abc` (sdbm hash, so deterministic and equal).
    let (id0, uri0) = uri_at(&term, 0).expect("col 0 is linked");
    assert_eq!(uri0, b"https://example.com");
    assert_eq!(uri_at(&term, 1), Some((id0, uri0)));
    // After the close, the third cell carries no link.
    assert_eq!(uri_at(&term, 2), None);
    assert_eq!(term.grid.row(0).cells[2].wc, b'C' as u32);
    // foot's url-mode default leaves the printed link un-underlined; a build
    // setting `url.osc8-underline=always` underlines it.
    assert_eq!(term.grid.row(0).cells[0].attrs.url(), OSC8_UNDERLINE);
}

#[test]
fn osc8_underline_print_and_fill_match_foot() {
    // foot sets the cell `url` (underline) bit for OSC-8 links only under
    // `url.osc8-underline=always`, in both `term_print` and `term_fill`. Hypothesis
    // gates both on `osc8_underline`; the URI is stored on print (clickable) and
    // erased on fill (foot's "print then erase"), regardless of the bit.

    // ALWAYS: print underlines the link and keeps it clickable.
    let mut term = Terminal::new(2, 8);
    term.osc8_underline = true;
    term.feed(b"\x1b]8;;http://x\x1b\\A\x1b]8;;\x1b\\");
    assert!(
        term.grid.row(0).cells[0].attrs.url(),
        "always: printed link underlined"
    );
    assert!(
        term.osc8_uri_at(0, 0).is_some(),
        "printed link stays clickable"
    );

    // ALWAYS: filling under an open link with SGR attrs sets the underline bit but
    // erases the URI (foot's term_fill quirk - underlined yet not clickable).
    let mut term = Terminal::new(2, 8);
    term.osc8_underline = true;
    term.feed(b"\x1b]8;;http://x\x1b\\");
    term.fill(0, 1, b'X', 3, true);
    assert!(
        term.grid.row(0).cells[1].attrs.url(),
        "always: filled cell underlined"
    );
    assert_eq!(
        term.osc8_uri_at(0, 1),
        None,
        "fill erases the clickable URI"
    );

    // A non-SGR fill never underlines, even under always (foot gates on use_sgr_attrs).
    let mut term = Terminal::new(2, 8);
    term.osc8_underline = true;
    term.feed(b"\x1b]8;;http://x\x1b\\");
    term.fill(0, 1, b'X', 3, false);
    assert!(
        !term.grid.row(0).cells[1].attrs.url(),
        "non-SGR fill never underlines"
    );

    // DEFAULT (url-mode): neither print nor fill sets the bit. Spelled out, as
    // the always cases above are - a build that configures the flag on would
    // otherwise seed this terminal with it.
    let mut term = Terminal::new(2, 8);
    term.osc8_underline = false;
    term.feed(b"\x1b]8;;http://x\x1b\\A");
    term.fill(1, 1, b'X', 3, true);
    assert!(
        !term.grid.row(0).cells[0].attrs.url(),
        "default: printed link not underlined"
    );
    assert!(
        !term.grid.row(1).cells[1].attrs.url(),
        "default: filled cell not underlined"
    );
}

#[test]
fn erase_clears_osc8_uri_and_underline_ranges() {
    let mut term = Terminal::new(4, 20);

    let uri_at = |term: &Terminal, col: i32| -> Option<Vec<u8>> { term.osc8_uri_at(0, col) };

    // Print "AB" under an OSC-8 link *and* a styled (curly) underline range, so
    // both range kinds cover the same cells.
    term.feed(b"\x1b[4:3m"); // curly underline -> stored as a range
    term.feed(b"\x1b]8;id=abc;https://example.com\x1b\\AB\x1b]8;;\x1b\\");
    assert_eq!(
        uri_at(&term, 0).as_deref(),
        Some(b"https://example.com".as_slice())
    );
    assert!(underline_range_at(&term, 0));

    // Erase the line (CSI K, route through erase_cell_range): both ranges drop.
    term.feed(b"\x1b[H\x1b[K");
    assert_eq!(uri_at(&term, 0), None);
    assert_eq!(uri_at(&term, 1), None);
    assert!(!underline_range_at(&term, 0));
    assert!(!underline_range_at(&term, 1));
}

#[test]
fn insert_char_clears_vacated_column_uri_range() {
    // ICH/DCH shift cell content but route their vacated columns through
    // self.erase -> erase_cell_range, which clears both range kinds.
    // Ranges themselves are not shifted with text (foot does not shift them
    // either - its ICH/DCH cases in `csi_dispatch` memmove the cells but leave the
    // row's URI ranges in place), so the link does not follow the moved char.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]8;id=abc;https://example.com\x1b\\A\x1b]8;;\x1b\\");
    assert!(term.osc8_uri_at(0, 0).is_some(), "col 0 starts linked");

    // Insert a blank at col 0: 'A' shifts to col 1, the vacated gap (col 0) is
    // erased -> its URI range clears. The moved char carries no range (not
    // shifted), so no column is linked afterwards.
    term.feed(b"\x1b[H\x1b[@");
    assert_eq!(term.grid.row(0).cells[1].wc, b'A' as u32);
    assert_eq!(term.osc8_uri_at(0, 0), None, "vacated gap cleared");
    assert_eq!(term.osc8_uri_at(0, 1), None, "range not shifted with text");
}

#[test]
fn ascii_printer_follows_the_bits_like_foot() {
    // foot's `term_update_ascii_printer` installs the fast printer whenever no
    // `bits_affecting_ascii_printer` bit is set, and the generic one otherwise.
    // Walk each bit on and off through the escapes that write it.
    let mut term = Terminal::new(4, 20);
    assert!(
        term.ascii_bits.is_clear(),
        "a fresh terminal has no bit set"
    );

    // IRM.
    term.feed(b"\x1b[4h");
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b[4l");
    assert!(term.ascii_bits.is_clear());

    // Underline style: a plain single underline is the cell bit alone, so it
    // keeps the fast printer; a styled one is a row range and does not.
    term.feed(b"\x1b[4m");
    assert!(
        term.ascii_bits.is_clear(),
        "SGR 4 alone is not a styled underline"
    );
    term.feed(b"\x1b[4:3m");
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b[4:1m");
    assert!(term.ascii_bits.is_clear(), "4:1 is single again");
    term.feed(b"\x1b[21m");
    assert!(!term.ascii_bits.is_clear(), "SGR 21 is a double underline");
    term.feed(b"\x1b[24m");
    assert!(term.ascii_bits.is_clear());

    // Underline colour, then both underline bits at once cleared by SGR 0.
    term.feed(b"\x1b[58;5;1m");
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b[59m");
    assert!(term.ascii_bits.is_clear());
    term.feed(b"\x1b[58;2;1;2;3m\x1b[4:5m");
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b[0m");
    assert!(
        term.ascii_bits.is_clear(),
        "sgr_reset clears both underline bits"
    );

    // OSC-8.
    term.feed(b"\x1b]8;;http://x\x1b\\");
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b]8;;\x1b\\");
    assert!(term.ascii_bits.is_clear());

    // Charset: the bit follows the *selected* set, so designating an unselected
    // one changes nothing until a shift selects it.
    term.feed(b"\x1b)0"); // G1 = graphics
    assert!(
        term.ascii_bits.is_clear(),
        "G1 is designated but not selected"
    );
    term.feed(b"\x0e"); // SO: select G1
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x0f"); // SI: back to G0
    assert!(term.ascii_bits.is_clear());
    term.feed(b"\x1b(0"); // G0 = graphics, while selected
    assert!(!term.ascii_bits.is_clear());
    term.feed(b"\x1b(B");
    assert!(term.ascii_bits.is_clear());
    term.feed(b"\x1b*0\x1bn"); // G2 = graphics, LS2
    assert!(!term.ascii_bits.is_clear());
    // DECSC with G2 selected, SI, then DECRC restores the G2 selection
    // (foot's `term_restore_cursor` refreshes the bit).
    term.feed(b"\x1b7\x0f");
    assert!(term.ascii_bits.is_clear());
    term.feed(b"\x1b8");
    assert!(
        !term.ascii_bits.is_clear(),
        "DECRC restores the G2 selection"
    );
    // A pending single shift is not a bit, but gates the fast path the same way
    // (foot's third printer) until its one glyph has printed through the shift.
    term.feed(b"\x0f\x1bN");
    assert!(term.ascii_bits.is_clear() && term.single_shift_pending);
    term.feed(b"q");
    assert_eq!(
        term.grid.row(0).cells[0].wc,
        '\u{2500}' as u32,
        "printed through G2"
    );
    assert!(
        term.ascii_bits.is_clear() && !term.single_shift_pending,
        "the shift reverted to G0 ASCII"
    );

    // DECSTR and RIS both zero the record.
    term.feed(b"\x1b[4h\x1b[4:3m\x1b[!p");
    assert!(term.ascii_bits.is_clear(), "DECSTR zeroes the bits");
    term.feed(b"\x1b[4h\x1bc");
    assert!(term.ascii_bits.is_clear(), "RIS zeroes the bits");
}

#[test]
fn ascii_under_each_bit_prints_generically() {
    // With a bit set, ASCII takes the generic `term_print` and gets everything
    // the fast printer leaves out: one case per bit.

    // IRM: the printed glyph shifts the line right.
    let mut term = Terminal::new(2, 8);
    term.feed(b"abc\x1b[H\x1b[4hX");
    assert_eq!(row_text(&term, 0), "Xabc");

    // Charset: the graphics set translates.
    let mut term = Terminal::new(2, 8);
    term.feed(b"\x1b(0q");
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{2500}' as u32);

    // Underline style: a curly underline is recorded as a row range.
    let mut term = Terminal::new(2, 8);
    term.feed(b"\x1b[4:3mA");
    assert!(underline_range_at(&term, 0));

    // Underline colour: a coloured single underline is a row range too.
    let mut term = Terminal::new(2, 8);
    term.feed(b"\x1b[4m\x1b[58;5;1mB");
    assert!(underline_range_at(&term, 0));

    // OSC-8: the cell is stamped with the link.
    let mut term = Terminal::new(2, 8);
    term.feed(b"\x1b]8;;http://x\x1b\\C");
    assert_eq!(
        term.osc8_uri_at(0, 0).as_deref(),
        Some(b"http://x".as_slice())
    );
}

#[test]
fn fast_printer_erases_stale_ranges_at_its_column() {
    // foot's `ascii_printer_fast` still erases the URI and underline ranges at
    // the column it writes when the row has range storage, so overwriting a
    // linked, styled cell with plain text drops both at that cell alone.
    let mut term = Terminal::new(2, 8);
    term.feed(b"\x1b[4:3m\x1b]8;;http://x\x1b\\AB\x1b]8;;\x1b\\\x1b[24m");
    assert!(term.ascii_bits.is_clear(), "every bit is clear again");
    assert!(term.osc8_uri_at(0, 0).is_some() && underline_range_at(&term, 0));
    term.feed(b"\x1b[HX");
    assert_eq!(term.grid.row(0).cells[0].wc, b'X' as u32);
    assert_eq!(term.osc8_uri_at(0, 0), None, "the link at col 0 is erased");
    assert!(
        !underline_range_at(&term, 0),
        "the range at col 0 is erased"
    );
    assert!(term.osc8_uri_at(0, 1).is_some(), "col 1 keeps its link");
    assert!(underline_range_at(&term, 1), "col 1 keeps its range");
}

#[test]
fn sgr_sets_bold_and_color() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[1;31mX");
    let cell = term.grid.row(0).cells[0];
    assert!(cell.attrs.bold());
    assert_eq!(cell.attrs.fg_src(), ColorSource::Base16);
    assert_eq!(cell.attrs.fg(), 1);
}

#[test]
fn decscusr_sets_style_and_blink() {
    // The opening state is whatever the build configures (foot's `cursor.style`
    // and `cursor.blink`); the code-to-shape mapping below is what this test is
    // for.
    let mut term = Terminal::new(24, 80);
    assert_eq!(term.cursor_style, CURSOR_STYLE);
    assert_eq!(term.cursor_blinks(), CURSOR_BLINK);

    term.feed(b"\x1b[5 q"); // blinking beam
    assert_eq!(term.cursor_style, CursorStyle::Beam);
    assert!(term.cursor_blinks());

    term.feed(b"\x1b[4 q"); // steady underline
    assert_eq!(term.cursor_style, CursorStyle::Underline);
    assert!(!term.cursor_blinks());

    // `1 q`/`2 q` name a block, which a configured hollow cursor overrides -
    // foot's `deccsusr` falls through to hollow for both.
    let block = if CURSOR_STYLE == CursorStyle::Hollow {
        CursorStyle::Hollow
    } else {
        CursorStyle::Block
    };

    term.feed(b"\x1b[2 q"); // steady block
    assert_eq!(term.cursor_style, block);
    assert!(!term.cursor_blinks());

    term.feed(b"\x1b[1 q"); // blinking block
    assert_eq!(term.cursor_style, block);
    assert!(term.cursor_blinks());

    term.feed(b"\x1b[0 q"); // reset to the configured style and blink
    assert_eq!(term.cursor_style, CURSOR_STYLE);
    assert_eq!(term.cursor_blinks(), CURSOR_BLINK);

    term.feed(b"\x1b[9 q"); // out of range: ignored, no change
    assert_eq!(term.cursor_style, CURSOR_STYLE);
}

#[test]
fn decrqss_reports_hollow_cursor_as_block() {
    let mut term = Terminal::new(24, 80);
    // The reply carries the blink as well as the shape, so steady it first
    // rather than inherit a configured `cursor.blink`. Hollow is config-only;
    // set it directly (no DECSCUSR code selects it).
    term.feed(b"\x1b[2 q");
    term.cursor_style = CursorStyle::Hollow;
    // foot's dcs.c reports hollow as steady block (mode 2): it falls through to
    // CURSOR_BLOCK, and the cursor is not blinking.
    term.feed(b"\x1bP$q q\x1b\\");
    assert_eq!(term.reply, b"\x1bP1$r2 q\x1b\\");
}

#[test]
fn decset_12_blink_independent_of_decscusr() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?12h"); // enable blink via att610 mode
    assert!(term.cursor_blinks());
    // A steady DECSCUSR must not cancel the DECSET-12 blink (separate sources).
    term.feed(b"\x1b[2 q");
    assert!(term.cursor_blinks());
    term.feed(b"\x1b[?12l"); // now both sources are off
    assert!(!term.cursor_blinks());
}

#[test]
fn window_report_ops() {
    let mut term = Terminal::new(24, 80);
    term.set_cell_size(8, 16);
    term.set_window_size(648, 400); // grid 640x384 + an 8x16 px margin
    // CSI 18 t - text area in chars (rows; cols).
    term.feed(b"\x1b[18t");
    assert_eq!(term.reply, b"\x1b[8;24;80t");
    // CSI 16 t - cell size in px (height; width).
    term.reply.clear();
    term.feed(b"\x1b[16t");
    assert_eq!(term.reply, b"\x1b[6;16;8t");
    // CSI 14 t - text area in px (rows*ch; cols*cw).
    term.reply.clear();
    term.feed(b"\x1b[14t");
    assert_eq!(term.reply, b"\x1b[4;384;640t"); // 24*16 ; 80*8
    // CSI 14 ; 2 t - full window in px, including the sub-cell margin.
    term.reply.clear();
    term.feed(b"\x1b[14;2t");
    assert_eq!(term.reply, b"\x1b[4;400;648t");

    // RIS (ESC c) must preserve the cell and window pixel sizes (they come from
    // the window layer, not the slave), so CSI 16 t / 14;2 t still report them.
    term.feed(b"\x1bc");
    term.reply.clear();
    term.feed(b"\x1b[16t");
    assert_eq!(term.reply, b"\x1b[6;16;8t");
    term.reply.clear();
    term.feed(b"\x1b[14;2t");
    assert_eq!(term.reply, b"\x1b[4;400;648t");
}

#[test]
fn window_op_14_gates_on_selector() {
    // foot's CSI 14 t replies only for the text-area (0) / window (2) selector;
    // any other second parameter is UNHANDLED (no reply). Sub-param 0 reports the
    // text area (the cell grid), sub-param 2 the full window in px - they differ by
    // the sub-cell margin when the window is not a whole number of cells.
    let mut term = Terminal::new(24, 80);
    term.set_cell_size(8, 16);
    // 80x24 grid = 640x384 px; a fixed-size/maximized window of 648x400 leaves an
    // 8px right and 16px bottom margin (foot's term->width/height incl. margins).
    term.set_window_size(648, 400);
    term.feed(b"\x1b[14t"); // default selector 0 -> text area = grid
    assert_eq!(term.reply, b"\x1b[4;384;640t");
    term.reply.clear();
    term.feed(b"\x1b[14;2t"); // window -> full window incl. margins
    assert_eq!(term.reply, b"\x1b[4;400;648t");
    // Selector 1 (and any other undefined value): silent, like foot.
    term.reply.clear();
    term.feed(b"\x1b[14;1t");
    assert!(term.reply.is_empty(), "CSI 14;1 t must not reply");
}

#[test]
fn window_report_iconified_and_position() {
    // foot hardcodes two state/position reports since it can't know the truth:
    // CSI 11 t -> not iconified (1), CSI 13 t -> position (0,0).
    let mut term = Terminal::new(24, 80);
    // CSI 11 t: always "not iconified" (1=not iconified, 2=iconified), no selector.
    term.feed(b"\x1b[11t");
    assert_eq!(term.reply, b"\x1b[1t");
    // CSI 13 t: window position, default selector 0 -> (0,0).
    term.reply.clear();
    term.feed(b"\x1b[13t");
    assert_eq!(term.reply, b"\x1b[3;0;0t");
    // CSI 13 ; 2 t: text-area position also replies (0,0).
    term.reply.clear();
    term.feed(b"\x1b[13;2t");
    assert_eq!(term.reply, b"\x1b[3;0;0t");
    // CSI 13 ; 1 t (and any other selector): silent, like foot's UNHANDLED.
    term.reply.clear();
    term.feed(b"\x1b[13;1t");
    assert!(term.reply.is_empty(), "CSI 13;1 t must not reply");
}

#[test]
fn window_report_screen_size() {
    // foot's CSI 15 t / 19 t report the current output's pixel size (px_real),
    // and 19 t divides it by the cell size. On no output (screen size 0), both
    // reply with 0;0 - which here falls out of the plumbed screen size being 0.
    let mut term = Terminal::new(24, 80);
    term.set_cell_size(8, 16);
    // No output yet -> 0;0 for both.
    term.feed(b"\x1b[15t");
    assert_eq!(term.reply, b"\x1b[5;0;0t");
    term.reply.clear();
    term.feed(b"\x1b[19t");
    assert_eq!(term.reply, b"\x1b[9;0;0t");

    // On a 1920x1080 monitor with an 8x16 cell: 15 t reports the px (height;
    // width), 19 t the char grid (1080/16 = 67 rows; 1920/8 = 240 cols).
    term.set_screen_size(1920, 1080);
    term.reply.clear();
    term.feed(b"\x1b[15t");
    assert_eq!(term.reply, b"\x1b[5;1080;1920t");
    term.reply.clear();
    term.feed(b"\x1b[19t");
    assert_eq!(term.reply, b"\x1b[9;67;240t");

    // The screen size is window-owned, so RIS preserves it (like cell/window px).
    term.feed(b"\x1bc");
    term.reply.clear();
    term.feed(b"\x1b[15t");
    assert_eq!(term.reply, b"\x1b[5;1080;1920t");
}

/// Whether a program can still set the window title. `locked-title` refuses
/// every OSC 0/2 once a title is in place (`term_set_window_title`), so the
/// tests below - which set a title and read it back - have nothing to observe
/// and skip.
fn title_can_be_set() -> bool {
    !LOCKED_TITLE
}

#[test]
fn title_rejects_non_printable() {
    if !title_can_be_set() {
        return;
    }
    // foot rejects a title with any non-printable code point
    // (is_valid_utf8_and_printable / isc32print), not just invalid UTF-8.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]2;ok\x07");
    assert_eq!(term.title, "ok");
    // C1 control (U+0080): valid UTF-8 but non-printable -> rejected.
    term.feed("\x1b]2;a\u{80}b\x07".as_bytes());
    assert_eq!(term.title, "ok", "a C1 control must be rejected");
    // Format char (U+200B ZERO WIDTH SPACE, Cf): non-control but non-printable.
    term.feed("\x1b]2;a\u{200b}b\x07".as_bytes());
    assert_eq!(term.title, "ok", "a format code point must be rejected");
    // Line separator (U+2028, Zl).
    term.feed("\x1b]2;a\u{2028}b\x07".as_bytes());
    assert_eq!(term.title, "ok", "a line separator must be rejected");

    // Printable non-ASCII must still be ACCEPTED (not over-rejected): an accented
    // letter, a CJK ideograph, and an ordinary NO-BREAK SPACE (Zs).
    term.feed("\x1b]2;caf\u{e9} \u{65e5}\u{a0}x\x07".as_bytes());
    assert_eq!(term.title, "caf\u{e9} \u{65e5}\u{a0}x");
}

#[test]
fn osc176_app_id_validate_revert_and_cap() {
    // foot's term_set_app_id: set, reject non-printable, empty -> default, cap 2048.
    let mut term = Terminal::new(24, 80);

    term.feed(b"\x1b]176;my.app\x1b\\");
    assert_eq!(term.app_id.as_deref(), Some("my.app"));
    assert!(term.app_id_dirty);

    // An empty payload reverts to the default (foot maps "" -> NULL).
    term.feed(b"\x1b]176;\x1b\\");
    assert_eq!(term.app_id, None);

    // A non-printable app-id (U+200B ZWSP, Cf) is rejected, keeping the current
    // value (foot's is_valid_utf8_and_printable). Set a baseline first.
    term.feed(b"\x1b]176;keep.me\x1b\\");
    term.feed("\x1b]176;bad\u{200b}id\x1b\\".as_bytes());
    assert_eq!(term.app_id.as_deref(), Some("keep.me"));

    // The `?` query is ignored (foot disabled it, #1894).
    term.feed(b"\x1b]176;?\x1b\\");
    assert_eq!(term.app_id.as_deref(), Some("keep.me"));

    // An over-long app-id is capped at 2048 bytes (foot's sway/river CPU guard).
    let long = "a".repeat(3000);
    term.feed(format!("\x1b]176;{long}\x1b\\").into_bytes().as_slice());
    assert_eq!(term.app_id.as_ref().map(String::len), Some(2048));
}

#[test]
fn osc_555_requests_screen_flash() {
    // foot-private OSC 555: an explicit "flash the screen". foot's osc_flash calls
    // term_flash(50) unconditionally; Hypothesis records the 50 ms request in
    // flash_pending for the window layer (ungated by the visual-bell config or
    // DEC mode 1042, unlike the BEL path).
    let mut term = Terminal::new(24, 80);
    assert_eq!(term.flash_pending, None);
    term.feed(b"\x1b]555\x1b\\");
    assert_eq!(term.flash_pending, Some(FlashOp::Start(50)));

    // A BEL drives bells_pending, and reaches flash_pending only through foot's
    // `conf->bell.flash` gate.
    term.flash_pending = None;
    term.visual_bell = false;
    term.feed(b"\x07");
    assert_eq!(term.bells_pending, 1);
    assert_eq!(term.flash_pending, None, "the gate is shut");

    term.visual_bell = true;
    term.feed(b"\x07");
    assert_eq!(term.flash_pending, Some(FlashOp::Start(BELL_FLASH_MS)));
}

#[test]
fn title_stack_push_pop() {
    if !title_can_be_set() {
        return;
    }
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]2;first\x07"); // OSC 2 set title
    assert_eq!(term.title, "first");
    term.feed(b"\x1b[22t"); // push title
    term.feed(b"\x1b]2;second\x07"); // change title
    assert_eq!(term.title, "second");
    term.feed(b"\x1b[23t"); // pop title
    assert_eq!(term.title, "first");
    // Popping an empty stack leaves the title unchanged.
    term.feed(b"\x1b[23t");
    assert_eq!(term.title, "first");
}

#[test]
fn title_stack_caps_depth() {
    // foot caps window_title_stack at 128 entries; further pushes are dropped so
    // untrusted output can't grow the stack without bound.
    let mut term = Terminal::new(24, 80);
    for _ in 0..200 {
        term.feed(b"\x1b[22t");
    }
    assert_eq!(term.title_stack.len(), 128);
}

#[test]
fn title_push_before_any_title_saves_default() {
    if !title_can_be_set() {
        return;
    }
    // foot's window_title is never NULL (it starts as the configured default), so
    // a CSI 22 t push issued before any OSC 0/2 saves that default; a later pop
    // restores it. The terminal here was never told a configured title, so it
    // holds the built-in DEFAULT_TITLE.
    let mut term = Terminal::new(24, 80);
    assert_eq!(term.title, super::DEFAULT_TITLE);
    term.feed(b"\x1b[22t"); // push (no title set yet)
    term.feed(b"\x1b]2;work\x07"); // change title
    assert_eq!(term.title, "work");
    term.feed(b"\x1b[23t"); // pop -> back to the default
    assert_eq!(term.title, super::DEFAULT_TITLE);
}

#[test]
fn set_default_title_seeds_title() {
    // The window layer's one-time seed (foot's init term_set_window_title(term,
    // conf->title)): it sets both the current title and the RIS-restore default.
    let mut term = Terminal::new(24, 80);
    term.set_default_title("myterm".to_string());
    assert_eq!(term.title, "myterm");
    assert!(term.title_dirty);
    term.feed(b"\x1b[22t"); // push the configured default
    term.feed(b"\x1b]2;other\x07");
    term.feed(b"\x1b[23t"); // pop
    assert_eq!(term.title, "myterm");
}

#[test]
fn ris_restores_default_title() {
    if !title_can_be_set() {
        return;
    }
    // foot's `term_reset` ends with `term_set_window_title(term,
    // term->conf->title)`: RIS restores the configured default title (preserved
    // across the reset) and raises `title_dirty` so the window re-applies it.
    let mut term = Terminal::new(24, 80);
    term.set_default_title("cfg".to_string());
    term.feed(b"\x1b]2;changed\x07"); // OSC 2 set title
    assert_eq!(term.title, "changed");
    term.title_dirty = false; // the window layer applied it
    term.feed(b"\x1bc"); // RIS
    assert_eq!(term.title, "cfg");
    assert!(term.title_dirty);
    // foot's `term_reset` never clears `window_title_has_been_set`, so the flag
    // survives RIS - this is what keeps `locked-title` locked across a reset. It
    // survives by not being written, and the post-RIS title change is then
    // rejected by `set_window_title`'s gate.
    assert!(
        term.title_has_been_set,
        "RIS must preserve title_has_been_set so locked-title outlasts a reset"
    );
}

#[test]
fn repeated_begin_sync_resignals_rearm() {
    // foot re-arms the 1s safety timer on every begin-sync
    // (term_enable_app_sync_updates), not just the off->on edge, so a repeated
    // CSI ?2026h extends the timeout. Hypothesis signals each begin via
    // sync_begin_pending for the event loop to re-arm.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?2026h"); // begin sync
    assert!(term.sync_updates);
    assert!(term.sync_begin_pending);

    // The event loop consumes the flag; a second begin while still synchronized
    // must re-signal a rearm.
    term.sync_begin_pending = false;
    term.feed(b"\x1b[?2026h");
    assert!(term.sync_updates);
    assert!(
        term.sync_begin_pending,
        "a repeated begin-sync must re-signal the safety-timer rearm"
    );

    // Ending sync does not signal a rearm.
    term.sync_begin_pending = false;
    term.feed(b"\x1b[?2026l");
    assert!(!term.sync_updates);
    assert!(!term.sync_begin_pending, "end-sync must not signal a rearm");
}

#[test]
fn ris_preserves_sync_updates_like_foot() {
    // foot's `term_reset` never resets `render.app_sync_updates`, so mode 2026
    // survives even a hard reset (RIS); the safety timeout still releases a stuck
    // hold. `reset` leaves the flag unwritten to match.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?2026h"); // DECSET synchronized output
    assert!(term.sync_updates);
    term.feed(b"\x1bc"); // RIS
    assert!(term.sync_updates, "RIS must leave mode 2026 (matches foot)");
}

/// Each BEL queues a ring of its own, as each is a `term_bell` call in foot.
#[test]
fn each_bel_queues_a_bell() {
    let mut term = Terminal::new(24, 80);
    assert_eq!(term.bells_pending, 0);
    term.feed(b"\x07");
    assert_eq!(term.bells_pending, 1);
    // Two in one write are two bells, not one: the window layer sees the batch
    // whole, where foot's loop has already rung twice by then.
    term.feed(b"\x07\x07");
    assert_eq!(term.bells_pending, 3);
}

#[test]
fn bel_gated_by_mode_1042() {
    // foot's term_bell early-returns when bell_action_enabled (mode 1042) is off
    // (terminal.c), firing no bell action. Hypothesis gates the visual-bell flash
    // the same way.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1042l"); // disable the bell action (mode 1042 off)
    term.feed(b"\x07"); // BEL
    assert!(
        term.bells_pending == 0,
        "BEL must not flash while mode 1042 is off"
    );

    term.feed(b"\x1b[?1042h"); // re-enable the bell action
    term.feed(b"\x07");
    assert_eq!(
        term.bells_pending, 1,
        "BEL flashes again once mode 1042 is on"
    );
}

#[test]
fn utf8_decoding() {
    let mut term = Terminal::new(24, 80);
    term.feed("h\u{e9}llo\u{2192}".as_bytes());
    assert_eq!(term.grid.row(0).cells[1].wc, '\u{e9}' as u32);
    assert_eq!(term.grid.row(0).cells[5].wc, '\u{2192}' as u32);
}

#[test]
fn single_shift_reverts_after_one_glyph() {
    let mut term = Terminal::new(4, 20);
    // Designate G2 as the VT100 graphics set, then SS2 (ESC N) selects it
    // for exactly one glyph. 'q' (0x71) maps to U+2500 in the graphics set; the
    // following 'q' must print as plain ASCII again (foot's single shift).
    term.feed(b"\x1b*0"); // ESC * 0 - designate G2 = graphics
    term.feed(b"\x1bNqq"); // SS2, then two 'q's
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{2500}' as u32); // graphic
    assert_eq!(term.grid.row(0).cells[1].wc, b'q' as u32); // reverted to ASCII
}

#[test]
fn single_shift_cancelled_by_locking_shift() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b+0"); // ESC + 0 - designate G3 = graphics
    // SS2 (pending) is superseded by LS3 (ESC o, lock G3) before any glyph.
    // The pending shift must NOT revert afterwards (foot cancels it), so
    // both glyphs print from the locked G3 graphics set.
    term.feed(b"\x1bN\x1boqq"); // SS2, LS3, 'q', 'q'
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{2500}' as u32);
    assert_eq!(term.grid.row(0).cells[1].wc, '\u{2500}' as u32);
}

#[test]
fn vs15_forces_text_presentation_width() {
    // foot forces a base+VS-15 (text presentation) cluster to width 1 via its
    // emoji_vs table, overriding the accumulated grapheme width. THERMOMETER
    // (U+1F321) is flagged vs15 in foot's table; with VS-15 it must stay one cell
    // wide, with no widening spacer. (VS-16 widening is the mirror case - see
    // vs16_widens_base_to_two_cells.)
    let mut term = Terminal::new(4, 20);
    term.feed("\u{1f321}\u{fe0e}".as_bytes()); // base + VS-15 (text)
    let wc = term.grid.row(0).cells[0].wc;
    assert!(
        wc >= CELL_COMB_CHARS_LO,
        "base+VS-15 must fold into a composed cluster"
    );
    assert_eq!(
        term.composed.width(wc),
        Some(1),
        "VS-15 must force text-presentation width 1, overriding the grapheme width"
    );
    assert!(
        term.grid.row(0).cells[1].wc < CELL_SPACER,
        "a width-1 VS-15 cluster must not leave a widening spacer"
    );
    assert_eq!(term.cursor().col, 1);
}

#[test]
fn single_shift_not_promoted_by_intervening_escape() {
    // foot's term_update_ascii_printer (run by SGR / IRM / OSC-8 / sixel) clobbers
    // the pending single-shift printer while charsets.selected stays on G2, so an
    // escape between SS2 and its glyph turns the single shift into a LOCKING shift.
    // Hypothesis reverts after exactly one printed glyph regardless of an intervening
    // escape (port.rst: single-shift-one-glyph - Hypothesis is more correct than foot).
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b*0"); // G2 = VT100 graphics
    term.feed(b"\x1bN"); // SS2: shift the next glyph to G2
    term.feed(b"\x1b[4m"); // an SGR (IRM / OSC-8 alike) before any glyph
    term.feed(b"qq"); // first 'q' is the shifted glyph, second must be ASCII
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{2500}' as u32); // graphic
    assert_eq!(
        term.grid.row(0).cells[1].wc,
        b'q' as u32,
        "a single shift must not become locking across an intervening escape"
    );
}

#[test]
fn rep_keeps_single_shift_pending() {
    // foot's REP (CSI b) repeats `last_printed` via `term_print` directly, NOT via
    // the ASCII printer, so it does NOT consume a pending single shift: it draws
    // the repeated glyph through the shift AND leaves the shift pending for the
    // next glyph. Hypothesis used to revert the shift inside term_print, so REP wrongly
    // consumed it.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b*0"); // G2 = VT100 graphics
    term.feed(b"x"); // plain 'x' (G0 ASCII), sets last_printed
    term.feed(b"\x1bN"); // SS2: shift the next glyph to G2
    term.feed(b"\x1b[b"); // REP: repeat 'x' once, through the pending shift
    term.feed(b"q"); // next ASCII glyph: the shift must still apply
    assert_eq!(term.grid.row(0).cells[0].wc, b'x' as u32); // plain 'x'
    assert!(
        term.grid.row(0).cells[1].wc >= 0x2500,
        "REP draws the repeated glyph through the single shift"
    );
    assert_eq!(
        term.grid.row(0).cells[2].wc,
        '\u{2500}' as u32,
        "the single shift must survive REP (foot leaves it pending), so 'q' is graphic"
    );
}

#[test]
fn a_row_rotating_back_from_the_ring_comes_back_blank() {
    // The ring is longer than the screen, so a row scrolled off is not reused on
    // the next scroll - it rotates back into view a whole ring later, still
    // holding what it had. It must arrive blank, which is the scroll erasing the
    // rows that scroll in rather than the ring being screen-sized.
    #[track_caller]
    fn assert_blank_after(scroll: &[u8]) {
        let mut term = Terminal::new(3, 4);
        term.feed(b"aaa\r\nbbb\r\nccc");
        // A full ring's worth of scrolls: every slot has been off screen and back.
        for _ in 0..term.grid.num_rows {
            term.feed(scroll);
        }
        for r in 0..3 {
            let row = term.grid.row(r);
            assert!(row.cells.iter().all(|c| c.wc == 0), "row {r} kept content");
        }
    }
    // Forward, off the bottom row; and reverse (RI) from the top, which rotates
    // the ring the other way.
    assert_blank_after(b"\r\n");
    assert_blank_after(b"\x1b[H\x1bM");
}

#[test]
fn a_scroll_region_does_not_resurrect_rows_from_the_ring() {
    // A DECSTBM region starting below the top is the case where the ring rotates
    // under rows that must not move: `scroll_partial` swaps them back with a
    // *negative* screen row, which `Grid::absolute` masks like any other. Scroll a
    // full ring's worth so every slot has passed through the region, and the rows
    // above it must still hold what they held.
    let mut term = Terminal::new(3, 4);
    term.feed(b"aaa\r\nbbb\r\nccc");
    term.feed(b"\x1b[2;3r"); // region = rows 1..2, leaving row 0 fixed
    for _ in 0..term.grid.num_rows {
        term.feed(b"\x1b[3;1H\r\n"); // to the region's last row, then scroll it
    }
    assert_eq!(row_text(&term, 0), "aaa", "a fixed row must not scroll");
    for r in 1..3 {
        let row = term.grid.row(r);
        assert!(row.cells.iter().all(|c| c.wc == 0), "row {r} kept content");
    }
}

#[test]
fn rep_clamps_count_to_grid() {
    // foot clamps the REP count to `num_rows * cols`; an unclamped param can reach
    // 0x7fffffff and loop billions of term_print calls. With the clamp, the most a
    // single REP can do is fill the grid once, so this test terminates promptly.
    let mut term = Terminal::new(4, 20);
    term.feed(b"x"); // sets last_printed
    term.feed(b"\x1b[H"); // home the cursor so the repeats fill from (0, 0)
    term.feed(b"\x1b[2147483647b"); // REP a pathological number of times
    // The cap is `num_rows * cols`, and `num_rows` is the ring rather than the
    // screen, so more than one grid-full is written: it wraps and scrolls, and
    // every cell ends up 'x' (with the loop terminating promptly).
    for r in 0..4 {
        for c in 0..20 {
            assert_eq!(term.grid.row(r).cells[c as usize].wc, b'x' as u32);
        }
    }
}

#[test]
fn single_shift_survives_non_ascii_glyph() {
    // foot reverts a single shift only on the ASCII printer path; a non-ASCII
    // glyph (the UTF-8 print path) leaves the shift pending so it applies to the
    // next ASCII glyph instead. Hypothesis used to revert on any printed glyph.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b*0"); // G2 = VT100 graphics
    term.feed(b"\x1bN"); // SS2: single-shift G2 for the next ASCII glyph
    term.feed("\u{00e9}".as_bytes()); // non-ASCII 'e-acute': must NOT consume it
    term.feed(b"q"); // ASCII 'q': the shift applies here -> U+2500
    assert_eq!(term.grid.row(0).cells[0].wc, '\u{00e9}' as u32);
    assert_eq!(
        term.grid.row(0).cells[1].wc,
        '\u{2500}' as u32,
        "the single shift must survive a non-ASCII glyph and apply to the next ASCII glyph"
    );
}

#[test]
fn scroll_on_last_line() {
    let mut term = Terminal::new(3, 10);
    term.feed(b"l1\r\nl2\r\nl3");
    assert_eq!(row_text(&term, 0), "l1");
    term.feed(b"\r\nl4"); // forces a scroll
    assert_eq!(row_text(&term, 0), "l2");
    assert_eq!(row_text(&term, 2), "l4");
}

#[test]
fn resize_preserves_content() {
    let mut term = Terminal::new(10, 20);
    term.feed(b"top line\r\nsecond line");
    // Grow then shrink; the text written near the origin must survive.
    term.resize(12, 24);
    assert_eq!(row_text(&term, 0), "top line");
    assert_eq!(row_text(&term, 1), "second line");
    term.resize(8, 6);
    assert_eq!(row_text(&term, 0), "top li"); // truncated to 6 cols
    assert_eq!(row_text(&term, 1), "second");
}

#[test]
fn selection_stops_before_the_pad_of_a_wrapped_wide_glyph() {
    // A wide glyph that does not fit pads the row's last column(s) with
    // spacers and wraps. Extending an endpoint to cover "the rest of a wide
    // character" must not run into that pad: it is no character's tail.
    let mut term = Terminal::new(2, 4);
    term.feed("abc\u{4e2d}".as_bytes()); // a b c <pad> / <wide> <spacer>
    assert_eq!(term.grid.row(0).cells[3].wc, CELL_SPACER);
    assert_eq!(term.grid.row(1).cells[1].wc, CELL_SPACER + 1);
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 2);
    assert!(term.grid.row(0).cells[2].attrs.selected());
    assert!(
        !term.grid.row(0).cells[3].attrs.selected(),
        "the pad is not the tail of a wide glyph"
    );
    assert_eq!(term.selection.coords.end, Coord { row: 0, col: 2 });
}

#[test]
fn selection_endpoint_on_the_pad_moves_onto_the_glyph_before_it() {
    // An endpoint dropped on the pad a wrapped wide glyph left is pulled back
    // onto the last real cell, whichever end of the selection it is: the pad
    // is neither selectable nor the tail of a character.
    let mut term = Terminal::new(2, 4);
    term.feed("abc\u{4e2d}".as_bytes()); // a b c <pad> / <wide> <spacer>
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 3);
    assert_eq!(term.selection.coords.end, Coord { row: 0, col: 2 });
    assert!(!term.grid.row(0).cells[3].attrs.selected());

    term.selection_start(0, 3, SelectionKind::Char, false);
    term.selection_update(0, 0);
    assert_eq!(term.selection.coords.start, Coord { row: 0, col: 2 });
    assert!(term.grid.row(0).cells[2].attrs.selected());
    assert!(!term.grid.row(0).cells[3].attrs.selected());
}

#[test]
fn render_pass_leaves_the_pad_of_a_wrapped_wide_glyph_unhighlighted() {
    // A selection spanning the wrap covers the pad cells like any trailing
    // cells of the row. The per-frame render pass drops the highlight from
    // trailing never-written cells; the pad holds nothing either.
    let mut term = Terminal::new(2, 4);
    term.feed("abc\u{4e2d}".as_bytes()); // a b c <pad> / <wide> <spacer>
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(1, 0);
    assert!(term.grid.row(0).cells[3].attrs.selected());
    term.selection_dirty_cells();
    assert!(term.grid.row(0).cells[2].attrs.selected());
    assert!(
        !term.grid.row(0).cells[3].attrs.selected(),
        "a trailing pad cell highlights like a never-written one"
    );
    assert!(
        term.grid.row(1).cells[1].attrs.selected(),
        "a wide glyph's own spacer stays lit"
    );
}

#[test]
fn scroll_up_shifts_selection_within_region() {
    // foot shifts a selection that lies entirely within the scrolling region with
    // the scroll, cancelling only when part scrolls out. Hypothesis used to clear
    // unconditionally. The selected bits ride the content up; the coords follow.
    let mut term = Terminal::new(6, 8);
    term.feed(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
    term.selection_start(2, 0, SelectionKind::Char, false);
    term.selection_update(2, 1); // cols 0-1 of row 2
    assert!(term.has_selection());
    assert!(term.grid.row(2).cells[0].attrs.selected());

    term.feed(b"\x1b[S"); // SU: scroll the whole screen up by 1
    assert!(
        term.has_selection(),
        "a selection within the region must survive a scroll"
    );
    assert!(
        term.grid.row(1).cells[0].attrs.selected(),
        "the selected cell must move up with the content"
    );
    assert!(
        !term.grid.row(2).cells[0].attrs.selected(),
        "the old row must no longer carry the selection"
    );
}

#[test]
fn scroll_up_cancels_selection_scrolled_out() {
    // If the scroll would carry part of the selection out of the region, foot
    // cancels it (selection_scroll_up: actual_start - rows < region.start).
    let mut term = Terminal::new(6, 8);
    term.feed(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(1, 1); // rows 0-1
    assert!(term.has_selection());

    term.feed(b"\x1b[S"); // top of the selection (row 0) would scroll out
    assert!(
        !term.has_selection(),
        "a selection scrolled past the region top must be cancelled"
    );
}

#[test]
fn scroll_down_shifts_and_cancels_selection() {
    // Symmetric to scroll-up for reverse scroll (SD): a selection within the
    // region shifts down; one whose bottom would pass region.end is cancelled.
    let mut term = Terminal::new(6, 8);
    term.feed(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
    term.selection_start(2, 0, SelectionKind::Char, false);
    term.selection_update(2, 1);
    term.feed(b"\x1b[T"); // SD: scroll down by 1 -> row 2 selection moves to row 3
    assert!(term.has_selection());
    assert!(term.grid.row(3).cells[0].attrs.selected());

    // A selection touching the last row is carried out by a downward scroll.
    term.feed(b"\x1b[5;1H"); // (no-op position)
    term.selection_start(5, 0, SelectionKind::Char, false);
    term.selection_update(5, 1);
    term.feed(b"\x1b[T");
    assert!(
        !term.has_selection(),
        "a selection scrolled past the region bottom must be cancelled"
    );
}

#[test]
fn scroll_cancels_selection_in_fixed_region() {
    // With a custom DECSTBM scroll region, a selection overlapping a non-scrolling
    // (fixed) region is cancelled on a scroll - foot cancels any selection touching
    // selection_on_top_region / selection_on_bottom_region.
    let mut term = Terminal::new(6, 8);
    term.feed(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
    term.feed(b"\x1b[3;6r"); // scroll region rows 3-6 (1-based) => [2,6)
    // Select row 0 (in the fixed top region above the scroll region).
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 1);
    assert!(term.has_selection());
    // Scroll within the region (cursor is inside it after DECSTBM homes it).
    term.feed(b"\x1b[S");
    assert!(
        !term.has_selection(),
        "a selection in the fixed region must be cancelled on a scroll"
    );
}

#[test]
fn altscreen_noop_switch_keeps_selection() {
    // foot guards every alt-screen side effect inside the actual-transition
    // branches (csi.c case 47/1047/1049: `if (enable && grid != &alt)` /
    // `else if (!enable && grid == &alt)`). A redundant DECSET/DECRST that does
    // not change screens must NOT clear an active selection - Hypothesis used to
    // clear it (and force a wasted repaint) on every call.
    let mut term = Terminal::new(6, 8);
    term.feed(b"r0\r\nr1\r\nr2");

    // A real switch onto the alt screen clears the normal-screen selection.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 1);
    assert!(term.has_selection());
    term.feed(b"\x1b[?1049h"); // normal -> alt: transition, clears
    assert!(
        !term.has_selection(),
        "a real switch onto the alt screen clears the selection"
    );

    // A redundant ?1049h while ALREADY on the alt screen is a no-op: a fresh
    // selection on the alt screen must survive it.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 1);
    assert!(term.has_selection());
    term.feed(b"\x1b[?1049h"); // alt -> alt: no-op
    assert!(
        term.has_selection(),
        "a redundant ?1049h while already on alt must not clear the selection"
    );

    // A real switch back to the normal screen clears it again.
    term.feed(b"\x1b[?1049l"); // alt -> normal: transition, clears
    assert!(!term.has_selection());

    // A redundant ?1049l while ALREADY on the normal screen is a no-op.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 1);
    assert!(term.has_selection());
    term.feed(b"\x1b[?1049l"); // normal -> normal: no-op
    assert!(
        term.has_selection(),
        "a redundant ?1049l while already on normal must not clear the selection"
    );
}

#[test]
fn saved_sgr_attributes_are_per_grid() {
    // DECSC/DECRC, CSI s/u and DECSET/DECRST 1048/1049 all save the pen through
    // one slot, so foot moved that slot from `vt` to `grid` (`grid.saved_attrs`).
    // An application that wraps its own output in an ESC7/ESC8 pair on the alt
    // screen would otherwise overwrite what DECSET 1049 saved on the *normal*
    // screen, and DECRST 1049 would hand the shell prompt the application's pen
    // even though the application reset it (sgr0) on the way out.
    let mut term = Terminal::new(4, 8);

    // Normal screen: italic pen, saved by DECSET 1049.
    term.feed(b"\x1b[3m\x1b[?1049h");

    // Alt screen: the application picks up a bold pen, wraps its output in
    // ESC7/ESC8, then resets the pen before leaving.
    term.feed(b"\x1b[1m\x1b7X\x1b8\x1b[0m\x1b[?1049l");

    // Back on the normal screen the pen must be the italic one 1049 saved.
    term.feed(b"Y");
    let cell = &term.grid.row(0).cells[0];
    assert!(
        cell.attrs.italic(),
        "DECRST 1049 must restore the pen DECSET 1049 saved on the normal grid"
    );
    assert!(
        !cell.attrs.bold(),
        "an ESC7 on the alt screen must not leak its pen into the normal grid's slot"
    );
}

/// The pen DECSC saved outlives RIS, as it does in foot.
///
/// `saved_attrs` is a `struct grid` member sitting beside the two cursors that
/// `term_reset`'s hard tail zeroes, and nothing but `term_save_cursor` /
/// `term_restore_cursor` writes it - so the tail steps over it and an `ESC 8`
/// after the reset still restores what the `ESC 7` before it saved.
#[test]
fn ris_keeps_the_saved_sgr_pen() {
    let mut term = Terminal::new(4, 8);

    term.feed(b"\x1b[1;31m\x1b7"); // bold red, then DECSC
    term.feed(b"\x1bc"); // RIS
    assert!(
        term.vt.attrs.sgr_eq(&Attributes::default()),
        "the live pen is reset"
    );

    term.feed(b"\x1b8X"); // DECRC, then print with the restored pen
    let cell = &term.grid.row(0).cells[0];
    assert!(cell.attrs.bold(), "bold");
    assert_eq!(cell.attrs.fg(), 1, "red");
}

#[test]
fn xtsave_aliases_alt_screen_modes() {
    // foot stores XTSAVE for modes 47/1047/1049 in one field (xtsave.alt_screen),
    // so a save with one of them and a restore with another share state.
    let mut term = Terminal::new(4, 20);

    // Enter the alt screen, XTSAVE via mode 47, then leave the alt screen.
    term.feed(b"\x1b[?1049h");
    assert!(term.alt_screen);
    term.feed(b"\x1b[?47s"); // save alt-active under the shared key
    term.feed(b"\x1b[?1049l");
    assert!(!term.alt_screen);

    // XTRESTORE via mode 1049 must re-apply what mode 47 saved (alt-active).
    term.feed(b"\x1b[?1049r");
    assert!(
        term.alt_screen,
        "XTSAVE(47) then XTRESTORE(1049) must share the alt-screen slot"
    );

    // The reverse direction shares the slot too: save with 1049, restore with 47.
    term.feed(b"\x1b[?1049s");
    term.feed(b"\x1b[?1049l");
    assert!(!term.alt_screen);
    term.feed(b"\x1b[?47r");
    assert!(
        term.alt_screen,
        "XTSAVE(1049) then XTRESTORE(47) must share the alt-screen slot"
    );
}

#[test]
fn resize_preserves_fitting_scroll_region() {
    // foot preserves a custom DECSTBM scroll region that still fits across a
    // resize (render.c); Hypothesis used to reset it to full every time.
    let mut term = Terminal::new(10, 20);
    term.feed(b"\x1b[3;7r"); // DECSTBM rows 3-7 (1-based) => [2, 7)
    assert_eq!((term.scroll_region.start, term.scroll_region.end), (2, 7));

    // Taller: the region still fits and is preserved verbatim.
    term.resize(12, 20);
    assert_eq!(
        (term.scroll_region.start, term.scroll_region.end),
        (2, 7),
        "a fitting custom scroll region must be preserved across resize"
    );

    // Shorter than the region end: the end clamps to the new height.
    term.resize(5, 20);
    assert_eq!(
        (term.scroll_region.start, term.scroll_region.end),
        (2, 5),
        "an oversized end clamps to the new height; the start still fits"
    );

    // Shorter than the region start: the start resets to 0.
    term.resize(2, 20);
    assert_eq!(
        term.scroll_region.start, 0,
        "a start that no longer fits resets"
    );
}

#[test]
fn resize_full_scroll_region_tracks_new_height() {
    // A full-screen region (end == old rows) must follow the new height, not stay
    // pinned at the old bottom - foot's `end >= old_rows` reset.
    let mut term = Terminal::new(10, 20);
    term.resize(15, 20);
    assert_eq!((term.scroll_region.start, term.scroll_region.end), (0, 15));
}

#[test]
fn resize_resets_linebreak_flag() {
    // foot allocates every row in grid_resize_without_reflow with linebreak=true
    // (grid_row_alloc) and copies only cells/dirty, so a non-reflow resize resets
    // the wrap flag. Hypothesis used to carry the old value across.
    let mut term = Terminal::new(4, 8);
    term.feed(b"0123456789"); // 10 chars in 8 cols -> row 0 wraps
    assert!(
        !term.grid.row(0).linebreak,
        "a wrapped row must have linebreak=false"
    );

    term.resize(6, 8);
    assert!(
        term.grid.row(0).linebreak,
        "a non-reflow resize must reset linebreak to true"
    );
}

#[test]
fn normal_screen_resize_preserves_and_finalizes_selection() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 4);

    term.resize(4, 10);

    assert!(term.has_selection());
    assert_eq!(term.selection_to_text().as_deref(), Some("hello"));
    term.selection_update(0, 8);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello"));
}

#[test]
fn normal_screen_resize_clips_preserved_selection() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 10);

    term.resize(4, 5);

    assert!(term.has_selection());
    assert_eq!(term.selection_to_text().as_deref(), Some("hello"));
}

#[test]
fn normal_screen_resize_clears_selection_truncated_by_width() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.selection_start(0, 6, SelectionKind::Char, false);
    term.selection_update(0, 10);

    term.resize(4, 5);

    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn normal_screen_resize_clears_block_selection_truncated_by_width() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world\r\nsecond line");
    term.selection_start(0, 6, SelectionKind::Block, false);
    term.selection_update(1, 10);

    term.resize(4, 5);

    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn normal_screen_resize_clears_selection_truncated_by_height() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"one\r\ntwo\r\nthree\r\nfour");
    term.selection_start(3, 0, SelectionKind::Char, false);
    term.selection_update(3, 3);

    term.resize(2, 20);

    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn alt_screen_resize_clears_selection() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b[?1047halt text");
    assert!(term.alt_screen);
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 2);
    assert!(term.has_selection());

    term.resize(4, 10);

    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn osc_sets_title() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]0;my title\x07");
    assert_eq!(term.title, "my title");
}

#[test]
fn mouse_off_by_default() {
    let mut term = Terminal::new(24, 80);
    term.mouse_down(1, mev(5, 10));
    assert!(term.reply.is_empty());
}

#[test]
fn mouse_sgr_report() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1000h\x1b[?1006h"); // click tracking + SGR encoding
    assert_eq!(term.mouse_tracking, MouseTracking::Click);
    assert_eq!(term.mouse_reporting, MouseReporting::Sgr);

    term.mouse_down(1, mev(3, 7)); // left button at row 3, col 7
    assert_eq!(term.reply, b"\x1b[<0;8;4M"); // col+1=8, row+1=4
    term.reply.clear();
    term.mouse_up(1, mev(3, 7));
    assert_eq!(term.reply, b"\x1b[<0;8;4m"); // 'm' marks release
}

#[test]
fn mouse_disable_only_resets_the_active_mode() {
    // foot disables a mouse tracking/encoding mode only when it is the active one
    // (csi.c); a disable of a *different* mode is a no-op. Hypothesis used to
    // turn off all tracking / revert encoding unconditionally.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1000h\x1b[?1006h"); // click tracking + SGR encoding
    assert_eq!(term.mouse_tracking, MouseTracking::Click);
    assert_eq!(term.mouse_reporting, MouseReporting::Sgr);

    // Disabling a DIFFERENT tracking mode (1003=motion) must not affect click.
    term.feed(b"\x1b[?1003l");
    assert_eq!(
        term.mouse_tracking,
        MouseTracking::Click,
        "?1003l must not disable the active click tracking"
    );
    // Disabling a DIFFERENT encoding (1015=urxvt) must not revert SGR.
    term.feed(b"\x1b[?1015l");
    assert_eq!(
        term.mouse_reporting,
        MouseReporting::Sgr,
        "?1015l must not revert the active SGR encoding"
    );

    // Disabling the ACTIVE modes does take effect.
    term.feed(b"\x1b[?1000l");
    assert_eq!(term.mouse_tracking, MouseTracking::None);
    term.feed(b"\x1b[?1006l");
    assert_eq!(term.mouse_reporting, MouseReporting::Normal);
}

#[test]
fn mouse_normal_report_and_scroll() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1000h"); // click tracking, default (Normal) encoding
    term.mouse_down(1, mev(0, 0));
    assert_eq!(term.reply, b"\x1b[M\x20\x21\x21"); // 32+0, 32+1, 32+1

    term.reply.clear();
    term.feed(b"\x1b[?1006h"); // switch to SGR
    term.mouse_down(5, mev(0, 0)); // scroll down
    assert_eq!(term.reply, b"\x1b[<65;1;1M"); // 64 (wheel) + 1
}

#[test]
fn alt_scroll_keys_only_on_alt_screen() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1007h"); // enable alternate-scroll
    // On the normal screen the wheel does nothing locally (no scrollback).
    assert_eq!(term.alt_scroll_keys(true), None);
    // On the alt screen it maps to cursor up/down (DECCKM-aware).
    term.feed(b"\x1b[?1049h");
    assert_eq!(term.alt_scroll_keys(true), Some(&b"\x1b[A"[..]));
    assert_eq!(term.alt_scroll_keys(false), Some(&b"\x1b[B"[..]));
    term.feed(b"\x1b[?1h"); // DECCKM -> application cursor keys
    assert_eq!(term.alt_scroll_keys(true), Some(&b"\x1bOA"[..]));
    // Disabling 1007 stops it.
    term.feed(b"\x1b[?1007l");
    assert_eq!(term.alt_scroll_keys(true), None);
}

#[test]
fn horizontal_wheel_encodes_buttons_6_7() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1000h\x1b[?1006h"); // click tracking + SGR
    // Horizontal wheel left = X button 6 -> encoded 64 + (6-4) = 66.
    term.mouse_down(6, mev(0, 0));
    assert_eq!(term.reply, b"\x1b[<66;1;1M");
    term.reply.clear();
    term.mouse_up(6, mev(0, 0));
    assert_eq!(term.reply, b"\x1b[<66;1;1m"); // 6/7 do get a release, unlike 4/5
}

#[test]
fn focus_events_mode() {
    let mut term = Terminal::new(24, 80);
    term.focus_changed(true);
    assert!(term.reply.is_empty()); // disabled by default
    // Enabling 1004 emits the current focus state at once (focused -> I).
    term.feed(b"\x1b[?1004h");
    assert_eq!(term.reply, b"\x1b[I");
    term.reply.clear();
    // A redundant enter (already focused) is suppressed, matching foot's
    // term_kbd_focus_in guard (`if (term->kbd_focus) return;`); only a real
    // transition reports.
    term.focus_changed(true);
    assert!(term.reply.is_empty());
    term.focus_changed(false); // real focus-out -> O
    term.focus_changed(true); // real focus-in  -> I
    assert_eq!(term.reply, b"\x1b[O\x1b[I");
}

#[test]
fn focus_report_on_enable_reflects_state() {
    let mut term = Terminal::new(24, 80);
    term.focus_changed(false); // window is unfocused
    term.feed(b"\x1b[?1004h"); // enabling reports the current (unfocused) state
    assert_eq!(term.reply, b"\x1b[O");
}

#[test]
fn fresh_terminal_is_unfocused_until_first_enter() {
    // foot zero-inits kbd_focus (false): a fresh terminal never reports
    // focus-in before the first keyboard enter. Enabling 1004 immediately must
    // report focus-out (CSI O), not focus-in.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?1004h");
    assert_eq!(term.reply, b"\x1b[O");
    term.reply.clear();
    // After the first enter (focus_changed(true)) a re-enable reports focus-in.
    term.feed(b"\x1b[?1004l");
    term.focus_changed(true);
    term.reply.clear();
    term.feed(b"\x1b[?1004h");
    assert_eq!(term.reply, b"\x1b[I");
}

#[test]
fn ris_preserves_display_scale() {
    // foot's `term_reset` leaves `term->scale` alone: the window owns the field,
    // not the slave.
    let mut term = Terminal::new(24, 80);
    term.set_scale(2.0);
    term.feed(b"\x1bc"); // RIS
    assert_eq!(term.scale, 2.0);
}

#[test]
fn ris_preserves_kbd_focus() {
    // foot's `term_reset` never touches kbd_focus - only real focus crossings
    // update it. Enabling 1004 right after a RIS in a focused window must
    // report focus-in, not a bogus focus-out.
    let mut term = Terminal::new(24, 80);
    term.focus_changed(true);
    term.feed(b"\x1bc"); // RIS
    term.reply.clear();
    term.feed(b"\x1b[?1004h");
    assert_eq!(term.reply, b"\x1b[I");
}

#[test]
fn dsr_status_report() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[5n");
    assert_eq!(term.reply, b"\x1b[0n"); // "device OK"
}

#[test]
fn dsr_cursor_position() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[6n"); // at home
    assert_eq!(term.reply, b"\x1b[1;1R");

    term.reply.clear();
    term.feed(b"\x1b[3;5H\x1b[6n"); // move to row 3, col 5 (1-based)
    assert_eq!(term.reply, b"\x1b[3;5R");
}

#[test]
fn dsr_cursor_position_origin_mode() {
    let mut term = Terminal::new(24, 80);
    // Scroll region rows 5..10 (1-based) + origin mode: row is relative.
    term.feed(b"\x1b[5;10r\x1b[?6h");
    // CUP 2;1 within the region lands on absolute row 6 (5 + 2 - 1).
    term.feed(b"\x1b[2;1H\x1b[6n");
    assert_eq!(term.reply, b"\x1b[2;1R"); // reported relative to region
}

#[test]
fn alt_screen_switch_preserves_normal() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"normal text");
    assert_eq!(row_text(&term, 0), "normal text");

    // Enter alt screen (1049): cursor saved, alt cleared.
    term.feed(b"\x1b[?1049h");
    assert!(term.alt_screen);
    assert_eq!(row_text(&term, 0), ""); // alt starts blank
    term.feed(b"\x1b[HALT");
    assert_eq!(row_text(&term, 0), "ALT");

    // Leave alt screen: the normal grid (and its content) is restored.
    term.feed(b"\x1b[?1049l");
    assert!(!term.alt_screen);
    assert_eq!(row_text(&term, 0), "normal text");
}

#[test]
fn soft_reset_on_alt_preserves_normal_cursor() {
    // DECSTR on the alt screen must flip back to the normal grid WITHOUT moving
    // the cursor to the alt grid's position - foot's term_reset only flips the
    // grid pointer (the per-grid cursor reset is hard-reset only).
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[4;6H"); // normal cursor -> row 4, col 6 (1-based) = (3, 5)
    assert_eq!((term.cursor().row, term.cursor().col), (3, 5));

    term.feed(b"\x1b[?1049h"); // enter alt (saves cursor)
    term.feed(b"\x1b[11;21H"); // move the ALT cursor to (10, 20)
    assert!(term.alt_screen);

    term.feed(b"\x1b[!p"); // DECSTR soft reset
    assert!(!term.alt_screen, "soft reset returns to the normal grid");
    assert_eq!(
        (term.cursor().row, term.cursor().col),
        (3, 5),
        "the normal grid's cursor must be preserved, not set to the alt cursor"
    );
}

#[test]
fn consecutive_scrolls_coalesce() {
    // foot's term_damage_scroll coalesces consecutive same-direction, same-region
    // scrolls into a single move with the summed line count. Hypothesis pushed a
    // separate entry per scroll.
    let mut term = Terminal::new(10, 8);
    term.feed(b"\x1b[S"); // SU by 1
    term.feed(b"\x1b[2S"); // SU by 2
    assert_eq!(
        term.render.scroll_damage.len(),
        1,
        "same-direction, same-region scrolls coalesce"
    );
    assert_eq!(term.render.scroll_damage[0].lines, 3);
    assert!(!term.render.scroll_damage[0].reverse);

    // The opposite direction is a different damage type -> a new entry.
    term.feed(b"\x1b[T"); // SD by 1
    assert_eq!(
        term.render.scroll_damage.len(),
        2,
        "an opposite-direction scroll does not coalesce"
    );
    assert!(term.render.scroll_damage[1].reverse);
}

#[test]
fn resize_drops_scroll_damage() {
    // foot's `render_resize` frees both grids' `scroll_damage`; Hypothesis shares one
    // list, so a resize must drop it - a scroll recorded against the old geometry
    // would otherwise replay as a pixel-block move sized for that geometry.
    let mut term = Terminal::new(4, 8);
    term.feed(b"\x1b[2S");
    assert!(
        !term.render.scroll_damage.is_empty(),
        "SU should record scroll damage"
    );

    term.resize(6, 12);
    assert!(
        term.render.scroll_damage.is_empty(),
        "a resize must drop scroll_damage"
    );
}

#[test]
fn alt_screen_switch_clears_scroll_damage() {
    // foot keeps scroll_damage per grid and frees the outgoing grid's pending
    // scroll moves on a switch (csi.c). Hypothesis shares one list, so a
    // screen switch must clear it - else a scroll recorded for the old grid would
    // be replayed as a pixel-block move over the new grid.
    let mut term = Terminal::new(4, 8);
    // Scroll the normal grid up: records pending scroll damage.
    term.feed(b"\x1b[2S");
    assert!(
        !term.render.scroll_damage.is_empty(),
        "SU should record scroll damage"
    );

    // Enter the alt screen: the normal grid's pending scroll must be dropped.
    term.feed(b"\x1b[?1049h");
    assert!(
        term.render.scroll_damage.is_empty(),
        "entering the alt screen must clear scroll_damage"
    );

    // Scroll on the alt grid, then leave: that pending scroll must be dropped too.
    term.feed(b"\x1b[2S");
    assert!(!term.render.scroll_damage.is_empty());
    term.feed(b"\x1b[?1049l");
    assert!(
        term.render.scroll_damage.is_empty(),
        "leaving the alt screen must clear scroll_damage"
    );
}

#[test]
fn alt_screen_1049_restores_cursor() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[5;10H"); // cursor to row 5, col 10 (1-based)
    assert_eq!(term.cursor().row, 4);
    assert_eq!(term.cursor().col, 9);

    term.feed(b"\x1b[?1049h"); // enter alt - saves cursor
    term.feed(b"\x1b[20;40H"); // move around on alt
    term.feed(b"\x1b[?1049l"); // leave - restores saved cursor

    assert_eq!(term.cursor().row, 4);
    assert_eq!(term.cursor().col, 9);
}

#[test]
fn alt_screen_resize_keeps_both_grids() {
    let mut term = Terminal::new(10, 20);
    term.feed(b"normal");
    term.feed(b"\x1b[?1047h\x1b[Halt-text");
    assert_eq!(row_text(&term, 0), "alt-text");

    // Resize while on alt, then switch back - normal content survives.
    term.resize(12, 24);
    assert_eq!(row_text(&term, 0), "alt-text");
    term.feed(b"\x1b[?1047l");
    assert_eq!(row_text(&term, 0), "normal");
}

#[test]
fn device_attributes_reply() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[c");
    // VT220 + ANSI colour (22) + rectangular editing (28) + OSC52 clipboard (52).
    assert_eq!(term.reply, b"\x1b[?62;22;28;52c");
}

#[test]
fn decrqm_reports_mode_status() {
    let mut term = Terminal::new(24, 80);

    // DEC private form: bracketed paste off -> reset (2), on -> set (1).
    term.feed(b"\x1b[?2004$p");
    assert_eq!(term.reply, b"\x1b[?2004;2$y");
    term.reply.clear();
    term.feed(b"\x1b[?2004h\x1b[?2004$p");
    assert_eq!(term.reply, b"\x1b[?2004;1$y");

    // An unknown private mode -> not recognised (0).
    term.reply.clear();
    term.feed(b"\x1b[?9999$p");
    assert_eq!(term.reply, b"\x1b[?9999;0$y");

    // Modes foot recognises but never implements -> permanently reset (4),
    // not 0: 9 (X10 mouse), 67 (DECBKM), 1001 (highlight mouse), 1005
    // (UTF-8 mouse). C2.
    for mode in [9, 67, 1001, 1005] {
        term.reply.clear();
        term.feed(format!("\x1b[?{mode}$p").as_bytes());
        assert_eq!(term.reply, format!("\x1b[?{mode};4$y").as_bytes());
    }

    // ANSI form: mode 4 (insert mode) off -> reset, on -> set.
    term.reply.clear();
    term.feed(b"\x1b[4$p");
    assert_eq!(term.reply, b"\x1b[4;2$y");
    term.reply.clear();
    term.feed(b"\x1b[4h\x1b[4$p");
    assert_eq!(term.reply, b"\x1b[4;1$y");
}

#[test]
fn secondary_device_attributes_reply() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[>c"); // CSI > c
    // ESC[>1;<6-digit version>;0c - VT220 type, firmware version, 0.
    assert!(term.reply.starts_with(b"\x1b[>1;"));
    assert!(term.reply.ends_with(b";0c"));
    // A non-zero leading parameter is ignored (no reply).
    term.reply.clear();
    term.feed(b"\x1b[>1c");
    assert!(term.reply.is_empty());
}

#[test]
fn tertiary_da_and_xtversion_reply() {
    let mut term = Terminal::new(24, 80);
    // Tertiary DA (CSI = c): DCS ! | <unit id> ST, "HYPO" in hex.
    term.feed(b"\x1b[=c");
    assert_eq!(term.reply, b"\x1bP!|4859504f\x1b\\");
    // A non-zero parameter is ignored.
    term.reply.clear();
    term.feed(b"\x1b[=1c");
    assert!(term.reply.is_empty());

    // XTVERSION (CSI > q): DCS > | hypothesis(version) ST.
    term.reply.clear();
    term.feed(b"\x1b[>q");
    assert!(term.reply.starts_with(b"\x1bP>|hypothesis("));
    assert!(term.reply.ends_with(b")\x1b\\"));
}

#[test]
fn decrqss_replies_for_known_settings() {
    let mut term = Terminal::new(24, 80);

    // DECSTBM: set a scroll region, then request it.
    term.feed(b"\x1b[3;10r");
    term.feed(b"\x1bP$qr\x1b\\");
    assert_eq!(term.reply, b"\x1bP1$r3;10r\x1b\\");

    // DECSCUSR: blinking beam (param 5) -> reply "5 q".
    term.reply.clear();
    term.feed(b"\x1b[5 q");
    term.feed(b"\x1bP$q q\x1b\\");
    assert_eq!(term.reply, b"\x1bP1$r5 q\x1b\\");

    // An unknown setting -> the "invalid" reply.
    term.reply.clear();
    term.feed(b"\x1bP$qZ\x1b\\");
    assert_eq!(term.reply, b"\x1bP0$r\x1b\\");

    // foot's decrqss_put caps collection at 2 bytes, so a request with trailing
    // bytes is truncated to its first two. ` qX` collapses to ` q` and still
    // replies DECSCUSR (the cursor is still the blinking beam set above).
    term.reply.clear();
    term.feed(b"\x1bP$q qX\x1b\\");
    assert_eq!(term.reply, b"\x1bP1$r5 q\x1b\\");
    // A 1-byte query with a trailing byte (`rX`) is NOT collapsed to `r`: it stays
    // 2 bytes, matches nothing, and gets the invalid reply - exactly as foot,
    // whose match is also exact-length (`n == 1 && query[0] == 'r'`).
    term.reply.clear();
    term.feed(b"\x1bP$qrX\x1b\\");
    assert_eq!(term.reply, b"\x1bP0$r\x1b\\");
}

#[test]
fn decrqss_sgr_reply_lists_the_active_attributes() {
    // Apply `sgr`, then ask DECRQSS to report the attributes back.
    #[track_caller]
    fn assert_reports(term: &mut Terminal, sgr: &[u8], reply: &[u8]) {
        term.reply.clear();
        term.feed(sgr);
        term.feed(b"\x1bP$qm\x1b\\");
        assert_eq!(term.reply, reply);
    }

    let mut term = Terminal::new(24, 80);
    // Nothing set reports the leading reset alone.
    assert_reports(&mut term, b"\x1b[0m", b"\x1bP1$r0m\x1b\\");
    // Every boolean attribute, in foot's emission order.
    assert_reports(
        &mut term,
        b"\x1b[0;1;2;3;5;7;8;9m",
        b"\x1bP1$r0;1;2;3;5;7;8;9m\x1b\\",
    );
    // A plain underline reports `4`, each style its own `4:n`.
    assert_reports(&mut term, b"\x1b[0;4m", b"\x1bP1$r0;4m\x1b\\");
    assert_reports(&mut term, b"\x1b[0;4:2m", b"\x1bP1$r0;4:2m\x1b\\");
    assert_reports(&mut term, b"\x1b[0;4:4m", b"\x1bP1$r0;4:4m\x1b\\");
    assert_reports(&mut term, b"\x1b[0;4:5m", b"\x1bP1$r0;4:5m\x1b\\");
    // Bold + 256-colour fg and bg. Every case resets first, so none depends on
    // the last.
    assert_reports(
        &mut term,
        b"\x1b[0;1;38;5;5;48;5;7m",
        b"\x1bP1$r0;1;38:5:5;48:5:7m\x1b\\",
    );
    // A styled + coloured underline.
    assert_reports(
        &mut term,
        b"\x1b[0;4:3;58:5:9m",
        b"\x1bP1$r0;4:3;58:5:9m\x1b\\",
    );
    // Base16 reports through foot's ANSI arithmetic: `n + 30` / `n + 40` for the
    // first eight, `n - 8 + 90` / `n - 8 + 100` for the bright half.
    assert_reports(&mut term, b"\x1b[0;91;42m", b"\x1bP1$r0;91;42m\x1b\\");
    assert_reports(&mut term, b"\x1b[0;31;102m", b"\x1bP1$r0;31;102m\x1b\\");
    // RGB reports in the colon form with the colour-space slot left empty, for the
    // fg, the bg and the underline alike.
    assert_reports(
        &mut term,
        b"\x1b[0;4:3;38:2::1:2:3;48:2::4:5:6;58:2::7:8:9m",
        b"\x1bP1$r0;4:3;38:2::1:2:3;48:2::4:5:6;58:2::7:8:9m\x1b\\",
    );
}

#[test]
fn decset_processes_all_params() {
    let mut term = Terminal::new(24, 80);
    // A single CSI ? ... h with several modes must set every one of them.
    term.feed(b"\x1b[?1;2004;1006h");
    assert!(term.application_cursor_keys); // 1
    assert!(term.bracketed_paste); // 2004
    assert_eq!(term.mouse_reporting, MouseReporting::Sgr); // 1006
    // And DECRST clears them all in one go.
    term.feed(b"\x1b[?1;2004;1006l");
    assert!(!term.application_cursor_keys);
    assert!(!term.bracketed_paste);
    assert_eq!(term.mouse_reporting, MouseReporting::Normal);
}

#[test]
fn niche_meta_modes_track_and_report() {
    let mut term = Terminal::new(24, 80);
    // Defaults (foot's): all on. DECRQM reports 1 (set).
    term.feed(b"\x1b[?1036$p");
    assert_eq!(term.reply, b"\x1b[?1036;1$y");
    // Reset 1034/1036, leave 1035/1042; DECRQM mirrors the new state.
    term.reply.clear();
    term.feed(b"\x1b[?1034l\x1b[?1036l");
    assert!(!term.meta_eight_bit);
    assert!(!term.meta_esc_prefix);
    assert!(term.num_lock_modifier);
    term.feed(b"\x1b[?1034$p");
    assert_eq!(term.reply, b"\x1b[?1034;2$y");
}

#[test]
fn modify_other_keys_toggle_and_query() {
    let mut term = Terminal::new(24, 80);
    // Default: level 1 (off). XTQMODKEYS (CSI ? 4 m) reports "> 4 ; 1 m".
    assert!(!term.modify_other_keys_2);
    term.feed(b"\x1b[?4m");
    assert_eq!(term.reply, b"\x1b[>4;1m");
    // Enable level 2 (CSI > 4 ; 2 m); query now reports 2.
    term.reply.clear();
    term.feed(b"\x1b[>4;2m");
    assert!(term.modify_other_keys_2);
    term.feed(b"\x1b[?4m");
    assert_eq!(term.reply, b"\x1b[>4;2m");
    // Any other value reverts to level 1; the disable form (CSI > 4 n) too.
    term.feed(b"\x1b[>4;1m");
    assert!(!term.modify_other_keys_2);
    term.feed(b"\x1b[>4;2m");
    term.feed(b"\x1b[>4n");
    assert!(!term.modify_other_keys_2);
    // RIS resets the level back to 1.
    term.feed(b"\x1b[>4;2m");
    assert!(term.modify_other_keys_2);
    term.feed(b"\x1bc");
    assert!(!term.modify_other_keys_2);
    // The other XTQMODKEYS resources report their fixed levels (foot): 0
    // (modifyKeyboard) -> 0, 1 (modifyCursorKeys) / 2 (modifyFunctionKeys) -> 1.
    // An absent resource defaults to 0; an unknown one gets no reply at all.
    term.reply.clear();
    term.feed(b"\x1b[?0m");
    assert_eq!(term.reply, b"\x1b[>0;0m");
    term.reply.clear();
    term.feed(b"\x1b[?1m");
    assert_eq!(term.reply, b"\x1b[>1;1m");
    term.reply.clear();
    term.feed(b"\x1b[?2m");
    assert_eq!(term.reply, b"\x1b[>2;1m");
    term.reply.clear();
    term.feed(b"\x1b[?m"); // no resource -> defaults to 0
    assert_eq!(term.reply, b"\x1b[>0;0m");
    term.reply.clear();
    term.feed(b"\x1b[?3m"); // unknown resource -> no reply
    assert!(term.reply.is_empty());
}

#[test]
fn key_modes_maps_every_mode() {
    // `key_modes` is a plain field-for-field copy, but three of the six are
    // named differently on either side (`application_cursor_keys`/`app_cursor`,
    // `application_keypad`/`app_keypad`, `num_lock_modifier`/`num_lock`), so a
    // crossed pair is same-typed and silent - the keyboard would just encode
    // the wrong mode. Set each mode alone and check it, and only it, arrives.

    // A mode's name, the `Terminal` field holding it, and the `KeyModes` field
    // it must reach.
    type ModeCase = (&'static str, fn(&mut Terminal, bool), fn(&KeyModes) -> bool);
    const MODES: [ModeCase; 6] = [
        (
            "1 (DECCKM)",
            |t, v| t.application_cursor_keys = v,
            |m| m.app_cursor,
        ),
        (
            "66 (DECKPAM)",
            |t, v| t.application_keypad = v,
            |m| m.app_keypad,
        ),
        (
            "1035 (numLock)",
            |t, v| t.num_lock_modifier = v,
            |m| m.num_lock,
        ),
        (
            "1036 (metaSendsEscape)",
            |t, v| t.meta_esc_prefix = v,
            |m| m.meta_esc_prefix,
        ),
        (
            "1034 (eightBitMeta)",
            |t, v| t.meta_eight_bit = v,
            |m| m.meta_eight_bit,
        ),
        (
            "XTMODKEYS level 2",
            |t, v| t.modify_other_keys_2 = v,
            |m| m.modify_other_keys_2,
        ),
    ];

    // Start from every mode off; each case sets its own and puts it back. A
    // missed reset fails the next case, which would then see two arrive.
    let mut term = Terminal::new(24, 80);
    for (_, set, _) in MODES {
        set(&mut term, false);
    }
    for (name, set, _) in MODES {
        set(&mut term, true);
        let modes = term.key_modes();
        // The modes that arrived, by name: exactly the one that was set. A
        // crossed pair shows up as the other mode's name on the left.
        let arrived: Vec<&str> = MODES
            .into_iter()
            .filter(|&(_, _, get)| get(&modes))
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(arrived, [name], "with only mode {name} set");
        set(&mut term, false);
    }
}

#[test]
fn xtgettcap_replies_for_known_and_unknown() {
    let mut term = Terminal::new(24, 80);
    // Query "Co" (436f) - colours = "256" (323536), and an unknown "ZZ".
    term.feed(b"\x1bP+q436f;5a5a\x1b\\");
    assert_eq!(
        term.reply,
        b"\x1bP1+r436f=323536\x1b\\\x1bP0+r5a5a\x1b\\".to_vec()
    );

    // A boolean capability ("bce" = 626365) replies with no value.
    term.reply.clear();
    term.feed(b"\x1bP+q626365\x1b\\");
    assert_eq!(term.reply, b"\x1bP1+r626365\x1b\\".to_vec());

    // An empty request -> a bare error reply.
    term.reply.clear();
    term.feed(b"\x1bP+q\x1b\\");
    assert_eq!(term.reply, b"\x1bP0+r\x1b\\".to_vec());

    // "RGB" (524742) = "8" (38): the truecolor capability tmux probes for to
    // decide whether to forward 24-bit colour. Must be answered or tmux
    // downsamples to 256 colours.
    term.reply.clear();
    term.feed(b"\x1bP+q524742\x1b\\");
    assert_eq!(term.reply, b"\x1bP1+r524742=38\x1b\\".to_vec());

    // "Tc" (5463) is the other truecolor cap tmux probes; it is answered as a
    // boolean (a positive reply to either Tc or RGB enables 24-bit passthrough).
    // Boolean caps reply without a value.
    term.reply.clear();
    term.feed(b"\x1bP+q5463\x1b\\");
    assert_eq!(term.reply, b"\x1bP1+r5463\x1b\\".to_vec());

    // The table is generated from terminfo/hypothesis.info, so it answers every
    // capability Hypothesis implements. Spot check a string cap: "Sync" (53796e63) =
    // "\E[?2026%?%p1%{1}%-%tl%eh%;"
    // (synchronized output / DECSET 2026). The value is hex-encoded with ESC
    // (0x1b -> "1b") leading.
    term.reply.clear();
    term.feed(b"\x1bP+q53796e63\x1b\\");
    let expected_sync = {
        let value = b"\x1b[?2026%?%p1%{1}%-%tl%eh%;";
        let mut hex = String::new();
        for b in value {
            write!(hex, "{b:02X}").unwrap();
        }
        format!("\x1bP1+r53796e63={hex}\x1b\\").into_bytes()
    };
    assert_eq!(term.reply, expected_sync);

    // foot's XTGETTCAP-only pseudo-caps (not in the terminfo table): TN/name =
    // the terminal name ("hypothesis"), and query-os-name = the running OS kernel
    // (uname, runtime). The value is hex-encoded uppercase, so "hypothesis" is
    // "6879706F746865736973". (D)
    term.reply.clear();
    term.feed(b"\x1bP+q544e\x1b\\"); // "TN"
    assert_eq!(
        term.reply,
        b"\x1bP1+r544e=6879706F746865736973\x1b\\".to_vec()
    );

    term.reply.clear();
    term.feed(b"\x1bP+q6e616d65\x1b\\"); // "name"
    assert_eq!(
        term.reply,
        b"\x1bP1+r6e616d65=6879706F746865736973\x1b\\".to_vec()
    );

    // "query-os-name" (71756572792d6f732d6e616d65): the value is the runtime
    // uname, so assert a successful value reply (not the P0+r error) with a
    // non-empty hex value.
    term.reply.clear();
    term.feed(b"\x1bP+q71756572792d6f732d6e616d65\x1b\\");
    let prefix = b"\x1bP1+r71756572792d6f732d6e616d65=";
    assert!(
        term.reply.starts_with(prefix) && term.reply.ends_with(b"\x1b\\"),
        "query-os-name must get a value reply, got {:?}",
        term.reply
    );
    assert!(
        term.reply.len() > prefix.len() + 2,
        "query-os-name value must be non-empty"
    );
}

#[test]
fn xtgettcap_keeps_the_dcs_buffer_allocated() {
    // `dcs_hook` and `dcs_unhook` both `clear()` the DCS buffer rather than
    // dropping it, so its capacity carries from one sequence to the next - tmux
    // probes a long run of capabilities at startup, one DCS each. The reply has
    // to take the buffer out of `self` to keep slices of it borrowed across the
    // `&mut self` writes, so it is the one place that can lose the allocation by
    // leaving the emptied replacement behind.
    let mut term = Terminal::new(4, 20);
    // Four hex-encoded names, long enough that the buffer cannot be a stub.
    term.feed(b"\x1bP+q544e;544e;544e;544e\x1b\\");
    assert!(
        term.vt.dcs.is_empty(),
        "dcs_unhook clears the buffer after the reply"
    );
    let grown = term.vt.dcs.capacity();
    assert!(
        grown >= 23,
        "the buffer's allocation must survive the reply, got capacity {grown}"
    );

    // A payload too large to be a capability query sheds its buffer instead, as
    // `action_osc_end` does for `vt.osc` - otherwise one oversized DCS would pin
    // its peak for the life of the terminal.
    let mut big = Terminal::new(4, 20);
    let mut seq = b"\x1bP+q".to_vec();
    seq.extend(std::iter::repeat_n(b'4', 8192));
    seq.extend_from_slice(b"\x1b\\");
    big.feed(&seq);
    assert_eq!(big.vt.dcs.capacity(), 0);

    // One byte under the threshold sheds it too: what an oversized DCS pins is
    // the allocation, and a `Vec` doubling to hold 4095 bytes holds 4096, so a
    // payload that never reaches the threshold by length still parks the whole
    // buffer for the process lifetime.
    let mut edge = Terminal::new(4, 20);
    let mut seq = b"\x1bP+q".to_vec();
    seq.extend(std::iter::repeat_n(b'4', 4095));
    seq.extend_from_slice(b"\x1b\\");
    edge.feed(&seq);
    assert_eq!(edge.vt.dcs.capacity(), 0);

    // An empty query replies without ever reaching the name loop, answering
    // before the take rather than taking and putting back - the exit that used to
    // carry a restore of its own to miss.
    term.feed(b"\x1bP+q\x1b\\");
    assert_eq!(
        term.vt.dcs.capacity(),
        grown,
        "an empty query must not drop the buffer either"
    );
}

#[test]
fn xtgettcap_collects_past_256_bytes() {
    // foot's xtgettcap_put grows the DCS buffer unbounded; tmux probes many caps
    // in a single `+ q a;b;c;...`. A request whose hex payload exceeds the old
    // 256-byte collection cap must still answer EVERY capability: the tail must
    // not be dropped, and a cap straddling the old boundary must not be cut
    // mid-byte (odd-length hex) into a spurious error reply.
    // 60 copies of "Co" (436f, colours = "256" = 323536), ';'-joined: the payload
    // is 5*60 - 1 = 299 hex bytes, well past 256. (Under the old cap only the
    // first ~51 fit, the 52nd was cut to a lone "4" -> odd hex -> error, and the
    // rest were dropped entirely.)
    const N: usize = 60;
    let mut term = Terminal::new(24, 80);
    let payload = vec!["436f"; N].join(";");
    let mut req = b"\x1bP+q".to_vec();
    req.extend_from_slice(payload.as_bytes());
    req.extend_from_slice(b"\x1b\\");
    term.feed(&req);

    let needle = b"\x1bP1+r436f=323536\x1b\\";
    let count = term
        .reply
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count();
    assert_eq!(
        count, N,
        "every capability must be answered, none truncated"
    );
    // No error replies: a mid-byte cut or a dropped/garbled tail would emit 0+r.
    assert!(
        !term.reply.windows(5).any(|w| w == b"\x1bP0+r"),
        "truncation must not produce a spurious error reply"
    );
}

#[test]
fn synchronized_output_toggle() {
    let mut term = Terminal::new(24, 80);
    assert!(!term.sync_updates);

    // DECSET 2026 begins, DECRST 2026 ends.
    term.feed(b"\x1b[?2026h");
    assert!(term.sync_updates);
    term.feed(b"\x1b[?2026l");
    assert!(!term.sync_updates);

    // DCS = 1 s begins, DCS = 2 s ends (ST-terminated).
    term.feed(b"\x1bP=1s\x1b\\");
    assert!(term.sync_updates);
    term.feed(b"\x1bP=2s\x1b\\");
    assert!(!term.sync_updates);
}

#[test]
fn decstr_soft_reset() {
    let mut term = Terminal::new(24, 80);
    // Set a pile of modes + SGR + a scroll region + alt screen, then DECSTR.
    term.feed(b"\x1b[?1h\x1b[?7l\x1b[?25l\x1b[4h\x1b[?2004h");
    term.feed(b"\x1b[?1000h\x1b[?1006h\x1b[?1049h");
    term.feed(b"\x1b[3;10r"); // scroll region
    term.feed(b"\x1b[1;31mtext"); // bold + colour
    assert!(term.alt_screen);

    term.feed(b"\x1b[!p"); // DECSTR

    assert!(!term.application_cursor_keys);
    assert!(term.auto_margin);
    assert!(!term.hide_cursor);
    assert!(!term.insert_mode);
    assert!(!term.bracketed_paste);
    assert_eq!(term.mouse_tracking, MouseTracking::None);
    assert_eq!(term.mouse_reporting, MouseReporting::Normal);
    assert!(!term.alt_screen, "DECSTR returns to the normal screen");
    assert_eq!(term.scroll_region.start, 0);
    assert_eq!(term.scroll_region.end, term.rows);
    assert!(term.vt.attrs.sgr_eq(&Attributes::default()), "SGR cleared");
}

/// A soft reset repaints the screen, which foot's does not.
///
/// DECSTR clears DECSCNM, and no cell changed, so nothing dirties a row: without
/// a full repaint the screen keeps the inverted colours it was painted with.
/// foot damages when DECSCNM changes by escape sequence and in the hard tail,
/// neither of which covers the reset (port.rst: decstr-repaints-nothing).
#[test]
fn decstr_repaints_what_reverse_video_left_inverted() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"text");
    assert!(term.take_render_full(), "the first frame is a full one");
    term.feed(b"\x1b[?5h"); // DECSCNM on - the mode handler damages
    assert!(term.take_render_full(), "DECSCNM raises it");
    assert!(!term.take_render_full(), "and a frame goes by");

    term.feed(b"\x1b[!p"); // DECSTR

    assert!(!term.reverse_video, "DECSCNM cleared");
    assert!(term.take_render_full(), "screen still painted inverted");
}

#[test]
fn overflow_prepass_dirties_neighbors() {
    // Simulate a settled frame, then a single dirty cell in the middle of a
    // run of overflowing glyphs. The pre-pass must dirty the whole run.
    let mut term = Terminal::new(1, 7);
    // A settled frame: every cell rendered (clean) and confined to its box -
    // foot's `render_cell` sets `confined = true` on every painted cell.
    for c in 0..7 {
        term.grid.row_mut(0).cells[c].attrs.set_clean(true);
        term.grid.row_mut(0).cells[c].attrs.set_confined(true);
    }
    term.grid.row_mut(0).dirty = false;
    // Cells 1..=4 overflow their box (e.g. a run of overhanging glyphs):
    // `confined == false`, as the renderer leaves them after a paint (render.c).
    for c in [1, 2, 3, 4] {
        term.grid.row_mut(0).cells[c].attrs.set_confined(false);
    }
    // Cell 3's content changed this frame.
    term.grid.row_mut(0).cells[3].attrs.set_clean(false);
    term.grid.row_mut(0).dirty = true;

    term.dirty_overflow_neighbors();

    let dirty: Vec<usize> = (0..7)
        .filter(|&c| !term.grid.row(0).cells[c].attrs.clean())
        .collect();
    // Left walk: 2,1 overflow into the run -> dirtied; 0 doesn't -> stops.
    // Right walk: 3,4 overflow -> dirtied; 5 doesn't but is repainted as the
    // first confined cell, then stops. 6 untouched.
    assert_eq!(dirty, vec![1, 2, 3, 4, 5]);
    assert!(term.grid.row(0).cells[0].attrs.clean() && term.grid.row(0).cells[6].attrs.clean());
}

#[test]
fn clearing_overflowing_glyph_repaints_neighbor() {
    // A glyph that overflows its box (foot's `confined == false`) - e.g. a
    // flashing bullet that spills into the next cell - must repaint its right
    // neighbour when it is overwritten/cleared. Otherwise the stranded overhang
    // ("screen-junk") stays in that neighbour. This exercises the present()
    // pipeline's terminal-side bookkeeping through the real print path, which is
    // where the `confined`-reset-on-write actually happens.
    let mut term = Terminal::new(1, 4);
    term.feed(b"\x1b[?25l"); // hide the cursor so dirty_cursor can't dirty col 2

    // Settled frame: every cell rendered (clean + confined), except col 1 whose
    // glyph overflowed into col 2 (confined == false) - exactly the state the
    // renderer leaves after painting an overflowing glyph (foot render.c).
    for c in 0..4 {
        let a = &mut term.grid.row_mut(0).cells[c].attrs;
        a.set_clean(true);
        a.set_confined(true);
    }
    term.grid.row_mut(0).cells[1].attrs.set_confined(false);
    term.grid.row_mut(0).dirty = false;

    // The app clears col 1 (prints a blank over the overflowing glyph). The print
    // path rewrites the cell's attrs, resetting `confined` to false (foot's zeroed
    // default - the conservative "this cell may overflow").
    term.feed(b"\x1b[1;2H ");
    assert!(
        !term.grid.row(0).cells[1].attrs.clean(),
        "rewritten col 1 is dirty"
    );
    assert!(
        !term.grid.row(0).cells[1].attrs.confined(),
        "rewriting a cell resets confined"
    );

    // Pre-pass: the dirty col 1 (not confined) must drag col 2 back into the dirty
    // set so its leftover overhang is repainted.
    term.dirty_cursor();
    term.dirty_overflow_neighbors();
    assert!(
        !term.grid.row(0).cells[2].attrs.clean(),
        "right neighbour of a cleared overflowing glyph must be repainted"
    );
}

#[test]
fn erased_line_marks_hard_break() {
    let mut term = Terminal::new(4, 10);
    term.feed(b"top\r\nbot");
    // IL at row 2 scrolls "bot" down and clears row 1 via erase_line, which
    // must mark the blank row as a hard break (foot's erase_line).
    term.feed(b"\x1b[2;1H\x1b[L");
    assert!(term.grid.row(1).linebreak);
}

#[test]
fn rectangular_fill_erase_copy_attrs() {
    let mut term = Terminal::new(6, 10);

    // DECFRA: fill rows 1..=3, cols 2..=5 with 'X'.
    term.feed(b"\x1b[88;2;3;4;6$x"); // ch=88('X'), top=2,left=3,bottom=4,right=6 (1-based)
    assert_eq!(term.grid.row(1).cells[2].wc, b'X' as u32);
    assert_eq!(term.grid.row(3).cells[5].wc, b'X' as u32);
    assert_eq!(term.grid.row(1).cells[1].wc, 0); // just outside
    assert_eq!(term.grid.row(4).cells[2].wc, 0);

    // DECERA: erase the inner rectangle rows 2..=3, cols 3..=4.
    term.feed(b"\x1b[3;4;4;5$z");
    assert_eq!(term.grid.row(2).cells[3].wc, 0);
    assert_eq!(term.grid.row(1).cells[2].wc, b'X' as u32); // outside erase, kept

    // DECCARA: make row 1, cols 3..=5 bold.
    term.feed(b"\x1b[2;4;2;6;1$r");
    assert!(term.grid.row(1).cells[3].attrs.bold());
    assert!(!term.grid.row(1).cells[2].attrs.bold());

    // DECRARA: toggle reverse on the same cells (off -> on).
    term.feed(b"\x1b[2;4;2;6;7$t");
    assert!(term.grid.row(1).cells[3].attrs.reverse());

    // DECCRA: copy rows 1..=1, cols 2..=5 to dest at row 5, col 0.
    term.feed(b"\x1b[2;3;2;6;1;6;1;1$v");
    assert_eq!(term.grid.row(5).cells[0].wc, b'X' as u32);
    assert!(term.grid.row(5).cells[1].attrs.bold()); // attributes copy too
}

#[test]
fn deccra_copies_multi_row_rectangle() {
    // A multi-row DECCRA must copy every row. foot's degenerate-bounds check
    // (`dst_bottom > dst_top`) drops any multi-row destination - a foot bug;
    // Hypothesis uses `dst_top > dst_bottom` per DEC STD 070, matching VTE.
    let mut term = Terminal::new(6, 10);
    term.feed(b"\x1b[1;1HABC"); // row 0, cols 0..=2
    term.feed(b"\x1b[2;1HDEF"); // row 1
    term.feed(b"\x1b[3;1HGHI"); // row 2

    // Copy source rows 1..=3, cols 1..=3 (1-based) to dest top=4, left=5.
    term.feed(b"\x1b[1;1;3;3;1;4;5;1$v");

    // All three destination rows (3..=5), cols 4..=6, match the source.
    let dst = |r: i32| -> String {
        (4..7)
            .map(|c| char::from_u32(term.grid.row(r).cells[c as usize].wc).unwrap_or(' '))
            .collect()
    };
    assert_eq!(dst(3), "ABC");
    assert_eq!(dst(4), "DEF"); // 2nd row - dropped by foot's buggy check
    assert_eq!(dst(5), "GHI"); // 3rd row - likewise
    // Source is untouched (no overlap).
    assert_eq!(term.grid.row(0).cells[0].wc, b'A' as u32);
}

#[test]
fn tab_marks_written_cells_unclean() {
    // foot's HT case sets clean = 0 on the TAB cell and every filler space
    // (vt.c), not just the row dirty flag. Mark the target cells clean first
    // (the renderer normally sets the bit; fresh cells start un-clean) so we
    // can observe HT clearing it. C4.
    let mut term = Terminal::new(4, 80);
    for c in 0..8 {
        term.grid.row_mut(0).cells[c].attrs.set_clean(true);
    }
    term.feed(b"\t"); // HT: col 0 -> next tab stop (col 8); writes cells 0..=7
    assert_eq!(term.grid.row(0).cells[0].wc, b'\t' as u32);
    for c in 0..8 {
        assert!(
            !term.grid.row(0).cells[c].attrs.clean(),
            "tab cell {c} marked un-clean"
        );
    }
}

#[test]
fn tab_at_last_column_stamps_marker_only_when_blank() {
    // At the last column next_tab_stop returns the same column (new_col ==
    // start_col). foot still stamps a TAB marker there if the cell is blank
    // (its emit_tab_char seeds from the start cell), but never overwrites a
    // non-blank cell (vt.c HT case).
    let mut term = Terminal::new(4, 80);
    term.feed(b"\x1b[80G\t"); // CHA to column 80 (col 79), then HT
    assert_eq!(term.grid.row(0).cells[79].wc, b'\t' as u32);

    let mut term = Terminal::new(4, 80);
    term.grid.row_mut(0).cells[79].wc = b'X' as u32;
    term.feed(b"\x1b[80G\t");
    assert_eq!(
        term.grid.row(0).cells[79].wc,
        b'X' as u32,
        "HT must not overwrite a non-blank last column"
    );
}

#[test]
fn osc22_sets_pointer_shape() {
    let mut term = Terminal::new(24, 80);
    // No OSC-22 user cursor yet (foot's NULL mouse_user_cursor).
    assert_eq!(term.pointer_shape, None);
    term.feed(b"\x1b]22;text\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::Text));
    assert!(term.pointer_shape_dirty);
    // An empty name clears the user cursor (back to grid logic), not the arrow.
    term.feed(b"\x1b]22;\x07");
    assert_eq!(term.pointer_shape, None);
    // "pointer" maps to the link/hand cursor.
    term.feed(b"\x1b]22;pointer\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::Pointer));
    // M-WIN-1: an explicit "default"/"arrow" is a resolvable user cursor
    // (Some(Default)), distinct from "no cursor" (None); foot honours it even
    // while the pointer is grabbed.
    term.feed(b"\x1b]22;default\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::Default));
    // Names from foot's cursor_string_to_server_shape table that hypothesis used to
    // mishandle or miss - each its own wp_cursor_shape, not an approximation.
    term.feed(b"\x1b]22;move\x07"); // was folded to Grabbing
    assert_eq!(term.pointer_shape, Some(PointerShape::Move));
    term.feed(b"\x1b]22;no-drop\x07"); // was folded to NotAllowed
    assert_eq!(term.pointer_shape, Some(PointerShape::NoDrop));
    term.feed(b"\x1b]22;hand1\x07"); // grab's xcursor alias, was Pointer
    assert_eq!(term.pointer_shape, Some(PointerShape::Grab));
    term.feed(b"\x1b]22;context-menu\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::ContextMenu));
    term.feed(b"\x1b]22;ne-resize\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::NeResize));
    term.feed(b"\x1b]22;zoom-in\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::ZoomIn));
    // dnd-ask / all-resize are cursor-shape v2 shapes: resolved here regardless,
    // dropped by the window layer when the compositor only offers v1.
    term.feed(b"\x1b]22;dnd-ask\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::DndAsk));
    term.feed(b"\x1b]22;all-resize\x07");
    assert_eq!(term.pointer_shape, Some(PointerShape::AllResize));
    // An unrecognised name has no wp_cursor_shape equivalent: clear (grid logic).
    term.feed(b"\x1b]22;bogus-name\x07");
    assert_eq!(term.pointer_shape, None);
}

#[test]
fn osc4_sets_and_queries_palette() {
    let mut term = Terminal::new(24, 80);
    // Set palette entry 1 to pure red, then read it back.
    term.feed(b"\x1b]4;1;rgb:ff/00/00\x07");
    assert_eq!(term.colors.table[1], 0xff_00_00);

    term.reply.clear();
    term.feed(b"\x1b]4;1;?\x07"); // BEL-terminated query -> BEL reply
    assert_eq!(term.reply, b"\x1b]4;1;rgb:ffff/0000/0000\x07");
}

#[test]
fn osc_default_colors_set_query_reset() {
    let mut term = Terminal::new(24, 80);
    let default_fg = term.colors.fg;
    let default_cursor = term.colors.cursor;

    // OSC 10/11/12 set fg, bg, cursor.
    term.feed(b"\x1b]10;rgb:11/22/33\x1b\\");
    term.feed(b"\x1b]11;#445566\x1b\\");
    term.feed(b"\x1b]12;rgb:77/88/99\x1b\\");
    assert_eq!(term.colors.fg, 0x11_22_33);
    assert_eq!(term.colors.bg, 0x44_55_66);
    assert_eq!(term.colors.cursor, Some(0x77_88_99));

    // ST-terminated query -> ST reply, channels doubled.
    term.reply.clear();
    term.feed(b"\x1b]11;?\x1b\\");
    assert_eq!(term.reply, b"\x1b]11;rgb:4444/5555/6666\x1b\\");

    // OSC 12 query reports the cursor colour set above.
    term.reply.clear();
    term.feed(b"\x1b]12;?\x07");
    assert_eq!(term.reply, b"\x1b]12;rgb:7777/8888/9999\x07");

    // OSC 110/111/112 reset to defaults.
    term.feed(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07");
    assert_eq!(term.colors.fg, default_fg);
    // OSC 112 resets to the *configured* cursor colour, as foot does (its case
    // 112 assigns the theme's `cursor.cursor`), not to "unset".
    assert_eq!(term.colors.cursor, default_cursor);

    // Reverse-video (`None`) is the one default whose reply is worth pinning: an
    // OSC 12 query answers BLACK, matching foot (its 1<<31 cursor_bg sentinel
    // masks to rgb:0000/0000/0000) rather than the cell foreground. A configured
    // colour comes back through the field and path the query above checks.
    if default_cursor.is_none() {
        term.reply.clear();
        term.feed(b"\x1b]12;?\x07");
        assert_eq!(term.reply, b"\x1b]12;rgb:0000/0000/0000\x07");
    }
}

#[test]
fn osc11_bg_change_forces_full_repaint_for_margins() {
    // A default-background change (OSC 11, and the OSC 111 reset) must force a
    // full repaint so the margin slivers - cleared to the default bg - are
    // re-filled. foot's osc_dispatch calls term_damage_margins, which makes
    // grid_render take the force_full_repaint path. A default foreground change
    // (OSC 10) only dirties cells, no margin repaint.
    let mut term = Terminal::new(24, 80);

    // OSC 10 (fg) must NOT force a full repaint.
    term.clear_render_dirty();
    term.render.render_full = false;
    term.feed(b"\x1b]10;rgb:11/22/33\x1b\\");
    assert!(
        !term.render.render_full,
        "OSC 10 (fg) must not force a full repaint"
    );

    // OSC 11 (bg) must force a full repaint (margins).
    term.render.render_full = false;
    term.feed(b"\x1b]11;#445566\x1b\\");
    assert!(
        term.render.render_full,
        "OSC 11 (bg) must force a full repaint to re-clear the margins"
    );

    // OSC 111 (bg reset) must likewise force a full repaint.
    term.render.render_full = false;
    term.feed(b"\x1b]111\x07");
    assert!(
        term.render.render_full,
        "OSC 111 (bg reset) must force a full repaint to re-clear the margins"
    );
}

#[test]
fn osc_selection_colors_set_query_reset() {
    let mut term = Terminal::new(24, 80);
    // OSC 17 sets the selection background, 19 the selection foreground.
    term.feed(b"\x1b]17;rgb:11/22/33\x1b\\");
    term.feed(b"\x1b]19;#445566\x1b\\");
    assert_eq!(term.colors.selection_bg, Some(0x11_22_33));
    assert_eq!(term.colors.selection_fg, Some(0x44_55_66));

    // Query 17 -> selection background, channels doubled.
    term.reply.clear();
    term.feed(b"\x1b]17;?\x1b\\");
    assert_eq!(term.reply, b"\x1b]17;rgb:1111/2222/3333\x1b\\");

    // 117/119 reset to Hypothesis's reverse-video default (None).
    term.feed(b"\x1b]117\x07\x1b]119\x07");
    assert_eq!(term.colors.selection_bg, None);
    assert_eq!(term.colors.selection_fg, None);

    // After reset, a query for the reverse-video default replies BLACK, matching
    // foot (its 0x80000000 selection sentinel masks to rgb:0000/0000/0000) - not
    // the effective paint colour.
    term.reply.clear();
    term.feed(b"\x1b]17;?\x07");
    assert_eq!(term.reply, b"\x1b]17;rgb:0000/0000/0000\x07");
    term.reply.clear();
    term.feed(b"\x1b]19;?\x07");
    assert_eq!(term.reply, b"\x1b]19;rgb:0000/0000/0000\x07");
}

#[test]
fn osc_selection_color_change_forces_repaint() {
    let mut term = Terminal::new(4, 20);
    // foot assigns selection_bg/fg on OSC 17/19 but does NO damage, so a visible
    // selection keeps its old colour until the next redraw. hypothesis forces a full
    // repaint so the highlight updates at once (port.rst: osc17-19-immediate-repaint).
    term.render.render_full = false;
    term.feed(b"\x1b]17;rgb:11/22/33\x1b\\");
    assert!(term.render.render_full, "OSC 17 must force a repaint");
    term.render.render_full = false;
    term.feed(b"\x1b]19;#445566\x1b\\");
    assert!(term.render.render_full, "OSC 19 must force a repaint");
}

#[test]
fn osc_empty_code_sets_title() {
    // foot's osc_dispatch leaves param=0 for an empty code (the OSC begins with
    // ';'), i.e. OSC 0 = set title. Hypothesis used to ignore an unparsable code.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b];hello\x07");
    assert_eq!(term.title, "hello");
}

#[test]
fn osc_leading_plus_code_is_rejected() {
    // A non-digit byte in the code (e.g. a leading '+') is UNHANDLED in foot's
    // digit loop; Rust's integer parser would otherwise accept '+'. `+11;...`
    // must NOT change the background.
    let mut term = Terminal::new(24, 80);
    let bg = term.colors.bg;
    term.feed(b"\x1b]+11;rgb:11/22/33\x07");
    assert_eq!(
        term.colors.bg, bg,
        "a '+'-prefixed OSC code must be ignored"
    );
}

#[test]
fn osc4_double_semicolon_repairs() {
    // foot parses OSC 4 with strtok, which collapses consecutive ';', so `4;;1;...`
    // still pairs (1, spec). Hypothesis's split-based parser used to bail on the empty
    // token.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]4;;1;rgb:ff/00/00\x07");
    assert_eq!(term.colors.table[1], 0xff_00_00);
}

#[test]
fn osc4_bad_index_stops_without_shifting() {
    // A malformed index must abandon the rest of the batch, not re-pair the
    // remaining tokens (which would shift every later pair by one). Index 1
    // is set; the junk field stops processing so index 2 stays untouched.
    let mut term = Terminal::new(24, 80);
    let orig2 = term.colors.table[2];
    term.feed(b"\x1b]4;1;rgb:ff/00/00;junk;2;rgb:00/ff/00\x07");
    assert_eq!(term.colors.table[1], 0xff_00_00);
    assert_eq!(
        term.colors.table[2], orig2,
        "a bad index must not let later pairs apply at a shifted offset"
    );
}

#[test]
fn colored_underline_repaints_on_any_palette_change() {
    // foot's term_damage_color underline pass matches on color_src ALONE
    // (terminal.c), with no index check, so any BASE256 palette change
    // dirties every BASE256-coloured underline. Hypothesis previously also required
    // the index to match, so an underline coloured index N could miss a repaint.
    let mut term = Terminal::new(2, 8);
    // A single underline coloured with palette index 5 (SGR 58:5:5 -> BASE256).
    term.feed(b"\x1b[4m\x1b[58:5:5mAB\x1b[m");
    term.clear_render_dirty();
    assert!(
        term.grid.row(0).cells[0].attrs.clean(),
        "cells should be clean after a presented frame"
    );

    // Change a DIFFERENT palette index (3). The cells' own colours are default,
    // so only the underline pass can dirty them - and it must, matching foot.
    term.feed(b"\x1b]4;3;rgb:00/ff/00\x07");
    assert!(
        !term.grid.row(0).cells[0].attrs.clean(),
        "a BASE256 underline must repaint on any palette change (color_src match)"
    );
}

#[test]
fn scan_full_dirty_rows_collects_full_rows_and_full_repaint() {
    // foot's reapply_old_damage scan: a row is "full" only when every cell is
    // dirty; one clean cell drops it and rules out a whole-viewport repaint.
    let (rows, cols) = (5, 8);
    let mut term = Terminal::new(rows, cols);
    // Start from a fully clean viewport (a fresh grid is all-dirty).
    for r in 0..rows {
        let row = term.grid.row_mut(r);
        row.dirty = false;
        for cell in &mut row.cells {
            cell.attrs.set_clean(true);
        }
    }

    // Rows 1 and 2 fully dirty (contiguous -> one interval); row 3 is dirty but
    // has one clean cell, so it is not "full".
    for r in [1, 2, 3] {
        let row = term.grid.row_mut(r);
        row.dirty = true;
        for cell in &mut row.cells {
            cell.attrs.set_clean(false);
        }
    }
    term.grid.row_mut(3).cells[4].attrs.set_clean(true);

    let mut full_rows = Vec::new();
    assert!(
        !term.scan_full_dirty_rows(&mut full_rows),
        "clean rows (0, 4) rule out a full repaint"
    );
    assert_eq!(
        full_rows,
        vec![(1, 3)],
        "rows 1 and 2 are fully dirty and merge into one interval"
    );

    // Every cell of every row dirty -> full repaint, the whole viewport as one
    // interval. The same buffer serves both scans, as the present path reuses
    // one across frames: the second call must clear the first's rows.
    term.mark_all_dirty();
    assert!(
        term.scan_full_dirty_rows(&mut full_rows),
        "every cell dirty -> full repaint"
    );
    assert_eq!(full_rows, vec![(0, rows)]);

    // A clean *row* rules out a full repaint on its own. The first case above
    // cannot show that: row 3's clean cell clears the same flag, so the branch
    // taken for rows 0 and 4 never has to work. Here every dirty row is fully
    // dirty, leaving the undirtied row as the only reason.
    let row = term.grid.row_mut(2);
    row.dirty = false;
    for cell in &mut row.cells {
        cell.attrs.set_clean(true);
    }
    assert!(
        !term.scan_full_dirty_rows(&mut full_rows),
        "an undirtied row rules out a full repaint"
    );
    assert_eq!(full_rows, vec![(0, 2), (3, rows)]);
}

#[test]
fn dirty_color_underline_pass_dirties_exact_spans() {
    // The dirty_color underline pass must dirty EXACTLY the cells under each
    // underline run whose color_src matches the changed source (foot's
    // term_damage_color: match on color_src alone, no index check) and nothing
    // else. Pins the span boundaries the in-place iteration produces; an
    // off-by-one in start/end would dirty the wrong columns.
    let mut term = Terminal::new(2, 10);
    // cols 0-1 plain; 2-4 BASE256 underline (idx 5); 5-6 plain; 7-8 BASE256
    // underline (idx 2); col 9 plain. fg/bg stay default, so only the underline
    // pass (the refactored code) can dirty anything.
    term.feed(b"ab\x1b[4m\x1b[58:5:5mcde\x1b[mfg\x1b[4m\x1b[58:5:2mhi\x1b[mj");
    let ranges: Vec<(i32, i32)> = term
        .grid
        .row(0)
        .underline_ranges()
        .iter()
        .filter(|r| r.data.color_src == ColorSource::Base256)
        .map(|r| (r.start, r.end))
        .collect();
    assert_eq!(ranges, vec![(2, 4), (7, 8)], "two BASE256 underline runs");

    mark_all_clean(&mut term);
    // Index 9 is used by NEITHER underline; color_src still matches, so both runs
    // repaint - exactly over their own columns.
    term.dirty_color(ColorSource::Base256, 9);
    let dirty: Vec<i32> = (0..term.cols)
        .filter(|&c| !term.grid.row(0).cells[c as usize].attrs.clean())
        .collect();
    assert_eq!(dirty, vec![2, 3, 4, 7, 8], "exactly the underlined columns");
    assert!(term.grid.row(0).dirty);
    assert!(!term.grid.row(1).dirty, "an untouched row stays clean");
}

#[test]
fn dirty_color_underline_pass_ignores_nonmatching_source() {
    // An RGB-coloured underline must not be dirtied by a BASE256 palette change
    // (color_src mismatch) - the refactored filter still gates on color_src.
    let mut term = Terminal::new(1, 6);
    term.feed(b"\x1b[4m\x1b[58:2::10:20:30mXYZ\x1b[mPQR");
    let r0 = &term.grid.row(0).underline_ranges()[0];
    assert_eq!((r0.start, r0.end), (0, 2));
    assert_eq!(r0.data.color_src, ColorSource::Rgb);

    mark_all_clean(&mut term);
    term.dirty_color(ColorSource::Base256, 5);
    for c in 0..term.cols {
        assert!(
            term.grid.row(0).cells[c as usize].attrs.clean(),
            "RGB underline untouched by BASE256 change, col {c}"
        );
    }
    assert!(!term.grid.row(0).dirty);
}

#[test]
fn osc104_resets_palette() {
    let mut term = Terminal::new(24, 80);
    let orig0 = term.colors.table[0];
    let orig1 = term.colors.table[1];
    term.feed(b"\x1b]4;0;rgb:ab/cd/ef;1;rgb:12/34/56\x07");
    assert_ne!(term.colors.table[0], orig0);

    // A cell painted in palette index 0, marked clean as if already presented.
    term.grid.row_mut(0).cells[0]
        .attrs
        .set_fg_src(ColorSource::Base256);
    term.grid.row_mut(0).cells[0].attrs.set_fg(0);
    term.clear_render_dirty();
    term.render.render_full = false;

    // Reset only entry 0; entry 1 stays changed. Damage is surgical (foot's
    // term_damage_color), not a full repaint: the index-0 cell is dirtied
    // but render_full stays clear.
    term.feed(b"\x1b]104;0\x07");
    assert_eq!(term.colors.table[0], orig0);
    assert_eq!(term.colors.table[1], 0x12_34_56);
    assert!(
        !term.render.render_full,
        "single-index 104 must not force a full repaint"
    );
    assert!(
        !term.grid.row(0).cells[0].attrs.clean(),
        "the index-0 cell is dirtied"
    );

    // Reset the whole table (no argument) -> full repaint (term_damage_view).
    term.feed(b"\x1b]104\x07");
    assert_eq!(term.colors.table[1], orig1);
    assert!(
        term.render.render_full,
        "104 with no args resets all -> full repaint"
    );
}

#[test]
fn csi_param_overflow_routes_to_dummy() {
    // More than 16 params: only 16 are kept and the 16th must stay 16.
    // The pre-fix bug appended the 17th+ digits onto params[15]; foot
    // routes the overflow to a throwaway dummy (vt.c).
    let mut term = Terminal::new(24, 80);
    let joined = (1..=20)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(";");
    let seq = [b"\x1b[".as_slice(), joined.as_bytes(), b"m"].concat();
    term.feed(&seq);
    assert_eq!(term.vt.params().len(), 16);
    assert_eq!(term.vt.params()[15].value, 16);

    // Same for sub-parameters: 20 colon subs on one param -> 16 kept, the
    // 16th sub stays 16 (vt.c).
    let mut term = Terminal::new(24, 80);
    let mut seq = b"\x1b[0".to_vec();
    for n in 1..=20 {
        seq.push(b':');
        seq.extend_from_slice(n.to_string().as_bytes());
    }
    seq.push(b'm');
    term.feed(&seq);
    assert_eq!(term.vt.params().len(), 1);
    assert_eq!(term.vt.params()[0].subs().len(), 16);
    assert_eq!(term.vt.params()[0].subs()[15], 16);
}

/// Mark every cell + row clean, so the next selection change reveals exactly
/// what it dirties.
fn mark_all_clean(term: &mut Terminal) {
    for r in 0..term.rows {
        let row = term.grid.row_mut(r);
        row.dirty = false;
        for cell in &mut row.cells {
            cell.attrs.set_clean(true);
        }
    }
}

/// A horizontal-only selection change (same row, more columns) must dirty
/// exactly the cells whose membership flipped - foot's `selection_modify`
/// region delta (`current - previous` to mark, `previous - current` to unmark) -
/// not the whole row and not other rows. Marking is synchronous, so the
/// `selection_update` call itself produces the dirtying.
#[test]
fn selection_horizontal_change_dirties_only_the_delta() {
    let mut term = Terminal::new(24, 80);
    term.feed(b"hello world this is a line of text");
    // Select row 0, cols 5..=10 (marks them), then establish the baseline.
    term.selection_start(0, 5, SelectionKind::Char, false);
    term.selection_update(0, 10);
    mark_all_clean(&mut term);

    // Extend horizontally on the same row to col 15: marks only cols 11..=15.
    term.selection_update(0, 15);
    for c in 0..term.cols {
        let dirty = !term.grid.row(0).cells[c as usize].attrs.clean();
        assert_eq!(dirty, (11..=15).contains(&c), "row 0 col {c}");
    }
    assert!(term.grid.row(0).dirty);
    assert!(!term.grid.row(1).dirty, "other rows untouched");

    // Shrinking back to col 12 unmarks cols 13..=15.
    mark_all_clean(&mut term);
    term.selection_update(0, 12);
    for c in 0..term.cols {
        let dirty = !term.grid.row(0).cells[c as usize].attrs.clean();
        assert_eq!(dirty, (13..=15).contains(&c), "shrink: row 0 col {c}");
    }

    // The per-frame MARK_FOR_RENDER pass over an all-written selection dirties
    // nothing (no never-written cells to fix up).
    mark_all_clean(&mut term);
    term.selection_dirty_cells();
    assert!(!term.grid.row(0).dirty, "no-op render pass must not dirty");
}

/// A linefeed at the bottom of the scroll region scrolls the grid. The renderer
/// moves the previously-painted cursor's pixels up with the scrolled block
/// (`grid_render_scroll`), so the cell those pixels land in - the *prior* screen
/// row - must be re-cleaned, or a phantom cursor is left behind there. `last_cursor`
/// holds a row *identity* (foot's `struct row *`), so dirtying it re-cleans the
/// same object wherever the ring now maps it; a fixed screen coord would dirty the
/// now-blank bottom row and leave the phantom at the beginning of the prior line.
#[test]
fn dirty_cursor_tracks_old_cell_across_a_scroll() {
    let mut term = Terminal::new(4, 8);
    // Cursor to bottom-left (row 3, col 0) - the bottom of the scroll region.
    term.feed(b"\x1b[4;1H");
    assert_eq!(term.cursor().row, 3);
    assert_eq!(term.cursor().col, 0);

    // Frame 1: record the painted cursor cell, then mark everything presented.
    term.dirty_cursor();
    mark_all_clean(&mut term);

    // A linefeed at the bottom scrolls; the cursor stays on screen row 3, but the
    // old cursor's pixels are moved up to screen row 2 by the renderer.
    term.feed(b"\n");
    assert_eq!(term.cursor().row, 3, "LF at the bottom scrolls, not moves");

    // Frame 2: dirty_cursor must re-clean the old cursor cell at its new screen
    // position (row 2), where the renderer scrolled its pixels - not the now-blank
    // bottom row.
    term.dirty_cursor();
    assert!(
        !term.grid.row(2).cells[0].attrs.clean(),
        "the old cursor cell, scrolled up to row 2, must be dirtied (no phantom)"
    );
    assert!(term.grid.row(2).dirty, "its row must be marked dirty");
}

/// The cached `grid.cur_row` (foot's `grid->cur_row`) must stay in sync with the
/// cursor's row across scrolls and auto-wraps, or prints land on the wrong row.
/// `cur_row_mut`'s debug-assert guards the invariant; this also checks the visible
/// result. Both a bottom-of-screen scroll (`scroll_partial` re-syncs `cur_row`) and
/// an auto-wrap (`print_linewrap`'s non-scroll branch re-syncs it) are exercised.
#[test]
fn cur_row_cache_tracks_scrolls_and_wraps() {
    // Scroll case: X on the bottom row, then CR+LF scrolls it up to row 2; the
    // next print must land on the fresh bottom row via the refreshed cur_row.
    let mut term = Terminal::new(4, 8);
    term.feed(b"\x1b[4;1HX\r\nY");
    assert_eq!(
        row_text(&term, 3),
        "Y",
        "print after scroll lands on new bottom"
    );
    assert_eq!(row_text(&term, 2), "X", "old bottom row scrolled up one");

    // Auto-wrap case: ABCD fills row 0, E wraps to row 1 col 0 - the wrapped char
    // must land there (cur_row refreshed on the wrap), not back on row 0.
    let mut term = Terminal::new(4, 4);
    term.feed(b"ABCDE");
    assert_eq!(row_text(&term, 0), "ABCD");
    assert_eq!(
        row_text(&term, 1),
        "E",
        "wrapped char lands on the next row"
    );
}

/// `cur_row` must stay valid through every operation that permutes the ring without
/// moving the cursor's row number: insert-line (`scroll_reverse_partial`),
/// delete-line (`scroll_partial`), reverse-index at the top (`scroll_reverse`),
/// the alt-screen swap, and a shrink-resize that clamps the cursor. Each prints
/// afterwards, so a stale `cur_row` either trips the debug-assert or lands the glyph
/// on the wrong row (caught by the content asserts, debug or release).
#[test]
fn cur_row_cache_survives_editing_paths() {
    // Insert-line: rows A,B,C,D; IL at row 1 pushes B,C down, blanks row 1; the
    // following print lands on the (now blank) row 1.
    let mut term = Terminal::new(4, 8);
    term.feed(b"A\r\nB\r\nC\r\nD");
    term.feed(b"\x1b[2;1H\x1b[LX"); // CUP row 2, IL, print X
    assert_eq!(
        [0, 1, 2, 3].map(|r| row_text(&term, r)),
        ["A", "X", "B", "C"],
        "insert-line then print"
    );

    // Delete-line: rows A,B,C,D; DL at row 1 removes B, pulls C,D up; print lands
    // on row 1 (now C).
    let mut term = Terminal::new(4, 8);
    term.feed(b"A\r\nB\r\nC\r\nD");
    term.feed(b"\x1b[2;1H\x1b[MY"); // CUP row 2, DL, print over the pulled-up C
    assert_eq!(
        [0, 1, 2, 3].map(|r| row_text(&term, r)),
        ["A", "Y", "D", ""],
        "delete-line then print"
    );

    // Reverse-index at the top scrolls the screen down; print lands on the new
    // blank top row.
    let mut term = Terminal::new(4, 8);
    term.feed(b"A\r\nB\r\nC\r\nD");
    term.feed(b"\x1b[1;1H\x1bMZ"); // CUP row 1, RI (scroll down), print Z
    assert_eq!(
        [0, 1, 2, 3].map(|r| row_text(&term, r)),
        ["Z", "A", "B", "C"],
        "reverse-index then print"
    );

    // Alt-screen round trip: printing on each screen must use that screen's
    // cur_row, and the normal screen's content survives.
    let mut term = Terminal::new(4, 8);
    term.feed(b"main");
    term.feed(b"\x1b[?1049h"); // enter alt (saves cursor)
    term.feed(b"\x1b[1;1Halt");
    assert_eq!(row_text(&term, 0), "alt", "alt screen print");
    term.feed(b"\x1b[?1049l"); // exit alt (restores cursor)
    assert_eq!(row_text(&term, 0), "main", "normal screen restored");
    term.feed(b"!"); // restored cursor was just after "main"
    assert_eq!(
        row_text(&term, 0),
        "main!",
        "print after alt-exit at restored cursor"
    );

    // Shrink-resize with the cursor on the bottom row: the cursor clamps to the
    // new bottom and a subsequent print lands there.
    let mut term = Terminal::new(6, 8);
    term.feed(b"\x1b[6;1H"); // cursor to bottom (row 5)
    term.resize(3, 8); // clamps cursor row 5 -> 2
    assert_eq!(term.cursor().row, 2, "cursor clamps to new bottom");
    term.feed(b"Q");
    assert_eq!(
        row_text(&term, 2),
        "Q",
        "print after shrink lands on clamped row"
    );
}

/// The flip side: a cursor *outside* the scroll region (e.g. parked on a bottom
/// status line) does not move when the region scrolls, and neither do its pixels.
/// Its tracked cell must stay put. Identity tracking gets this for free - the
/// out-of-region object keeps its index and the ring keeps it on the same screen
/// row - whereas a fixed screen coord re-resolved through the offset, or a raw
/// ring index, would mis-track it (a partial scroll permutes the ring around it).
#[test]
fn dirty_cursor_outside_region_unmoved_by_scroll() {
    let mut term = Terminal::new(4, 8);
    // Scroll region = rows 1..=3 (top=2, bottom=4 in 1-based DECSTBM); row 0 is
    // the out-of-region "status line".
    term.feed(b"\x1b[2;4r");
    // Park the cursor on row 0, col 0 (origin mode off, so absolute addressing).
    term.feed(b"\x1b[1;1H");
    assert_eq!(term.cursor().row, 0);

    // Frame 1: record + present.
    term.dirty_cursor();
    mark_all_clean(&mut term);

    // Scroll the region (rows 1..4) up by one. Row 0 is untouched on screen.
    term.scroll(1);

    // Frame 2: the old cursor cell is still at screen (0, 0) - dirty it there.
    term.dirty_cursor();
    assert!(
        !term.grid.row(0).cells[0].attrs.clean(),
        "an out-of-region cursor cell stays at its screen position across a scroll"
    );
    assert!(term.grid.row(0).dirty);
}

#[test]
fn cht_cbt_multi_stop_and_huge_count() {
    // Tab stops at 0, 8, 16, ... in an 80-column grid.
    let mut term = Terminal::new(4, 80);

    // CHT with an explicit count advances that many stops in one go.
    term.feed(b"\x1b[3I"); // col 0 -> 8 -> 16 -> 24
    assert_eq!(term.cursor().col, 24);

    // CBT retreats the requested number of stops.
    term.feed(b"\x1b[2Z"); // col 24 -> 16 -> 8
    assert_eq!(term.cursor().col, 8);

    // A huge CHT count must not hang (the old per-step loop iterated the
    // argument that many times); it stops at the last tab stop, col 72.
    term.feed(b"\x1b[2147483647I");
    assert_eq!(term.cursor().col, 72);

    // A huge CBT count likewise returns to col 0 in a single scan.
    term.feed(b"\x1b[2147483647Z");
    assert_eq!(term.cursor().col, 0);
}

#[test]
fn xtpushcolors_push_pop_restores_palette() {
    let mut term = Terminal::new(24, 80);
    let orig = term.colors.table[1];

    // CSI # P pushes the current palette onto slot idx+1 = 1.
    term.feed(b"\x1b[#P");
    assert_eq!(term.color_stack_idx, 1);
    assert_eq!(term.color_stack.len(), 1);

    // Change palette entry 1, then CSI # Q pops -> the pushed value is restored.
    term.feed(b"\x1b]4;1;rgb:00/00/00\x1b\\");
    assert_eq!(term.colors.table[1], 0x00_00_00);
    term.feed(b"\x1b[#Q");
    assert_eq!(term.colors.table[1], orig);
    assert_eq!(term.color_stack_idx, 0);

    // XTREPORTCOLORS reports the (now 0) index and the stack size (still 1 slot
    // allocated), matching foot's `CSI ? idx ; size # Q`.
    term.reply.clear();
    term.feed(b"\x1b[#R");
    assert_eq!(term.reply, b"\x1b[?0;1#Q");
}

#[test]
fn xtpushcolors_clamps_pathological_slot() {
    // A huge Pm must not attempt a giant allocation: foot clamps the slot to 128
    // (`max_slot`) and pushes there; Hypothesis mirrors that clamp-and-proceed.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[2147483647#P");
    assert_eq!(term.color_stack.len(), 128);
    assert_eq!(term.color_stack_idx, 128);
}

#[test]
fn ris_resets_tab_stops() {
    // RIS restores the default 8-column tab stops (DEC initial state; xterm and
    // VTE do the same), even after a custom layout. foot's term_reset leaves tab
    // stops untouched; hypothesis resets them (port.rst: ris-tab-reset). The soft reset
    // (DECSTR) leaves them, matching foot.
    let mut term = Terminal::new(4, 40);
    term.feed(b"\x1b[3g"); // TBC 3: clear all tab stops
    term.feed(b"\x1b[6G\x1bH"); // cursor to col 5 (1-based 6), HTS sets a stop there
    term.feed(b"\r\t"); // from col 0, HT lands on the only stop
    assert_eq!(term.cursor().col, 5);
    term.feed(b"\x1bc"); // RIS
    term.feed(b"\t"); // default stops restored: HT from col 0 -> col 8
    assert_eq!(term.cursor().col, 8);
}

#[test]
fn xtsave_xtrestore_roundtrips_dec_modes() {
    let mut term = Terminal::new(24, 80);

    // Enable bracketed paste, save it (CSI ?2004 s), disable, then restore.
    term.feed(b"\x1b[?2004h");
    assert!(term.bracketed_paste);
    term.feed(b"\x1b[?2004s");
    term.feed(b"\x1b[?2004l");
    assert!(!term.bracketed_paste);
    term.feed(b"\x1b[?2004r");
    assert!(term.bracketed_paste);

    // Multiple modes in one save/restore escape (1000 mouse-click + 2004 paste).
    term.feed(b"\x1b[?1000h");
    term.feed(b"\x1b[?1000;2004s"); // both currently on
    term.feed(b"\x1b[?1000l\x1b[?2004l"); // both off
    assert_eq!(term.mouse_tracking, MouseTracking::None);
    assert!(!term.bracketed_paste);
    term.feed(b"\x1b[?1000;2004r"); // restore both
    assert_eq!(term.mouse_tracking, MouseTracking::Click);
    assert!(term.bracketed_paste);

    // XTRESTORE of a never-saved TRACKED mode RESETS it to off: foot reads the
    // zero-init xtsave field and applies decset_decrst(param, false), not a no-op.
    term.feed(b"\x1b[?1h"); // DECCKM on, never XTSAVE'd
    assert!(term.application_cursor_keys);
    term.feed(b"\x1b[?1r"); // restore -> reset to off
    assert!(!term.application_cursor_keys);
    // An untracked mode (mode 9999 is unrecognised) is ignored, no panic.
    term.feed(b"\x1b[?9999r");
}

#[test]
fn xtsave_survives_ris() {
    // foot's term_reset never touches the xtsave shadow, so a saved mode restores
    // even across a hard reset (RIS). `reset` leaves it unwritten to match.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b[?2004h\x1b[?2004s"); // enable + save bracketed paste
    term.feed(b"\x1bc"); // RIS -> bracketed paste back to default (off)
    assert!(!term.bracketed_paste);
    term.feed(b"\x1b[?2004r"); // restore from the surviving shadow
    assert!(term.bracketed_paste);
}

#[test]
fn cli_default_colors_survive_reset() {
    // `--foreground`/`--background` set the default fg/bg (foot's `conf->colors`),
    // so OSC 110/111 and RIS restore the override - not the config default that
    // `Palette::default` alone reads.
    let mut term = Terminal::new(24, 80);
    let (fg, bg) = (0x11_22_33, 0x44_55_66); // both differ from the config defaults
    term.set_default_colors(Some(fg), Some(bg));
    assert_eq!((term.colors.fg, term.colors.bg), (fg, bg));

    // A program recolours, then resets to default (OSC 110 fg, 111 bg).
    term.colors.fg = 0x00_00_00;
    term.colors.bg = 0xff_ff_ff;
    term.feed(b"\x1b]110\x07");
    term.feed(b"\x1b]111\x07");
    assert_eq!((term.colors.fg, term.colors.bg), (fg, bg));

    // RIS (hard reset) restores the override too, rather than reverting to config.
    term.colors.fg = 0x00_00_00;
    term.colors.bg = 0xff_ff_ff;
    term.feed(b"\x1bc");
    assert_eq!((term.colors.fg, term.colors.bg), (fg, bg));
}

#[test]
fn mode_2048_size_notifications() {
    let mut term = Terminal::new(24, 80);
    term.set_cell_size(8, 16); // cell_width=8, cell_height=16

    // Enabling reports the current size at once: rows;cols;height_px;width_px.
    term.feed(b"\x1b[?2048h");
    assert_eq!(term.reply, b"\x1b[48;24;80;384;640t"); // 24*16, 80*8

    // A resize sends a fresh report.
    term.reply.clear();
    term.resize(10, 20);
    assert_eq!(term.reply, b"\x1b[48;10;20;160;160t"); // 10*16, 20*8

    // DECRQM reports it set (CSI ? 2048 $ p -> CSI ? 2048 ; 1 $ y).
    term.reply.clear();
    term.feed(b"\x1b[?2048$p");
    assert_eq!(term.reply, b"\x1b[?2048;1$y");

    // A settle that leaves the grid where it is still reports: the pixel fields
    // are the text area, so a cell-size change moves them on its own, and foot's
    // `tiocswinsz` reports on every resize past its early-out - not only on a
    // change in the count.
    term.reply.clear();
    term.set_cell_size(9, 18);
    term.resize(10, 20);
    assert_eq!(term.reply, b"\x1b[48;10;20;180;180t"); // 10*18, 20*9

    // Disabling is silent and stops further reports.
    term.feed(b"\x1b[?2048l");
    term.reply.clear();
    term.resize(12, 24);
    assert!(term.reply.is_empty());
}

#[test]
fn decstr_resets_title_and_clears_vt() {
    if !title_can_be_set() {
        return;
    }
    let mut term = Terminal::new(24, 80);

    // OSC 2 sets the title; DECSTR (CSI ! p) reverts it to the default, like foot.
    term.feed(b"\x1b]2;hello\x1b\\");
    assert_eq!(term.title, "hello");
    term.feed(b"\x1b[!p");
    assert_eq!(term.title, super::DEFAULT_TITLE);

    // DECSTR also clears vt.last_printed, so a following REP repeats nothing.
    term.feed(b"X");
    assert_eq!(term.vt.last_printed, b'X' as u32);
    term.feed(b"\x1b[!p");
    assert_eq!(term.vt.last_printed, 0);
}

#[test]
fn char_width_uses_utf8proc_like_foot() {
    // foot's c32width uses utf8proc_charwidth; the unicode-width crate disagrees on
    // ~700 code points. Verify hypothesis matches foot (utf8proc) for the universal
    // cases and the headline soft-hyphen case unicode-width gets wrong.
    assert_eq!(char_width('A' as u32), 1);
    assert_eq!(char_width(0x4e00), 2); // CJK ideograph: 2 cells
    assert_eq!(char_width(0x0301), 0); // combining acute: zero-width
    // U+00AD SOFT HYPHEN: utf8proc 1, unicode-width 0 (which would drop it).
    assert_eq!(char_width(0x00ad), 1);
}

#[test]
fn soft_hyphen_occupies_a_cell_not_dropped() {
    // U+00AD has utf8proc width 1, so foot prints it; hypothesis used to drop it
    // (unicode-width 0 -> the `width <= 0` return in process_and_print_non_ascii).
    let mut term = Terminal::new(4, 20);
    term.feed("a\u{00ad}b".as_bytes());
    assert_eq!(term.grid.row(0).cells[0].wc, b'a' as u32);
    assert_eq!(term.grid.row(0).cells[1].wc, 0x00ad);
    assert_eq!(term.grid.row(0).cells[2].wc, b'b' as u32);
    assert_eq!(term.cursor().col, 3);
}

#[test]
fn osc_code_overflows_wrap_like_foot() {
    let mut term = Terminal::new(4, 20);
    // foot accumulates the OSC code into an unsigned int, wrapping mod 2^32, so
    // 2^32 + 2 dispatches as OSC 2 (set title); hypothesis used to drop it.
    term.feed(b"\x1b]4294967298;wrapped\x07");
    assert_eq!(term.title, "wrapped");
}

#[test]
fn osc66_w_accepts_leading_whitespace() {
    let mut term = Terminal::new(4, 20);
    // foot's strtoul skips leading whitespace in w=, so `w= 2` forces width 2;
    // hypothesis's parse used to reject the space.
    term.feed(b"\x1b]66;w= 2;X\x1b\\");
    let wc = term.grid.row(0).cells[0].wc;
    assert!(wc >= CELL_COMB_CHARS_LO);
    assert_eq!(term.composed.width(wc), Some(2));
}

#[test]
fn osc66_forced_width_creates_cluster() {
    let mut term = Terminal::new(4, 20);
    // OSC 66 ; w=2 ; X -> "X" rendered as one 2-cell cluster.
    term.feed(b"\x1b]66;w=2;X\x1b\\");
    let wc = term.grid.row(0).cells[0].wc;
    assert!(wc >= CELL_COMB_CHARS_LO);
    assert_eq!(term.composed.width(wc), Some(2));
    assert_eq!(term.cursor().col, 2); // the cluster occupies 2 columns
}

#[test]
fn osc66_forced_width_survives_combining_mark() {
    let mut term = Terminal::new(4, 20);
    // A 3-cell forced-width 'A', then a combining acute folds onto it. foot's
    // grapheme fold inherits the cluster's forced_width, so the cell stays 3 cells
    // wide rather than being recomputed to the base char's natural width.
    term.feed(b"\x1b]66;w=3;A\x1b\\");
    assert_eq!(term.composed.width(term.grid.row(0).cells[0].wc), Some(3));

    term.feed("\u{0301}".as_bytes()); // combining acute -> folds onto the cluster
    let wc = term.grid.row(0).cells[0].wc;
    assert!(wc >= CELL_COMB_CHARS_LO);
    assert_eq!(
        term.composed.width(wc),
        Some(3),
        "a mark folded onto a forced-width cluster must keep the forced width"
    );
    assert_eq!(
        term.cursor().col,
        3,
        "the cluster must still span its 3 columns"
    );
}

#[test]
fn osc66_forced_fold_dedups_composed_entry() {
    let mut term = Terminal::new(4, 20);
    // foot looks up a combining fold with forced_width=0 but inserts the cluster's
    // inherited (non-zero) forced_width, so re-folding the same mark onto a forced
    // cluster allocates a duplicate composed entry every time (leaking toward the
    // cap). hypothesis keys lookup and insert on the same forced width, so it dedups
    // (port.rst: composed-fold-forced-dedup).
    term.feed(b"\x1b]66;w=3;A\x1b\\");
    term.feed("\u{0301}".as_bytes()); // fold combining acute onto the forced 'A'
    let key = term.grid.row(0).cells[0].wc;
    let n = term.composed.entries.len();

    // The identical cluster + fold on a fresh cell must reuse both entries.
    term.feed(b"\r\n");
    term.feed(b"\x1b]66;w=3;A\x1b\\");
    term.feed("\u{0301}".as_bytes());
    assert_eq!(
        term.grid.row(1).cells[0].wc,
        key,
        "the re-folded cluster must reuse the same key"
    );
    assert_eq!(
        term.composed.entries.len(),
        n,
        "re-folding must not allocate a duplicate composed entry"
    );
}

#[test]
fn osc66_same_run_distinct_per_forced_width() {
    let mut term = Terminal::new(4, 20);
    // The same text at two different forced widths must intern as DISTINCT
    // clusters (foot keys interning on forced_width), each keeping its own width.
    term.feed(b"\x1b]66;w=2;A\x1b\\"); // 'A' forced to 2 cells at col 0
    term.feed(b"\x1b]66;w=4;A\x1b\\"); // 'A' forced to 4 cells at col 2
    let wc2 = term.grid.row(0).cells[0].wc;
    let wc4 = term.grid.row(0).cells[2].wc;
    assert_ne!(
        wc2, wc4,
        "the same run at different forced widths must be distinct keys"
    );
    assert_eq!(term.composed.width(wc2), Some(2));
    assert_eq!(term.composed.width(wc4), Some(4));
}

/// The registered cluster `key` names, as an interning prefix.
fn cluster(key: u32) -> Prefix<'static> {
    Prefix::Cluster(Composed::slot(key).expect("a live cluster key"))
}

#[test]
fn composed_extension_agrees_with_whole_run_interning() {
    // A mark folded onto a cell extends the base entry's stored hash one step
    // (foot's `composed_key_from_key`); the OSC-66 path hashes its whole prefix
    // at once. Both must land on the same key for the same run, in either
    // order, and a run extended twice must dedup against itself.
    let m1 = '\u{0332}';
    let m2 = '\u{0301}';
    let mut c = Composed::default();
    let whole = c.intern(Prefix::Chars(&['x', m1]), m2, 1, 0).unwrap();
    let step1 = c.intern(Prefix::Chars(&['x']), m1, 1, 0).unwrap();
    assert_ne!(step1, whole, "the two-code-point prefix is its own cluster");
    let step2 = c.intern(cluster(step1), m2, 1, 0).unwrap();
    assert_eq!(step2, whole, "extending to the same run dedups against it");
    assert_eq!(c.intern(cluster(step1), m2, 1, 0), Some(whole), "and again");
    assert_eq!(c.entries.len(), 2);

    // The other order: extension first, then the whole run.
    let mut c = Composed::default();
    let step1 = c.intern(Prefix::Chars(&['y']), m1, 1, 0).unwrap();
    let step2 = c.intern(cluster(step1), m2, 1, 0).unwrap();
    assert_eq!(c.intern(Prefix::Chars(&['y', m1]), m2, 1, 0), Some(step2));
    assert_eq!(c.entries.len(), 2);

    // A different forced width is a different key on both paths.
    let forced = c.intern(cluster(step1), m2, 3, 3).unwrap();
    assert_ne!(forced, step2);
    assert_eq!(c.intern(Prefix::Chars(&['y', m1]), m2, 3, 3), Some(forced));
    assert_eq!(c.entries.len(), 3);
}

#[test]
fn composed_extension_caps_the_run_like_foot() {
    // foot's 255-code-point cap: a mark folded onto a full run replaces the
    // run's last code point rather than being dropped.
    let mut c = Composed::default();
    let mut key = c.intern(Prefix::Chars(&['x']), '\u{0300}', 1, 0).unwrap();
    for _ in 2..MAX_CLUSTER_LEN {
        key = c.intern(cluster(key), '\u{0300}', 1, 0).unwrap();
    }
    assert_eq!(c.lookup(key).unwrap().len(), MAX_CLUSTER_LEN);
    let capped = c.intern(cluster(key), '\u{0301}', 1, 0).unwrap();
    let run = c.lookup(capped).unwrap();
    assert_eq!(run.len(), MAX_CLUSTER_LEN, "the run stays at the cap");
    assert_eq!(run[MAX_CLUSTER_LEN - 1], '\u{0301}', "the tail is replaced");
    assert_eq!(run[MAX_CLUSTER_LEN - 2], '\u{0300}');
    assert_eq!(
        c.intern(cluster(key), '\u{0301}', 1, 0),
        Some(capped),
        "the capped run dedups too"
    );
}

#[test]
fn osc66_w0_prints_normally() {
    let mut term = Terminal::new(4, 20);
    // w=0 prints the run as ordinary cells (as if the OSC were absent).
    term.feed(b"\x1b]66;w=0;hi\x1b\\");
    assert_eq!(term.grid.row(0).cells[0].wc, b'h' as u32);
    assert_eq!(term.grid.row(0).cells[1].wc, b'i' as u32);
    assert_eq!(term.cursor().col, 2);
}

#[test]
fn osc176_sets_and_resets_app_id() {
    let mut term = Terminal::new(4, 20);
    assert_eq!(term.app_id, None);

    // OSC 176 sets the runtime app-id and flags it for the window layer.
    term.feed(b"\x1b]176;myapp\x1b\\");
    assert_eq!(term.app_id.as_deref(), Some("myapp"));
    assert!(term.app_id_dirty);

    // A bare "?" query is ignored (foot disables it).
    term.app_id_dirty = false;
    term.feed(b"\x1b]176;?\x1b\\");
    assert_eq!(term.app_id.as_deref(), Some("myapp"));
    assert!(!term.app_id_dirty);

    // DECSTR resets the app-id to the default (None), like foot's common path.
    term.feed(b"\x1b[!p");
    assert_eq!(term.app_id, None);
    assert!(term.app_id_dirty);
}

#[test]
fn mode_2031_theme_query() {
    let mut term = Terminal::new(4, 20);
    // CSI ? 996 n -> Hypothesis is single-theme (dark), so always CSI ? 997 ; 1 n.
    term.feed(b"\x1b[?996n");
    assert_eq!(term.reply, b"\x1b[?997;1n");

    // Mode 2031 round-trips through DECSET + the private DECRQM.
    term.feed(b"\x1b[?2031h");
    assert!(term.report_theme_changes);
    term.reply.clear();
    term.feed(b"\x1b[?2031$p");
    assert_eq!(term.reply, b"\x1b[?2031;1$y");
}

#[test]
fn mode_2033_visibility_reports() {
    let mut term = Terminal::new(4, 20);
    // CSI ? 998 n is one-shot: it answers without enabling mode 2033.
    term.feed(b"\x1b[?998n");
    assert_eq!(term.reply, b"\x1b[?999;1n");
    assert!(!term.visibility_reports);

    // A suspended window is the only "not visible" (2) answer. The edge yields no
    // report while the mode is off, and never lands in `reply` - the window layer
    // writes it to the PTY itself.
    term.reply.clear();
    assert_eq!(term.suspended_changed(true), None);
    assert!(term.reply.is_empty());
    term.feed(b"\x1b[?998n");
    assert_eq!(term.reply, b"\x1b[?999;2n");

    // Enabling reports the current visibility at once; disabling is silent.
    term.reply.clear();
    term.feed(b"\x1b[?2033h");
    assert!(term.visibility_reports);
    assert_eq!(term.reply, b"\x1b[?999;2n");
    // A redundant enable re-reports (foot's `case 2033` has no edge check), so
    // this must not be "optimised" into an edge.
    term.reply.clear();
    term.feed(b"\x1b[?2033h");
    assert_eq!(term.reply, b"\x1b[?999;2n");
    term.reply.clear();
    term.feed(b"\x1b[?2033l");
    assert!(!term.visibility_reports);
    assert!(term.reply.is_empty());

    // With the mode on, a report is due on the suspension edge - and only the
    // edge: a repeated state yields nothing.
    term.feed(b"\x1b[?2033h");
    term.reply.clear();
    assert_eq!(term.suspended_changed(false), Some(&b"\x1b[?999;1n"[..]));
    assert_eq!(term.suspended_changed(false), None);
    assert!(term.reply.is_empty());

    // Round-trips through the private DECRQM and XTSAVE/XTRESTORE.
    term.feed(b"\x1b[?2033$p");
    assert_eq!(term.reply, b"\x1b[?2033;1$y");
    term.feed(b"\x1b[?2033s"); // Save (on).
    term.feed(b"\x1b[?2033l");
    term.reply.clear();
    term.feed(b"\x1b[?2033r"); // Restore -> on, so it reports again.
    assert!(term.visibility_reports);
    assert_eq!(term.reply, b"\x1b[?999;1n");

    // Both resets clear the mode (foot's term_reset common path), while the
    // window's suspension - not terminal state - survives RIS.
    let _ = term.suspended_changed(true);
    term.feed(b"\x1b[!p"); // DECSTR (soft).
    assert!(!term.visibility_reports);
    term.feed(b"\x1b[?2033h");
    term.feed(b"\x1bc"); // RIS (hard).
    assert!(!term.visibility_reports);
    assert!(term.window_suspended);
    term.reply.clear();
    term.feed(b"\x1b[?998n");
    assert_eq!(term.reply, b"\x1b[?999;2n");
}

#[test]
fn xtgettcap_bad_hex_is_silent() {
    let mut term = Terminal::new(4, 20);
    // Odd-length hex cap name -> no reply at all (foot returns silently).
    term.feed(b"\x1bP+q414\x1b\\");
    assert!(term.reply.is_empty());
    // A well-formed but unknown cap still gets the 0+r error reply ("zz").
    term.feed(b"\x1bP+q7a7a\x1b\\");
    assert_eq!(term.reply, b"\x1bP0+r7a7a\x1b\\");
}

#[test]
fn cluster_width_uses_utf8proc_not_unicode_width() {
    // foot's GRAPHEME_WIDTH_DOUBLE accumulates the cluster width with c32width
    // (utf8proc): `min(grapheme_width + c32width(mark), 2)`. Hypothesis uses char_width
    // (utf8proc) for both terms too, NOT the unicode-width crate, which disagrees
    // with utf8proc on a set of code points. U+302E HANGUL SINGLE DOT TONE MARK is
    // width 2 in utf8proc but 0 in unicode-width, so folding a combining acute
    // (U+0301, width 0) onto it must keep the cell two wide - foot's min(2 + 0, 2)
    // = 2. The former unicode-width path measured the cluster string as 0, clamped
    // to 1, and orphaned the wide base's continuation spacer.
    let mut term = Terminal::new(4, 20);
    term.feed("\u{302e}\u{301}".as_bytes());
    let wc = term.grid.row(0).cells[0].wc;
    assert!(
        wc >= CELL_COMB_CHARS_LO,
        "base + combining mark must fold into a composed cluster"
    );
    assert_eq!(term.composed.lookup(wc), Some(&['\u{302e}', '\u{301}'][..]));
    assert_eq!(
        term.composed.width(wc),
        Some(2),
        "cluster width must follow utf8proc (2), not unicode-width (which gives 1)"
    );
    assert!(
        term.grid.row(0).cells[1].wc >= CELL_SPACER,
        "a width-2 cluster keeps its continuation spacer"
    );
    assert_eq!(term.cursor().col, 2);
}

#[test]
fn decscusr_reset_restores_configured_blink() {
    let mut term = Terminal::new(24, 80);
    // Odd/even parameters set blink from parity...
    term.set_cursor_style(1);
    assert!(term.cursor_blinks());
    term.set_cursor_style(2);
    assert!(!term.cursor_blinks());
    // ...but reset (0) restores the configured default rather than clearing blink
    // (foot gates `deccsusr = param & 1` on `param > 0`).
    term.set_cursor_style(0);
    assert_eq!(term.cursor_blinks(), CURSOR_BLINK);
}

/// Every sequence that writes a cursor-blink enable asks the window layer for
/// the `term_cursor_blink_update` foot calls on the spot, whether or not the
/// enable it writes is a change - foot's call is unconditional too, and it is
/// the call that reads the enable against the timer.
#[test]
fn cursor_blink_enables_request_an_update() {
    let mut term = Terminal::new(24, 80);
    assert!(!term.cursor_blink_update_pending);

    for seq in [
        b"\x1b[?12h".as_slice(), // DECSET 12
        b"\x1b[?12l",            // DECRST 12
        b"\x1b[?12l",            // DECRST 12 again, no change
        b"\x1b[1 q",             // DECSCUSR blinking block
        b"\x1b[0 q",             // DECSCUSR reset
    ] {
        term.feed(seq);
        assert!(term.cursor_blink_update_pending, "{seq:?}");
        term.cursor_blink_update_pending = false;
    }

    // A parameter DECSCUSR does not take writes nothing, and asks for nothing.
    term.feed(b"\x1b[7 q");
    assert!(!term.cursor_blink_update_pending);
}

#[test]
fn default_title_registers_even_when_equal_to_seed() {
    let mut term = Terminal::new(24, 80);
    // `title` is seeded to DEFAULT_TITLE, but applying that same default must still
    // register as a title application (foot's `window_title` starts NULL, so the
    // first set always proceeds and raises the has-been-set flag). Otherwise
    // `locked-title` would fail to lock the very first OSC 0/2 change.
    assert!(!term.title_dirty);
    term.set_default_title(DEFAULT_TITLE.to_string());
    assert!(term.title_dirty);
}

#[test]
fn parser_survives_adversarial_byte_streams() {
    // Threat model: PTY output is untrusted (any program the user runs writes to
    // it). Feed pseudo-random streams and pathological control strings
    // (long/unterminated OSC, DCS, and CSI parameter lists) to the VT parser;
    // the assertion is simply that none of this panics. Deterministic xorshift
    // keeps it reproducible.
    let mut rng: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for _ in 0..500 {
        let mut term = Terminal::new(24, 80);
        let len = (next() % 4096) as usize;
        let bytes: Vec<u8> = (0..len).map(|_| (next() & 0xff) as u8).collect();
        term.feed(&bytes);
    }

    // Unbounded control strings (OSC and XTGETTCAP payloads have no length
    // limit): these grow buffers but must not panic.
    let mut term = Terminal::new(24, 80);
    term.feed(b"\x1b]0;"); // OSC set-title, then a large unterminated payload
    term.feed(&vec![b'A'; 200_000]);
    term.feed(b"\x1b\\");
    term.feed(b"\x1b["); // CSI with a huge parameter list
    for _ in 0..20_000 {
        term.feed(b"1;");
    }
    term.feed(b"m");
    term.feed(b"\x1bP+q"); // XTGETTCAP DCS with a long body
    term.feed(&vec![b'6'; 100_000]);
    term.feed(b"\x1b\\");
}

/// A double-width glyph printed in the last column with IRM on shifts nothing.
///
/// `print_insert` has no room to move anything to: `col + width` is one past
/// the row. foot's `memmove` of zero bytes is a no-op there and its dirty loop
/// never runs, but `copy_within` rejects an out-of-range destination even for
/// an empty copy - so before the guard this aborted the process, from three
/// escape sequences any program can send.
#[test]
fn insert_mode_survives_a_wide_glyph_in_the_last_column() {
    let mut term = Terminal::new(6, 12);

    term.feed(b"\x1b[4h"); // IRM on
    term.feed(b"\x1b[1;12H"); // last column
    term.feed("\u{1F44D}".as_bytes()); // double-width

    // The glyph does not fit, so the column it could not fill is padded with a
    // spacer and the glyph wraps - foot's `term_print` pads with `print_spacer`
    // and forces the line-wrap, having already called `print_insert`.
    assert_eq!(term.grid.row(0).cells[11].wc, cell::CELL_SPACER, "padded");
    assert_eq!(
        term.grid.row(1).cells[0].wc,
        u32::from('\u{1F44D}'),
        "wrapped"
    );
}

/// OSC 66 reaches `print_insert` with a `w=` the row cannot hold.
///
/// The same zero-length shift as the wide glyph above, from a sequence that has
/// nothing to do with character widths: foot's `kitty_text_size` prints the run
/// through `term_print` with insert mode live, so any `w=` past the columns
/// left lands on the guard.
#[test]
fn insert_mode_survives_an_osc_66_run_wider_than_the_row() {
    let mut term = Terminal::new(6, 12);

    term.feed(b"\x1b[4h"); // IRM on
    term.feed(b"\x1b[1;10H"); // three columns left
    term.feed(b"\x1b]66;w=4;A\x1b\\"); // forced to four

    assert_eq!(term.grid.row(0).cells[11].wc, cell::CELL_SPACER, "padded");
    assert_eq!(term.cursor().row, 1, "wrapped");
}

/// A wide glyph with no room left repaints the columns it pads with spacers.
///
/// foot's `term_print` writes those spacers into the row it is about to leave,
/// then sets `row->dirty` on the row it wrapped to - so the padded row keeps
/// whatever it was showing until something unrelated repaints it (port.rst:
/// wide-wrap-spacers-not-repainted).
#[test]
fn a_wrapping_wide_glyph_repaints_the_columns_it_pads() {
    let mut term = Terminal::new(6, 12);

    term.feed(b"\x1b[1;12Hx");
    for row in 0..term.rows {
        term.grid.row_mut(row).dirty = false; // as a frame having been presented leaves it
    }

    term.feed(b"\x1b[1;12H");
    term.feed("\u{1F44D}".as_bytes()); // double-width, one column left

    assert_eq!(term.grid.row(0).cells[11].wc, cell::CELL_SPACER, "padded");
    assert!(term.grid.row(0).dirty, "the padded row repaints");
}

/// DECSTR on the alt screen unmarks the cells its selection covered.
///
/// `selection_clear` unmarks through the *active* grid, so a cancel run after
/// the grids swap walks the normal grid and leaves the alt grid's `selected`
/// bits standing. foot's `selection_cancel` has no per-cell bit, which is why
/// its own statement order is free and ours is not.
#[test]
fn decstr_on_the_alt_screen_unmarks_the_cells_it_selected() {
    let mut term = Terminal::new(6, 12);
    term.feed(b"\x1b[?1049h"); // alt screen
    term.feed(b"alt text");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 5);
    assert!(
        term.grid.row(0).cells[0].attrs.selected(),
        "marked to begin with"
    );

    term.feed(b"\x1b[!p"); // DECSTR, which leaves the alt screen

    // The alt grid is the inactive one now.
    assert!(
        !term.inactive_grid.row(0).cells[0].attrs.selected(),
        "no marked cell left behind on the alt grid"
    );
}

#[test]
fn a_drag_truncates_from_the_grid_it_started_with() {
    // foot rebuilds the screen from a copy of the grid taken when the drag began
    // (`render_resize`), so narrowing and widening again inside one drag gives the
    // text back. Truncating each intermediate size from the one before it instead
    // loses the text for good - which is what the settled resizes below do.
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.resize_interactive(4, 5);
    assert_eq!(row_text(&term, 0), "hello");
    term.resize_interactive(4, 20);
    term.resize(4, 20);
    assert_eq!(row_text(&term, 0), "hello world");

    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.resize(4, 5);
    term.resize(4, 20);
    assert_eq!(
        row_text(&term, 0),
        "hello",
        "a settled resize truncates for keeps; only a drag has a grid to go back to"
    );
}

#[test]
fn a_drag_that_moves_no_grid_dimension_stashes_nothing() {
    // foot's "grid layout unaffected" early-out sits above its stash, so a drag
    // whose sizes all round to the same cell count leaves the ptmx running and
    // the cursor where it was.
    let mut term = Terminal::new(4, 20);
    term.resize_interactive(4, 20);
    assert!(!term.resizing_interactively());
    assert!(!term.hide_cursor);
}

#[test]
fn a_settled_drag_ends_at_unchanged_dimensions() {
    // The configure that clears the `resizing` state carries the size the drag
    // has already applied, so the settle must not be skipped as a no-op: it is
    // what ends the drag - the cursor comes back and the stash goes. foot forces
    // its resize past the same early-out (`RESIZE_FORCE`, `xdg_surface_configure`).
    let mut term = Terminal::new(4, 20);
    term.resize_interactive(4, 10);
    assert!(term.resizing_interactively());
    assert!(term.hide_cursor, "the temporary grid is not shown a caret");

    term.resize(4, 10);
    assert!(!term.resizing_interactively());
    assert!(!term.hide_cursor);
}

#[test]
fn a_drag_gives_back_the_cursor_visibility_it_found() {
    // DECTCEM off before the drag stays off after it: foot saves `hide_cursor`
    // rather than clearing it on settle.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b[?25l"); // DECTCEM: hide the cursor
    assert!(term.hide_cursor);
    term.resize_interactive(4, 10);
    term.resize(4, 20);
    assert!(term.hide_cursor);
}

#[test]
fn a_drag_clamps_the_cursor_against_the_grid_it_restored() {
    // The cursor comes back with the stash, so "was on the bottom row, stay on
    // the bottom row" is a question about the stashed grid's height - not about
    // the height the last intermediate size happened to leave behind.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b[4;1H"); // CUP to the bottom row
    assert_eq!(term.grid.cursor.point.row, 3);

    term.resize_interactive(2, 20);
    term.resize_interactive(6, 20);
    term.resize(6, 20);
    assert_eq!(term.grid.cursor.point.row, 5);
}

#[test]
fn a_drag_restores_the_selection_it_clipped() {
    // foot saves the selection endpoints alongside the grid, so a drag that
    // narrows past a selection and widens again does not eat it: the clipping
    // each intermediate size does is undone with the grid it was done to.
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 10);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello world"));

    term.resize_interactive(4, 5);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello"));
    term.resize_interactive(4, 20);
    term.resize(4, 20);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello world"));
}

#[test]
fn a_drag_gives_the_alternate_screen_no_stash() {
    // foot resizes the alternate grid from the live grid on every configure,
    // outside the branch that stashes the normal one: its content belongs to an
    // application that will redraw it on `SIGWINCH`. The normal grid underneath
    // is stashed all the same.
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    term.feed(b"\x1b[?1049h\x1b[H"); // alternate screen, cursor home
    term.feed(b"alternate screen");

    term.resize_interactive(4, 5);
    term.resize_interactive(4, 20);
    term.resize(4, 20);
    assert_eq!(
        row_text(&term, 0),
        "alter",
        "the alternate screen truncates for keeps, as foot's does"
    );

    term.feed(b"\x1b[?1049l");
    assert_eq!(row_text(&term, 0), "hello world");
}
