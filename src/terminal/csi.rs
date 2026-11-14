//! CSI (Control Sequence Introducer) dispatch.
//!
//! Ported from foot's `csi.c` - the `csi_dispatch` switch and `csi_sgr`.
//! Covers cursor movement, SGR (incl. 256-colour and RGB), ED/EL, IL/DL,
//! ICH/DCH/ECH, tabs, scroll region, save/restore, Device Attributes, and the
//! common DEC private modes. Window-ops (CSI t) and the long tail are omitted.

use std::cmp::min;
use std::fmt::Write as _;

use super::cell::{
    Attributes, ColorSource, CursorOrigin, MouseReporting, MouseTracking, ScrollRegion,
    UnderlineRangeData, UnderlineStyle,
};
use super::{AsciiPrinterBits, StackBuf, Terminal};
use crate::utf8proc::char_width;

/// Upper bound on the XTerm colour-stack depth (XTPUSHCOLORS), matching foot's
/// `max_slot` in `csi.c`. See [`Terminal::xtpushcolors`].
const COLOR_STACK_MAX: usize = 128;

/// Upper bound on the `CSI 22 t` title-stack depth, matching foot's
/// `window_title_stack` cap in `csi.c`.
const TITLE_STACK_MAX: usize = 128;

/// DECRQM "not recognised" status (foot's `DECRPM_NOT_RECOGNIZED`).
const DECRPM_NOT_RECOGNIZED: i32 = 0;

/// DECRQM "permanently reset" status (foot's `DECRPM_PERMANENTLY_RESET`): the
/// mode is recognised but Hypothesis never implements it, so it can never be set.
const DECRPM_PERMANENTLY_RESET: i32 = 4;

/// Apply one DECCARA/DECRARA SGR parameter to a cell's attributes. Only the
/// bold/underline/blink/reverse subset is supported (as in foot); `toggle` is
/// DECRARA (flip) vs DECCARA (set/reset). Param 0 affects all four at once.
fn apply_rect_sgr(attrs: &mut Attributes, param: i32, toggle: bool) {
    // DECCARA/DECRARA only toggle the plain underline *bit* (no styled/coloured
    // underline, so no row range involved), matching foot's `csi.c` `case 'r'`/`'t'`.
    match (param, toggle) {
        (0, false) => {
            attrs.set_bold(false);
            attrs.set_underline(false);
            attrs.set_blink(false);
            attrs.set_reverse(false);
        }
        (0, true) => {
            attrs.set_bold(!attrs.bold());
            attrs.set_underline(!attrs.underline());
            attrs.set_blink(!attrs.blink());
            attrs.set_reverse(!attrs.reverse());
        }
        (1, false) => attrs.set_bold(true),
        (1, true) => attrs.set_bold(!attrs.bold()),
        (4, false) => attrs.set_underline(true),
        (4, true) => attrs.set_underline(!attrs.underline()),
        (5, false) => attrs.set_blink(true),
        (5, true) => attrs.set_blink(!attrs.blink()),
        (7, false) => attrs.set_reverse(true),
        (7, true) => attrs.set_reverse(!attrs.reverse()),
        // The reset params only apply to DECCARA (foot's DECRARA omits them).
        (22, false) => attrs.set_bold(false),
        (24, false) => attrs.set_underline(false),
        (25, false) => attrs.set_blink(false),
        (27, false) => attrs.set_reverse(false),
        _ => {}
    }
}

/// Parse `CARGO_PKG_VERSION` into `(major, minor, patch)`, used by the DA
/// replies (each component is reported as two digits, like foot's version).
fn package_version() -> (u32, u32, u32) {
    let mut it = env!("CARGO_PKG_VERSION").split('.');
    let major = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

/// Map a boolean mode state to a DECRQM status: 1 = set, 2 = reset. Mirrors
/// foot's `decrpm`.
fn decrpm(enabled: bool) -> i32 {
    if enabled { 1 } else { 2 }
}

/// The XTSAVE shadow key for a DEC private mode. foot stores the alt-screen modes
/// 47 / 1047 / 1049 in a SINGLE field (`xtsave.alt_screen`), so saving with one
/// of them and restoring with another shares state; collapse the three to one key
/// to match (`xtsave` / `xtrestore`, csi.c). Every other mode keys on its own
/// number.
fn xtsave_key(param: i32) -> i32 {
    match param {
        47 | 1047 | 1049 => 1049,
        other => other,
    }
}

impl Terminal {
    fn sgr_reset(&mut self) {
        self.vt.attrs = Attributes::default();
        // The styled/coloured-underline pen resets with the rest of the SGR
        // state (foot's `sgr_reset` zeroes `vt.underline`).
        self.vt.underline = UnderlineRangeData::default();
        self.ascii_bits.set(
            AsciiPrinterBits::ULINE_STYLE | AsciiPrinterBits::ULINE_COLOR,
            false,
        );
    }

    /// Set the underline style. The per-cell `attrs.underline` bit records
    /// *whether* the pen underlines; `vt.underline.style` records the *style* the
    /// printer turns into a row range when it isn't a plain single underline.
    /// Mirrors foot's `csi_sgr` `case 4`/`21`/`24`.
    fn set_underline(&mut self, style: UnderlineStyle) {
        self.vt.attrs.set_underline(style != UnderlineStyle::None);
        self.vt.underline.style = style;
        // foot's `style > UNDERLINE_SINGLE` across its cases 4, 21 and 24: only
        // a style the printer records as a row range needs the generic path.
        let styled = !matches!(style, UnderlineStyle::None | UnderlineStyle::Single);
        self.ascii_bits.set(AsciiPrinterBits::ULINE_STYLE, styled);
    }

    /// Resolve an extended colour starting at parameter `i`.
    /// Returns `(source, packed_color, extra_params_consumed)`.
    /// Mirrors the `38/48/58` colour parsing in `csi_sgr`.
    fn sgr_color(&self, i: usize) -> Option<(ColorSource, u32, usize)> {
        let params = self.vt.params();
        let p = &params[i];
        let sub = p.subs();
        let remaining = params.len() - i - 1;

        // Indexed: 38;5;<idx>
        if remaining >= 2 && params[i + 1].value == 5 {
            let color = min(params[i + 2].value, 255);
            return Some((ColorSource::Base256, color, 2));
        }
        // RGB: 38;2;<r>;<g>;<b>
        if remaining >= 4 && params[i + 1].value == 2 {
            let r = params[i + 2].value & 0xff;
            let g = params[i + 3].value & 0xff;
            let b = params[i + 4].value & 0xff;
            return Some((ColorSource::Rgb, r << 16 | g << 8 | b, 4));
        }
        // Indexed: 38:5:<idx>
        if sub.len() >= 2 && sub[0] == 5 {
            return Some((ColorSource::Base256, min(sub[1], 255), 0));
        }
        // RGB: 38:2:[<color-space>:]<r>:<g>:<b>
        if sub.len() >= 4 && sub[0] == 2 {
            let base = if sub.len() >= 5 { 2 } else { 1 };
            let r = sub[base] & 0xff;
            let g = sub[base + 1] & 0xff;
            let b = sub[base + 2] & 0xff;
            return Some((ColorSource::Rgb, r << 16 | g << 8 | b, 0));
        }
        None
    }

    fn csi_sgr(&mut self) {
        if self.vt.params().is_empty() {
            self.sgr_reset();
            return;
        }

        let mut i = 0;
        while i < self.vt.params().len() {
            let param = self.vt.params()[i].value;
            match param {
                0 => self.sgr_reset(),
                1 => self.vt.attrs.set_bold(true),
                2 => self.vt.attrs.set_dim(true),
                3 => self.vt.attrs.set_italic(true),
                4 => {
                    // SGR 4 (bare) = single underline. The style is picked only
                    // when there is *exactly one* colon sub-param (foot's
                    // `sub.idx == 1`): 4:0 off, 4:1-4:5 the styles, any other
                    // sub-value off (foot's `default: case UNDERLINE_NONE`).
                    // Bare 4 (no subs) and 4:2:7 etc. (>=2 subs) stay a plain
                    // single underline. Mirrors foot's `case 4`.
                    let subs = self.vt.params()[i].subs();
                    let style = if subs.len() == 1 {
                        match subs[0] {
                            1 => UnderlineStyle::Single,
                            2 => UnderlineStyle::Double,
                            3 => UnderlineStyle::Curly,
                            4 => UnderlineStyle::Dotted,
                            5 => UnderlineStyle::Dashed,
                            _ => UnderlineStyle::None, // 0 and >5 turn it off
                        }
                    } else {
                        UnderlineStyle::Single
                    };
                    self.set_underline(style);
                }
                5 => self.vt.attrs.set_blink(true),
                7 => self.vt.attrs.set_reverse(true),
                8 => self.vt.attrs.set_conceal(true),
                9 => self.vt.attrs.set_strikethrough(true),
                21 => self.set_underline(UnderlineStyle::Double), // double underline
                22 => {
                    self.vt.attrs.set_bold(false);
                    self.vt.attrs.set_dim(false);
                }
                23 => self.vt.attrs.set_italic(false),
                24 => self.set_underline(UnderlineStyle::None),
                25 => self.vt.attrs.set_blink(false),
                27 => self.vt.attrs.set_reverse(false),
                28 => self.vt.attrs.set_conceal(false),
                29 => self.vt.attrs.set_strikethrough(false),
                30..=37 => {
                    self.vt.attrs.set_fg_src(ColorSource::Base16);
                    self.vt.attrs.set_fg(param - 30);
                }
                38 | 48 | 58 => {
                    if let Some((src, color, advance)) = self.sgr_color(i) {
                        match param {
                            38 => {
                                self.vt.attrs.set_fg_src(src);
                                self.vt.attrs.set_fg(color);
                            }
                            48 => {
                                self.vt.attrs.set_bg_src(src);
                                self.vt.attrs.set_bg(color);
                            }
                            _ => {
                                // 58: underline colour (same parsing as 38/48),
                                // held on the pen and recorded as a row range by
                                // the printer (foot's `vt.underline.color*`).
                                self.vt.underline.color_src = src;
                                self.vt.underline.color = color;
                                self.ascii_bits.set(AsciiPrinterBits::ULINE_COLOR, true);
                            }
                        }
                        i += advance;
                    }
                }
                39 => self.vt.attrs.set_fg_src(ColorSource::Default),
                59 => {
                    // Reset underline colour -> fall back to the foreground.
                    self.vt.underline.color_src = ColorSource::Default;
                    self.vt.underline.color = 0;
                    self.ascii_bits.set(AsciiPrinterBits::ULINE_COLOR, false);
                }
                40..=47 => {
                    self.vt.attrs.set_bg_src(ColorSource::Base16);
                    self.vt.attrs.set_bg(param - 40);
                }
                49 => self.vt.attrs.set_bg_src(ColorSource::Default),
                90..=97 => {
                    self.vt.attrs.set_fg_src(ColorSource::Base16);
                    self.vt.attrs.set_fg(param - 90 + 8);
                }
                100..=107 => {
                    self.vt.attrs.set_bg_src(ColorSource::Base16);
                    self.vt.attrs.set_bg(param - 100 + 8);
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Dispatch a complete CSI sequence with the given final byte.
    /// Mirrors `csi_dispatch`.
    pub(super) fn csi_dispatch(&mut self, final_byte: u8) {
        use super::vt::private;
        match self.vt.private {
            0 => self.csi_dispatch_main(final_byte),
            private::QUESTION => self.csi_dispatch_dec_private(final_byte),
            private::SPACE => self.csi_dispatch_space(final_byte),
            private::BANG => self.csi_dispatch_bang(final_byte),
            private::GT => self.csi_dispatch_gt(final_byte),
            private::EQ => self.csi_dispatch_eq(final_byte),
            private::DOLLAR => self.csi_dispatch_dollar(final_byte),
            private::QUESTION_DOLLAR => self.csi_dispatch_dec_private_dollar(final_byte),
            private::HASH => self.csi_dispatch_hash(final_byte),
            _ => {}
        }
    }

    /// CSI sequences with a `#` (0x23) intermediate: the XTerm colour stack -
    /// XTPUSHCOLORS (`CSI # P`), XTPOPCOLORS (`CSI # Q`) and XTREPORTCOLORS
    /// (`CSI # R`). Ported from foot's `csi.c` `case '#'`.
    fn csi_dispatch_hash(&mut self, final_byte: u8) {
        match final_byte {
            b'P' => self.xtpushcolors(),
            b'Q' => self.xtpopcolors(),
            b'R' => {
                // XTREPORTCOLORS: reply `CSI ? <idx> ; <size> # Q` (foot reports
                // the current slot index and the stack's allocated size).
                let mut reply = StackBuf::new();
                let _ = write!(
                    reply,
                    "\x1b[?{};{}#Q",
                    self.color_stack_idx,
                    self.color_stack.len()
                );
                self.to_slave(reply.as_bytes());
            }
            _ => {}
        }
    }

    /// XTPUSHCOLORS (`CSI Pm # P`): save the current palette onto the colour
    /// stack. `Pm == 0` (or absent) pushes onto the slot after the current one
    /// (foot's `idx + 1`), even mid-stack; a non-zero `Pm` targets that exact 1-
    /// based slot, growing the stack and seeding any new intermediate slots with
    /// the current palette (foot's `csi.c` XTPUSHCOLORS). A slot past
    /// [`COLOR_STACK_MAX`] is clamped to the cap, mirroring foot's `max_slot`.
    fn xtpushcolors(&mut self) {
        let mut slot = self.vt_param_get(0, 0) as usize;
        if slot == 0 {
            slot = self.color_stack_idx + 1;
        }
        slot = min(slot, COLOR_STACK_MAX);
        while self.color_stack.len() < slot {
            self.color_stack.push(self.colors.clone());
        }
        self.color_stack_idx = slot;
        self.color_stack[slot - 1] = self.colors.clone();
    }

    /// XTPOPCOLORS (`CSI Pm # Q`): restore a palette from the colour stack.
    /// `Pm == 0` (or absent) pops the current slot and decrements the index
    /// (foot); a non-zero `Pm` restores that exact 1-based slot. An empty stack or
    /// out-of-range slot is a no-op (foot logs an error). Ported from foot's
    /// `csi.c` XTPOPCOLORS.
    fn xtpopcolors(&mut self) {
        let mut slot = self.vt_param_get(0, 0) as usize;
        if slot == 0 {
            slot = self.color_stack_idx;
        }
        if slot > 0 && slot <= self.color_stack.len() {
            self.colors = self.color_stack[slot - 1].clone();
            self.color_stack_idx = slot - 1;
            // A whole-palette swap affects almost every cell, so foot damages the
            // entire view + margins rather than per-index; Hypothesis forces a full
            // repaint (term_damage_view / term_damage_margins).
            self.render.render_full = true;
        }
    }

    /// CSI sequences with a `$` (0x24) intermediate. Hypothesis answers the ANSI form
    /// of DECRQM here, at `CSI Pm $ p`. ROUTING DIVERGENCE: foot answers IRM
    /// DECRQM at `CSI ? Pm p` instead (QUESTION private, final `p`, no `$`; see
    /// csi.c, the `case '?'` -> `case 'p'` block) and its `$` dispatch has no
    /// `p` case. Reply format (`CSI Pm;status $ y`) and "only mode 4 (IRM) is
    /// reportable" match foot; only the triggering escape differs.
    fn csi_dispatch_dollar(&mut self, final_byte: u8) {
        match final_byte {
            b'p' => {
                // DECRQM (ANSI form): only mode 4 (IRM) is reportable, matching
                // foot (foot routes this at `CSI ? Pm p`; hypothesis at `CSI Pm $ p`).
                let param = self.vt_param_get(0, 0);
                let status = if param == 4 {
                    decrpm(self.insert_mode)
                } else {
                    DECRPM_NOT_RECOGNIZED
                };
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[{param};{status}$y");
                self.to_slave(reply.as_bytes());
            }
            // Rectangular editing ops (advertised as feature 28 in the primary
            // DA reply). Ported from foot's `csi.c` `case '$'`.
            b'r' => self.deccara(),
            b't' => self.decrara(),
            b'v' => self.deccra(),
            b'x' => self.decfra(),
            b'z' => self.decera(),
            _ => {}
        }
    }

    /// Resolve a rectangular area from parameters `[first_idx..first_idx+4]`
    /// (top, left, bottom, right; 1-based, origin-mode aware), returning the
    /// inclusive absolute `(top, left, bottom, right)`. `None` if degenerate.
    /// Mirrors foot's `params_to_rectangular_area`.
    fn rect_area(&self, first_idx: usize) -> Option<(i32, i32, i32, i32)> {
        let rel_top = self.vt_param_get(first_idx, 1) - 1;
        let left = min(self.vt_param_get(first_idx + 1, 1) - 1, self.cols - 1);
        let rel_bottom = self.vt_param_get(first_idx + 2, self.rows) - 1;
        let right = min(
            self.vt_param_get(first_idx + 3, self.cols) - 1,
            self.cols - 1,
        );
        if rel_top > rel_bottom || left > right {
            return None;
        }
        let top = self.row_rel_to_abs(rel_top);
        let bottom = self.row_rel_to_abs(rel_bottom);
        Some((top, left, bottom, right))
    }

    /// DECFRA (`CSI Pch ; T;L;B;R $ x`) - fill a rectangle with a character.
    fn decfra(&mut self) {
        let ch = self.vt_param_get(0, 0) as u8;
        if !((32..126).contains(&ch) || ch >= 160) {
            return;
        }
        let Some((top, left, bottom, right)) = self.rect_area(1) else {
            return;
        };
        for r in top..=bottom {
            self.fill(r, left, ch, right - left + 1, true);
        }
    }

    /// DECERA (`CSI T;L;B;R $ z`) - erase a rectangle (using the current SGR bg).
    fn decera(&mut self) {
        let Some((top, left, bottom, right)) = self.rect_area(0) else {
            return;
        };
        for r in top..=bottom {
            self.erase(r, left, r, right);
        }
    }

    /// DECCRA (`CSI Ts;Ls;Bs;Rs;Ps;Td;Ld;Pd $ v`) - copy a rectangle. Hypothesis has
    /// no "pages", so source/dest page params must be 1.
    fn deccra(&mut self) {
        let Some((src_top, src_left, src_bottom, src_right)) = self.rect_area(0) else {
            return;
        };
        let src_page = self.vt_param_get(4, 1);
        let dst_rel_top = self.vt_param_get(5, 1) - 1;
        let dst_left = min(self.vt_param_get(6, 1) - 1, self.cols - 1);
        let dst_page = self.vt_param_get(7, 1);
        if src_page != 1 || dst_page != 1 {
            return;
        }

        let dst_rel_bottom = dst_rel_top + (src_bottom - src_top);
        let dst_right = min(dst_left + (src_right - src_left), self.cols - 1);
        let dst_top = self.row_rel_to_abs(dst_rel_top);
        let dst_bottom = self.row_rel_to_abs(dst_rel_bottom);
        // Reject only a genuinely degenerate destination (left past right /
        // top below bottom), per DEC STD 070. Matches foot's guard
        // `dst_left > dst_right || dst_top > dst_bottom` (csi.c, DECCRA).
        if dst_left > dst_right || dst_top > dst_bottom {
            return;
        }

        // The overlap-clipped extent copied (the rest falls off the screen).
        let row_count = min(src_bottom - src_top, dst_bottom - dst_top) + 1;
        let cell_count = (min(src_right - src_left, dst_right - dst_left) + 1) as usize;

        // Source and destination may overlap; snapshot the source first.
        let mut snapshot: Vec<Vec<super::cell::Cell>> = Vec::with_capacity(row_count as usize);
        for r in 0..row_count {
            let row = self.grid.row(src_top + r);
            snapshot.push(row.cells[src_left as usize..src_left as usize + cell_count].to_vec());
        }
        for (r, cells) in snapshot.into_iter().enumerate() {
            let row = self.grid.row_mut(dst_top + r as i32);
            row.dirty = true;
            let dst = &mut row.cells[dst_left as usize..dst_left as usize + cell_count];
            dst.copy_from_slice(&cells);
            for cell in dst {
                cell.attrs.set_clean(false);
            }
            // foot erases the destination row's hyperlink ranges after the cell
            // copy (csi.c DECCRA: `grid_row_uri_range_erase(row, dst_left,
            // dst_right)`). Hypothesis holds OSC-8 links as row-level ranges, so the
            // cell copy above never moves them; clear the stale destination
            // links to match foot. (`dst_right == dst_left + cell_count - 1`.)
            row.uri_range_erase(dst_left, dst_right);
        }
    }

    /// DECCARA (`CSI T;L;B;R ; Ps... $ r`) - set a subset of SGR attributes over a
    /// rectangle. DECRARA (`$ t`) toggles them instead; both share `rect_attrs`.
    fn deccara(&mut self) {
        self.rect_attrs(false);
    }

    fn decrara(&mut self) {
        self.rect_attrs(true);
    }

    fn rect_attrs(&mut self, toggle: bool) {
        let Some((top, left, bottom, right)) = self.rect_area(0) else {
            return;
        };
        // The SGR-like parameters follow the four rectangle params. Snapshot them
        // into a stack buffer (CSI params are hard-capped at 16, so `[i32; 16]`
        // always fits) rather than a heap Vec: foot reads `vt.params.v[i]`
        // directly inside the cell loop (csi.c DECCARA), allocating nothing. The
        // snapshot only exists to release the `&self` param borrow before the
        // loop takes `&mut self.grid`.
        let mut sgr_buf = [0i32; 16];
        let n = self.vt.params().len().saturating_sub(4).min(sgr_buf.len());
        for (k, slot) in sgr_buf[..n].iter_mut().enumerate() {
            *slot = self.vt_param_get(4 + k, 0);
        }
        let sgr = &sgr_buf[..n];
        for r in top..=bottom {
            let row = self.grid.row_mut(r);
            row.dirty = true;
            for c in left..=right {
                let cell = &mut row.cells[c as usize];
                for &p in sgr {
                    apply_rect_sgr(&mut cell.attrs, p, toggle);
                }
                cell.attrs.set_clean(false);
            }
        }
    }

    /// CSI sequences with a `?$` (`'?'` then `'$'`) intermediate: the DEC
    /// private form of DECRQM (`CSI ? Pm $ p`). Mirrors foot's `case 0x243f`.
    fn csi_dispatch_dec_private_dollar(&mut self, final_byte: u8) {
        if final_byte != b'p' {
            return;
        }
        let param = self.vt_param_get(0, 0);
        let status = self.decrqm_private(param);
        let mut reply = StackBuf::new();
        let _ = write!(reply, "\x1b[?{param};{status}$y");
        self.to_slave(reply.as_bytes());
    }

    /// DECRQM status for a DEC private mode. Mirrors foot's `decrqm`: 0 = not
    /// recognised, 1 = set, 2 = reset, 4 = permanently reset (a mode foot/Hypothesis
    /// never implements). Only the modes Hypothesis actually tracks are reported.
    fn decrqm_private(&self, param: i32) -> i32 {
        match param {
            1 => decrpm(self.application_cursor_keys),
            5 => decrpm(self.reverse_video),
            6 => decrpm(self.origin == CursorOrigin::Relative),
            7 => decrpm(self.auto_margin),
            12 => decrpm(self.cursor_blink_decset),
            25 => decrpm(!self.hide_cursor),
            45 => decrpm(self.reverse_wrap),
            66 => decrpm(self.application_keypad),
            1000 => decrpm(self.mouse_tracking == MouseTracking::Click),
            1002 => decrpm(self.mouse_tracking == MouseTracking::Drag),
            1003 => decrpm(self.mouse_tracking == MouseTracking::Motion),
            1004 => decrpm(self.focus_events),
            1006 => decrpm(self.mouse_reporting == MouseReporting::Sgr),
            1007 => decrpm(self.alt_scrolling),
            1015 => decrpm(self.mouse_reporting == MouseReporting::Urxvt),
            1016 => decrpm(self.mouse_reporting == MouseReporting::SgrPixels),
            1034 => decrpm(self.meta_eight_bit),
            1035 => decrpm(self.num_lock_modifier),
            1036 => decrpm(self.meta_esc_prefix),
            1042 => decrpm(self.bell_action_enabled),
            47 | 1047 | 1049 => decrpm(self.alt_screen),
            2004 => decrpm(self.bracketed_paste),
            2026 => decrpm(self.sync_updates),
            // Mode 2027 (grapheme-cluster shaping). Hypothesis clusters via utf8proc
            // and measures widths with the grapheme-width = double method, so it
            // reports the live toggle state, matching foot's `csi.c::decrqm`
            // (which returns `decrpm(grapheme_shaping)` for its default DOUBLE
            // width method).
            2027 => decrpm(self.grapheme_shaping),
            2031 => decrpm(self.report_theme_changes),
            2033 => decrpm(self.visibility_reports),
            2048 => decrpm(self.size_notifications),
            // Modes foot recognises but never implements -> "permanently reset"
            // (4), not "not recognised" (0). These are out of scope for Hypothesis
            // too: 9 = X10 mouse, 67 = DECBKM backarrow key, 1001 = highlight
            // mouse tracking, 1005 = UTF-8 mouse. Mirrors foot's `decrqm`.
            9 | 67 | 1001 | 1005 => DECRPM_PERMANENTLY_RESET,
            _ => DECRPM_NOT_RECOGNIZED,
        }
    }

    /// The current enabled state of DEC private mode `param`, or `None` when Hypothesis
    /// does not track it (XTSAVE then skips it, as foot skips its unimplemented
    /// modes). Derived from [`decrqm_private`](Self::decrqm_private): 1 = set,
    /// 2 = reset; "not recognised"/"permanently reset" -> `None`.
    fn dec_mode_state(&self, param: i32) -> Option<bool> {
        match self.decrqm_private(param) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    /// XTSAVE (`CSI ? Pm s`): snapshot mode `Pm`'s current state into the shadow
    /// for a later XTRESTORE. Mirrors foot's `xtsave`. Mode 1048 saves the cursor
    /// (foot's special case, no boolean stored); any other tracked mode stores its
    /// boolean state.
    fn xtsave(&mut self, param: i32) {
        if param == 1048 {
            self.save_cursor();
            return;
        }
        if let Some(enabled) = self.dec_mode_state(param) {
            self.saved_dec_modes.insert(xtsave_key(param), enabled);
        }
    }

    /// XTRESTORE (`CSI ? Pm r`): re-apply a mode saved by XTSAVE. Mirrors foot's
    /// `xtrestore`. Mode 1048 sets `enable = true` -> `decset_decrst(1048, true)`,
    /// which *saves* the cursor (a foot quirk -- "restore" of 1048 saves rather
    /// than restores -- reproduced for parity). For any other tracked mode foot
    /// reads its `xtsave` field and applies `decset_decrst` unconditionally; that
    /// field is zero-initialised, so a mode that was never XTSAVE'd restores to OFF
    /// (foot resets it), it is NOT a no-op. An untracked mode (no `dec_mode_state`)
    /// is ignored, like foot's switch `default` and its 9/67/1001/1005 `return`s.
    fn xtrestore(&mut self, param: i32) {
        if param == 1048 {
            self.save_cursor();
            return;
        }
        if self.dec_mode_state(param).is_some() {
            let enabled = self
                .saved_dec_modes
                .get(&xtsave_key(param))
                .copied()
                .unwrap_or(false);
            self.decset_decrst(param, enabled);
        }
    }

    /// CSI sequences with a `>` (0x3e) intermediate. Hypothesis implements Secondary
    /// Device Attributes (`CSI > c`), like foot's `case '>'`.
    fn csi_dispatch_gt(&mut self, final_byte: u8) {
        match final_byte {
            b'c' if self.vt_param_get(0, 0) == 0 => {
                // Secondary DA: terminal type 1 (VT220), firmware version, 0.
                // foot encodes its version as MMNNPP (two digits each); Hypothesis
                // does the same from its package version, kept in sync with the
                // primary DA reply above.
                let (major, minor, patch) = package_version();
                let mut reply = StackBuf::new();
                let _ = write!(
                    reply,
                    "\x1b[>1;{:02}{:02}{:02};0c",
                    major % 100,
                    minor % 100,
                    patch % 100
                );
                self.to_slave(reply.as_bytes());
            }
            b'q' if self.vt_param_get(0, 0) == 0 => {
                // XTVERSION (`CSI > q`): reply `DCS > | <name>(<version>) ST`,
                // like foot's `foot(...)`. Apps use it to detect the emulator.
                let mut reply = StackBuf::new();
                let _ = write!(
                    reply,
                    "\x1bP>|hypothesis({})\x1b\\",
                    env!("CARGO_PKG_VERSION")
                );
                self.to_slave(reply.as_bytes());
            }
            b'm' => {
                // XTMODKEYS set (`CSI > Pp ; Ps m`), foot's `case '>'`/`'m'`. With
                // no parameters it's "reset all" (a no-op in foot). Otherwise
                // resource 4 = modifyOtherKeys: level 2 enables CSI-27 reporting,
                // any other value reverts to level 1. Resources 0/1/2 (modify
                // Keyboard/CursorKeys/FunctionKeys) are accepted but ignored - Hypothesis
                // always reports modifiers on cursor/function keys.
                if !self.vt.params().is_empty() && self.vt_param_get(0, 0) == 4 {
                    self.modify_other_keys_2 = self.vt_param_get(1, -1) == 2;
                }
            }
            // XTMODKEYS disable (`CSI > Pp n`): resource 4 reverts modifyOtherKeys
            // to level 1 (foot, like xterm, can't fully disable it). Default
            // resource is 2 (modifyFunctionKeys).
            b'n' if self.vt_param_get(0, 2) == 4 => self.modify_other_keys_2 = false,
            _ => {}
        }
    }

    /// CSI sequences with an `=` (0x3d) intermediate. Hypothesis implements Tertiary
    /// Device Attributes (`CSI = c`), like foot's `case '='`.
    fn csi_dispatch_eq(&mut self, final_byte: u8) {
        if final_byte == b'c' && self.vt_param_get(0, 0) == 0 {
            // Tertiary DA: reply `DCS ! | <unit-id> ST`, the unit ID being four
            // hex pairs. foot reports "FOOT"; Hypothesis reports "HYPO"
            // (0x4859504f), the name trimmed to the four-byte unit ID.
            self.to_slave(b"\x1bP!|4859504f\x1b\\");
        }
    }

    /// CSI sequences with a `!` (0x21) intermediate. Only DECSTR
    /// (`CSI ! p`), soft terminal reset, like foot's `case '!'`.
    fn csi_dispatch_bang(&mut self, final_byte: u8) {
        if final_byte == b'p' {
            self.soft_reset();
        }
    }

    fn csi_dispatch_main(&mut self, final_byte: u8) {
        match final_byte {
            b'b' => self.csi_rep(),
            b'c' if self.vt_param_get(0, 0) == 0 => {
                // Primary DA: report as VT220 with ANSI colour + OSC52 clipboard (52).
                self.to_slave(b"\x1b[?62;22;28;52c");
            }
            b'd' => {
                // VPA - vertical line position absolute
                let rel_row = self.vt_param_get(0, 1) - 1;
                let row = self.row_rel_to_abs(rel_row);
                self.cursor_to(row, self.grid.cursor.point.col);
            }
            b'm' => self.csi_sgr(),
            b'n' => self.csi_dsr(),
            b'A' => self.cursor_up(self.vt_param_get(0, 1)),
            b'e' | b'B' => self.cursor_down(self.vt_param_get(0, 1)),
            b'a' | b'C' => self.cursor_right(self.vt_param_get(0, 1)),
            b'D' => self.cursor_left(self.vt_param_get(0, 1)),
            b'E' => {
                // CNL - cursor next line
                self.cursor_down(self.vt_param_get(0, 1));
                self.cursor_left(self.grid.cursor.point.col);
            }
            b'F' => {
                // CPL - cursor previous line
                self.cursor_up(self.vt_param_get(0, 1));
                self.cursor_left(self.grid.cursor.point.col);
            }
            b'g' => self.csi_tab_clear(),
            b'`' | b'G' => {
                // CHA - cursor horizontal absolute
                let col = min(self.vt_param_get(0, 1), self.cols) - 1;
                self.cursor_col(col);
            }
            b'f' | b'H' => {
                // CUP - cursor position
                let rel_row = self.vt_param_get(0, 1) - 1;
                let row = self.row_rel_to_abs(rel_row);
                let col = min(self.vt_param_get(1, 1), self.cols) - 1;
                self.cursor_to(row, col);
            }
            b'J' => self.csi_erase_screen(),
            b'K' => self.csi_erase_line(),
            b'L' => self.csi_insert_lines(),
            b'M' => self.csi_delete_lines(),
            b'P' => self.csi_delete_chars(),
            b'@' => self.csi_insert_chars(),
            b'S' => {
                let r = self.scroll_region;
                let amount = min(self.vt_param_get(0, 1), r.end - r.start);
                self.scroll(amount);
            }
            b'T' => {
                let r = self.scroll_region;
                let amount = min(self.vt_param_get(0, 1), r.end - r.start);
                self.scroll_reverse(amount);
            }
            b'X' => self.csi_erase_chars(),
            b'I' => self.csi_tab_forward(),
            b'Z' => self.csi_tab_backward(),
            // SM/RM - only IRM (mode 4) is implemented, like foot.
            b'h' | b'l' if self.vt_param_get(0, 0) == 4 => {
                self.set_insert_mode(final_byte == b'h');
            }
            b'r' => {
                // DECSTBM - set top/bottom margins
                let start = self.vt_param_get(0, 1);
                let end = min(self.vt_param_get(1, self.rows), self.rows);
                if end > start {
                    self.scroll_region = ScrollRegion {
                        start: start - 1,
                        end,
                    };
                    self.cursor_home();
                }
            }
            b's' => self.save_cursor(),
            b't' => self.csi_window_ops(),
            b'u' => self.restore_cursor(),
            _ => {}
        }
    }

    /// Window manipulation (`CSI Ps ; ... t`). Hypothesis implements the constant-reply
    /// state/position ops (11 = report not-iconified, 13 = report position 0,0),
    /// the size/cell reports (14 = text-area/window px, 15 = screen px, 16 = cell
    /// px, 18 = text-area in chars, 19 = screen chars) and the title stack
    /// (22 = push, 23 = pop). The screen-size ops (15/19) report the current
    /// output's pixel size, plumbed in from the window layer via
    /// `set_screen_size` (0 when on no output). Other geometry ops are out of
    /// scope. For 22/23 the second parameter selects icon/title (0 = both,
    /// 1 = icon, 2 = title); the title stack acts on 0 or 2. Mirrors foot's
    /// `csi.c` window-op cases.
    fn csi_window_ops(&mut self) {
        let op = self.vt_param_get(0, 0);
        match op {
            // Report whether the window is iconified (foot's csi.c case 11). We
            // can't know, so always report "not iconified" (1), as foot does.
            11 => self.to_slave(b"\x1b[1t"),
            // Report window position (foot's csi.c case 13). We can't know it, so
            // always report (0,0). The second parameter selects window (0) or
            // text-area (2) position; foot replies for those two only.
            13 => match self.vt_param_get(1, 0) {
                0 | 2 => self.to_slave(b"\x1b[3;0;0t"),
                _ => {}
            },
            // Report text-area / window size in pixels (foot's csi.c case 14). The
            // second parameter selects 0 = text area, 2 = window; foot replies for
            // those two only (`UNHANDLED`, no reply, otherwise). Sub-param 0 is the
            // text area = window minus margins, which here is exactly the cell grid
            // (`cols*cell_width` x `rows*cell_height`). Sub-param 2 is the full
            // window including the sub-cell margin (foot's `term->width`/`height`),
            // which the window layer plumbs in via `set_window_size`; they differ
            // only when the window is not a whole number of cells (fixed-size /
            // maximized).
            14 => {
                let (h, w) = match self.vt_param_get(1, 0) {
                    0 => (self.rows * self.cell_height, self.cols * self.cell_width),
                    2 => (self.win_height, self.win_width),
                    _ => return,
                };
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[4;{h};{w}t");
                self.to_slave(reply.as_bytes());
            }
            // Report screen size in pixels (foot's csi.c case 15): the current
            // output's `px_real`, plumbed in via `set_screen_size`. It is 0 when
            // the surface is on no output, so this naturally replies `5;0;0`
            // there, matching foot.
            15 => {
                let mut reply = StackBuf::new();
                let _ = write!(
                    reply,
                    "\x1b[5;{};{}t",
                    self.screen_height, self.screen_width
                );
                self.to_slave(reply.as_bytes());
            }
            // Report cell size in pixels.
            16 => {
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[6;{};{}t", self.cell_height, self.cell_width);
                self.to_slave(reply.as_bytes());
            }
            // Report text-area size in characters.
            18 => {
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[8;{};{}t", self.rows, self.cols);
                self.to_slave(reply.as_bytes());
            }
            // Report screen size in characters (foot's csi.c case 19): the
            // current output's `px_real` divided by the cell size, or `9;0;0`
            // when on no output (or before the cell size is known).
            19 => {
                let (h, w) = if self.screen_width > 0
                    && self.screen_height > 0
                    && self.cell_width > 0
                    && self.cell_height > 0
                {
                    (
                        self.screen_height / self.cell_height,
                        self.screen_width / self.cell_width,
                    )
                } else {
                    (0, 0)
                };
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[9;{h};{w}t");
                self.to_slave(reply.as_bytes());
            }
            // Title stack: 22 = push, 23 = pop. The second parameter selects
            // icon/title (0 = both, 1 = icon, 2 = title); the stack acts on 0/2.
            22 | 23 => {
                let what = self.vt_param_get(1, 0);
                if what != 0 && what != 2 {
                    return;
                }
                if op == 22 {
                    // foot pushes `term->window_title`, which is never NULL, so a
                    // push always saves something - even before any OSC 0/2. The
                    // stack is capped (foot caps `window_title_stack` at 128) so
                    // unbounded pushes can't exhaust memory.
                    if self.title_stack.len() < TITLE_STACK_MAX {
                        self.title_stack.push(self.title.clone());
                    }
                } else if let Some(title) = self.title_stack.pop() {
                    self.set_window_title(title);
                }
            }
            _ => {}
        }
    }

    /// CSI sequences with a space (0x20) intermediate. Only DECSCUSR
    /// (`CSI Ps SP q`) is implemented, like foot's `case ' '`.
    fn csi_dispatch_space(&mut self, final_byte: u8) {
        if final_byte == b'q' {
            self.set_cursor_style(self.vt_param_get(0, 0));
        }
    }

    fn csi_dispatch_dec_private(&mut self, final_byte: u8) {
        // XTQMODKEYS query (`CSI ? Pp m`), foot's `case '?'`/`'m'`: report a
        // modifyKeys resource's level. Only resource 4 (modifyOtherKeys) carries
        // real state; 0/1/2 report their fixed levels. Reply `CSI > Pp ; Pv m`.
        if final_byte == b'm' {
            let resource = self.vt_param_get(0, 0);
            let value = match resource {
                0 => 0,                                       // modifyKeyboard
                1 | 2 => 1,                                   // modifyCursor/FunctionKeys
                4 => i32::from(self.modify_other_keys_2) + 1, // 1 or 2
                _ => return,                                  // unknown resource - no reply
            };
            let mut reply = StackBuf::new();
            let _ = write!(reply, "\x1b[>{resource};{value}m");
            self.to_slave(reply.as_bytes());
            return;
        }
        // XTSAVE (`CSI ? Pm s`) / XTRESTORE (`CSI ? Pm r`): save or re-apply DEC
        // private mode states. foot loops over `params.idx` (no params -> no-op),
        // calling xtsave/xtrestore per mode (csi.c `case '?'` -> `'s'`/`'r'`).
        match final_byte {
            b's' => {
                for i in 0..self.vt.params().len() {
                    let param = self.vt_param_get(i, 0);
                    self.xtsave(param);
                }
                return;
            }
            b'r' => {
                for i in 0..self.vt.params().len() {
                    let param = self.vt_param_get(i, 0);
                    self.xtrestore(param);
                }
                return;
            }
            // foot's `case '?'`/`'n'` one-shot queries:
            //
            // `CSI ? 996 n` queries the theme mode (pairs with mode 2031). Hypothesis is
            // single-theme, so it always reports dark: `CSI ? 997 ; 1 n` (foot: `;1`
            // dark, `;2` light).
            //
            // `CSI ? 998 n` queries visibility (pairs with mode 2033). Unlike the
            // mode this is one-shot - answering does not enable 2033.
            b'n' => {
                match self.vt_param_get(0, 0) {
                    996 => self.to_slave(b"\x1b[?997;1n"),
                    998 => {
                        let report = self.visibility_report();
                        self.to_slave(report);
                    }
                    _ => {}
                }
                return;
            }
            _ => {}
        }
        // DECSET (h) / DECRST (l)
        let set = match final_byte {
            b'h' => true,
            b'l' => false,
            _ => return,
        };
        // Loop over every parameter, like foot's `csi.c` DECSET/DECRST dispatch
        // (`for i in params: decset(v[i])`); `CSI ? a;b;c h` sets all of a/b/c.
        for i in 0..self.vt.params().len().max(1) {
            let param = self.vt_param_get(i, 0);
            self.decset_decrst(param, set);
        }
    }

    /// Apply a single DEC private mode set/reset. Mirrors foot's
    /// `decset_decrst`.
    fn decset_decrst(&mut self, param: i32, set: bool) {
        match param {
            1 => self.application_cursor_keys = set, // DECCKM
            5 => {
                // DECSCNM - reverse video inverts the whole screen's appearance.
                self.reverse_video = set;
                self.render.render_full = true;
            }
            6 => {
                // DECOM - origin mode
                self.set_origin(set);
                self.cursor_home();
            }
            7 => {
                // DECAWM - toggling auto-wrap clears the deferred-wrap flag
                self.auto_margin = set;
                self.grid.cursor.lcf = false;
            }
            12 => self.set_cursor_blink_mode(set), // att610 cursor blink
            25 => self.hide_cursor = !set,         // DECTCEM
            45 => self.set_reverse_wrap(set),
            47 | 1047 => self.set_alt_screen(set, false), // alternate screen
            66 => self.application_keypad = set,          // DECNKM

            // Mouse tracking (which events to report).
            1000 => self.set_mouse_tracking(set, MouseTracking::Click),
            1002 => self.set_mouse_tracking(set, MouseTracking::Drag),
            1003 => self.set_mouse_tracking(set, MouseTracking::Motion),

            1007 => self.alt_scrolling = set, // alternate-scroll mode
            1004 => {
                // Report focus in/out. On enable, emit the current focus state
                // immediately (foot does the same), so apps that probe it don't
                // wait for the next focus change.
                self.focus_events = set;
                if set {
                    self.to_slave(if self.kbd_focus { b"\x1b[I" } else { b"\x1b[O" });
                }
            }

            // Save/restore cursor only (no screen switch).
            1048 => {
                if set {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            // Alternate screen + save/restore cursor + clear on entry.
            1049 => self.set_alt_screen(set, true),

            // Mouse report encoding.
            1006 => self.set_mouse_reporting(set, MouseReporting::Sgr),
            1015 => self.set_mouse_reporting(set, MouseReporting::Urxvt),
            1016 => self.set_mouse_reporting(set, MouseReporting::SgrPixels),

            // Niche keyboard/bell modes - tracked for DECSET/DECRST + DECRQM,
            // like foot (Hypothesis's input layer doesn't act on them; see the
            // fields' docs in `mod.rs`).
            1034 => self.meta_eight_bit = set,
            1035 => self.num_lock_modifier = set,
            1036 => self.meta_esc_prefix = set,
            1042 => self.bell_action_enabled = set,

            2004 => self.bracketed_paste = set,
            2026 => self.set_sync_updates(set), // synchronized output
            2027 => self.grapheme_shaping = set, // grapheme cluster shaping
            2031 => self.report_theme_changes = set, // report theme changes
            2033 => {
                // Visibility reports. Enabling reports the current visibility
                // immediately; disabling is silent (foot's `csi.c` case 2033).
                self.visibility_reports = set;
                if set {
                    // Unconditional, so a redundant enable re-reports - foot's
                    // `case 2033` has no edge check.
                    let report = self.visibility_report();
                    self.to_slave(report);
                }
            }
            2048 => {
                // In-band size notifications. Enabling reports the current size
                // immediately (foot's term_enable_size_notifications); disabling is
                // silent (foot's term_disable_size_notifications).
                self.size_notifications = set;
                if set {
                    self.send_size_notification();
                }
            }
            _ => {}
        }
    }

    fn set_mouse_tracking(&mut self, set: bool, mode: MouseTracking) {
        // foot disables a tracking mode only when it is the ACTIVE one
        // (`decset_decrst`, csi.c): `else if (mouse_tracking == MODE) mouse_tracking
        // = NONE`. So e.g. `CSI ?1003l` is a no-op while CLICK tracking (1000) is
        // active, rather than turning all tracking off.
        let new = if set {
            mode
        } else if self.mouse_tracking == mode {
            MouseTracking::None
        } else {
            self.mouse_tracking
        };
        if new != self.mouse_tracking {
            self.mouse_tracking = new;
            // The grid pointer is the I-beam unless an app has mouse tracking on
            // (foot's term_xcursor_update); flag a pointer-shape refresh so the
            // window layer re-evaluates I-beam vs arrow.
            self.pointer_shape_dirty = true;
        }
    }

    fn set_mouse_reporting(&mut self, set: bool, mode: MouseReporting) {
        // Like set_mouse_tracking: a disable reverts to Normal only when the
        // disabled encoding is the active one (foot csi.c), so `CSI ?1006l`
        // does nothing unless SGR encoding is currently active.
        self.mouse_reporting = if set {
            mode
        } else if self.mouse_reporting == mode {
            MouseReporting::Normal
        } else {
            self.mouse_reporting
        };
    }

    // --- helpers for the longer cases -------------------------------------

    fn csi_dsr(&mut self) {
        // DSR - Device Status Report. Mirrors foot's `case 'n'`.
        match self.vt_param_get(0, 0) {
            // DSR 0 and 5 both mean "report device status", answering `ESC [ 0 n`.
            // foot handles 5 only, so an application probing with 0 (neovim's
            // start-up DSR latency check, which the suckless-st fork patches in)
            // gets no answer and waits out its timeout. Ported from that fork
            // (commit "Add DSR 0/5 support for neovim compatibility").
            0 | 5 => self.to_slave(b"\x1b[0n"), // "device OK"
            6 => {
                // u7 - cursor position query. Reply is 1-based; in origin
                // (relative) mode the row is relative to the scroll region.
                let point = self.grid.cursor.point;
                let row = match self.origin {
                    CursorOrigin::Absolute => point.row,
                    CursorOrigin::Relative => point.row - self.scroll_region.start,
                };
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1b[{};{}R", row + 1, point.col + 1);
                self.to_slave(reply.as_bytes());
            }
            _ => {}
        }
    }

    fn csi_rep(&mut self) {
        // REP - repeat the last printed character.
        let wc = self.vt.last_printed;
        if wc == 0 {
            return;
        }
        // Clamp the repeat count to the grid's cell count (foot: REP capped at
        // `num_rows * cols`); a VT param can reach 0x7fffffff, which would loop
        // billions of `term_print` calls. `num_rows` counts ring slots, so the cap is
        // looser than one screen-full - looser still in foot, whose ring carries the
        // scrollback this has none of (port.rst: rep-count-cap-smaller).
        let max_count = self.grid.num_rows * self.cols;
        let count = min(self.vt_param_get(0, 1), max_count);
        // A composed-cluster key (CELL_COMB_CHARS) carries its own effective
        // width; char_width would see U+FFFD and lose a 2-wide cluster. Mirrors
        // foot's REP using the composed node's forced_width/width (csi.c).
        let width = self.composed.width(wc).unwrap_or_else(|| char_width(wc));
        if width > 0 {
            for _ in 0..count {
                self.term_print(wc, width, false);
            }
        }
    }

    fn csi_tab_clear(&mut self) {
        match self.vt_param_get(0, 0) {
            0 => {
                let col = self.grid.cursor.point.col;
                self.tab_stops.retain(|&t| t != col);
            }
            3 => self.tab_stops.clear(),
            _ => {}
        }
    }

    fn csi_erase_screen(&mut self) {
        let cursor = self.grid.cursor.point;
        match self.vt_param_get(0, 0) {
            0 => self.erase(cursor.row, cursor.col, self.rows - 1, self.cols - 1),
            1 => self.erase(0, 0, cursor.row, cursor.col),
            2 => {
                self.erase(0, 0, self.rows - 1, self.cols - 1);
                // ED 2 also drops this screen's placements (the fork's
                // `gfx_clear_screen` in its `case 'J'`: the image data stays, so
                // a program may place it again without retransmitting).
                self.gfx_clear_screen();
            }
            // Mode 3 (erase scrollback) is a no-op: Hypothesis has no scrollback
            // buffer, so there is nothing to erase. foot implements it via
            // `term_erase_scrollback` (terminal.c). Matches foot's pre-scrollback
            // behaviour (the grid was always ring-sized to visible rows only).
            _ => return,
        }
        self.grid.cursor.lcf = false;
    }

    fn csi_erase_line(&mut self) {
        let cursor = self.grid.cursor.point;
        match self.vt_param_get(0, 0) {
            0 => self.erase(cursor.row, cursor.col, cursor.row, self.cols - 1),
            1 => self.erase(cursor.row, 0, cursor.row, cursor.col),
            2 => self.erase(cursor.row, 0, cursor.row, self.cols - 1),
            _ => return,
        }
        self.grid.cursor.lcf = false;
    }

    fn csi_insert_lines(&mut self) {
        let row = self.grid.cursor.point.row;
        if row < self.scroll_region.start || row >= self.scroll_region.end {
            return;
        }
        let count = min(self.vt_param_get(0, 1), self.scroll_region.end - row);
        self.scroll_reverse_partial(
            ScrollRegion {
                start: row,
                end: self.scroll_region.end,
            },
            count,
        );
        self.grid.cursor.lcf = false;
        self.grid.cursor.point.col = 0;
    }

    fn csi_delete_lines(&mut self) {
        let row = self.grid.cursor.point.row;
        if row < self.scroll_region.start || row >= self.scroll_region.end {
            return;
        }
        let count = min(self.vt_param_get(0, 1), self.scroll_region.end - row);
        self.scroll_partial(
            ScrollRegion {
                start: row,
                end: self.scroll_region.end,
            },
            count,
        );
        self.grid.cursor.lcf = false;
        self.grid.cursor.point.col = 0;
    }

    fn csi_delete_chars(&mut self) {
        let cursor = self.grid.cursor.point;
        let count = min(self.vt_param_get(0, 1), self.cols - cursor.col);
        let remaining = (self.cols - (cursor.col + count)) as usize;
        let row = self.grid.cur_row_mut();
        row.cells.copy_within(
            (cursor.col + count) as usize..(cursor.col as usize + count as usize + remaining),
            cursor.col as usize,
        );
        row.dirty = true;
        // The shifted-left cells moved on screen: mark them for repaint.
        for cell in &mut row.cells[cursor.col as usize..cursor.col as usize + remaining] {
            cell.attrs.set_clean(false);
        }
        self.erase(
            cursor.row,
            cursor.col + remaining as i32,
            cursor.row,
            self.cols - 1,
        );
        self.grid.cursor.lcf = false;
    }

    fn csi_insert_chars(&mut self) {
        let cursor = self.grid.cursor.point;
        let count = min(self.vt_param_get(0, 1), self.cols - cursor.col);
        let remaining = (self.cols - (cursor.col + count)) as usize;
        let row = self.grid.cur_row_mut();
        row.cells.copy_within(
            cursor.col as usize..(cursor.col as usize + remaining),
            (cursor.col + count) as usize,
        );
        row.dirty = true;
        // The shifted-right cells moved on screen: mark them for repaint.
        for cell in &mut row.cells
            [(cursor.col + count) as usize..(cursor.col as usize + count as usize + remaining)]
        {
            cell.attrs.set_clean(false);
        }
        self.erase(cursor.row, cursor.col, cursor.row, cursor.col + count - 1);
        self.grid.cursor.lcf = false;
    }

    fn csi_erase_chars(&mut self) {
        let cursor = self.grid.cursor.point;
        let count = min(self.vt_param_get(0, 1), self.cols - cursor.col);
        self.erase(cursor.row, cursor.col, cursor.row, cursor.col + count - 1);
        self.grid.cursor.lcf = false;
    }

    fn csi_tab_forward(&mut self) {
        // CHT - advance N tab stops in one pass over `tab_stops`, mirroring
        // foot's CHT loop (csi_dispatch, case 'I').
        let mut count = self.vt_param_get(0, 1);
        let col = self.grid.cursor.point.col;
        let mut new_col = col;
        for &t in &self.tab_stops {
            if t > new_col {
                count -= 1;
                if count < 0 {
                    break;
                }
                new_col = t;
            }
        }
        debug_assert!(new_col >= col);
        let lcf = self.grid.cursor.lcf;
        self.cursor_right(new_col - col);
        self.grid.cursor.lcf = lcf;
    }

    fn csi_tab_backward(&mut self) {
        // CBT - retreat N tab stops in one pass, mirroring foot's CBT
        // (csi_dispatch, case 'Z'); see csi_tab_forward.
        let mut count = self.vt_param_get(0, 1);
        let col = self.grid.cursor.point.col;
        let mut new_col = col;
        for &t in self.tab_stops.iter().rev() {
            if t < new_col {
                count -= 1;
                if count < 0 {
                    break;
                }
                new_col = t;
            }
        }
        debug_assert!(col >= new_col);
        self.cursor_left(col - new_col);
    }
}
