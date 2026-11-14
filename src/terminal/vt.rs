//! The VT escape/control-sequence parser.
//!
//! A direct port of foot's `vt.c`, which implements the DEC ANSI parser state
//! machine (<https://vt100.net/emu/dec_ansi_parser>) with UTF-8 decoding folded
//! in. The `state_*_switch` functions and the `action_*` helpers mirror foot's
//! structure one-to-one (the UTF-8 states deliberately diverge on
//! overlong/surrogate handling; see below). DCS passthrough is dispatched into
//! [`super::dcs`] (synchronized
//! output, DECRQSS, XTGETTCAP); see that module for the supported subset.

use super::Terminal;
use super::cell::{Attributes, UnderlineRangeData};
use super::dcs::DcsHandler;

/// Parser states. Mirrors foot's `enum state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    OscString,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsIgnore,
    DcsPassthrough,
    SosPmApcString,
    Utf8_21,
    Utf8_31,
    Utf8_32,
    Utf8_41,
    Utf8_42,
    Utf8_43,
}

/// Packed CSI/DCS private/intermediate bytes (`Vt::private`): each is the
/// intermediate character's ASCII code; a two-intermediate sequence packs the
/// first into the low byte and the second into the next byte up (LSB-first, see
/// [`Terminal::action_collect`]). Shared by the CSI and DCS dispatchers.
///
/// [`Terminal::action_collect`]: super::Terminal
pub(super) mod private {
    pub const QUESTION: u32 = b'?' as u32; // 0x3f
    pub const SPACE: u32 = b' ' as u32; // 0x20
    pub const BANG: u32 = b'!' as u32; // 0x21
    pub const GT: u32 = b'>' as u32; // 0x3e
    pub const EQ: u32 = b'=' as u32; // 0x3d
    pub const DOLLAR: u32 = b'$' as u32; // 0x24
    pub const PLUS: u32 = b'+' as u32; // 0x2b
    pub const HASH: u32 = b'#' as u32; // 0x23
    /// `?$` (DECRQM private form): `?` low byte, `$` next byte up.
    pub const QUESTION_DOLLAR: u32 = QUESTION | (DOLLAR << 8); // 0x243f
}

/// The colon-separated sub-parameters of one CSI/DCS parameter. Mirrors foot's
/// `struct vt_subparams` with its fixed `value[16]` array (no heap allocation
/// during parsing). foot's `cur` pointer (which sub-slot digits accumulate into)
/// is modeled by the Vt-level `sub_active`/`sub_overflow` flags, since Rust
/// can't hold the self-referential pointer.
#[derive(Debug, Clone, Copy, Default)]
struct VtSubparams {
    /// Number of sub-parameters collected (foot's `idx`).
    idx: u8,
    value: [u32; 16],
    /// Overflow sink for digits past the 16-subparam cap (foot's `dummy`).
    dummy: u32,
}

/// A single CSI/DCS parameter with its sub-parameters. Mirrors foot's
/// `struct vt_param`.
#[derive(Debug, Clone, Copy, Default)]
pub struct VtParam {
    pub value: u32,
    sub: VtSubparams,
}

impl VtParam {
    /// The colon sub-parameters collected on this parameter (foot's
    /// `sub.value[0..sub.idx]`).
    pub fn subs(&self) -> &[u32] {
        &self.sub.value[..self.sub.idx as usize]
    }
}

/// The parameter list of a control sequence. Mirrors foot's anonymous `params`
/// struct in `struct vt`: a fixed `v[16]` array plus an overflow `dummy`. foot's
/// `cur` pointer (the current parameter) is modeled by `idx` (the count) and the
/// Vt-level `param_overflow` flag (`cur == &dummy`).
#[derive(Debug, Clone, Default)]
struct VtParams {
    /// Number of parameters collected (foot's `idx`).
    idx: u8,
    v: [VtParam; 16],
    /// Overflow sink for parameters past the 16-param cap (foot's `dummy`).
    dummy: VtParam,
}

/// The current OSC-8 hyperlink "pen". Mirrors foot's anonymous `vt.osc8` struct.
/// foot stores the URI as a raw `char *` (`xstrdup` of the OSC payload, never
/// UTF-8 validated) and hands those exact bytes to the launcher, so the URI is an
/// owned `Vec<u8>` here too rather than a `String`: a non-UTF-8 OSC-8 URI must
/// still open, byte-for-byte, the way foot opens it. `None` = no link open.
#[derive(Debug, Clone, Default)]
pub struct Osc8 {
    pub id: u64,
    pub uri: Option<Vec<u8>>,
}

/// Parser working state, held inside [`Terminal`]. Mirrors foot's `struct vt`.
#[derive(Debug)]
pub struct Vt {
    pub state: State,
    pub last_printed: u32,
    pub grapheme_state: i32,
    pub codepoint_merging_ok: bool,
    pub utf8: u32,
    params: VtParams,
    /// Models foot's `params.cur` / `sub.cur` pointers (which Rust can't hold as
    /// self-referential borrows). `param_overflow` => the param cap was hit, so
    /// the current param is `params.dummy`. `sub_active` => a `:` sub-parameter
    /// is open on the current param (digits go to its last sub, not `value`).
    /// `sub_overflow` => the sub cap was hit, so digits go to that param's
    /// `sub.dummy`.
    param_overflow: bool,
    sub_active: bool,
    sub_overflow: bool,
    /// Collected private/intermediate bytes, packed LSB-first (foot's `private`).
    pub private: u32,
    pub attrs: Attributes,
    /// The current pen's underline style/colour (foot's `vt.underline`). The
    /// per-cell `attrs.underline` bit says *whether* a cell is underlined; this
    /// holds the *style/colour* the printer records as a row range when it isn't
    /// the trivial default. Reset by SGR 0 / RIS / DECSTR; deliberately *not*
    /// saved by DECSC (matching foot's `term_save_cursor`, which saves only
    /// `attrs`).
    pub underline: UnderlineRangeData,
    /// The current OSC-8 hyperlink "pen" (foot's `vt.osc8`): the URI/id the
    /// printer stamps onto each cell it writes while a link is open. `uri` is
    /// `Some` between an `OSC 8 ; ; URI` and its close (`OSC 8 ; ;`); cleared by
    /// RIS / DECSTR. Mirrors foot's `osc8 { id, uri }` (a `NULL` `uri` = closed).
    pub osc8: Osc8,
    pub osc: Vec<u8>,
    /// Whether the OSC currently being dispatched was terminated by BEL (`\a`)
    /// rather than ST (`ESC \`). Query replies (OSC 4/10/11/...?) echo the same
    /// terminator, mirroring foot's `vt.osc.bel`.
    pub osc_bel: bool,
    /// Bytes collected during the current DCS passthrough (foot's `vt.dcs.data`).
    pub dcs: Vec<u8>,
    /// The handler selected for the current DCS passthrough (foot's
    /// `vt.dcs.{put,unhook}_handler`). See [`DcsHandler`].
    pub dcs_handler: DcsHandler,
    /// Bytes collected during the current APC string (kitty graphics protocol,
    /// `ESC _ G ... ESC \`). st's fork keeps these in `strescseq`; foot ignores
    /// APC payloads entirely, so this has no foot counterpart.
    pub apc: Vec<u8>,
    /// Whether the string being collected is an APC (`ESC _`) rather than an
    /// SOS (`ESC X`) or PM (`ESC ^`), whose bytes are dropped.
    pub apc_active: bool,
}

impl Default for Vt {
    fn default() -> Self {
        Self {
            state: State::Ground,
            last_printed: 0,
            grapheme_state: 0,
            codepoint_merging_ok: false,
            utf8: 0,
            params: VtParams::default(),
            param_overflow: false,
            sub_active: false,
            sub_overflow: false,
            private: 0,
            attrs: Attributes::default(),
            underline: UnderlineRangeData::default(),
            osc8: Osc8::default(),
            osc: Vec::new(),
            osc_bel: false,
            dcs: Vec::new(),
            dcs_handler: DcsHandler::None,
            apc: Vec::new(),
            apc_active: false,
        }
    }
}

impl Vt {
    /// The collected parameters (foot's `params.v[0..idx]`).
    pub fn params(&self) -> &[VtParam] {
        &self.params.v[..self.params.idx as usize]
    }
}

/// Most bytes one OSC payload may collect. foot grows `vt.osc` without a bound
/// (`osc_ensure_size`), which lets any program on the PTY - local or remote over
/// SSH - pin the terminal's heap by never sending the terminator. Real payloads
/// (a clipboard copy, a title, an OSC 99 icon) stay well under this.
pub const OSC_MAX: usize = 8 * 1024 * 1024;

impl Terminal {
    /// Read parameter `idx`, returning `default_value` when absent or zero.
    /// Mirrors `vt_param_get`.
    pub(super) fn vt_param_get(&self, idx: usize, default_value: i32) -> i32 {
        let p = &self.vt.params;
        if idx < p.idx as usize {
            let value = p.v[idx].value & 0x7fff_ffff;
            if value != 0 {
                return value as i32;
            }
        }
        default_value
    }

    // --- actions ----------------------------------------------------------

    fn action_clear(&mut self) {
        // Resetting the count is enough; slots are re-zeroed as they're reused.
        // foot resets only idx/private; cur is re-pointed lazily on the next
        // param. We additionally reset the param_overflow/sub_active/sub_overflow
        // flags that model cur.
        self.vt.params.idx = 0;
        self.vt.private = 0;
        self.vt.param_overflow = false;
        self.vt.sub_active = false;
        self.vt.sub_overflow = false;
    }

    fn action_param_lazy_init(&mut self) {
        if self.vt.params.idx == 0 {
            // foot's lazy_init: cur = &v[0]; value = 0; sub.idx = 0; sub.cur = NULL.
            let p = &mut self.vt.params;
            p.v[0].value = 0;
            p.v[0].sub.idx = 0;
            p.idx = 1;
            self.vt.param_overflow = false;
            self.vt.sub_active = false;
            self.vt.sub_overflow = false;
        }
    }

    fn action_param_new(&mut self) {
        self.action_param_lazy_init();
        // A fresh parameter has no open sub-parameter yet (foot sets sub.cur =
        // NULL on the new param).
        self.vt.sub_active = false;
        self.vt.sub_overflow = false;
        // Cap parameter count at 16 like foot; excess digits collapse onto the
        // dummy so they never corrupt the 16th live param (vt.c).
        let p = &mut self.vt.params;
        if (p.idx as usize) < p.v.len() {
            let i = p.idx as usize;
            p.v[i].value = 0;
            p.v[i].sub.idx = 0;
            p.idx += 1;
            self.vt.param_overflow = false;
        } else {
            p.dummy.value = 0;
            p.dummy.sub.idx = 0;
            self.vt.param_overflow = true;
        }
    }

    fn action_param_new_subparam(&mut self) {
        self.action_param_lazy_init();
        self.vt.sub_active = true;
        let param = self.current_param();
        // Cap sub-parameters at 16 like foot; excess goes to sub.dummy (vt.c).
        if (param.sub.idx as usize) < param.sub.value.len() {
            let si = param.sub.idx as usize;
            param.sub.value[si] = 0;
            param.sub.idx += 1;
            self.vt.sub_overflow = false;
        } else {
            param.sub.dummy = 0;
            self.vt.sub_overflow = true;
        }
    }

    fn action_param(&mut self, c: u8) {
        self.action_param_lazy_init();
        let digit = (c - b'0') as u32;
        let value = self.current_param_value();
        *value = value.wrapping_mul(10).wrapping_add(digit);
    }

    /// The current param the next digit / sub-param attaches to: the open param
    /// `v[idx-1]`, or the overflow dummy once the >16 param cap is hit. Mirrors
    /// foot's `params.cur` indirection (vt.c).
    fn current_param(&mut self) -> &mut VtParam {
        if self.vt.param_overflow {
            &mut self.vt.params.dummy
        } else {
            let i = (self.vt.params.idx - 1) as usize;
            &mut self.vt.params.v[i]
        }
    }

    /// The `u32` the next parameter digit is accumulated into. Mirrors foot's
    /// `params.cur` / `sub.cur` indirection: the current param's `value` or its
    /// open sub-parameter, or an overflow dummy once a cap is hit.
    fn current_param_value(&mut self) -> &mut u32 {
        let sub_active = self.vt.sub_active;
        let sub_overflow = self.vt.sub_overflow;
        let param = self.current_param();
        if sub_overflow {
            &mut param.sub.dummy
        } else if sub_active {
            &mut param.sub.value[(param.sub.idx - 1) as usize]
        } else {
            &mut param.value
        }
    }

    fn action_collect(&mut self, c: u8) {
        // Pack up to four private/intermediate bytes, LSB-first, into the
        // first empty byte slot.
        let c = c as u32;
        let slots = self.vt.private.to_le_bytes();
        if slots[0] == 0 {
            self.vt.private = c;
        } else if slots[1] == 0 {
            self.vt.private |= c << 8;
        } else if slots[2] == 0 {
            self.vt.private |= c << 16;
        } else if slots[3] == 0 {
            self.vt.private |= c << 24;
        }
    }

    fn action_osc_start(&mut self) {
        self.vt.osc.clear();
    }

    fn action_osc_put(&mut self, c: u8) {
        // Bounded, unlike foot: bytes past `OSC_MAX` are dropped, so the payload
        // then dispatches malformed instead of growing without limit.
        if self.vt.osc.len() < OSC_MAX {
            self.vt.osc.push(c);
        }
    }

    fn action_osc_end(&mut self, bel: bool) {
        self.vt.osc_bel = bel;
        self.osc_dispatch();
        // foot frees the OSC payload buffer once it grew past 4096 bytes
        // (vt.c `action_osc_end`), so a one-off large OSC - e.g. an OSC 52
        // clipboard set, which can carry megabytes of base64 - does not pin its
        // peak capacity for the process lifetime. The `clear()` at osc_start
        // alone keeps the high-water; this is the single-Vec equivalent of
        // foot's `free()`. Small OSCs (titles, colours) stay well under 4096 and
        // never trigger it, so ordinary traffic keeps reusing the buffer.
        if self.vt.osc.len() >= 4096 {
            self.vt.osc = Vec::new();
        }
    }

    // DCS dispatch lives in `dcs.rs` (synchronized output; later DECRQSS).
    fn action_hook(&mut self, c: u8) {
        self.dcs_hook(c);
    }
    fn action_put(&mut self, c: u8) {
        self.dcs_put(c);
    }
    fn action_unhook(&mut self) {
        self.dcs_unhook();
    }

    // APC dispatch lives in `kitty_gfx.rs`: the only APC form Hypothesis answers is
    // kitty's `ESC _ G ... ESC \`, whose payload is collected here the way an
    // OSC payload is (`vt.apc`), then handed over at the terminator.
    fn action_apc_start(&mut self) {
        self.vt.apc.clear();
        self.vt.apc_active = true;
    }

    fn action_apc_put(&mut self, c: u8) {
        // Bounded, unlike `vt.osc` (which mirrors foot's unbounded buffer): a
        // kitty upload is chunked into small APCs (`m=1`), so one payload
        // exceeding the cap is malformed rather than merely large. The cap is
        // the protocol's own upload ceiling; bytes past it are dropped and the
        // sequence then decodes as a truncated payload, which the graphics
        // handler answers with `ETOOBIG`/`EDECODE` exactly as the fork does.
        if self.vt.apc.len() < super::kitty_gfx::MAX_UPLOAD_BYTES {
            self.vt.apc.push(c);
        }
    }

    fn action_apc_end(&mut self) {
        self.apc_dispatch();
        // A one-off large APC would otherwise pin its peak for the process
        // lifetime, as `action_osc_end` avoids for `vt.osc`.
        if self.vt.apc.capacity() >= OSC_MAX / 2 {
            self.vt.apc = Vec::new();
        }
    }

    fn action_utf8_print(&mut self, wc: u32) {
        self.process_and_print_non_ascii(wc);
    }

    // --- state transitions (mirror foot's state_*_switch) -----------------

    fn anywhere(&mut self, data: u8) -> State {
        match data {
            0x18 | 0x1a => {
                self.action_execute(data);
                State::Ground
            }
            0x1b => {
                self.action_clear();
                State::Escape
            }
            0x80..=0x9f => State::Ground,
            _ => self.vt.state,
        }
    }

    fn state_ground(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::Ground
            }
            0x20..=0x7e => {
                self.action_print(data);
                State::Ground
            }
            0xc2..=0xdf => {
                self.vt.utf8 = ((data & 0x1f) as u32) << 6;
                State::Utf8_21
            }
            0xe0..=0xef => {
                self.vt.utf8 = ((data & 0x0f) as u32) << 12;
                State::Utf8_31
            }
            0xf0..=0xf4 => {
                self.vt.utf8 = ((data & 0x07) as u32) << 18;
                State::Utf8_41
            }
            _ => self.anywhere(data),
        }
    }

    fn state_escape(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::Escape
            }
            0x20..=0x2f => {
                self.action_collect(data);
                State::EscapeIntermediate
            }
            0x30..=0x4f | 0x51..=0x57 | 0x59 | 0x5a | 0x5c | 0x60..=0x7e => {
                self.action_esc_dispatch(data);
                State::Ground
            }
            0x50 => {
                self.action_clear();
                State::DcsEntry
            }
            // SOS (0x58) and PM (0x5e) stay unparsed, as in foot. APC (0x5f)
            // is collected only because kitty's graphics protocol lives there;
            // `state_sos_pm_apc_string` guards the collection on the APC byte.
            0x58 | 0x5e => {
                self.vt.apc_active = false;
                State::SosPmApcString
            }
            0x5f => {
                self.action_apc_start();
                State::SosPmApcString
            }
            0x5b => {
                self.action_clear();
                State::CsiEntry
            }
            0x5d => {
                self.action_osc_start();
                State::OscString
            }
            0x7f => State::Escape,
            _ => self.anywhere(data),
        }
    }

    fn state_escape_intermediate(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::EscapeIntermediate
            }
            0x20..=0x2f => {
                self.action_collect(data);
                State::EscapeIntermediate
            }
            0x30..=0x7e => {
                self.action_esc_dispatch(data);
                State::Ground
            }
            0x7f => State::EscapeIntermediate,
            _ => self.anywhere(data),
        }
    }

    fn state_csi_entry(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::CsiEntry
            }
            0x20..=0x2f => {
                self.action_collect(data);
                State::CsiIntermediate
            }
            0x30..=0x39 => {
                self.action_param(data);
                State::CsiParam
            }
            0x3a => {
                self.action_param_new_subparam();
                State::CsiParam
            }
            0x3b => {
                self.action_param_new();
                State::CsiParam
            }
            0x3c..=0x3f => {
                self.action_collect(data);
                State::CsiParam
            }
            0x40..=0x7e => {
                self.csi_dispatch(data);
                State::Ground
            }
            0x7f => State::CsiEntry,
            _ => self.anywhere(data),
        }
    }

    fn state_csi_param(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::CsiParam
            }
            0x20..=0x2f => {
                self.action_collect(data);
                State::CsiIntermediate
            }
            0x30..=0x39 => {
                self.action_param(data);
                State::CsiParam
            }
            0x3a => {
                self.action_param_new_subparam();
                State::CsiParam
            }
            0x3b => {
                self.action_param_new();
                State::CsiParam
            }
            0x3c..=0x3f => State::CsiIgnore,
            0x40..=0x7e => {
                self.csi_dispatch(data);
                State::Ground
            }
            0x7f => State::CsiParam,
            _ => self.anywhere(data),
        }
    }

    fn state_csi_intermediate(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::CsiIntermediate
            }
            0x20..=0x2f => {
                self.action_collect(data);
                State::CsiIntermediate
            }
            0x30..=0x3f => State::CsiIgnore,
            0x40..=0x7e => {
                self.csi_dispatch(data);
                State::Ground
            }
            0x7f => State::CsiIntermediate,
            _ => self.anywhere(data),
        }
    }

    fn state_csi_ignore(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => {
                self.action_execute(data);
                State::CsiIgnore
            }
            0x40..=0x7e => State::Ground,
            // foot's `state_csi_ignore_switch` falls through to `anywhere`, so a
            // CAN/SUB aborts to Ground, an ESC clears and restarts the parser,
            // and C1 controls drop to Ground. (0x20..0x3f and 0x7f stay in
            // CsiIgnore via `anywhere` returning the current state.)
            _ => self.anywhere(data),
        }
    }

    fn state_osc_string(&mut self, data: u8) -> State {
        match data {
            0x07 => {
                self.action_osc_end(true);
                State::Ground
            }
            0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1c..=0x1f => State::OscString,
            0x18 | 0x1a => {
                self.action_osc_end(false);
                self.action_execute(data);
                State::Ground
            }
            0x1b => {
                self.action_osc_end(false);
                self.action_clear();
                State::Escape
            }
            _ => {
                self.action_osc_put(data);
                State::OscString
            }
        }
    }

    // NOTE: arms mirror foot's vt.c state-table rows (the VT500 parser state
    // diagram); identical bodies are deliberate transcription, not duplication.
    #[allow(clippy::match_same_arms)]
    fn state_dcs_entry(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => State::DcsEntry,
            0x20..=0x2f => {
                self.action_collect(data);
                State::DcsIntermediate
            }
            0x30..=0x39 => {
                self.action_param(data);
                State::DcsParam
            }
            0x3a => State::DcsIgnore,
            0x3b => {
                self.action_param_new();
                State::DcsParam
            }
            0x3c..=0x3f => {
                self.action_collect(data);
                State::DcsParam
            }
            0x40..=0x7e => {
                self.action_hook(data);
                State::DcsPassthrough
            }
            0x7f => State::DcsEntry,
            _ => self.anywhere(data),
        }
    }

    // NOTE: arms mirror foot's vt.c state-table rows (the VT500 parser state
    // diagram); identical bodies are deliberate transcription, not duplication.
    #[allow(clippy::match_same_arms)]
    fn state_dcs_param(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => State::DcsParam,
            0x20..=0x2f => {
                self.action_collect(data);
                State::DcsIntermediate
            }
            0x30..=0x39 => {
                self.action_param(data);
                State::DcsParam
            }
            0x3a | 0x3c..=0x3f => State::DcsIgnore,
            0x3b => {
                self.action_param_new();
                State::DcsParam
            }
            0x40..=0x7e => {
                self.action_hook(data);
                State::DcsPassthrough
            }
            0x7f => State::DcsParam,
            _ => self.anywhere(data),
        }
    }

    // NOTE: arms mirror foot's vt.c state-table rows (the VT500 parser state
    // diagram); identical bodies are deliberate transcription, not duplication.
    #[allow(clippy::match_same_arms)]
    fn state_dcs_intermediate(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x1f => State::DcsIntermediate,
            0x20..=0x2f => {
                self.action_collect(data);
                State::DcsIntermediate
            }
            0x30..=0x3f => State::DcsIgnore,
            0x40..=0x7e => {
                self.action_hook(data);
                State::DcsPassthrough
            }
            0x7f => State::DcsIntermediate,
            _ => self.anywhere(data),
        }
    }

    fn state_dcs_ignore(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x7f => State::DcsIgnore,
            _ => self.anywhere(data),
        }
    }

    // NOTE: arms mirror foot's vt.c state-table rows (the VT500 parser state
    // diagram); identical bodies are deliberate transcription, not duplication.
    #[allow(clippy::match_same_arms)]
    fn state_dcs_passthrough(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x7e => {
                self.action_put(data);
                State::DcsPassthrough
            }
            0x7f => State::DcsPassthrough,
            0x18 | 0x1a => {
                self.action_unhook();
                self.action_execute(data);
                State::Ground
            }
            0x1b => {
                self.action_unhook();
                self.action_clear();
                State::Escape
            }
            0x80..=0x9f => {
                self.action_unhook();
                State::Ground
            }
            _ => State::DcsPassthrough,
        }
    }

    fn state_sos_pm_apc_string(&mut self, data: u8) -> State {
        match data {
            0x00..=0x17 | 0x19 | 0x1c..=0x7f => {
                // Only APC payloads are worth keeping (see `action_apc_put`);
                // SOS/PM bytes are dropped, as foot drops all three.
                if self.vt.apc_active {
                    self.action_apc_put(data);
                }
                State::SosPmApcString
            }
            // ESC: ST (`ESC \`) begins here, so the payload is complete. Same
            // shape as `state_dcs_passthrough`, which also dispatches on this
            // byte; the `\` that follows is consumed by `state_escape` as a
            // final byte with no action attached.
            0x1b => {
                if self.vt.apc_active {
                    self.action_apc_end();
                }
                self.action_clear();
                State::Escape
            }
            // CAN/SUB, and a C1 control byte, abort the string without
            // dispatching: a kitty command is only complete at ST.
            0x18 | 0x1a | 0x80..=0x9f => {
                self.vt.apc_active = false;
                self.anywhere(data)
            }
            _ => self.anywhere(data),
        }
    }

    // UTF-8 continuation states. Each appends the next 6 bits; on the final
    // byte the scalar is printed. A non-continuation byte emits U+FFFD and
    // re-dispatches in ground (matching foot).

    fn state_utf8_21(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= (data & 0x3f) as u32;
            let wc = self.vt.utf8;
            self.action_utf8_print(wc);
            State::Ground
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    fn state_utf8_31(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= ((data & 0x3f) as u32) << 6;
            State::Utf8_32
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    fn state_utf8_32(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= (data & 0x3f) as u32;
            let wc = self.vt.utf8;
            // Reject overlong 3-byte encodings (< 0x800) and UTF-16
            // surrogates; emit U+FFFD instead. Rejecting overlong forms is
            // mandated by RFC 3629 / Unicode TR36 (a security measure) and
            // matches the W3 Encoding Standard decoder and VTE (the GNOME
            // widget, vte 0.81.0-84-gf2f37d86, which rejects overlong ->
            // U+FFFD with dedicated tests). foot diverges on both cases:
            // it decodes overlong forms ("We don't try to detect") and
            // drops surrogates silently (action_utf8_33 does `return;` with
            // no output), whereas hypothesis emits U+FFFD for both. This is a
            // deliberate divergence (port.rst: overlong-utf8). (Unlike the
            // W3 algorithm's one-U+FFFD-per-subpart rule, Hypothesis emits a
            // single U+FFFD per rejected sequence.)
            if wc < 0x800 || (0xd800..=0xdfff).contains(&wc) {
                self.action_utf8_print(0xfffd);
                return State::Ground;
            }
            self.action_utf8_print(wc);
            State::Ground
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    fn state_utf8_41(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= ((data & 0x3f) as u32) << 12;
            State::Utf8_42
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    fn state_utf8_42(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= ((data & 0x3f) as u32) << 6;
            State::Utf8_43
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    fn state_utf8_43(&mut self, data: u8) -> State {
        if let 0x80..=0xbf = data {
            self.vt.utf8 |= (data & 0x3f) as u32;
            let wc = self.vt.utf8;
            // Reject overlong 4-byte encodings (< 0x10000) and code points
            // beyond U+10FFFF; emit U+FFFD instead (matches W3 / VTE, not
            // foot - see the 3-byte path above; port.rst: overlong-utf8).
            if !(0x10000..=0x10_ffff).contains(&wc) {
                self.action_utf8_print(0xfffd);
                return State::Ground;
            }
            self.action_utf8_print(wc);
            State::Ground
        } else {
            self.action_utf8_print(0xfffd);
            self.state_ground(data)
        }
    }

    /// Feed bytes from the slave through the parser. Mirrors `vt_from_slave`.
    ///
    /// Caller must not feed while a drag-resize has a grid stashed: what is on
    /// screen is then a temporary, and anything written to it is thrown away when
    /// the drag settles. foot asserts the same thing at the one call site that
    /// could (`fdm_ptmx`, terminal.c), having stopped reading the ptmx for the
    /// duration.
    pub fn feed(&mut self, data: &[u8]) {
        debug_assert!(!self.resizing_interactively());
        let mut state = self.vt.state;
        let mut index = 0;
        while index < data.len() {
            // Ground printable ASCII is the hot path: a run of it prints byte
            // after byte with no state change, so take the whole run rather
            // than look the dispatch table up once per byte. Every byte still
            // goes through `action_print`, in order, exactly as it would one at
            // a time; only the state dispatch between them is skipped.
            if state == State::Ground && matches!(data[index], 0x20..=0x7e) {
                let run = data[index..]
                    .iter()
                    .take_while(|byte| matches!(**byte, 0x20..=0x7e))
                    .count();
                for &byte in &data[index..index + run] {
                    self.action_print(byte);
                }
                index += run;
                continue;
            }
            let byte = data[index];
            state = match state {
                State::Ground => self.state_ground(byte),
                State::Escape => self.state_escape(byte),
                State::EscapeIntermediate => self.state_escape_intermediate(byte),
                State::CsiEntry => self.state_csi_entry(byte),
                State::CsiParam => self.state_csi_param(byte),
                State::CsiIntermediate => self.state_csi_intermediate(byte),
                State::CsiIgnore => self.state_csi_ignore(byte),
                State::OscString => self.state_osc_string(byte),
                State::DcsEntry => self.state_dcs_entry(byte),
                State::DcsParam => self.state_dcs_param(byte),
                State::DcsIntermediate => self.state_dcs_intermediate(byte),
                State::DcsIgnore => self.state_dcs_ignore(byte),
                State::DcsPassthrough => self.state_dcs_passthrough(byte),
                State::SosPmApcString => self.state_sos_pm_apc_string(byte),
                State::Utf8_21 => self.state_utf8_21(byte),
                State::Utf8_31 => self.state_utf8_31(byte),
                State::Utf8_32 => self.state_utf8_32(byte),
                State::Utf8_41 => self.state_utf8_41(byte),
                State::Utf8_42 => self.state_utf8_42(byte),
                State::Utf8_43 => self.state_utf8_43(byte),
            };
            self.vt.state = state;
            index += 1;
        }
    }
}
