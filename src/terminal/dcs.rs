//! DCS (Device Control String) dispatch.
//!
//! Ported from foot's `dcs.c`, trimmed to Hypothesis's scope: synchronized output
//! (DCS `= 1 s` / `= 2 s`), DECRQSS (`$ q`) and XTGETTCAP (`+ q`, answered from
//! the capability table built from `terminfo/hypothesis.info`). foot also handles
//! sixel (`q`), which stays out of scope.
//!
//! foot routes DCS by storing a pair of function pointers (`put`/`unhook`) at
//! hook time, keyed on the intermediate byte(s) + final byte. Hypothesis records the
//! equivalent [`DcsHandler`] tag instead and dispatches on it at unhook.

use std::fmt::Write as _;

use super::cell::{ColorSource, CursorStyle, UnderlineStyle};
use super::{StackBuf, Terminal};

/// Which DCS handler is active for the current passthrough. Selected at hook
/// time from the intermediate(s) + final byte; dispatched at unhook. Mirrors
/// foot's `vt.dcs.{put,unhook}_handler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DcsHandler {
    /// Unrecognised sequence; collected bytes are discarded.
    #[default]
    None,
    /// DCS `$ q <request> ST` - DECRQSS (request a setting's current value).
    Decrqss,
    /// DCS `= 1 s` - begin a synchronized update (iTerm2 BSU/ESU spec).
    SyncBegin,
    /// DCS `= 2 s` - end a synchronized update.
    SyncEnd,
    /// DCS `+ q <hex-names> ST` - XTGETTCAP (terminfo capability query).
    XtGetTcap,
}

/// Largest DCS buffer kept for the next sequence. The value is the threshold
/// `action_osc_end` applies to `vt.osc` (foot's 4096 in `vt.c`).
const DCS_KEEP_MAX: usize = 4096;
/// Most bytes one XTGETTCAP request may collect. foot grows this buffer
/// unbounded (`xtgettcap_put`), so a program that never terminates the string
/// could pin the heap; a real multi-capability probe is a few hundred bytes.
pub(super) const DCS_MAX: usize = 1024 * 1024;

impl Terminal {
    /// Begin a DCS passthrough. Mirrors foot's `dcs_hook`: pick the handler from
    /// the packed intermediate(s) (`vt.private`) and the final byte.
    pub(super) fn dcs_hook(&mut self, final_byte: u8) {
        use super::vt::private;
        self.vt.dcs.clear();
        self.vt.dcs_handler = match (self.vt.private, final_byte) {
            // '$' intermediate, 'q' final: DECRQSS (request setting).
            (private::DOLLAR, b'q') => DcsHandler::Decrqss,
            // '+' intermediate, 'q' final: XTGETTCAP (terminfo query).
            (private::PLUS, b'q') => DcsHandler::XtGetTcap,
            // '=' intermediate, 's' final: synchronized output, param 1/2.
            (private::EQ, b's') => match self.vt_param_get(0, 0) {
                1 => DcsHandler::SyncBegin,
                2 => DcsHandler::SyncEnd,
                _ => DcsHandler::None,
            },
            _ => DcsHandler::None,
        };
    }

    /// Collect a DCS data byte for the DECRQSS / XTGETTCAP handlers; the
    /// synchronized-output handlers ignore it. foot uses a distinct put function
    /// per handler: `decrqss_put` (dcs.c) hard-caps DECRQSS at 2 bytes (its only
    /// valid queries are `r`, `m` and ` q`), while `xtgettcap_put` grows without
    /// a bound so a long multi-cap `+ q a;b;c;...` request - e.g. tmux probing
    /// many terminfo caps in one query - arrives whole. Hypothesis keeps DECRQSS at 2
    /// bytes and caps XTGETTCAP at [`DCS_MAX`]: a probe is far smaller, and an
    /// unterminated one must not pin the heap. The buffer is cleared per
    /// passthrough in `dcs_hook`/`dcs_unhook`, as in foot.
    pub(super) fn dcs_put(&mut self, c: u8) {
        match self.vt.dcs_handler {
            DcsHandler::XtGetTcap if self.vt.dcs.len() < DCS_MAX => self.vt.dcs.push(c),
            // foot's decrqss_put hard-caps at 2 bytes (`if idx >= 2 return`), so a
            // request with trailing bytes is truncated to its first two: ` qX`
            // collapses to ` q` and still matches DECSCUSR, exactly as in foot.
            DcsHandler::Decrqss if self.vt.dcs.len() < 2 => self.vt.dcs.push(c),
            _ => {}
        }
    }

    /// Finish a DCS passthrough and dispatch. Mirrors `dcs_unhook`.
    pub(super) fn dcs_unhook(&mut self) {
        match self.vt.dcs_handler {
            DcsHandler::Decrqss => self.decrqss_reply(),
            DcsHandler::XtGetTcap => self.xtgettcap_reply(),
            DcsHandler::SyncBegin => self.set_sync_updates(true),
            DcsHandler::SyncEnd => self.set_sync_updates(false),
            DcsHandler::None => {}
        }
        self.vt.dcs_handler = DcsHandler::None;
        // Shed a large payload's buffer rather than clearing it, in the spirit of
        // `action_osc_end` for `vt.osc`: keeping it is what makes a run of small
        // sequences cheap - tmux probes capabilities one DCS at a time - but a
        // one-off large one would otherwise pin its peak for the process
        // lifetime. A DCS that big is not a capability query; foot needs no
        // threshold here because `dcs_unhook` `free()`s this buffer on every
        // unhook.
        //
        // Tested on the capacity, where foot tests the length (`vt->osc.idx`):
        // what gets pinned is the allocation, and a `Vec` that doubled to hold
        // 4095 bytes holds 4096, so a length test parks the whole buffer at one
        // byte under the threshold. foot can test the length because it is not
        // keeping the buffer either way.
        if self.vt.dcs.capacity() >= DCS_KEEP_MAX {
            self.vt.dcs = Vec::new();
        } else {
            self.vt.dcs.clear();
        }
    }

    /// Answer a DECRQSS request (`DCS $ q <setting> ST`) for the named setting's
    /// current value. Mirrors foot's `decrqss_unhook`: a valid request replies
    /// `DCS 1 $ r <value> ST`, an unrecognised one `DCS 0 $ r ST`. Hypothesis answers
    /// DECSTBM (`r`), SGR (`m`) and DECSCUSR (` q`).
    fn decrqss_reply(&mut self) {
        match self.vt.dcs.as_slice() {
            b"r" => {
                let mut reply = StackBuf::new();
                let _ = write!(
                    reply,
                    "\x1bP1$r{};{}r\x1b\\",
                    self.scroll_region.start + 1,
                    self.scroll_region.end
                );
                self.to_slave(reply.as_bytes());
            }
            // SGR can list many parameters (each colour up to `38:2::r:g:b`), so -
            // like foot's reallocating reply buffer - it is assembled on the heap
            // rather than in a fixed stack buffer, and sent in foot's three pieces.
            b"m" => {
                let sgr = self.decrqss_sgr();
                self.to_slave(b"\x1bP1$r");
                self.to_slave(sgr.as_bytes());
                self.to_slave(b"m\x1b\\");
            }
            b" q" => {
                let mut reply = StackBuf::new();
                let _ = write!(reply, "\x1bP1$r{} q\x1b\\", self.decrqss_cursor_style());
                self.to_slave(reply.as_bytes());
            }
            _ => self.to_slave(b"\x1bP0$r\x1b\\"),
        }
    }

    /// Reconstruct the active SGR attributes as a `;`-separated parameter list
    /// (always led by `0`, reset), mirroring foot's SGR DECRQSS branch.
    fn decrqss_sgr(&self) -> String {
        let attrs = &self.vt.attrs;
        // The styled/coloured-underline pen (style + colour) lives outside the
        // cell attrs, in `vt.underline` (foot's `vt.underline`).
        let underline = &self.vt.underline;
        // The leading reset is always present, so every parameter after it
        // carries its own `;` and there is no separator state to track.
        let mut sgr = String::from("0");
        if attrs.bold() {
            sgr.push_str(";1");
        }
        if attrs.dim() {
            sgr.push_str(";2");
        }
        if attrs.italic() {
            sgr.push_str(";3");
        }
        if attrs.underline() {
            // A styled underline reports as `4:n`; plain single underline as `4`.
            sgr.push_str(match underline.style {
                UnderlineStyle::Double => ";4:2",
                UnderlineStyle::Curly => ";4:3",
                UnderlineStyle::Dotted => ";4:4",
                UnderlineStyle::Dashed => ";4:5",
                _ => ";4",
            });
        }
        if attrs.blink() {
            sgr.push_str(";5");
        }
        if attrs.reverse() {
            sgr.push_str(";7");
        }
        if attrs.conceal() {
            sgr.push_str(";8");
        }
        if attrs.strikethrough() {
            sgr.push_str(";9");
        }
        push_sgr_color(&mut sgr, attrs.fg_src(), attrs.fg(), Some((30, 90)), 38);
        push_sgr_color(&mut sgr, attrs.bg_src(), attrs.bg(), Some((40, 100)), 48);
        // The underline colour is the one foot reports with no base16 form.
        push_sgr_color(&mut sgr, underline.color_src, underline.color, None, 58);
        sgr
    }

    /// Answer an XTGETTCAP request (`DCS + q <hex-names> ST`). The payload is one
    /// or more `;`-separated, hex-encoded terminfo capability names. For each, a
    /// known capability replies `DCS 1 + r <hexname>[=<hexvalue>] ST` (boolean
    /// caps omit the value), an unknown one `DCS 0 + r <hexname> ST`. Ported from
    /// foot's `xtgettcap_unhook`/`xtgettcap_reply`; the capability set comes from
    /// `lookup_capability` (the table generated from `terminfo/hypothesis.info`).
    fn xtgettcap_reply(&mut self) {
        // An empty payload is not a name: `split` would yield one empty slice and
        // reply to it as an unknown capability. Answered before the take below,
        // so this exit has no buffer in hand to put back.
        if self.vt.dcs.is_empty() {
            self.to_slave(b"\x1bP0+r\x1b\\");
            return;
        }
        // Taken out so the `hex_name` slices below stay borrowed across the
        // `&mut self` reply calls, and put back at the end to keep the
        // allocation - `osc_dispatch` takes and restores `vt.osc` for the same
        // reason. Both ends of a DCS sequence `clear()` this buffer rather than
        // dropping it (`dcs_hook`, `dcs_unhook`), so leaving the emptied
        // replacement behind would be the one place that undoes that.
        //
        // WARNING: nothing from here to the restore may `return` - it would hand
        // the buffer back empty. One loop with no exits keeps that easy to see;
        // over more code the pair would want scoping to a closure.
        //
        // NOTE: foot has no such buffer to keep - `dcs_unhook` `free()`s
        // `vt.dcs.data` outright and `dcs_hook` asserts it NULL on the way in.
        // Hypothesis holds the capacity across sequences instead, which is why this
        // needs restoring rather than matching foot and dropping it.
        let data = std::mem::take(&mut self.vt.dcs);
        for hex_name in data.split(|&b| b == b';') {
            // Invalid hex (odd length or a bad digit): foot's xtgettcap_reply
            // returns without replying (`if (name == NULL) { LOG_WARN; return; }`),
            // so emit nothing for this cap and move on - NOT an error reply.
            let Some(bytes) = hex_decode(hex_name) else {
                continue;
            };
            match String::from_utf8(bytes).ok() {
                // foot's terminfo generator adds XTGETTCAP-only pseudo-caps that
                // are not standard terminfo entries (so they are absent from
                // Hypothesis's generated table): TN/name (the terminal/entry name) and
                // query-os-name. foot bakes query-os-name at *build* time
                // (generate-builtin-terminfo.py -> `os.uname().sysname`),
                // reporting the build machine's OS; Hypothesis answers it from `uname`
                // at run-time - the running OS. port.rst: xtgettcap-os-name-runtime.
                Some(name) => match special_capability(&name) {
                    Some(value) => self.xtgettcap_send(hex_name, Some(&value)),
                    None => match lookup_capability(&name) {
                        // `Some("")` is a boolean capability: present, no value.
                        Some("") => self.xtgettcap_send(hex_name, None),
                        Some(value) => self.xtgettcap_send(hex_name, Some(value)),
                        None => self.xtgettcap_err(hex_name),
                    },
                },
                // Valid hex that decodes to non-UTF-8: no capability can match, so
                // foot's lookup fails and it sends the unknown-cap error reply.
                None => self.xtgettcap_err(hex_name),
            }
        }
        self.vt.dcs = data;
    }

    /// Send one success reply, `DCS 1 + r <hexname>[=<hexvalue>] ST`, as a single
    /// buffer (foot assembles the whole reply before writing it). `value == None`
    /// is a boolean capability, replied without the `=value`.
    fn xtgettcap_send(&mut self, hex_name: &[u8], value: Option<&str>) {
        let mut reply = b"\x1bP1+r".to_vec();
        reply.extend_from_slice(hex_name);
        if let Some(value) = value {
            reply.push(b'=');
            reply.extend_from_slice(hex_encode(value.as_bytes()).as_bytes());
        }
        reply.extend_from_slice(b"\x1b\\");
        self.to_slave(&reply);
    }

    fn xtgettcap_err(&mut self, hex_name: &[u8]) {
        let mut reply = b"\x1bP0+r".to_vec();
        reply.extend_from_slice(hex_name);
        reply.extend_from_slice(b"\x1b\\");
        self.to_slave(&reply);
    }

    /// The DECSCUSR parameter matching the current cursor style + blink, the way
    /// foot's DECRQSS does: 2 block / 4 underline / 6 beam, minus one to mark a
    /// blinking cursor.
    fn decrqss_cursor_style(&self) -> i32 {
        let mut mode = match self.cursor_style {
            // A hollow cursor reports as block: foot's dcs.c lets CURSOR_HOLLOW
            // fall through to CURSOR_BLOCK (no DECSCUSR code stands for hollow).
            CursorStyle::Block | CursorStyle::Hollow => 2,
            CursorStyle::Underline => 4,
            CursorStyle::Beam => 6,
        };
        if self.cursor_blink_deccsusr {
            mode -= 1;
        }
        mode
    }
}

/// Look up a terminfo capability by name. Returns `Some("")` for a supported
/// boolean capability, `Some(value)` for a string/number capability, or `None`
/// if unsupported.
///
/// The table is *generated* at build time from `terminfo/hypothesis.info` (the single
/// source of truth for Hypothesis's advertised capabilities; see `build.rs`).
/// Deriving it from the terminfo keeps the two in sync - a hand-maintained
/// subset is exactly what once dropped `RGB`/`Tc` and broke 24-bit colour under
/// tmux.
// Generated lookup table: boolean capabilities share the `Some("")` body and
// distinct capabilities can share a value, so identical arms are inherent.
#[allow(clippy::match_same_arms)]
fn lookup_capability(name: &str) -> Option<&'static str> {
    include!(concat!(env!("OUT_DIR"), "/terminfo_caps.rs"))
}

/// The XTGETTCAP-only pseudo-capabilities foot's terminfo generator injects but
/// that are not real terminfo entries: `TN`/`name` (the terminal/entry name) and
/// `query-os-name` (the running OS kernel name, `uname().sysname`). `None` for
/// anything else (deferred to the generated table).
fn special_capability(name: &str) -> Option<String> {
    match name {
        "TN" | "name" => Some("hypothesis".to_string()),
        "query-os-name" => Some(os_sysname()),
        _ => None,
    }
}

/// The OS kernel name from `uname(2)` (e.g. "Linux"), for the `query-os-name`
/// XTGETTCAP cap. Empty on failure.
fn os_sysname() -> String {
    // SAFETY: `uts` is a valid, writable utsname; `uname` only fills it.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&raw mut uts) } != 0 {
        return String::new();
    }
    // `sysname` is a NUL-terminated C string in a fixed-size i8 array.
    let bytes =
        unsafe { std::slice::from_raw_parts(uts.sysname.as_ptr().cast::<u8>(), uts.sysname.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Decode an ASCII-hex byte string (e.g. `"54 4e"` -> `b"TN"`). `None` if the
/// length is odd or a digit is invalid.
fn hex_decode(s: &[u8]) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_chunks::<2>()
        .0
        .iter()
        .map(|p| {
            let hi = (p[0] as char).to_digit(16)?;
            let lo = (p[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

/// Encode bytes as uppercase ASCII hex, matching foot's reply encoding.
fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        // Both nibbles are 0..=15 by construction, so a table index replaces the
        // `unwrap` a `char::from_digit` call needed.
        out.push(char::from(DIGITS[(b >> 4) as usize]));
        out.push(char::from(DIGITS[(b & 0xf) as usize]));
    }
    out
}

/// Append one `;`-prefixed SGR colour parameter for DECRQSS; the default source
/// appends nothing (foot omits it). `base16` is the pair of ANSI offsets for the
/// base16 form (30/90 fg, 40/100 bg), or `None` for the underline colour, which
/// foot reports only as 256-colour or RGB. `ext` is the extended selector (38
/// fg, 48 bg, 58 underline).
fn push_sgr_color(
    out: &mut String,
    src: ColorSource,
    value: u32,
    base16: Option<(u32, u32)>,
    ext: u32,
) {
    match src {
        ColorSource::Default => {}
        ColorSource::Base16 => {
            if let Some((base, bright)) = base16 {
                let n = if value >= 8 {
                    value - 8 + bright
                } else {
                    value + base
                };
                let _ = write!(out, ";{n}");
            }
        }
        ColorSource::Base256 => {
            let _ = write!(out, ";{ext}:5:{value}");
        }
        ColorSource::Rgb => {
            let _ = write!(
                out,
                ";{ext}:2::{}:{}:{}",
                (value >> 16) & 0xff,
                (value >> 8) & 0xff,
                value & 0xff
            );
        }
    }
}
