// SPDX-License-Identifier: MIT

use super::*;

impl Terminal {
    /// Test shorthand for "is this cell highlighted": run the per-frame
    /// trailing-empty fixup (what `present()` does via `selection_dirty_cells`),
    /// then read the bit the renderer reads.
    fn is_selected(&mut self, row: i32, col: i32) -> bool {
        self.selection_dirty_cells();
        self.grid.row(row).cells[col as usize].attrs.selected()
    }
}

#[test]
fn char_selection_single_line() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    // Select "ello w" -> row 0, cols 1..=6.
    term.selection_start(0, 1, SelectionKind::Char, false);
    term.selection_update(0, 6);
    assert_eq!(term.selection_to_text().as_deref(), Some("ello w"));
    assert!(term.is_selected(0, 1) && term.is_selected(0, 6));
    assert!(!term.is_selected(0, 0) && !term.is_selected(0, 7));
}

#[test]
fn char_selection_strips_trailing_blanks() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hi");
    // Select the whole first row; trailing blank cells must be dropped.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 19);
    assert_eq!(term.selection_to_text().as_deref(), Some("hi"));
}

#[test]
fn selection_joins_softwrap_breaks_hard() {
    // 4 columns: "abcd" fills the row and soft-wraps into "ef".
    let mut term = Terminal::new(4, 4);
    term.feed(b"abcdef");
    // Then a hard newline and another word.
    term.feed(b"\r\ngh");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(2, 1);
    // Soft-wrap "abcd"+"ef" joins; the hard break before "gh" is a newline.
    assert_eq!(term.selection_to_text().as_deref(), Some("abcdef\ngh"));
}

#[test]
fn word_selection_expands_to_boundaries() {
    let mut term = Terminal::new(4, 30);
    term.feed(b"foo bar/baz qux");
    // Double-click inside "bar/baz" (a path-like token) at col 9.
    term.selection_start(0, 9, SelectionKind::Word, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("bar/baz"));
}

#[test]
fn single_row_selection_does_not_highlight_other_rows() {
    // A single-row (word/char) selection must light up only its own row's
    // span - never the same columns on other rows. Regression for the
    // "tall-block" glitch where double-clicking a word, then forcing other rows
    // to repaint, highlighted the word's columns on every line with text. With
    // foot's per-cell `selected` bit, `mark_selected_region` only ever visits
    // cells in the selection's own rows, so other rows can never be lit.
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello\r\nworld");
    // Double-click "hello" on row 0 (cols 0..=4).
    term.selection_start(0, 1, SelectionKind::Word, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello"));
    assert!(term.is_selected(0, 0) && term.is_selected(0, 4));
    // Row 1 holds "world" under the same columns but is outside the selection.
    for col in 0..5 {
        assert!(
            !term.is_selected(1, col),
            "row 1 col {col} must not be highlighted by a row-0 selection",
        );
    }
}

/// Whether the build keeps foot's default word-delimiter set. The tests below
/// pin which characters that set makes word characters and which delimiters -
/// `=` and `&` inside a token, `:` splitting one - so a build with a set of its
/// own has none of foot's classification left to check.
fn word_delimiters_match_foot() -> bool {
    crate::defaults::resolve().word_delimiters.is_none()
}

#[test]
fn word_selection_matches_foot_delimiters() {
    if !word_delimiters_match_foot() {
        return;
    }
    let mut term = Terminal::new(4, 40);
    // `=`, `&`, `#` are word chars in foot's default set: the whole token
    // is selected when double-clicking inside it.
    term.feed(b"key=val&x#y end");
    term.selection_start(0, 3, SelectionKind::Word, false); // inside "key=val&x#y"
    assert_eq!(term.selection_to_text().as_deref(), Some("key=val&x#y"));

    // `:` is a delimiter (unlike ST/RS's old set): host:port splits.
    let mut term = Terminal::new(4, 40);
    term.feed(b"host:8080");
    term.selection_start(0, 6, SelectionKind::Word, false); // inside "8080"
    assert_eq!(term.selection_to_text().as_deref(), Some("8080"));

    // Parentheses/quotes/comma/pipe remain delimiters.
    let mut term = Terminal::new(4, 40);
    term.feed(b"a,(b)|c");
    term.selection_start(0, 3, SelectionKind::Word, false); // inside "b"
    assert_eq!(term.selection_to_text().as_deref(), Some("b"));
}

#[test]
fn word_selection_uses_foot_libc_character_classes() {
    let mut term = Terminal::new(4, 20);
    term.feed("a\u{00a0}b c".as_bytes());

    term.selection_start(0, 1, SelectionKind::Word, false);

    assert_eq!(term.selection_to_text().as_deref(), Some("a\u{00a0}b"));
}

#[test]
fn word_selection_wide_char_at_right_margin() {
    // A wide char ending a row leaves its spacer in the last column, so the
    // rightward word scan hits the wrap while skipping spacers. Whether the word
    // carries on to the next row is decided by the row's linebreak flag, not by
    // where the spacers happen to fall (foot's `selection_find_word_boundary_right`).

    // Hard break after the wide char: the word ends at the glyph.
    let mut term = Terminal::new(4, 5);
    term.feed("abc\u{4e00}\r\nxy".as_bytes());
    assert_eq!(term.grid.row(0).cells[3].wc, 0x4e00); // sanity: wide lead
    term.selection_start(0, 0, SelectionKind::Word, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("abc\u{4e00}"));

    // Soft wrap: the same word continues onto the wrapped row.
    let mut term = Terminal::new(4, 5);
    term.feed("abc\u{4e00}xy".as_bytes());
    term.selection_start(0, 0, SelectionKind::Word, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("abc\u{4e00}xy"));
}

#[test]
fn wide_char_endpoint_expands_to_cover_glyph() {
    // A selection endpoint landing on a wide char's continuation spacer must
    // expand outward to cover the whole glyph (foot's wide-char fixup in
    // selection_update), else the lead (or spacer) cell is dropped. C3.
    // "a" + CJK U+4E00 (width 2: lead col 1 + spacer col 2) + "b" col 3.
    let make = || {
        let mut term = Terminal::new(4, 10);
        term.feed("a\u{4e00}b".as_bytes());
        assert_eq!(term.grid.row(0).cells[1].wc, 0x4e00); // sanity: wide lead
        term
    };

    // Linear: selecting from the spacer (col 2) to 'b' (col 3) backs the
    // earlier endpoint left to the lead cell (col 1).
    let mut term = make();
    term.selection_start(0, 2, SelectionKind::Char, false);
    term.selection_update(0, 3);
    assert!(!term.is_selected(0, 0), "'a' outside");
    assert!(term.is_selected(0, 1), "wide-char lead included");
    assert!(term.is_selected(0, 2));
    assert!(term.is_selected(0, 3));

    // Block: a right corner landing on the wide-char lead (col 1) extends
    // right over the trailing spacer (col 2).
    let mut term = make();
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(0, 1);
    assert!(term.is_selected(0, 1), "wide-char lead");
    assert!(term.is_selected(0, 2), "trailing spacer included");
    assert!(!term.is_selected(0, 3), "'b' outside");
}

#[test]
fn word_selection_on_space_or_delim_selects_the_run() {
    if !word_delimiters_match_foot() {
        return;
    }
    // foot's word-boundary scan extends over the run of the *clicked cell's
    // class*: a double-click on whitespace selects the contiguous whitespace
    // run, on a delimiter the contiguous delimiter run (not a single cell).
    // Asserted via the highlight span (`is_selected`) because extraction
    // strips a pure-blank selection to nothing.
    let mut term = Terminal::new(4, 30);
    term.feed(b"ab  cd"); // two spaces between the words, cols 2 and 3
    term.selection_start(0, 2, SelectionKind::Word, false); // click on a space
    assert!(!term.is_selected(0, 1), "'b' is a different class");
    assert!(term.is_selected(0, 2), "space run start");
    assert!(term.is_selected(0, 3), "space run end");
    assert!(!term.is_selected(0, 4), "'c' is a different class");

    // A delimiter run: "))" between word chars.
    let mut term = Terminal::new(4, 30);
    term.feed(b"a))b"); // delimiters at cols 1 and 2
    term.selection_start(0, 1, SelectionKind::Word, false); // click on a delimiter
    assert!(!term.is_selected(0, 0), "'a' is a different class");
    assert!(term.is_selected(0, 1), "delim run start");
    assert!(term.is_selected(0, 2), "delim run end");
    assert!(!term.is_selected(0, 3), "'b' is a different class");
}

#[test]
fn word_spaces_selection_only_splits_on_whitespace() {
    let mut term = Terminal::new(4, 40);
    term.feed(b"one foo,bar:baz two");
    term.selection_start(0, 8, SelectionKind::Word, true);
    assert_eq!(term.selection_to_text().as_deref(), Some("foo,bar:baz"));
}

#[test]
fn quote_selection_selects_inside_quotes() {
    if !word_delimiters_match_foot() {
        return;
    }
    let mut term = Terminal::new(4, 40);
    term.feed(br#"say "hello world" now"#);
    term.selection_start(0, 8, SelectionKind::Quote, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello world"));
}

#[test]
fn quote_selection_falls_back_to_line() {
    let mut term = Terminal::new(4, 40);
    term.feed(b"no quotes here");
    term.selection_start(0, 3, SelectionKind::Quote, false);
    assert_eq!(
        term.selection_to_text().as_deref(),
        Some("no quotes here\n")
    );
}

#[test]
fn multirow_selection_skips_trailing_blanks() {
    // foot's empty_count deferral: on an interior row of a multi-row
    // selection, trailing never-written cells are not highlighted, but an
    // interior blank between written cells is.
    let mut term = Terminal::new(4, 10);
    term.feed(b"abcdefghij"); // row 0: full
    // Row 1: 'd' at col 0, an unwritten gap at col 1, 'f' at col 2, then
    // trailing blanks. CUP jumps over col 1 so it stays wc == 0.
    term.feed(b"\x1b[2;1Hd\x1b[2;3Hf");
    term.feed(b"\x1b[3;1Hklmno"); // row 2
    // Multi-row linear (char) selection spanning rows 0..=2.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(2, 4);

    // Interior row 1: written cells and the interior gap stay lit; the
    // trailing blanks to the right margin do not.
    assert!(term.is_selected(1, 0), "'d' is written");
    assert!(term.is_selected(1, 1), "interior gap, written cell follows");
    assert!(term.is_selected(1, 2), "'f' is written");
    assert!(!term.is_selected(1, 3), "first trailing blank");
    assert!(!term.is_selected(1, 9), "last trailing blank");
}

#[test]
fn block_selection_is_rectangular() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"abcdef\r\nghijkl\r\nmnopqr");
    // Block from (0,1) to (2,3): cols 1..=3 of rows 0..=2.
    term.selection_start(0, 1, SelectionKind::Block, false);
    term.selection_update(2, 3);
    assert_eq!(term.selection_to_text().as_deref(), Some("bcd\nhij\nnop"));
    // Cells inside the rectangle are selected; those outside are not.
    assert!(term.is_selected(1, 2));
    assert!(!term.is_selected(1, 0));
    assert!(!term.is_selected(1, 4));
    assert!(!term.is_selected(3, 2)); // row outside the block
}

#[test]
fn block_selection_returning_to_start_col_stays_rightward() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"abcdef\r\nuvwxyz");

    // FOOT commit 382e9a31: when a block drag moves right, then back to the
    // starting column, equality with the starting column is still rightward.
    // ST/RS has no mutable direction field, but this pins the same behavior.
    term.selection_start(0, 3, SelectionKind::Block, false);
    term.selection_update(1, 5);
    term.selection_update(1, 3);

    assert_eq!(term.selection_to_text().as_deref(), Some("d\nx"));
    assert!(term.is_selected(0, 3));
    assert!(term.is_selected(1, 3));
    assert!(!term.is_selected(0, 2));
    assert!(!term.is_selected(0, 4));
    assert!(!term.is_selected(1, 2));
    assert!(!term.is_selected(1, 4));
}

#[test]
fn block_selection_strips_trailing_blanks_per_row() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"ab\r\nwxyz");
    // Block cols 0..=5 of rows 0..=1: row 0 is "ab" + blanks, row 1 "wxyz".
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(1, 5);
    assert_eq!(term.selection_to_text().as_deref(), Some("ab\nwxyz"));
}

#[test]
fn block_selection_expands_composed_cluster() {
    let mut term = Terminal::new(4, 20);
    // UMBRELLA + VS-16 = one 2-wide composed cluster (lead key + spacer). The
    // block path used to copy the CELL_COMB_CHARS key via char::from_u32 ->
    // U+FFFD; it must expand to the full base + marks run like the normal path
    // (foot's shared extract_one expands clusters in block mode too).
    term.feed("\u{2602}\u{fe0f}".as_bytes());
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(0, 1);
    assert_eq!(
        term.selection_to_text().as_deref(),
        Some("\u{2602}\u{fe0f}")
    );
}

#[test]
fn block_selection_tab_swallows_filler() {
    // A TAB in a block selection must survive as one `\t`, swallowing its visual
    // filler spaces - foot's shared extract_one sets tab_spaces_left in block mode
    // too. ST/RS's block path used to copy `\t` + the literal filler spaces.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\tab"); // tab (stop at col 8) + filler + "ab"
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(0, 12);
    assert_eq!(term.selection_to_text().as_deref(), Some("\tab"));
}

#[test]
fn block_selection_empty_last_row_no_trailing_newline() {
    // foot's default-kind extract_finish trims a trailing newline, so an empty
    // last block row does not leave a dangling `\n`.
    let mut term = Terminal::new(4, 20);
    term.feed(b"ab\r\ncd"); // rows 0,1 have content; rows 2,3 are empty
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(2, 3); // include the empty row 2
    assert_eq!(
        term.selection_to_text().as_deref(),
        Some("ab\ncd"),
        "an empty last block row must not keep a trailing newline"
    );
}

#[test]
fn block_selection_of_blank_rows_yields_no_text() {
    // A block over nothing but never-written cells emits one newline per row
    // change and no content, so over two rows the shared tail's trailing-newline
    // trim leaves an empty string. foot returns that string and every caller drops
    // it (`text_to_clipboard` rejects `text[0] == '\0'`); here that is `None`.
    let mut term = Terminal::new(4, 20);
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(1, 3);
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn block_selection_all_spacer_row_emits_no_line() {
    // A block row that is entirely wide-char continuation spacers (the lead sits
    // left of the block) must emit no line - foot returns early on spacers, before
    // the new-row newline. ST/RS used to emit a spurious blank line. A
    // width-1 block on a middle row whose single column is a spacer is the only
    // way to get an all-spacer block row (spacers never sit adjacent).
    let mut term = Terminal::new(4, 20);
    // Row 0 "ab", row 1 a wide char at cols 0-1 (col 1 = spacer), row 2 "cd".
    term.feed("ab\r\n\u{65e5}\r\ncd".as_bytes());
    // Block over col 1 only; the start/end cells ('b'/'d') are narrow, so the
    // range is not widened, and row 1's col 1 is purely a spacer.
    term.selection_start(0, 1, SelectionKind::Block, false);
    term.selection_update(2, 1);
    assert_eq!(
        term.selection_to_text().as_deref(),
        Some("b\nd"),
        "an all-spacer block row must not emit a blank line"
    );
}

#[test]
fn tab_survives_copy_as_single_char() {
    let mut term = Terminal::new(4, 20);
    // A leading TAB (tab stop at col 8) writes \t + filler spaces, then text.
    term.feed(b"\tab");
    assert_eq!(term.grid.row(0).cells[0].wc, b'\t' as u32);
    assert_eq!(term.grid.row(0).cells[8].wc, b'a' as u32);
    // Selecting the line copies the tab as one \t, not tab + 7 spaces.
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 19);
    assert_eq!(term.selection_to_text().as_deref(), Some("\tab"));
}

#[test]
fn line_selection_takes_whole_row() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"  spaced text");
    term.selection_start(0, 5, SelectionKind::Line, false);
    // Whole row selected: the never-written cells past the text are empty
    // (wc == 0) and stripped; the two leading *printed* spaces are kept. A
    // line-wise selection ends in a trailing newline (foot parity).
    assert_eq!(term.selection_to_text().as_deref(), Some("  spaced text\n"));
}

#[test]
fn line_selection_spans_softwrapped_rows() {
    // 4 columns: "abcdefgh" soft-wraps over rows 0..=1, then a hard break.
    let mut term = Terminal::new(4, 4);
    term.feed(b"abcdefgh\r\nz");
    // Triple-click anywhere on the wrapped line selects the whole thing.
    term.selection_start(1, 2, SelectionKind::Line, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("abcdefgh\n"));
    assert!(term.is_selected(0, 0) && term.is_selected(1, 3));
    // The line below (after the hard break) is a separate line.
    term.selection_start(2, 0, SelectionKind::Line, false);
    assert_eq!(term.selection_to_text().as_deref(), Some("z\n"));
}

#[test]
fn selection_extend_grows_and_shrinks() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");
    // Select "ello" (cols 1..=4).
    term.selection_start(0, 1, SelectionKind::Char, false);
    term.selection_update(0, 4);
    assert_eq!(term.selection_to_text().as_deref(), Some("ello"));

    // Right-click past the end extends it forward, keeping the start fixed.
    term.selection_extend(0, 8);
    assert_eq!(term.selection_to_text().as_deref(), Some("ello wor"));

    // Right-click before the start extends backward (start pivots to end).
    term.selection_extend(0, 0);
    assert_eq!(term.selection_to_text().as_deref(), Some("hello wor"));

    // Extending with no selection is a no-op.
    let mut empty = Terminal::new(4, 20);
    empty.feed(b"abc");
    empty.selection_extend(0, 2);
    assert!(!empty.has_selection());
}

#[test]
fn no_drag_char_selection_is_incomplete() {
    let mut term = Terminal::new(4, 20);
    term.feed(b"hello world");

    term.selection_start(0, 1, SelectionKind::Char, false);
    term.selection_finalize();

    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);

    term.selection_extend(0, 8);
    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn clearing_and_scroll_drop_selection() {
    let mut term = Terminal::new(3, 10);
    term.feed(b"abc");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 2);
    assert!(term.has_selection());
    // The selection sits on row 0; scrolling up carries its top out of the region,
    // so it is cancelled (foot's selection_scroll_up, see B1 selection_scroll).
    term.feed(b"\r\n\r\n\r\nx"); // forces a scroll
    assert!(!term.has_selection());
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn scroll_unmarks_selected_cells() {
    // foot's `selection_cancel` clears the per-cell `selected` bit *before* the
    // grid mutates, so a scroll (which rotates the ring under the selection)
    // cannot strand a stale highlight on a moved cell. Read the raw bit (no
    // re-sync, which would clear it anyway) to catch a stranded bit.
    let mut term = Terminal::new(3, 10);
    term.feed(b"abc");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 2); // marks the cells synchronously (foot's selection_modify)
    assert!(term.grid.row(0).cells[0].attrs.selected());
    assert!(term.grid.row(0).cells[2].attrs.selected());

    term.feed(b"\r\n\r\n\r\nx"); // forces a scroll -> selection_clear
    assert!(!term.has_selection());
    for r in 0..term.rows {
        for c in 0..term.cols {
            assert!(
                !term.grid.row(r).cells[c as usize].attrs.selected(),
                "stale selected bit at row {r} col {c}",
            );
        }
    }
}

#[test]
fn shrink_then_clear_leaves_no_stale_bits() {
    // Marking is synchronous (foot's selection_modify on every change), so a
    // shrink unmarks the cropped-off tail immediately and the bits always match
    // the live coords. A subsequent clear then unmarks exactly the lit cells,
    // leaving nothing stranded.
    let mut term = Terminal::new(2, 20);
    term.feed(b"a long line of text!");
    term.selection_start(0, 5, SelectionKind::Char, false);
    term.selection_update(0, 15); // marks cols 5..=15
    assert!(term.grid.row(0).cells[15].attrs.selected());

    term.selection_update(0, 10); // shrink: cols 11..=15 unmarked now
    assert!(!term.grid.row(0).cells[15].attrs.selected());
    term.selection_clear();
    for c in 0..term.cols {
        assert!(
            !term.grid.row(0).cells[c as usize].attrs.selected(),
            "stale selected bit at col {c} after clear",
        );
    }
}

#[test]
fn static_selection_rederives_trailing_empties_on_write() {
    // A cell written under a static selection can turn trailing never-written
    // cells into interior empties (now highlighted). foot's per-frame
    // `selection_dirty_cells` (MARK_FOR_RENDER) re-derives the bit, so the
    // highlight follows the content without the selection geometry changing.
    let mut term = Terminal::new(2, 10);
    term.feed(b"ab"); // cols 0,1 written; 2..=9 never-written
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 5); // select cols 0..=5
    assert!(term.is_selected(0, 1), "written cell lit");
    assert!(!term.is_selected(0, 2), "trailing empty not lit");
    assert!(!term.is_selected(0, 5), "trailing empty not lit");

    // Write 'c' into col 4 (1-based col 5). Selection geometry is unchanged.
    term.feed(b"\x1b[1;5Hc");
    assert!(term.is_selected(0, 2), "now an interior empty -> lit");
    assert!(term.is_selected(0, 3), "now an interior empty -> lit");
    assert!(term.is_selected(0, 4), "written cell lit");
    assert!(!term.is_selected(0, 5), "still a trailing empty");
}

#[test]
fn resize_then_clear_leaves_no_stale_selected_bits() {
    // A normal-screen resize copies cells (and their `selected` bit) into the
    // new grid, then `selection_clip_to_screen` reconciles the bits to the
    // clipped geometry via `selection_modify`. The shrink test above only drags
    // via `selection_update`; exercise the real `resize()` -> clip path and
    // confirm a subsequent clear leaves nothing stranded - a bit outside the
    // clipped region would survive, since `selection_clear` only walks the
    // clipped coords.
    let mut term = Terminal::new(3, 20);
    term.feed(b"the quick brown fox\r\njumps over the lazy\r\ndog here too");
    // Multi-row selection whose tail (cols 10..=19, and row 2) the shrink drops.
    term.selection_start(0, 5, SelectionKind::Char, false);
    term.selection_update(1, 15);
    assert!(term.grid.row(0).cells[12].attrs.selected());

    term.resize(2, 10); // drop row 2 and cols 10..=19
    assert!(
        term.has_selection(),
        "selection survives a normal-screen resize"
    );

    term.selection_clear();
    for r in 0..term.rows {
        for c in 0..term.cols {
            assert!(
                !term.grid.row(r).cells[c as usize].attrs.selected(),
                "stale selected bit at row {r} col {c} after resize + clear",
            );
        }
    }
}

#[test]
fn selection_walk_covers_the_cells_between_its_endpoints() {
    // `foreach_selected` against an independent statement of what a selection
    // covers: for a block the rows and columns between the two endpoints,
    // otherwise every cell whose row-major index falls between them. Neither
    // builds spans the way the walk does, so a walk bug cannot hide in both.
    //
    // Compared in order, not as sets, so this pins the row-major emission order
    // as well - `extract_one` reads a row change as a line break, so a walk that
    // covered the right cells out of order would still copy the wrong text.
    //
    // In-grid coords only. Out of the grid there is no plain reading of "between
    // the endpoints" to check against; `selection_clear_clamps_where_the_region_does`
    // covers that case instead.
    const N: i32 = 4;

    fn check(kind: SelectionKind, start: Coord, end: Coord) {
        let mut got: Vec<(i32, i32)> = Vec::new();
        Terminal::foreach_selected(kind, start, end, N, |r, x1, x2| {
            for c in x1..=x2 {
                got.push((r, c));
            }
        });

        let lin = |c: Coord| c.row * N + c.col;
        let linear = lin(start).min(lin(end))..=lin(start).max(lin(end));
        let rows = start.row.min(end.row)..=start.row.max(end.row);
        let cols = start.col.min(end.col)..=start.col.max(end.col);
        let mut want: Vec<(i32, i32)> = Vec::new();
        for r in 0..N {
            for c in 0..N {
                let inside = if kind == SelectionKind::Block {
                    rows.contains(&r) && cols.contains(&c)
                } else {
                    linear.contains(&lin(Coord { row: r, col: c }))
                };
                if inside {
                    want.push((r, c));
                }
            }
        }
        assert_eq!(want, got, "{kind:?} {start:?}-{end:?}");
    }

    let coords = || (0..N).flat_map(|row| (0..N).map(move |col| Coord { col, row }));
    for kind in [
        SelectionKind::Char,
        SelectionKind::Word,
        SelectionKind::Line,
        SelectionKind::Block,
    ] {
        for start in coords() {
            for end in coords() {
                check(kind, start, end);
            }
        }
    }
}

#[test]
fn selection_clear_clamps_where_the_region_does() {
    // `selection_clear` walks `foreach_selected` and `region_for_coords` builds
    // foot's rects: two statements of the geometry, as foot has, with a grid
    // clamp at the end of each (`unmark_row` bounds a row span, `region_for_coords`
    // bounds a rect). They must agree or a cancel strands a highlight the mark
    // passes lit. Hence the coords running past both edges, which is the state
    // `selection_clip_to_screen` can hold after a shrink.
    //
    // `selection_walk_covers_the_cells_between_its_endpoints` checks the walk
    // against an independent statement; this checks the region against the walk.
    const N: i32 = 4;

    // Compared in order rather than as sets, so a region that covered a cell twice
    // would fail here as well.
    fn check(kind: SelectionKind, start: Coord, end: Coord) {
        let mut term = Terminal::new(N, N);
        term.selection.kind = kind;
        term.selection.coords.start = start;
        term.selection.coords.end = end;

        // The cells the region covers, which the mark passes light.
        let mut want: Vec<(i32, i32)> = Vec::new();
        if start.row >= 0 && end.row >= 0 {
            let mut region = Vec::new();
            Terminal::region_for_coords(kind, N, N, start, end, &mut region);
            // Canonical, as `subtract_two` requires: at most foot's three rects,
            // descending the grid, none sharing a row, and no two abutting with
            // the same span (a first row from column 0 must have coalesced into
            // the block below it).
            assert!(region.len() <= 3, "{kind:?} {start:?}-{end:?}: {region:?}");
            for pair in region.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                assert!(a.y2 <= b.y1, "{kind:?} {start:?}-{end:?}: {region:?}");
                let abuts = a.y2 == b.y1;
                let same_span = (a.x1, a.x2) == (b.x1, b.x2);
                assert!(
                    !(abuts && same_span),
                    "{kind:?} {start:?}-{end:?}: {region:?}"
                );
            }
            for b in &region {
                for r in b.y1..b.y2 {
                    for c in b.x1..b.x2 {
                        want.push((r, c));
                    }
                }
            }
        }
        want.sort_unstable();

        // Light every cell, cancel, and collect what went out.
        for r in 0..N {
            let row = term.grid.row_mut(r);
            for c in 0..N {
                row.cells[c as usize].attrs.set_selected(true);
            }
        }
        term.selection_clear();

        let mut got: Vec<(i32, i32)> = Vec::new();
        for r in 0..N {
            let row = term.grid.row(r);
            for c in 0..N {
                if !row.cells[c as usize].attrs.selected() {
                    got.push((r, c));
                }
            }
        }
        assert_eq!(want, got, "{kind:?} {start:?}-{end:?}");
    }

    let coords = || (-1..(N + 2)).flat_map(|row| (-1..(N + 2)).map(move |col| Coord { col, row }));
    for kind in [
        SelectionKind::Char,
        SelectionKind::Word,
        SelectionKind::Line,
        SelectionKind::Block,
    ] {
        for start in coords() {
            for end in coords() {
                check(kind, start, end);
            }
        }
    }
}

#[test]
fn line_selection_of_blank_rows_yields_no_text() {
    // The line-wise tail appends its newline only to text that exists: foot skips
    // the whole kind switch when nothing was extracted (`extract_finish_wide`'s
    // `idx == 0`), so blank cells copy as no text rather than a bare newline.
    let mut term = Terminal::new(4, 8);
    term.selection_start(1, 0, SelectionKind::Line, false);
    term.selection_update(1, 7);
    assert_eq!(term.selection_to_text(), None);
}

#[test]
fn block_selection_breaks_soft_wrapped_rows() {
    // A block breaks every row unconditionally, where the linear path defers a
    // newline only on a hard break or a blank either side. Rows that soft-wrapped
    // are the only place the two differ - with a hard break the linear path emits
    // the same newline, which is why the block branch needs a wrapped row to pin.
    let mut term = Terminal::new(4, 4);
    term.feed(b"abcdefgh"); // wraps: row 0 "abcd" (no linebreak), row 1 "efgh"
    assert!(!term.grid.row(0).linebreak);
    term.selection_start(0, 0, SelectionKind::Block, false);
    term.selection_update(1, 1);
    assert_eq!(term.selection_to_text().as_deref(), Some("ab\nef"));
}

#[test]
fn char_selection_breaks_on_a_full_hard_broken_row() {
    // The deferred newline reads the *previous* row's `linebreak` (foot's
    // `ctx->last_row->linebreak`). A row filled to its last column is the only way
    // to reach that test on its own: leave one cell blank and `empty_count > 0`
    // carries the newline instead, which is what the other span tests hit.
    let mut term = Terminal::new(4, 4);
    term.feed(b"abcd\r\nefgh");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(1, 3);
    assert_eq!(term.selection_to_text().as_deref(), Some("abcd\nefgh"));
}

#[test]
fn unhighlighting_a_trailing_empty_dirties_its_row() {
    // The per-frame `MARK_FOR_RENDER` pass is the one variant that does not dirty
    // rows up front, so the trailing-empty branch has to dirty its own - else the
    // renderer never repaints the cells it just un-highlighted.
    let mut term = Terminal::new(4, 8);
    term.feed(b"hi");
    term.selection_start(0, 0, SelectionKind::Char, false);
    term.selection_update(0, 7);
    for r in 0..4 {
        term.grid.row_mut(r).dirty = false;
    }
    term.selection_dirty_cells();
    assert!(term.grid.row(0).dirty);
    assert!(!term.grid.row(0).cells[2].attrs.selected());
}

#[test]
fn scroll_cancels_a_selection_reaching_above_the_region() {
    // `selection_on_rows` orders the two endpoint rows before testing the overlap.
    // Here the selection's topmost row sits inside the non-scrolling area above
    // the region, which cannot shift with the content, so the scroll cancels it.
    //
    // NOTE: the assertion has to be reachable only through that ordering. A
    // selection starting on row 0 would cancel either way - the shift alone would
    // carry it off the top of the grid and invalidate the coords.
    let mut term = Terminal::new(5, 4);
    term.feed(b"aaaa\r\nbbbb\r\ncccc\r\ndddd\r\neeee");
    term.selection_start(1, 0, SelectionKind::Char, false);
    term.selection_update(3, 3);
    term.selection_scroll(ScrollRegion { start: 2, end: 5 }, 1, false);
    assert!(!term.has_selection());
}

#[test]
fn extending_a_block_dragged_up_and_left_moves_the_far_corner() {
    // The endpoints are stored in drag order, so a block dragged up and to the
    // left holds its bottom-right corner first. `selection_extend_block` orders
    // both axes before picking a corner to move; without that it anchors to the
    // wrong one.
    let mut term = Terminal::new(5, 6);
    term.feed(b"aaaaaa\r\nbbbbbb\r\ncccccc\r\ndddddd\r\neeeeee");
    term.selection_start(3, 4, SelectionKind::Block, false);
    term.selection_update(1, 1);
    term.selection_finalize();
    term.selection_extend(0, 0);
    assert_eq!(term.selection.coords.start, Coord { col: 4, row: 3 });
    assert_eq!(term.selection.coords.end, Coord { col: 0, row: 0 });
    assert_eq!(
        term.selection_to_text().as_deref(),
        Some("aaaaa\nbbbbb\nccccc\nddddd")
    );
}

#[test]
fn extending_a_block_to_its_midpoint_column_moves_the_nearer_corner() {
    // Ordering the two columns only shows up when the extension point is exactly
    // between them: either way round, whichever corner is nearer wins, and the two
    // orderings pick the same one. On a tie `<` is false and the left corner
    // moves, as foot's `abs(col - top_left.col) < abs(col - top_right.col)` does.
    let mut term = Terminal::new(5, 6);
    term.feed(b"aaaaaa\r\nbbbbbb\r\ncccccc\r\ndddddd\r\neeeeee");
    term.selection_start(3, 4, SelectionKind::Block, false);
    term.selection_update(1, 0); // columns 0..=4, so column 2 is the midpoint
    term.selection_finalize();
    term.selection_extend(0, 2);
    assert_eq!(term.selection.coords.start, Coord { col: 0, row: 3 });
    assert_eq!(term.selection.coords.end, Coord { col: 2, row: 0 });
}
