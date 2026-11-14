//! Wayland window + the main event loop.
//!
//! Ties together the Wayland surface (`wayland.c`/`shm.c` in foot), the
//! `swash`-based renderer (`render.rs`), the terminal core (`terminal/`) and the
//! PTY (`pty.rs`). The loop multiplexes the Wayland socket and the PTY master
//! fd with `poll(2)`, feeding shell output into the parser and presenting the
//! grid. Keyboard input is translated in `input.rs`.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
// Only the notification helper's stdout is read through the `Read` trait.
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::sync::{Arc, OnceLock};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_fixes, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat,
    wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1 as cursor_shape_device,
    wp_cursor_shape_manager_v1 as cursor_shape_mgr,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1 as fractional_mgr, wp_fractional_scale_v1 as fractional_scale,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1 as primary_manager,
    zwp_primary_selection_device_v1 as primary_device,
    zwp_primary_selection_offer_v1 as primary_offer,
    zwp_primary_selection_source_v1 as primary_source,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1 as activation_token;
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1 as activation;
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1 as decoration_mgr,
    zxdg_toplevel_decoration_v1 as toplevel_decoration,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::system_bell::v1::client::xdg_system_bell_v1 as system_bell;
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1 as icon_mgr, xdg_toplevel_icon_v1 as icon,
};

use crate::args::{Args, InitialSize, WindowMode};
use crate::defaults::SelectionTarget;
use crate::font::Font;
use crate::input::{KeyAction, Keyboard};
use crate::keybind::Mods;
use crate::notify::{
    ActiveNotification, IconArg, NOTIFICATION_ICON_CACHE_MAX, NotifIcon, notification_should_show,
    promote_title_body,
};
use crate::pty::{self, Pty};
use crate::region::{self, BoxI, CoalesceScratch};
use crate::render;
use crate::terminal::{
    ClipboardOp, Coord, FlashOp, Modifiers, MouseEvent, Notification, NotificationOp, PointerShape,
    SelectionKind, Terminal, Urgency,
};
use crate::uri::{host_is_localhost, uri_parse};

/// MIME type we *request* when reading a foreign selection (our preferred form).
const MIME_UTF8: &str = "text/plain;charset=utf-8";

/// The Wayland `app_id` (and the `--app-name` passed to `notify-send`). foot uses
/// its own app-id here so the compositor and notification daemon can attribute
/// the window/notification to the terminal.
pub const WINDOW_APP_ID: &str = "hypothesis";

/// MIME types we *offer* on our own selections, matching foot's set. Beyond the
/// standard `text/plain` forms, GTK/Qt apps and Emacs request the X11-atom-style
/// names (`UTF8_STRING`/`STRING`/`TEXT`); an app only asks for a type that was
/// advertised, so omitting these makes paste into such apps fail even though our
/// `Send` handler serves any requested type.
const OFFER_MIME_TYPES: &[&str] = &[MIME_UTF8, "text/plain", "TEXT", "STRING", "UTF8_STRING"];

/// The best MIME type a foreign selection advertises, in foot's preference order
/// (`select_mime_type_for_offer`): `text/uri-list` beats the UTF-8 forms, which
/// beat the plain/legacy forms. Tracked per data-offer (as the offer object's
/// `Mutex` user-data) and used to choose what to request when pasting.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum OfferMime {
    #[default]
    Unset,
    TextPlain,
    Utf8,
    UriList,
    Text,
    String,
    Utf8String,
}

impl OfferMime {
    /// Map an advertised MIME-type string to our enum (`Unset` if unrecognised).
    fn from_str(s: &str) -> Self {
        match s {
            "text/plain" => Self::TextPlain,
            MIME_UTF8 => Self::Utf8,
            "text/uri-list" => Self::UriList,
            "TEXT" => Self::Text,
            "STRING" => Self::String,
            "UTF8_STRING" => Self::Utf8String,
            _ => Self::Unset,
        }
    }

    /// The MIME-type string to request, or `None` when no usable type was offered.
    fn as_str(self) -> Option<&'static str> {
        Some(match self {
            Self::Unset => return None,
            Self::TextPlain => "text/plain",
            Self::Utf8 => MIME_UTF8,
            Self::UriList => "text/uri-list",
            Self::Text => "TEXT",
            Self::String => "STRING",
            Self::Utf8String => "UTF8_STRING",
        })
    }

    /// Upgrade to `offered` if it is preferred over what we have, mirroring foot's
    /// `select_mime_type_for_offer`.
    fn prefer(&mut self, offered: Self) {
        use OfferMime::{String, Text, TextPlain, Unset, UriList, Utf8, Utf8String};
        match offered {
            TextPlain | Text | String => {
                if *self == Unset {
                    *self = offered;
                }
            }
            Utf8 | Utf8String => {
                if matches!(*self, Unset | TextPlain | Text | String) {
                    *self = offered;
                }
            }
            UriList => *self = offered,
            Unset => {}
        }
    }
}

/// Sanitize pasted bytes, mirroring foot's `fdm_receive`. Strips ESC and the
/// other non-formatting C0 controls (a paste-injection guard, applied even in
/// bracketed paste - a pasted `\e[201~` would otherwise close the bracket early
/// and run the remainder as commands). BS, DEL and NUL are stripped only when not
/// bracketed (foot keeps them in bracketed paste). When not bracketed, newlines
/// are normalised to CR (`\n` and `\r\n` -> `\r`) so each pasted line acts as Enter.
pub fn sanitize_paste(data: &[u8], bracketed: bool) -> Vec<u8> {
    // One-shot form of the streaming sanitiser, so the classification rules
    // live in one place: the whole selection is one chunk and a trailing
    // deferred `\r` flushes at "EOF". foot likewise has a single sanitiser
    // (`fdm_receive`); the buffered callers are the Hypothesis-only paths.
    let mut out = Vec::with_capacity(data.len());
    let mut pending_cr = false;
    sanitize_stream(&mut pending_cr, bracketed, data, &mut out);
    if pending_cr {
        out.push(b'\r');
    }
    out
}

/// Streaming form of [`sanitize_paste`]: append the sanitized form of `chunk` to
/// `out`, carrying a deferred trailing `\r` across chunk boundaries via `pending_cr`
/// so a `\r\n` split across two reads still collapses to a single `\r`. This keeps
/// the streamed output byte-identical to sanitizing the whole selection at once -
/// unlike foot's `fdm_receive`, whose per-chunk look-ahead lets a boundary `\r\n`
/// through as `\r\r` (port.rst: crlf-chunk-boundary). The caller emits a still-
/// deferred `\r` (a chunk that ended in one) once at EOF.
fn sanitize_stream(pending_cr: &mut bool, bracketed: bool, chunk: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    if *pending_cr {
        // The previous chunk ended in a deferred `\r`: emit it now, and swallow a
        // leading `\n` so a boundary-straddling `\r\n` still collapses to one `\r`.
        *pending_cr = false;
        out.push(b'\r');
        if chunk.first() == Some(&b'\n') {
            i = 1;
        }
    }
    // Scan for the next byte needing work and copy the clean run before it in
    // one extend - foot's `fdm_receive` delivers whole runs the same way (its
    // `skip_one` hands the decoder everything up to each special byte).
    //
    // The special set: C0 controls except the formatting ones (\b \t \n \v
    // \f \r) - ESC (0x1b) falls in this range and is stripped - plus, in a
    // non-bracketed paste only, BS, DEL and NUL (foot strips these per XTerm's
    // disallowedPasteControls, keeping them in bracketed mode; stripping a
    // non-bracketed BS stops a pasted backspace from eating already-typed
    // input) and the newline rewrites.
    let mut run = i;
    while i < chunk.len() {
        let b = chunk[i];
        let special = matches!(b, 0x01..=0x07 | 0x0e..=0x1f)
            || (!bracketed && matches!(b, 0x00 | 0x08 | 0x7f | b'\n' | b'\r'));
        if !special {
            i += 1;
            continue;
        }
        out.extend_from_slice(&chunk[run..i]);
        match b {
            // Only reachable when not bracketed (see `special`).
            b'\n' => out.push(b'\r'),
            b'\r' => {
                if i + 1 < chunk.len() {
                    out.push(b'\r');
                    if chunk[i + 1] == b'\n' {
                        i += 1; // \r\n -> \r
                    }
                } else {
                    // Trailing `\r`: defer to the next chunk (or EOF) so a `\r\n`
                    // straddling the boundary is still collapsed rather than doubled.
                    *pending_cr = true;
                }
            }
            _ => {} // stripped
        }
        i += 1;
        run = i;
    }
    out.extend_from_slice(&chunk[run..]);
}

/// Decode one `text/uri-list` line, mirroring foot's `decode_one_uri`: a
/// localhost `file://` URI becomes its percent-decoded path (shell-quoted when
/// `quote`), other URIs paste verbatim, and consecutive URIs are separated by a
/// space (`add_space`, set once a URI has been emitted - foot's `ctx->add_space`).
/// Empty lines and lines `uri_parse` rejects (no scheme / no path) are skipped -
/// which is also how comment and blank lines fall out, since foot has no
/// `#`-comment special case.
fn decode_one_uri(line: &[u8], quote: bool, add_space: &mut bool, out: &mut Vec<u8>) {
    if line.is_empty() {
        return;
    }
    let Some(uri) = uri_parse(line) else {
        return;
    };
    if *add_space {
        out.push(b' ');
    }
    *add_space = true;
    if uri.scheme == b"file" && host_is_localhost(uri.host) {
        if quote {
            push_single_quoted(out, &uri.path);
        } else {
            out.extend_from_slice(&uri.path);
        }
    } else {
        out.extend_from_slice(line);
    }
}

/// How received offer chunks are decoded on their way to the consumer: foot's
/// `clipboard_receive::decoder` hook (`fdm_receive_decoder_{plain,uri}`),
/// chosen by the offer's MIME type. Every foreign receive streams; nothing
/// holds the whole value (foot carries a partial line at most, Hypothesis the same).
enum OfferDecoder {
    /// Pass each chunk through untouched (`fdm_receive_decoder_plain`).
    Plain,
    /// `text/uri-list`: hold the partial final line across chunks (foot's
    /// `ctx->buf`) and decode each complete line as it arrives
    /// ([`decode_one_uri`]); `finish` decodes the last, unterminated line.
    /// `quote` is captured when the read begins, like foot's `quote_paths`.
    Uri {
        line: Vec<u8>,
        add_space: bool,
        quote: bool,
    },
}

/// Where decoded offer bytes go: foot's receive `cb` hook, chosen by the
/// action.
///
/// foot strips C0/ESC from the *raw* stream (`fdm_receive`) and only then
/// decodes, so control bytes produced by URI percent-decoding (e.g. `%1b` ->
/// ESC) reach the slave unstripped; Hypothesis decodes first and sanitises the
/// decoded output here, so those controls are stripped too - more
/// paste-injection-hardened than foot. port.rst: paste-uri-decode-then-sanitize.
enum OfferSink {
    /// Paste content, sanitised as it arrives (foot's `receive_offer` ->
    /// `term_paste_data_to_slave`); `pending_cr` carries the sanitiser's
    /// deferred trailing `\r` across chunks (see [`sanitize_stream`]).
    /// `bracketed` selects the sanitisation rules, captured at receive start
    /// like foot's `ctx->bracketed` (foot reads it in `fdm_receive`'s
    /// raw-stream sanitise; Hypothesis sanitises post-decode, here). The closing
    /// marker re-checks the live state instead (`OfferAction::done`, foot's
    /// `receive_offer_done`).
    Paste { pending_cr: bool, bracketed: bool },
    /// The OSC 52 reply, base64-encoded with a partial 3-byte group carried
    /// across chunks (foot's `from_clipboard_cb`); `finish` emits the final
    /// padded quartet (`from_clipboard_done`). The reply prefix and terminator
    /// are emitted by the receive begin/completion sites, not here.
    Osc52 { carry: [u8; 3], len: usize },
}

impl OfferDecoder {
    /// Feed one received chunk through the decoder into `sink`.
    fn feed(&mut self, chunk: &[u8], sink: &mut OfferSink, out: &mut Vec<u8>) {
        match self {
            Self::Plain => sink.write(chunk, out),
            Self::Uri {
                line,
                add_space,
                quote,
            } => {
                line.extend_from_slice(chunk);
                let mut decoded = Vec::new();
                let mut start = 0;
                while let Some(n) = line[start..].iter().position(|&b| b == b'\r' || b == b'\n') {
                    decode_one_uri(&line[start..start + n], *quote, add_space, &mut decoded);
                    start += n + 1;
                }
                line.drain(..start);
                if !decoded.is_empty() {
                    sink.write(&decoded, out);
                }
            }
        }
    }

    /// Flush at completion: decode the final unterminated URI line (foot's
    /// `fdm_receive_finish_uri`), then finish the sink.
    fn finish(&mut self, sink: &mut OfferSink, out: &mut Vec<u8>) {
        if let Self::Uri {
            line,
            add_space,
            quote,
        } = self
        {
            let mut decoded = Vec::new();
            decode_one_uri(line, *quote, add_space, &mut decoded);
            if !decoded.is_empty() {
                sink.write(&decoded, out);
            }
        }
        sink.finish(out);
    }
}

impl OfferSink {
    /// Consume decoded bytes, appending the sink's output form to `out`.
    fn write(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        // Empty input must be a no-op, not merely wasteless: a Paste sink
        // flushes a deferred `\r` at the head of every write, so an empty
        // call would emit a carried boundary `\r` early and double a
        // straddling `\r\n`. Callers skip empty writes anyway; this keeps
        // the invariant here rather than in call-site discipline.
        if bytes.is_empty() {
            return;
        }
        match self {
            Self::Paste {
                pending_cr,
                bracketed,
            } => sanitize_stream(pending_cr, *bracketed, bytes, out),
            Self::Osc52 { carry, len } => {
                let mut bytes = bytes;
                // Top up a partial group carried from the previous chunk.
                if *len > 0 {
                    while *len < 3 && !bytes.is_empty() {
                        carry[*len] = bytes[0];
                        *len += 1;
                        bytes = &bytes[1..];
                    }
                    if *len == 3 {
                        base64::encode_into(&carry[..], out);
                        *len = 0;
                    }
                }
                // Encode the whole 3-byte groups; hold the remainder.
                let whole = bytes.len() / 3 * 3;
                base64::encode_into(&bytes[..whole], out);
                for &b in &bytes[whole..] {
                    carry[*len] = b;
                    *len += 1;
                }
            }
        }
    }

    /// Flush at completion: the sanitiser's still-deferred `\r`, or the final
    /// padded base64 quartet.
    fn finish(&mut self, out: &mut Vec<u8>) {
        match self {
            Self::Paste { pending_cr, .. } => {
                if *pending_cr {
                    *pending_cr = false;
                    out.push(b'\r');
                }
            }
            Self::Osc52 { carry, len } => {
                if *len > 0 {
                    base64::encode_into(&carry[..*len], out);
                    *len = 0;
                }
            }
        }
    }
}

/// POSIX single-quote a byte run: wrap it in `'...'` and escape each embedded
/// `'` as the 4-byte sequence `'\''`, so `a'b` -> `'a'\''b'`. Byte-oriented (no
/// UTF-8 assumption), since a dropped path is arbitrary bytes.
///
/// This differs from foot's `decode_one_uri` (selection.c), which
/// wraps the path in single quotes and escapes each inner `'` as `\'` (a strchr
/// loop that emits each preceding run then `\'`). That `\'` escape is not robust
/// POSIX - inside a `'...'` run a backslash is literal, so the closing `'` ends
/// the quote and `\` survives. hypothesis uses the canonical `'\''` instead, which is
/// unambiguous and correct (port.rst: uri-single-quote-escape).
fn push_single_quoted(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'\'');
    for &b in bytes {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
}

/// Which selection a paste reads from.
#[derive(Clone, Copy)]
enum PasteKind {
    Clipboard,
    Primary,
}

/// Default font size in pixels, used when `--font` gives no size: 24 device
/// pixels, matching suckless st's default `pixelsize=24`, the same default
/// every unsized list entry gets ([`crate::font::DEFAULT_ENTRY_PX`]).
pub const FONT_PX: f32 = crate::font::DEFAULT_ENTRY_PX;

/// Fixed-point unit for the buffer scale: the scale is stored as an integer
/// number of 1/120ths (`scale_120`), matching the `wp_fractional_scale_v1` wire
/// units (`preferred_scale` = scale x 120, so 1.5x arrives as 180). Keeping it
/// integer means every scale-driven geometry computation is exact integer
/// arithmetic -- no float rounding, no epsilon compares. 120 is divisible by
/// 1..=8, so all the usual integer scales (1x=120, 2x=240, ...) and common
/// fractional ones (1.25x=150, 1.5x=180, 1.75x=210) are exact. The lone float is
/// the font pixel size (`base_font_px x scale_120 / 120`), intrinsic to swash.
const SCALE_UNIT: i32 = 120;

/// How much one zoom press (Ctrl+= / Ctrl+- and st's Ctrl+Shift+`Page_Up` /
/// `Page_Down` / `K` / `J`) changes the font size: one device pixel, exactly as
/// suckless st's `zoom` adds `arg.f` to the used `FC_PIXEL_SIZE`. st steps in
/// pixels rather than points, so the step does not vary with the display DPI,
/// and one press always moves the raster by a whole pixel.
pub const ZOOM_STEP_PX: f32 = 1.0;
/// Clamp range for the zoomable font size, in logical pixels.
pub const FONT_PX_MIN: f32 = 6.0;
pub const FONT_PX_MAX: f32 = 72.0;

/// Text-blink (SGR 5) half-period, milliseconds (~twice a second). The cursor
/// blink runs on a separate timer at [`CURSOR_BLINK_RATE_MS`] - foot keeps the
/// two independent (`blink` vs `cursor_blink`), so they need not share a phase.
pub const BLINK_INTERVAL_MS: i32 = 500;
/// Cursor-blink half-period, milliseconds (foot's `cursor.blink-rate`, default
/// 500). Independent of the text-blink rate above.
pub const CURSOR_BLINK_RATE_MS: i32 = match crate::defaults::resolve().cursor_blink_rate_ms {
    Some(ms) if ms > i32::MAX as u64 => i32::MAX,
    Some(ms) => ms as i32,
    None => 500,
};
/// Delayed-render debounce, nanoseconds. The lower bound (0.5 ms) restarts on
/// every PTY read to coalesce a burst of writes into one frame; the upper bound
/// (~8.3 ms, ~120 Hz) caps the wait so a continuous stream still renders. Match
/// foot's `delayed_render_lower_ns` / `delayed_render_upper_ns` defaults.
const RENDER_DEBOUNCE_LOWER_NS: i64 = 500_000;
const RENDER_DEBOUNCE_UPPER_NS: i64 = 8_333_333;
/// Whether a BEL received while unfocused signals urgency to the compositor
/// (foot's `bell.urgent`, default off). Configurable via `config/user.rs`
/// (`ConfigDefaults::bell_urgent`).
const BELL_URGENT: bool = match crate::defaults::resolve().bell_urgent {
    Some(v) => v,
    None => false,
};
/// How long a drag-resize must pause before its size is applied and the child
/// told about it, milliseconds. foot's `resize-delay-ms`, default 100
/// (`config.c`); Hypothesis does not make it configurable.
const RESIZE_DELAY_MS: i32 = 100;
/// Synchronized-output safety timeout, milliseconds: force-release a sync
/// update the application never ended (foot does the same).
const SYNC_TIMEOUT_MS: i32 = 1000;
/// Max gap between clicks counted as a double/triple click, milliseconds.
/// Matches foot's hard-coded 300 ms button-count window.
pub const MULTI_CLICK_MS: i64 = match crate::defaults::resolve().multi_click_ms {
    Some(ms) if ms > i64::MAX as u64 => i64::MAX,
    Some(ms) => ms as i64,
    None => 300,
};
/// Which selection a completed mouse drag is copied to (foot's
/// `selection-target`). Defaults to the primary selection, like foot; the
/// explicit copy binding always targets the clipboard regardless. See
/// [`State::commit_selection`].
const SELECTION_TARGET: SelectionTarget = match crate::defaults::resolve().selection_target {
    Some(v) => v,
    None => SelectionTarget::Primary,
};
/// Foreign-selection (paste / OSC 52 / drag-and-drop) inactivity timeout:
/// complete the drain when the owner sends nothing for this long. foot's 2 s
/// clipboard-receive timeout (`begin_receive_clipboard`, `selection.c`),
/// re-armed on every received chunk like foot's per-receive timerfd.
const OFFER_INACTIVITY_MS: i64 = 2000;
/// Working capacity `PtyOut::buf` keeps after a fully-drained flush. A backlog
/// that grew past this (a large bracketed paste into a slow child) is released
/// back to the allocator; ordinary keystroke/reply traffic stays well under it,
/// so it never reallocates. See [`PtyOut::flush`].
const PTY_OUT_KEEP: usize = 8192;

/// After a flush wrote up to `pos` bytes from the front of `buf`, drop the consumed
/// prefix and return the new offset: fully (clearing the buffer) when everything
/// drained, otherwise only once `pos` is at least half the buffer, so the tail moved
/// never exceeds the prefix dropped and total copying stays linear in the payload.
/// The unwritten tail `buf[pos..]` is always preserved in order. See
/// [`PtyOut::flush`].
fn compact_pty_out(buf: &mut Vec<u8>, pos: usize) -> usize {
    if pos == buf.len() {
        buf.clear();
        0
    } else if pos * 2 >= buf.len() {
        buf.drain(..pos);
        0
    } else {
        pos
    }
}

/// Output bound for the slave, with the paste hold-back applied on the way
/// in. foot keeps the same state as flat fields on `struct terminal`
/// (`ptmx_buffers`, `ptmx_paste_buffers`, `is_sending_paste_data`); grouping
/// it lets the receive path and the reply forward borrow it apart from the
/// rest of the window. Every writer takes the master fd as
/// `Option<BorrowedFd>`, `None` once the child is reaped - foot's `ptmx < 0`
/// guard ("We're probably in "hold"") in `term_to_slave` /
/// `term_paste_data_to_slave`: nothing can drain the buffer then (the dead
/// PTY is dropped from the poll set, so `POLLOUT` never fires again), so the
/// bytes are refused at the source rather than accumulated for the rest of a
/// `--hold` session.
#[derive(Default)]
struct PtyOut {
    /// Bytes queued for the PTY that the (non-blocking) master fd hasn't
    /// accepted yet. Drained on `POLLOUT`. Prevents a full PTY write buffer from
    /// busy-spinning or deadlocking the event loop.
    ///
    /// The unwritten data is `buf[pos..]`: partial writes advance the offset
    /// (foot's `ptmx_buffer::idx`) and the consumed prefix is compacted only
    /// once it reaches half the buffer, keeping the bytes moved linear in the
    /// payload. Fully drained resets both, so `is_empty` still means "nothing
    /// pending".
    buf: Vec<u8>,
    /// Offset into `buf` of the first not-yet-written byte (see `buf`).
    pos: usize,
    /// A receive is in flight - foot's `is_sending_paste_data`: new paste
    /// requests are ignored, OSC 52 queries answer empty, DnD offers are
    /// rejected at enter, and non-paste slave output is held back (below).
    ///
    /// A dedicated flag rather than `!pending_reads.is_empty()`, as in foot,
    /// which keeps it on `struct terminal` and has no receive list at all (its
    /// `clipboard_receive` contexts are registered with the fdm one by one).
    /// Cleared only once *every* in-flight receive has completed, where foot
    /// clears it on the first (port.rst: paste-hold-until-all-receives-done).
    is_sending_paste_data: bool,
    /// Non-paste bytes (typed input, replies) queued while a selection
    /// receive is in flight, released after the paste data lands. foot keeps
    /// the same split as two slave buffer queues (`ptmx_buffers` vs
    /// `ptmx_paste_buffers`, `term_to_slave` in terminal.c): events must not
    /// jump the queue ahead of paste data whose receive began first.
    held: Vec<u8>,
}

impl PtyOut {
    /// Whether nothing is pending: the test the poll loop arms `POLLOUT` on.
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Queue non-paste bytes (typed input, replies) for the slave. While a
    /// foreign-selection receive is in flight they are held back and released
    /// only after the paste data lands - foot's `term_to_slave`, which queues
    /// normal data in `ptmx_buffers` while `is_sending_paste_data` is set so
    /// events cannot jump the queue ahead of a paste whose receive began
    /// first (foot issue #101). Paste-channel bytes go via
    /// [`Self::queue_paste`] instead.
    fn queue(&mut self, master: Option<BorrowedFd>, data: &[u8]) {
        // The reaped check comes before the hold-back so `held` cannot keep
        // growing after the child is gone (`write_with` refuses too, for the
        // direct path).
        if data.is_empty() || master.is_none() {
            return;
        }
        if self.is_sending_paste_data {
            self.held.extend_from_slice(data);
            return;
        }
        // Invariant: the held buffer is empty whenever no receive is in flight
        // (`end_paste` releases it when the last read completes), so a direct
        // write here can never overtake held-back bytes. A future removal path
        // that forgets the release would silently reorder input; trip in debug
        // builds instead.
        debug_assert!(self.held.is_empty());
        self.write_with(master, |out| out.extend_from_slice(data));
    }

    /// Queue paste-channel bytes (paste data + bracket markers, the OSC 52
    /// reply) for the slave, bypassing the paste hold-back above: foot's
    /// `term_paste_data_to_slave` (`ptmx_paste_buffers`).
    ///
    /// One deliberate divergence: in foot the paste channel has strict
    /// priority - paste data jumps ahead of normal bytes already queued by an
    /// earlier EAGAIN (`term_paste_data_to_slave` checks only its own queue,
    /// and `fdm_ptmx_out` drains the paste buffers first). Here both channels
    /// share the `buf` FIFO, so paste data lands *behind* any pre-receive
    /// backlog, preserving arrival order. Only observable when the child
    /// stops reading the PTY across a paste; foot's reordering there is an
    /// artifact of its two-list bookkeeping, not behaviour to match
    /// (port.rst: paste-shared-fifo-order).
    fn queue_paste(&mut self, master: Option<BorrowedFd>, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.write_with(master, |out| out.extend_from_slice(data));
    }

    /// Write an already-buffered paste to the PTY. `bracketed` is the state
    /// captured at receive start: it selects the sanitisation rules
    /// (`sanitize_paste`: ESC/C0 controls stripped, newlines normalised), and
    /// the opening `ESC[200~` was emitted then; the caller closes the paste
    /// via [`OfferAction::done`].
    ///
    /// Only the immediate completions land here ([`OfferAction::complete_now`]:
    /// our own selection text, already in memory). A foreign paste never does -
    /// it is streamed chunk-by-chunk in [`PendingRead::stream`] (foot's
    /// `fdm_receive`), so a large selection is never buffered in full before
    /// writing begins. If the child stops reading, the stream does back up
    /// whole in `buf` - exactly as in foot, whose `ptmx_paste_buffers`
    /// queue is likewise uncapped (nothing pauses the receive fd on backlog);
    /// [`Self::flush`]'s shrink handles reclaiming that one-off spike.
    fn paste(&mut self, master: Option<BorrowedFd>, data: &[u8], bracketed: bool) {
        let data = sanitize_paste(data, bracketed);
        self.queue_paste(master, &data);
    }

    /// Append slave output produced by `fill`, then flush - unless a backlog
    /// already existed: [`Self::flush`] only leaves bytes behind on EAGAIN, so
    /// a pre-existing backlog means the master is full and another write is
    /// doomed; accumulate until `POLLOUT` drains it. This is foot's shape,
    /// derived from the buffer rather than latched in a flag: `term_to_slave`
    /// / `term_paste_data_to_slave` enqueue without writing whenever their
    /// queue is non-empty, and `fdm_ptmx_out` drains unconditionally when
    /// EPOLLOUT fires.
    fn write_with(&mut self, master: Option<BorrowedFd>, fill: impl FnOnce(&mut Vec<u8>)) {
        let Some(master) = master else {
            return;
        };
        let backlogged = self.pos < self.buf.len();
        fill(&mut self.buf);
        if !backlogged {
            self.flush(master);
        }
    }

    /// Drain as much of `buf` as the master will accept without blocking.
    fn flush(&mut self, master: BorrowedFd) {
        // NOTE: keep separate from `write_nonblocking` (the clipboard send): the
        // channels disagree on zero-write (retry on POLLOUT here, reader-gone
        // there) and EINTR (drop-and-log here, retry there). foot keeps the same
        // split: `fdm_ptmx_out` (terminal.c) vs `fdm_send` (selection.c).
        while self.pos < self.buf.len() {
            match pty::write_some(master, &self.buf[self.pos..]) {
                Ok(0) => break, // EAGAIN: wait for POLLOUT
                Ok(n) => {
                    self.pos += n;
                }
                Err(e) => {
                    // Unrecoverable write error (not EAGAIN, which maps to
                    // Ok(0)): the child is almost certainly gone, so the read
                    // side will hit EOF and stop the loop. Drop the backlog, but
                    // log it rather than swallowing the bytes silently.
                    eprintln!(
                        "hypothesis: PTY write failed, dropping {} byte(s): {e}",
                        self.buf.len() - self.pos
                    );
                    self.buf.clear();
                    self.pos = 0;
                    break;
                }
            }
        }
        self.pos = compact_pty_out(&mut self.buf, self.pos);
        // Reclaim a paste-sized backlog once it has fully drained. `drain`/`clear`
        // keep the high-water capacity, so a one-off large bracketed paste into a
        // slow child would otherwise pin that memory for the process lifetime.
        // foot frees each queued to-slave buffer the moment it is written
        // (terminal.c `fdm_ptmx_out`); this is the single-Vec equivalent. The
        // `is_empty` guard skips the EAGAIN case (backlog still pending), and the
        // retained `PTY_OUT_KEEP` floor means ordinary keystroke/reply traffic -
        // which never approaches it - never reallocates.
        if self.buf.is_empty() && self.buf.capacity() > PTY_OUT_KEEP {
            self.buf.shrink_to(PTY_OUT_KEEP);
        }
    }

    /// A foreign-selection receive begins: hold non-paste bytes back from
    /// here on. foot sets `is_sending_paste_data` at the start of every
    /// receive path (`selection_from_{clipboard,primary}`,
    /// `osc_from_clipboard`, the DnD `drop`).
    fn begin_paste(&mut self) {
        self.is_sending_paste_data = true;
    }

    /// The last in-flight receive completed: all paste data is out, so release
    /// the non-paste bytes held back while it ran. foot's `fdm_ptmx_out` does
    /// the same - it flushes `ptmx_paste_buffers` first and the normal
    /// `ptmx_buffers` only once the paste has ended.
    fn end_paste(&mut self, master: Option<BorrowedFd>) {
        self.is_sending_paste_data = false;
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            self.queue(master, &held);
        }
    }
}

/// What the poll loop should do with the Wayland display fd given its `revents`.
#[derive(Debug, PartialEq, Eq)]
enum DisplayFdAction {
    /// Readable: drain the socket.
    Read,
    /// Hangup/error with no readable data: the compositor is gone. Treating this as
    /// fatal is what stops a busy loop - a bare HUP keeps `poll` returning at once,
    /// so without exiting the loop spins at 100%.
    Disconnected,
    /// Nothing to do this wake.
    Idle,
}

/// Classify the display fd's `revents`. `POLLIN` wins even alongside `POLLHUP` so
/// buffered events are drained before the disconnect is noticed; a bare
/// `POLLHUP`/`POLLERR`/`POLLNVAL` (no `POLLIN`) is the fatal-disconnect case.
fn display_fd_action(revents: libc::c_short) -> DisplayFdAction {
    if revents & libc::POLLIN != 0 {
        DisplayFdAction::Read
    } else if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        DisplayFdAction::Disconnected
    } else {
        DisplayFdAction::Idle
    }
}

/// The PTY master's entry in the poll set: what it is watched for, and whether it
/// is watched at all. `master` is `None` once it has been given up, which drops it
/// from the set - poll(2) ignores fd -1 - as foot's `fdm_ptmx` drops it with
/// `fdm_del` on the hangup it reads.
///
/// `paused` holds while a drag-resize has a stashed grid. Readability stops there:
/// what is on screen is then a temporary, so anything parsed into it would be
/// thrown away when the drag settles. foot's `term_ptmx_pause` (terminal.c) clears
/// the same EPOLLIN and keeps EPOLLOUT, so the child still gets keystrokes, and
/// leaves the fd registered.
///
/// A paused master that has reported a hangup (`hung_up`) leaves the set until the
/// drag ends, which foot does not do: POLLHUP is reported regardless of what the
/// mask asks for, so foot wakes on it for the length of the drag and skips it
/// every time (port.rst: `hold-drag-hup-spin`). Nothing is lost by not watching -
/// the hangup and the output behind it keep, and the read that collects them
/// resumes with POLLIN when the drag settles.
///
/// NOTE: the hangup is the trigger, not the client having been collected, though
/// the collection is what the loop acts on. It comes from SIGCHLD, and the kernel
/// delivers that inside the wait only when the wait would otherwise sleep (poll's
/// `do_poll` looks at pending signals only once no fd is ready) - which a hung-up
/// master in the set never lets it do. Gating on the collection would wait on a
/// signal the spin itself withholds. In my tests a pipe hung up under an empty
/// mask kept `ppoll` from delivering a pending SIGCHLD for as long as it stayed in
/// the set.
fn pty_pollfd(
    master: Option<RawFd>,
    paused: bool,
    have_output: bool,
    hung_up: bool,
) -> libc::pollfd {
    let events =
        if paused { 0 } else { libc::POLLIN } | if have_output { libc::POLLOUT } else { 0 };
    libc::pollfd {
        fd: if events == 0 && hung_up {
            -1
        } else {
            master.unwrap_or(-1)
        },
        events,
        revents: 0,
    }
}

type BoxError = Box<dyn std::error::Error>;

pub fn run(args: &Args) -> Result<u8, BoxError> {
    // Take SIGCHLD before the PTY child, the notification helpers or the render
    // workers exist, so every one of them starts under the block (foot arms it
    // from `reaper_init`, likewise before any terminal).
    let sigmask = pty::block_sigchld()?;

    // `--font` is the regular-style font list: its primary sets the family (name
    // or path) and the pixel size, its tail the fallback fonts.
    let px = args.font.size_px().unwrap_or(FONT_PX).max(1.0);
    let font = Font::load_with(
        &args.font,
        [
            args.font_bold.as_ref(),
            args.font_italic.as_ref(),
            args.font_bold_italic.as_ref(),
        ],
        px,
    )?;
    let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);

    // Resolve the requested size to a whole cell grid: a pixel size (`-g`) is
    // snapped down to whole cells; a cell size (`-W`) is used directly.
    let (cols, rows) = match args.size {
        InitialSize::Pixels(w, h) => ((w as i32 / cell_w).max(1), (h as i32 / cell_h).max(1)),
        InitialSize::Cells(c, r) => (c as i32, r as i32),
    };
    let width = cols * cell_w;
    let height = rows * cell_h;

    let mut term = Terminal::new(rows, cols);
    // Apply any `--foreground`/`--background` override as the default fg/bg, so it
    // is what OSC 110/111 and RIS restore (OSC 10/11 can still change it live).
    term.set_default_colors(args.foreground, args.background);
    // Seed the configured default title (foot's init `term_set_window_title(term,
    // conf->title)`), so it is the title a `CSI 22 t` push saves and the one RIS
    // restores.
    term.set_default_title(args.title.clone());
    term.set_cell_size(cell_w, cell_h);
    // Seed the window pixel size for `CSI 14 t` sub-param 2; relayout keeps it
    // current. Pre-configure the window is exactly the grid.
    term.set_window_size(width, height);
    // Hand the terminal the regular primary face's glyph coverage so its
    // combining-mark pre-composition decision can match foot's font-aware choice
    // (without it the terminal always pre-composes). Coverage is size-independent,
    // so set it once here rather than on every scale change.
    term.set_font_coverage(|c| font.covers_char(c));
    let pty = Pty::spawn(
        rows as u16,
        cols as u16,
        cell_w as u16,
        cell_h as u16,
        args.command.as_deref(),
        args.login_shell,
        args.working_directory.as_deref(),
        &args.term,
    )?;

    let conn = Connection::connect_to_env()?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();
    conn.display().get_registry(&qh, ());

    // Timer for key auto-repeat, multiplexed into the main loop.
    let repeat_timer = TimerFd::new()?;

    // Timers for text blink and cursor blink (each toggles ~twice a second).
    // Created disarmed and armed lazily, only while blinking text / a blinking
    // cursor is on screen - foot arms each `*.fd` from render and self-disarms in
    // its tick, so an idle terminal never wakes for them. They run independently
    // so text and cursor need not share a blink phase. See `present`/the ticks.
    let blink_timer = TimerFd::new()?;
    let cursor_blink_timer = TimerFd::new()?;

    // One-shot timer for the visual-bell flash.
    let flash_timer = TimerFd::new()?;

    // One-shot safety timer for synchronized output: if an app begins a
    // synchronized update (DECSET 2026 / DCS = 1 s) but never ends it, this
    // fires after ~1 s and force-releases the frame hold (foot does the same).
    let sync_timer = TimerFd::new()?;

    // Delayed-render debounce timers (foot's `delayed_render_timer`): the lower
    // (~0.5 ms) restarts on each PTY read to coalesce a burst of writes; the
    // upper (~8.3 ms ~= 120 Hz) caps the wait so a continuous stream still
    // renders. Both one-shot, armed only while output is being debounced.
    let render_lower = TimerFd::new()?;
    let render_upper = TimerFd::new()?;

    // One-shot settle timer for an interactive resize (foot's TIOCSWINSZ timer).
    let resize_timer = TimerFd::new()?;

    let mut state = State {
        compositor: None,
        shm: None,
        wm_base: None,
        fixes: None,
        decoration_mgr: None,
        toplevel_decoration: None,
        activation_mgr: None,
        urgency_token_pending: false,
        system_bell_mgr: None,
        icon_mgr: None,
        icon_sizes: Vec::new(),
        window_icon: None,
        icon_dirty: false,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        fractional: Fractional::default(),
        seat: None,
        keyboard_obj: None,
        pointer_obj: None,
        keyboard: Keyboard::new(),
        kbd_focus: false,
        visual_focus: false,
        ptr_focus: false,
        cursor_shape_mgr: None,
        cursor_shape_device: None,
        cursor_shape_version: 0,
        applied_pointer_shape: PointerShape::Default,
        clipboard: Clipboard::default(),
        last_serial: 0,
        pointer: Pointer {
            col: 0,
            row: 0,
            px_x: 0,
            px_y: 0,
            surface_x: 0.0,
            surface_y: 0.0,
            axis_accum: [0.0; 2],
            axis_accum_120: [0; 2],
            axis_have_discrete: [false; 2],
            buttons: Vec::new(),
            selecting: false,
            press_cell: (-1, -1),
            click_count: 0,
            last_button_ms: 0,
            last_released_button: 0,
        },
        timers: Timers {
            repeat_timer,
            // No key repeat until the compositor sends RepeatInfo (foot starts
            // `repeat.rate` at 0 - zero-initialised - and `start_repeater` returns
            // early while rate == 0). A pre-seeded rate would repeat at the wrong
            // cadence for the brief window before RepeatInfo arrives.
            repeat_rate: 0,
            repeat_delay: 0,
            repeat_key: 0,
            blink: Blink::new(blink_timer),
            cursor_blink: Blink::new(cursor_blink_timer),
            flash_timer,
            flash_on: false,
            sync_timer,
            render_lower,
            render_upper,
            resize_timer,
        },
        layout: Layout {
            width,
            height,
            logical_w: width,
            logical_h: height,
            fixed_size: false,
            scale_120: SCALE_UNIT,
            use_viewport: false,
            base_font_px: px,
            default_font_px: px,
            outputs: Vec::new(),
            output_scale: HashMap::new(),
            output_px: HashMap::new(),
            output_names: HashMap::new(),
            surface_outputs: Vec::new(),
            cols,
            rows,
            cell_w,
            cell_h,
            centered: false,
            margin_x: 0,
            margin_y: 0,
        },
        metrics: WindowMetrics {
            buffer: (width, height),
            scale: 1.0,
            cell: (cell_w, cell_h),
        },
        configured: false,
        running: true,
        // The resolved default app-id (foot's `conf->app_id`): the initial
        // toplevel app-id, the notification app-name/icon fallback, and the value
        // an empty OSC 176 reverts to. `-a`/`--app-id` overrides the built-in.
        default_app_id: args
            .app_id
            .clone()
            .unwrap_or_else(|| WINDOW_APP_ID.to_string()),
        hold: args.hold,
        dirty: true,
        suspended: false,
        resizing: false,
        present: Presenter {
            frame_callback: None,
            buffers: Vec::new(),
            last_present: None,
            next_serial: 0,
            flash_was_on: false,
            force_full: false,
            preapply: false,
            frames_since_immediate_release: 0,
            posted_preapply: None,
            warned_slow_release: false,
        },
        render_scratch: render::RenderScratch::default(),
        painted: render::PaintedCells::default(),
        render_workers: render::Workers::from_config(),
        present_scratch: PresentScratch::default(),
        pty_out: PtyOut::default(),
        pending_writes: Vec::new(),
        pending_reads: Vec::new(),
        active_notifications: Vec::new(),
        notification_icons: Vec::new(),
        reaping: Vec::new(),
        term,
        pty,
        font,
    };

    // Bind globals.
    event_queue.roundtrip(&mut state)?;
    let compositor = state.compositor.clone().ok_or("wl_compositor missing")?;
    let wm_base = state.wm_base.clone().ok_or("xdg_wm_base missing")?;
    state.shm.as_ref().ok_or("wl_shm missing")?;

    // Wire the clipboard + primary-selection data devices to the seat (both are
    // optional - a compositor may not advertise primary selection).
    if let (Some(mgr), Some(seat)) = (&state.clipboard.data_device_mgr, &state.seat) {
        state.clipboard.data_device = Some(mgr.get_data_device(seat, &qh, ()));
    }
    if let (Some(mgr), Some(seat)) = (&state.clipboard.primary_mgr, &state.seat) {
        state.clipboard.primary_device = Some(mgr.get_device(seat, &qh, ()));
    }

    // Create the toplevel surface.
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(args.title.clone());
    toplevel.set_app_id(state.default_app_id.clone());
    // Ask the compositor to draw server-side decorations (titlebar/border). Hypothesis
    // draws no CSD itself, so without this the window is borderless on
    // compositors that default to client-side decorations (e.g. GNOME/KDE). On a
    // compositor that only offers CSD this is effectively a no-op (we stay
    // undecorated, as before, since we can't draw our own) -- we ignore the
    // negotiated-mode `configure` event for the same reason. The object is kept
    // in `state` so the SSD mode persists for the window's lifetime.
    if let Some(mgr) = &state.decoration_mgr {
        let deco = mgr.get_toplevel_decoration(&toplevel, &qh, ());
        deco.set_mode(toplevel_decoration::Mode::ServerSide);
        state.toplevel_decoration = Some(deco);
    }
    // Request an initial window state; the compositor then sends a configure
    // with the chosen size, which the normal resize path picks up. `None` output
    // for fullscreen lets the compositor pick which output to use.
    match args.window_mode {
        WindowMode::Normal => {}
        WindowMode::Maximized => toplevel.set_maximized(),
        WindowMode::Fullscreen => toplevel.set_fullscreen(None),
    }
    // Per-surface fractional-scaling objects: only when both managers exist. The
    // viewport maps the device-pixel buffer onto a logical destination, and the
    // fractional-scale object reports the compositor's preferred scale (its
    // `preferred_scale` event drives `recompute_scale`). Both are kept alive in
    // `state` for the surface's lifetime.
    if let (Some(vp), Some(fm)) = (
        &state.fractional.viewporter,
        &state.fractional.fractional_mgr,
    ) {
        state.fractional.viewport = Some(vp.get_viewport(&surface, &qh, ()));
        state.fractional.fractional_scale = Some(fm.get_fractional_scale(&surface, &qh, ()));
    }

    // Mark the surface fully opaque. Hypothesis always renders opaque (it has no
    // transparency, see port.rst osc11-alpha), so the compositor can skip
    // compositing whatever is behind the window. foot does the same in
    // `wayl_win_alpha_changed` whenever the surface is opaque, using an
    // INT32_MAX-sized region. The opaque region is double-buffered surface state,
    // so setting it once here persists across the per-frame buffer commits.
    let opaque = compositor.create_region(&qh, ());
    opaque.add(0, 0, i32::MAX, i32::MAX);
    surface.set_opaque_region(Some(&opaque));
    opaque.destroy();

    surface.commit();
    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);

    main_loop(&conn, &mut event_queue, &qh, &mut state, &sigmask)
}

/// The multiplexed Wayland + PTY event loop.
fn main_loop(
    conn: &Connection,
    event_queue: &mut wayland_client::EventQueue<State>,
    qh: &QueueHandle<State>,
    state: &mut State,
    sigmask: &libc::sigset_t,
) -> Result<u8, BoxError> {
    // PTY master read buffer. 24 KiB matches foot (`fdm_ptmx`, terminal.c) so a
    // heavy output burst drains in ~3x fewer read() syscalls than an 8 KiB
    // buffer. A stack array, like foot's (fdm.c): the hot read path stays
    // allocation-free, and one 24 KiB frame at the top of the main loop is
    // nowhere near any stack limit.
    #[allow(clippy::large_stack_arrays)]
    let mut read_buf = [0u8; 24 * 1024];
    // Reused across iterations so a steady event stream allocates nothing - foot
    // registers its fds once with epoll and reads into a stack array (fdm.c), so
    // its loop never mallocs per wakeup. Rebuilt (clear + push) each turn because
    // the fd set and the POLLOUT gate vary, but the capacity persists.
    let mut fds: Vec<libc::pollfd> = Vec::new();

    while state.running {
        event_queue.dispatch_pending(state)?;
        if !state.running {
            break;
        }
        event_queue.flush()?;

        // Prepare a synchronized Wayland read; if None, events are still
        // queued - dispatch them before polling again.
        let Some(guard) = event_queue.prepare_read() else {
            continue;
        };

        let wl_fd = guard.connection_fd().as_raw_fd();
        fds.clear();
        fds.extend_from_slice(&[
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            pty_pollfd(
                state.pty.live_master().map(|fd| fd.as_raw_fd()),
                state.term.resizing_interactively(),
                !state.pty_out.is_empty(),
                state.pty.hung_up(),
            ),
            libc::pollfd {
                fd: state.timers.repeat_timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.blink.timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.cursor_blink.timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.flash_timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.sync_timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.render_lower.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.render_upper.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.timers.resize_timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ]);
        // Watch each in-flight clipboard/primary send for writability, so a
        // partial write resumes from the poll loop (foot registers the send fd
        // with the fdm on EPOLLOUT). These trail the fixed entries above.
        //
        // Snapshot the polled count: the `dispatch_pending` below can deliver a
        // `Send` event whose handler pushes a *new* `PendingWrite` (a partial
        // first write), and that entry has no pollfd this iteration - the
        // resume pass must only index `fds` for the first `polled_writes`
        // entries or it reads past the end of the Vec.
        let pending_base = fds.len();
        let polled_writes = state.pending_writes.len();
        for pw in &state.pending_writes {
            fds.push(libc::pollfd {
                fd: pw.fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            });
        }
        // Watch each in-flight foreign-selection read (paste / OSC 52 query /
        // drag-and-drop) for readability - foot registers the receive fd with
        // its fdm on EPOLLIN (`begin_receive_clipboard`, selection.c). Same
        // post-dispatch growth rule as `pending_writes` above: only the first
        // `polled_reads` entries have a pollfd this iteration.
        let read_base = fds.len();
        let polled_reads = state.pending_reads.len();
        for pr in &state.pending_reads {
            fds.push(libc::pollfd {
                fd: pr.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Watch each tracked notification helper's stdout: the daemon id / a
        // triggered action arrive there, and EOF signals the notification closed.
        // Unlike the two lists above, these are not read back out of `fds` by
        // position - see the hand-off below `poll`.
        let notif_base = fds.len();
        for an in &state.active_notifications {
            fds.push(libc::pollfd {
                // A helper that closed stdout leaves the poll set, foot's
                // `fdm_del(fdm, fd)` on the EPOLLHUP in `fdm_notify_stdout` (it
                // sets `stdout_fd = -1` beside it, and poll(2) ignores fd -1).
                // There is nothing left to read, and a hung-up pipe is reported
                // ready whatever the mask asks for: left in, it would return from
                // every wait, and a wait that never sleeps never delivers the
                // SIGCHLD that finalises the helper - the fd would be spinning on
                // the very signal that would take it out of the set.
                fd: if an.eof { -1 } else { an.stdout.as_raw_fd() },
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // Block indefinitely unless a selection read's inactivity deadline is
        // pending: the poll-loop equivalent of foot's per-receive timeout
        // timerfd (`fdm_receive_timeout`), which would be one more fd here for
        // no gain.
        // A deadline is always `monotonic_ms() + OFFER_INACTIVITY_MS`, so the wait
        // is at most that - only the *late* side needs folding, to poll(2)'s
        // "return at once" rather than a negative "block forever".
        let timeout = state
            .pending_reads
            .iter()
            .map(|pr| pr.deadline_ms)
            .min()
            .map_or(-1, |deadline| (deadline - monotonic_ms()).max(0) as i32);
        // Wait with SIGCHLD unblocked, foot's `epoll_pwait(..., &fdm->sigmask)`:
        // blocked everywhere else, it can only land here, so a child exiting is a
        // wake-up rather than a race with the flag read below.
        let ts = libc::timespec {
            tv_sec: libc::time_t::from(timeout.max(0) / 1000),
            tv_nsec: libc::c_long::from(timeout.max(0) % 1000) * 1_000_000,
        };
        let rc = unsafe {
            libc::ppoll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                if timeout < 0 {
                    std::ptr::null()
                } else {
                    &raw const ts
                },
                sigmask,
            )
        };
        // Collect what died, ahead of the fd events and of the EINTR return below
        // - where foot's `fdm_poll` runs the handlers for the signals it flagged.
        if pty::take_sigchld() {
            state.reap_children(qh);
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                drop(guard);
                continue;
            }
            return Err(err.into());
        }

        // Hand each helper its own readiness before anything can disturb the
        // list. `fds` matches `active_notifications` by position and only here,
        // where nothing has run since the array was built; the drain that acts
        // on it comes much later, after `run_notification_ops`, which both
        // empties the list (a reset frees every record) and appends to it (a
        // notification shown). Keeping those positions in step across all of
        // that is not worth attempting - a mismatch would read the wrong pipe or
        // close the wrong notification, and silently. foot has no such mapping
        // to keep, its `fdm` dispatching a callback per fd, and carrying the
        // readiness on the entry is the nearest thing to that.
        for (an, pfd) in state
            .active_notifications
            .iter_mut()
            .zip(&fds[notif_base..])
        {
            an.revents = pfd.revents;
        }

        // Wayland socket.
        match display_fd_action(fds[0].revents) {
            DisplayFdAction::Read => {
                let _ = guard.read();
            }
            DisplayFdAction::Disconnected => {
                // A disconnect can report HUP/ERR with no POLLIN; without treating it
                // as fatal, poll() returns immediately every iteration - a 100% busy
                // loop. foot treats a Wayland failure as fatal, so surface it here.
                drop(guard);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "Wayland compositor disconnected (POLLHUP/POLLERR on display fd)",
                )
                .into());
            }
            DisplayFdAction::Idle => {
                drop(guard);
            }
        }
        event_queue.dispatch_pending(state)?;

        // PTY master. First, prevent the *cursor* from blinking while typing:
        // force it solid and start its interval over, on every wake of the
        // master and ahead of the read - foot's `fdm_ptmx` has this and only
        // this at its top, before a byte is read or parsed. Blinking *text* is
        // left alone: foot writes `blink.fd` from `fdm_blink` alone, so SGR-5
        // text keeps its phase through a burst of output, and re-arming it here
        // would cost a `timerfd_settime` per read wakeup for as long as such
        // text is on screen.
        if fds[1].revents != 0 && state.timers.cursor_blink.timer.armed {
            state.timers.cursor_blink.start(CURSOR_BLINK_RATE_MS);
        }

        // POLLERR/POLLNVAL are included so a broken master fd triggers a
        // read, whose error then ends the loop, rather than spinning unhandled.
        //
        // `pty_pollfd` clears POLLIN while paused but cannot mask POLLHUP or
        // POLLERR, which poll(2) reports regardless, so the pause is repeated here
        // - as foot repeats it in `fdm_ptmx` after clearing EPOLLIN, above its own
        // hangup branch. What foot does not do is remember the hangup it skipped:
        // left in the set, the master returns from every wait for the rest of the
        // drag, and a wait that never sleeps never delivers the SIGCHLD that would
        // collect the client (port.rst: `hold-drag-hup-spin`). Remembered, the
        // master sits the pause out, the wait sleeps, `reap_children` gets its
        // signal, and the resumed read collects the hangup when the drag settles.
        if state.term.resizing_interactively() {
            if fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                state.pty.note_hangup();
            }
        } else if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
            != 0
        {
            // foot caps a non-HUP read burst at 10 iterations of the 24 KiB buffer
            // before yielding to the event loop, so a flood of output cannot starve
            // Wayland dispatch / rendering (terminal.c). Any data left unread keeps
            // POLLIN asserted, so the next poll iteration drains the next burst. On
            // HUP, drain all the way to EOF (foot uses SIZE_MAX iterations there).
            let hup = fds[1].revents & libc::POLLHUP != 0;
            let max_iterations = if hup { usize::MAX } else { 10 };
            let mut read_any = false;
            for _ in 0..max_iterations {
                match state.pty.read(&mut read_buf) {
                    Ok(0) => {
                        state.on_ptmx_hangup(); // EOF: the slave side is closed
                        break;
                    }
                    Ok(n) => {
                        state.term.feed(&read_buf[..n]);
                        read_any = true;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {} // retry
                    // EIO is how the master reports the slave side closed: the
                    // hangup, read the same way as foot's `fdm_ptmx` reads it
                    // ("assume PTY was closed"). Anything else is an error foot
                    // does not try to survive - its `fdm_ptmx` returns false and
                    // the event loop ends with a failure exit - and neither does
                    // this.
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                        state.on_ptmx_hangup();
                        break;
                    }
                    Err(e) => {
                        return Err(std::io::Error::new(
                            e.kind(),
                            format!("failed to read from pseudo terminal: {e}"),
                        )
                        .into());
                    }
                }
            }
            if read_any {
                let timers = &mut state.timers;
                // Delayed render: rather than present this intermediate state,
                // debounce so a multi-write client update coalesces into one frame.
                // Restart the lower (quiet-period) timer on every read and arm the
                // upper (cap) timer once; a frame is presented when either fires
                // (foot's fdm_ptmx delayed_render handling). During synchronized
                // output there is no debounce - the frame is held until the update
                // ends - so just mark dirty for the sync-end present.
                if state.term.sync_updates {
                    state.dirty = true;
                } else {
                    timers.render_lower.arm_ns(RENDER_DEBOUNCE_LOWER_NS, 0);
                    if !timers.render_upper.armed {
                        timers.render_upper.arm_ns(RENDER_DEBOUNCE_UPPER_NS, 0);
                    }
                }
            }
        }

        // PTY writable: drain any output buffered while the master was full.
        if fds[1].revents & libc::POLLOUT != 0 {
            state.pty_out.flush(state.pty.as_fd());
        }

        // Resume any clipboard/primary send whose fd became writable. Entries are
        // visited in the same order they were pushed above, so `pending_base + i`
        // indexes each one's pollfd. A completed/errored write drops the entry,
        // closing the pipe via `OwnedFd`; a partial one keeps its new offset.
        if !state.pending_writes.is_empty() {
            let mut i = 0;
            state.pending_writes.retain_mut(|pw| {
                // Entries past `polled_writes` were pushed by the
                // `dispatch_pending` above, after the poll: they have no pollfd
                // (indexing `fds` for them would be out of bounds, or - with
                // notification fds trailing - read the wrong entry). Keep them
                // as not-yet-writable; they get polled next iteration.
                if i >= polled_writes {
                    return true;
                }
                let revents = fds[pending_base + i].revents;
                i += 1;
                if revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) == 0 {
                    return true; // not writable yet
                }
                match write_nonblocking(pw.fd.as_fd(), &pw.data, pw.off) {
                    Some(off) if off < pw.data.len() => {
                        pw.off = off;
                        true // more to write next time
                    }
                    _ => false, // complete or hard error: drop, closing the fd
                }
            });
        }

        // Drain in-flight foreign-selection reads (new data, EOF, inactivity
        // timeout); a completed read leaves the list and dispatches its action
        // (paste / OSC 52 reply / DnD finish). foot's `fdm_receive`.
        if !state.pending_reads.is_empty() {
            state.drain_offer_reads(&fds, read_base, polled_reads);
        }

        // Key auto-repeat timer fired.
        if fds[2].revents & libc::POLLIN != 0 {
            state.on_repeat_tick(conn, qh);
        }

        // Text-blink timer fired: flip phase, repaint only if blinking cells exist.
        if fds[3].revents & libc::POLLIN != 0 {
            state.on_blink_tick();
        }

        // Cursor-blink timer fired: flip the cursor phase, repaint if it blinks.
        if fds[4].revents & libc::POLLIN != 0 {
            state.on_cursor_blink_tick();
        }

        // Visual-bell flash timer fired: end the flash and repaint untinted.
        if fds[5].revents & libc::POLLIN != 0 {
            state.on_flash_tick();
        }

        // Synchronized-output safety timer fired: the application began a
        // synchronized update but never ended it - force-release the hold.
        if fds[6].revents & libc::POLLIN != 0 {
            state.on_sync_tick();
        }

        // Delayed-render debounce fired (lower quiet-period or upper cap): the
        // coalescing window for buffered output has elapsed, so present now.
        if fds[7].revents & libc::POLLIN != 0 || fds[8].revents & libc::POLLIN != 0 {
            state.timers.render_lower.drain();
            state.timers.render_upper.drain();
            state.timers.cancel_render_debounce();
            state.dirty = true;
        }

        // Interactive-resize settle timer fired: the drag paused long enough for
        // the size it stopped at to be the one meant.
        if fds[9].revents & libc::POLLIN != 0 {
            state.on_resize_tick();
        }

        // Arm/disarm the safety timer as synchronized output is toggled, so a
        // dropped "end synchronized update" can't freeze the screen forever. foot
        // re-arms the 1 s timer on EVERY begin (term_enable_app_sync_updates), so a
        // repeated CSI ?2026h extends the timeout instead of letting an early arm
        // fire mid-update; re-arm on each begin, not just the off->on edge.
        if state.term.sync_begin_pending {
            state.term.sync_begin_pending = false;
            if state.term.sync_updates {
                state.timers.sync_timer.arm_ms(SYNC_TIMEOUT_MS, 0); // one-shot
                // Sync holds rendering, so nothing should present until it ends -
                // as foot's `term_enable_app_sync_updates` disarms its own
                // delayed-render timers.
                state.timers.cancel_render_debounce();
            }
        }
        if !state.term.sync_updates {
            state.timers.sync_timer.disarm();
        }

        // Ring each BEL the terminal counted since the last pass: `term_bell`
        // runs per BEL byte in foot, so a `\a\a` is two of everything.
        for _ in 0..std::mem::take(&mut state.term.bells_pending) {
            state.ring_bell(qh);
        }

        // RIS asks for the text blink to start over at its visible phase, foot's
        // `blink.state = BLINK_ON` and the `fdm_del` of the timer beside it. The
        // screen it erased holds no blinking cell any more, so `on_blink_tick`
        // would stop it on its own within a period; doing it here is what lets
        // blinking text printed straight after the reset start out visible, as
        // it does in foot.
        if std::mem::take(&mut state.term.blink_reset_pending) {
            state.timers.blink.stop();
        }

        // The `term_cursor_blink_update` calls the parse owes: DECSET 12,
        // DECSCUSR and RIS raise the request where foot makes the call, and
        // the timer and phase it acts on are here.
        if std::mem::take(&mut state.term.cursor_blink_update_pending) {
            state.cursor_blink_update();
        }

        // The terminal's visual-bell requests: `term_flash` and the
        // `flash.active = false` in `term_reset`, both of which foot performs on
        // the spot. Nothing to order here - the terminal keeps one slot and
        // leaves the last of them in it, so whichever the batch ended with is
        // the one that arrives.
        match state.term.flash_pending.take() {
            Some(FlashOp::Start(ms)) => {
                // The flash is painted off `flash_on` and turned off by the
                // timer alone, so the duration has to be one `timerfd_settime`
                // will take: a zero is a disarm and a value past `i32::MAX`
                // casts negative into an EINVAL nothing looks at, either of
                // them leaving the screen tinted with nothing to untint it.
                debug_assert!(ms > 0 && i32::try_from(ms).is_ok(), "unusable flash {ms}ms");
                state.timers.flash_timer.arm_ms(ms as i32, 0); // one-shot
                state.timers.flash_on = true;
                state.dirty = true;
            }
            // foot's renderer reads `flash.active` every frame, so clearing it
            // ends the flash at once and the armed timer fires against nothing.
            // Here the flag drives the paint, so disarm the timer with it rather
            // than leave a wake-up that would find the flash already over.
            //
            // Only when one is running. The terminal cannot see the flag, so it
            // sends the cancel on every reset, and a reset is nearly always a
            // reset of a screen that was not flashing: foot's store of `false`
            // over `false` costs nothing, while a `dirty` here would present
            // ahead of the render debounce.
            Some(FlashOp::Cancel) if state.timers.flash_on => {
                state.timers.flash_timer.disarm();
                state.timers.flash_on = false;
                state.dirty = true;
            }
            // A cancel for a flash that was never on screen, or nothing pending.
            Some(FlashOp::Cancel) | None => {}
        }

        // Forward terminal replies (Device Attributes, mouse reports, ...) to the
        // shell through `PtyOut::queue`, the one routing site for non-paste
        // data (the paste hold-back diversion and its ordering invariant live
        // there). Clear rather than drop, so `term.reply` keeps its capacity
        // for the next report - the mouse-drag path reuses it once per cell
        // crossed.
        if !state.term.reply.is_empty() {
            state
                .pty_out
                .queue(state.pty.live_master(), &state.term.reply);
            state.term.reply.clear();
        }

        // Carry out any queued OSC 52 clipboard actions (set/query).
        if !state.term.clipboard.is_empty() {
            state.run_clipboard_ops(conn, qh);
        }

        // Carry out queued desktop-notification ops (OSC 9/777/99): show/close/
        // alive/cache-icon, spawning and tracking notify-send helpers.
        if !state.term.notification_ops.is_empty() {
            state.run_notification_ops();
        }

        // Read tracked notification helpers: the daemon's id, and any action the
        // user triggered. A helper that has closed and exited is finalised by
        // `reap_children` at the top of the loop, as foot splits the two between
        // `fdm_notify_stdout` and the `notif_done` its reaper runs - or here, on
        // the EOF that takes its pipe out of the set, when its exit got in first.
        //
        // That split is what settles the order against everything here: an exit
        // is acted on before this iteration's ops (a reset included) and before
        // its `p=alive`, since foot dispatches its signals ahead of its fds. So a
        // helper that exited in this snapshot is gone from the reply, and a reset
        // in the same snapshot finds its record already finalised rather than
        // silently dropping the report the client asked for.
        if !state.active_notifications.is_empty() {
            state.poll_notifications(qh);
        }

        // Apply an OSC 22 pointer-shape change while the pointer is over us.
        if state.term.pointer_shape_dirty {
            state.term.pointer_shape_dirty = false;
            state.apply_pointer_shape();
        }

        // Apply a window-title change (OSC 0/2, the `CSI 22/23 t` stack, or a RIS
        // restoring the configured default). `term.title` is never empty - it is
        // seeded with the default at startup, like foot's `term->window_title`.
        if state.term.title_dirty {
            state.term.title_dirty = false;
            if let Some(tl) = &state.toplevel {
                tl.set_title(state.term.title.clone());
            }
        }

        // Apply a window app-id change (OSC 176, or a RIS/DECSTR reset to the
        // default). `app_id == None` is the built-in default. Mirrors the title
        // application above; foot applies the app-id via term_set_app_id.
        if state.term.app_id_dirty {
            state.term.app_id_dirty = false;
            if let Some(tl) = &state.toplevel {
                tl.set_app_id(
                    state
                        .term
                        .app_id
                        .clone()
                        .unwrap_or_else(|| state.default_app_id.clone()),
                );
            }
        }

        // (Re)build the window icon on demand once configured, so it is rasterised
        // at the now-known device scale (and rebuilt if the scale later changes).
        // Cheap when nothing changed: `update_window_icon` early-outs on its cache.
        if state.icon_dirty && state.configured {
            state.update_window_icon(qh);
        }

        // Present at most one frame per compositor frame callback: if a frame is
        // already in flight, stay dirty and present when the callback fires.
        // Synchronized output holds the frame until the app ends the update (or
        // the safety timer fires), so the batched changes appear atomically.
        // A suspended (hidden) window does not present at all; dirtiness
        // accumulates and is flushed on the resume edge (`set_suspended`).
        if state.dirty
            && state.configured
            && !state.suspended
            && state.present.frame_callback.is_none()
            && !state.term.sync_updates
        {
            present(state, qh)?;
            state.dirty = false;
            // A frame went out, so whatever the debounce was waiting to coalesce
            // has been presented. Cheap on the usual frame, where nothing was
            // armed: a disarm of a timer that is down is a bool test.
            state.timers.cancel_render_debounce();
        }
    }

    // Let go of the notification helpers, leaving them running.
    state.cleanup_notifications();

    // The window goes before the child is waited for, as in foot: a window
    // close runs `term_shutdown`, which sends the SIGHUP, and `fdm_shutdown`
    // destroys the window (`wayl_win_destroy`, with a roundtrip) on the next
    // poll while the child is given its 30 s steps; `term_destroy` runs once
    // the reaper has it. A client that ignores SIGHUP holds the process for a
    // minute, and a window left mapped for that would be a frozen one. The
    // roundtrip's result is not wanted: a compositor that has gone takes its
    // windows with it.
    if let Some(toplevel) = state.toplevel.take() {
        toplevel.destroy();
    }
    if let Some(xdg_surface) = state.xdg_surface.take() {
        xdg_surface.destroy();
    }
    if let Some(surface) = state.surface.take() {
        surface.destroy();
    }
    let _ = event_queue.roundtrip(state);

    // Propagate the child's exit status (foot's `term_destroy`: the status its
    // reaper recorded, else a blocking terminate and wait). With `-H`/`--hold`
    // the child was already reaped when it exited, and `reap` hands back that
    // code rather than terminating and waiting again.
    Ok(state.pty.reap())
}
/// The virtual size of a scrollable pool, and how far into it a buffer's pixels
/// begin: foot's `max_pool_size` and `(max_pool_size / 4) & ~(page_sz - 1)`
/// (`get_new_buffers`, shm.c). The file is sparse, so this is address space
/// rather than memory - only the pages a scroll has walked into are resident,
/// and the hole punched behind it releases the ones it left. Starting a quarter
/// in leaves a reverse scroll somewhere to walk back to.
const MAX_POOL_SIZE: usize = 512 * 1024 * 1024;

/// Whether the kernel can punch holes in a memfd, probed once on the first pool
/// that asks for it - foot probes the same way, with a one-byte `fallocate` in
/// `get_new_buffers`. Without it an SHM scroll would walk the pool forward
/// without ever releasing what it walked past, so a pool that cannot punch is
/// not scrollable and the frame keeps the memmove.
fn can_punch_hole() -> bool {
    static CAN_PUNCH_HOLE: OnceLock<bool> = OnceLock::new();
    *CAN_PUNCH_HOLE.get_or_init(|| {
        let Ok(file) = shm_file() else {
            return false;
        };
        if file.set_len(1).is_err() {
            return false;
        }
        // SAFETY: the file is our own memfd, sized to the byte being punched,
        // and nothing is mapped over it.
        let rc = unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                0,
                1,
            )
        };
        rc == 0
    })
}

/// One shm pool: the backing file and the single `MAP_SHARED` mapping over it,
/// owned apart from the `wl_buffer` the compositor sees.
///
/// Split out of [`PoolBuffer`] because a mapping can outlive its buffer. A
/// pre-apply job ([`Preapply`]) holds the buffer it is bringing up to date and
/// the frame it is copying from on a render thread, and the pool may drop either
/// while it runs: a suspend frees every released buffer, a resize the
/// wrong-sized ones, and the window's teardown frees them all before the pool's
/// own `Drop` joins the threads. foot refcounts its buffers (`shm_addref` /
/// `shm_unref`, shm.c) and that job is what needs it; an `Arc` of [`Pixels`] is
/// that refcount.
struct Pool {
    /// Backing shm file, kept open for the lifetime of the mapping. A scrollable
    /// pool needs it after creation to punch holes in; foot closes the fd of one
    /// that will never scroll for exactly that reason (`get_new_buffers`).
    file: File,
    /// Base of the `MAP_SHARED` mapping over the file (`len` bytes).
    base: *mut u8,
    len: usize,
}

// SAFETY: the mapping is this value's own - `Pool::map` makes it and `Drop`
// unmaps it - so it stays valid wherever the value goes, and nothing about it is
// bound to the thread that mapped it. `Sync`, which is what makes `Arc<Pool>`
// `Send`, is about the handle alone: reaching the pixels through it goes via
// [`Pixels::as_mut_slice`], whose safety contract is what keeps two writers apart.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    /// Map a pool of `len` bytes over a fresh shm file.
    fn map(len: usize) -> Result<Self, BoxError> {
        let file = shm_file()?;
        file.set_len(len as u64)?;
        // SAFETY: fd is valid and sized to `len`; MAP_SHARED so the compositor
        // sees our writes. Result is checked against MAP_FAILED.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(Box::new(std::io::Error::last_os_error()));
        }
        Ok(Self {
            file,
            base: base.cast::<u8>(),
            len,
        })
    }

    /// Release `len` bytes of the pool from `start` - the pages a scroll walked
    /// past, which nothing will read again until the window comes back around to
    /// them. foot's trim in `shm_scroll_forward` / `shm_scroll_reverse`.
    ///
    /// Nothing is reported because nothing can be done: a refused punch leaves
    /// pages resident that need not be, and the frame is unaffected either way.
    fn punch_hole(&self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        // SAFETY: `file` is our own memfd and the range lies within it.
        unsafe {
            libc::fallocate(
                self.file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                start as libc::off_t,
                len as libc::off_t,
            )
        };
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: `base`/`len` came from our own `mmap`; dropped exactly once -
        // this type is neither `Copy` nor `Clone`.
        unsafe { libc::munmap(self.base.cast::<libc::c_void>(), self.len) };
    }
}

/// The frame's destination: the buffer's window into its pool, and the pool it
/// can be moved within.
///
/// A frame paints through [`Target::pixels`]. An SHM scroll moves the window
/// ([`Target::shm_scroll`]) rather than the pixels, which is why this carries
/// the whole pool and not just the window - the slice a frame paints into has to
/// survive the move. The `wl_buffer` is re-created at the window's final
/// position once the frame is composed ([`Presenter::instantiate_offset`]),
/// where foot re-creates it per scroll inside `shm_scroll_forward`.
///
/// Whether the window can move at all is the pool being bigger than it, so there
/// is no separate flag to keep in step with the geometry: a pool that is exactly
/// its window leaves nowhere to go, and [`Target::shm_scroll`] declines. That is
/// what [`Pixels::map_scrollable`] falls back to wherever foot's `shm_can_scroll`
/// would say no.
struct Target<'a> {
    /// The buffer's whole mapping. One pool per buffer, so nothing else aliases
    /// it.
    pool: &'a mut [u8],
    /// Byte offset of the window within the pool.
    offset: usize,
    /// Bytes in the window - the frame's pixels.
    len: usize,
}

impl Target<'_> {
    /// The pixels the frame paints into.
    fn pixels(&mut self) -> &mut [u8] {
        &mut self.pool[self.offset..self.offset + self.len]
    }

    /// Replay `sd` by moving the window through the pool instead of moving the
    /// pixels through the window - foot's `shm_scroll` (shm.c), less the parts
    /// the caller owns.
    ///
    /// Returns whether the window moved. `false` means nothing was touched and
    /// the caller must fall back to [`scroll_pixels`]; the window moving is what
    /// obliges the caller to re-create the `wl_buffer` over it and punch the
    /// pages it left behind ([`Presenter::instantiate_offset`]).
    ///
    /// What still costs a copy is the bands that do *not* scroll - the grid rows
    /// outside the scroll region, which have to keep their place on screen while
    /// everything around them shifts. A full-height region has neither, which is
    /// the case this exists for: it moves no pixels at all.
    fn shm_scroll(&mut self, geom: FrameGeom, sd: &crate::terminal::ScrollDamage) -> bool {
        let FrameGeom {
            width,
            rows,
            cell_h,
            margin_y,
            ..
        } = geom;
        // The upper bound is guaranteed by foot's condition at the caller, which
        // cannot hold unless the scroll stays inside its region: `lines >=
        // region_rows` forces `lines + start + (rows - end) >= rows`, never below
        // `rows / 2`. The bands below rely on it - it is what keeps them from
        // overlapping. The lower bound is foot's `xassert(rows > 0)`
        // (`shm_scroll_forward`): a scroll of nothing would move the window
        // nowhere and still report that it had, leaving the caller repainting
        // margins for a frame that never scrolled.
        debug_assert!(sd.lines > 0 && sd.lines < sd.region.end - sd.region.start);
        let stride = (width * 4) as usize;
        let (len, pool_len) = (self.len, self.pool.len());
        let diff = (sd.lines * cell_h) as usize * stride;

        // Where the window is heading, or `None` if that runs off the pool.
        let step = |from: usize| -> Option<usize> {
            if sd.reverse {
                from.checked_sub(diff)
            } else {
                Some(from + diff).filter(|&to| to + len <= pool_len)
            }
        };
        // Out of room at this end of the pool: wrap to the far end and set off
        // again - foot's `wrap_buffer`. One copy of the whole window, paid once
        // per walk of the pool, which is what the pool is oversized to make
        // rare. Overlapping the window with itself is not a single
        // `copy_within` (foot asserts against it too), and a wrap that still
        // leaves no room is no use - a pool only a page or two bigger than the
        // window aligns its far end down to the near one - so either declines to
        // the memmove.
        let new_offset = if let Some(to) = step(self.offset) {
            to
        } else {
            let base = if sd.reverse {
                (pool_len - len) & !(page_size() - 1)
            } else {
                0
            };
            let Some(to) = step(base).filter(|_| base.abs_diff(self.offset) > len) else {
                return false;
            };
            self.pool.copy_within(self.offset..self.offset + len, base);
            self.offset = base;
            to
        };

        // The bands that must not move with the window: the grid rows above the
        // scroll region and those below it. Each keeps its place on screen, so
        // each is copied from where it sits in the old window to the same place
        // in the new one. foot splits these either side of its re-instantiation,
        // having only one window addressable at a time; both are addressable
        // here, which is also why neither needs an ordering against the other.
        for (y, h) in [
            (margin_y, sd.region.start * cell_h),
            (
                margin_y + sd.region.end * cell_h,
                (rows - sd.region.end) * cell_h,
            ),
        ] {
            if h == 0 {
                continue;
            }
            let (src, dst) = (
                self.offset + y as usize * stride,
                new_offset + y as usize * stride,
            );
            self.pool.copy_within(src..src + h as usize * stride, dst);
        }
        self.offset = new_offset;
        true
    }
}

/// One buffer's pixels: a window of `len` bytes at `offset` into a [`Pool`].
///
/// The window is immutable. An SHM scroll does not advance `offset` in place, it
/// replaces the whole value ([`Presenter::instantiate_offset`]), so a pre-apply
/// job holding an older one goes on reading the window it was handed instead of
/// watching the offset move under it. foot separates them the same way, by
/// destroying its pixman images and building new ones (`instantiate_offset`).
struct Pixels {
    pool: Arc<Pool>,
    offset: usize,
    len: usize,
}

impl Pixels {
    /// Map `len` bytes of a fresh shm file, the pool being exactly the pixels.
    fn map(len: usize) -> Result<Self, BoxError> {
        Ok(Self {
            pool: Arc::new(Pool::map(len)?),
            offset: 0,
            len,
        })
    }

    /// Map `len` bytes of pixels inside an oversized pool that an SHM scroll can
    /// walk through. Falls back to an exact-size pool - and so to the memmove
    /// scroll - on 32-bit (too little address space, as foot's `shm_can_scroll`
    /// says), when the pixels are too big to leave room to scroll into, or when
    /// holes cannot be punched.
    fn map_scrollable(len: usize) -> Result<Self, BoxError> {
        let offset = scroll_pool_offset();
        if cfg!(target_pointer_width = "64") && len <= MAX_POOL_SIZE - offset && can_punch_hole() {
            // A pool this size is address space, not memory, but the mapping can
            // still be refused (an `RLIMIT_AS`, a crowded address space). That is
            // one more reason to scroll by memmove, not a reason to lose the
            // frame, so it falls through with the rest.
            if let Ok(pool) = Pool::map(MAX_POOL_SIZE) {
                return Ok(Self {
                    pool: Arc::new(pool),
                    offset,
                    len,
                });
            }
        }
        Self::map(len)
    }

    /// The same pixels moved to `offset` in the same pool - what an SHM scroll
    /// produces. Cheap: the mapping is shared, only the window moves.
    fn at_offset(&self, offset: usize) -> Self {
        debug_assert!(offset + self.len <= self.pool.len);
        Self {
            pool: Arc::clone(&self.pool),
            offset,
            len: self.len,
        }
    }

    /// The backing file, for `wl_shm::create_pool`.
    fn fd(&self) -> BorrowedFd<'_> {
        self.pool.file.as_fd()
    }

    /// The pixels, for reading. Valid for a buffer the compositor is reading
    /// too, and for one a pre-apply job is copying *from*: readers cannot race.
    fn as_slice(&self) -> &[u8] {
        // SAFETY: the window lies within our own `mmap` (`map_scrollable` sizes
        // it so, `at_offset` asserts it), and the mapping outlives `self`.
        unsafe { std::slice::from_raw_parts(self.pool.base.add(self.offset), self.len) }
    }

    /// The pixels, for writing.
    ///
    /// # Safety
    ///
    /// The caller must be the only one reading or writing this window for as
    /// long as the slice lives: the compositor must have released the buffer,
    /// and no other holder of the `Arc` - a [`Preapply`] job - may be running.
    //
    // The whole point of the type: the mapping is shared through an `Arc` and
    // written through this. `&mut self` would put the exclusivity on the handle,
    // which is where it cannot be - a pre-apply job holds a second `Arc` to the
    // very buffer it writes - so the contract above carries it instead.
    #[allow(clippy::mut_from_ref)]
    unsafe fn as_mut_slice(&self) -> &mut [u8] {
        // SAFETY: the window is as `as_slice` describes it; the uniqueness is
        // the caller's to vouch for.
        unsafe { std::slice::from_raw_parts_mut(self.pool.base.add(self.offset), self.len) }
    }

    /// The whole pool, for writing: the extent an SHM scroll may move the window
    /// within. Same contract as [`Self::as_mut_slice`], over more of the file.
    ///
    /// # Safety
    ///
    /// As [`Self::as_mut_slice`].
    #[allow(clippy::mut_from_ref)]
    unsafe fn pool_as_mut_slice(&self) -> &mut [u8] {
        // SAFETY: `base`/`len` are the mapping itself, which outlives `self`;
        // the uniqueness is the caller's to vouch for.
        unsafe { std::slice::from_raw_parts_mut(self.pool.base, self.pool.len) }
    }
}

/// The system page size, for aligning a pool offset.
fn page_size() -> usize {
    // SAFETY: `sysconf` with a valid name; a negative return means "no limit",
    // which for a page size cannot happen - fall back to 4 KiB if it ever does.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page > 0 { page as usize } else { 4096 }
}

/// The pool bytes a window move left behind: the part of where the window was
/// that where it is does not cover, as `(start, len)`.
///
/// A deliberate departure from foot, which punches from the start of the pool
/// every time and so re-punches holes it already made; the pool ends up in the
/// same state, and the cost stops growing with the walk (port.rst:
/// `shm-scroll-punch-vacated`).
///
/// A wrap moves the window clear of where it was, and then the whole of the old
/// window is what it vacated - which the same expression gives.
fn vacated_range(was: usize, offset: usize, win: usize) -> (usize, usize) {
    let (start, end) = if offset > was {
        (was, (was + win).min(offset))
    } else {
        ((offset + win).max(was), was + win)
    };
    (start, end.saturating_sub(start))
}

/// Where a scrollable pool's pixels start, page-aligned: foot's
/// `(max_pool_size / 4) & ~(page_sz - 1)`.
fn scroll_pool_offset() -> usize {
    (MAX_POOL_SIZE / 4) & !(page_size() - 1)
}

/// A memory-mapped shm `wl_buffer` reused across frames (see [`Presenter::buffers`]
/// and [`State::acquire_buffer`]). The mapping lets `present` write the frame
/// with a single `memcpy` instead of a `write(2)` into a fresh file.
struct PoolBuffer {
    /// Identity that outlives the `wl_buffer`. An SHM scroll re-creates the
    /// protocol object at the scrolled-to offset, giving it a *new* id, so the
    /// ids kept outside the pool ([`Presenter::last_present`], [`Preapplied`])
    /// name this instead. foot has the same stable handle for free: it keys on
    /// the `buffer_private` pointer, which `instantiate_offset` does not move.
    serial: u64,
    buffer: wl_buffer::WlBuffer,
    /// The compositor's handle on the pool the pixels are in, kept alive because
    /// an SHM scroll creates a *new* `wl_buffer` from it at the scrolled-to
    /// offset. A buffer keeps working after its pool is destroyed (per spec), so
    /// this would otherwise go the moment the buffer was made, as it does for
    /// the icon buffers (`icon_buffer`).
    pool: wl_shm_pool::WlShmPool,
    /// The frame's pixels, refcounted apart from the buffer - see [`Pixels`].
    pixels: Arc<Pixels>,
    width: i32,
    height: i32,
    /// True between `commit` and the buffer's `wl_buffer::Release`: the
    /// compositor may still be reading it, so it must not be reused or unmapped.
    in_use: bool,
    /// Frames since this buffer last held the current frame (foot's `buffer.age`):
    /// 0 = it holds the last presented frame, 1 = the frame before it, etc. Bumped
    /// for every *other* buffer on each acquire; reset to 0 after a present. Fresh
    /// buffers start "very old" so they get a full repaint. Drives reconcile.
    age: u32,
    /// The damage boxes painted into this buffer when it was last rendered
    /// (foot's `buffer.dirty`). For an age-1 target, copying these from the last
    /// presented buffer is exactly the diff it is missing.
    dirty: Vec<BoxI>,
}

impl PoolBuffer {
    /// The mapped pixels as a mutable byte slice, with the `dirty` list lent
    /// beside them - what a frame is composed into. The pixels come off the
    /// mapping rather than a field, so the two borrows do not overlap. The one
    /// place the pool writes through a mapping, so callers stay in safe code.
    fn target(&mut self) -> (Target<'_>, &mut Vec<BoxI>) {
        let (offset, len) = (self.pixels.offset, self.pixels.len);
        // SAFETY: `&mut self` makes this the pool's only route to the buffer.
        // The compositor only reads a buffer while `in_use`, and `present` never
        // writes an `in_use` buffer (`acquire_buffer` skips them), so the slice
        // does not race the compositor. The one other holder the mapping can
        // have is a pre-apply job, which `present` collects
        // (`State::collect_preapply`) before it acquires a target at all.
        let pool = unsafe { self.pixels.pool_as_mut_slice() };
        (Target { pool, offset, len }, &mut self.dirty)
    }

    /// The mapped pixels as a shared byte slice, for reading the last presented
    /// frame during the reconcile. Unlike [`Self::target`] this is valid
    /// for an `in_use` buffer, which the last presented one usually is: the
    /// compositor may be reading it at the same time and two readers cannot
    /// race.
    fn as_slice(&self) -> &[u8] {
        self.pixels.as_slice()
    }
}

impl Drop for PoolBuffer {
    fn drop(&mut self) {
        // The compositor's half only: the mapping goes with the last `Arc` to
        // it, which a pre-apply job may still be holding (see [`Pixels`]).
        self.buffer.destroy();
        self.pool.destroy();
    }
}

impl State {
    /// Index of a free pooled buffer matching `width`x`height`, creating one if
    /// none is available. Wrong-size buffers no longer in use are dropped first
    /// so the pool doesn't grow across resizes.
    fn acquire_buffer(
        &mut self,
        qh: &QueueHandle<Self>,
        width: i32,
        height: i32,
    ) -> Result<usize, BoxError> {
        // Reap released buffers whose size no longer matches (e.g. after a
        // resize). In-use buffers are kept until their Release arrives. foot
        // purges a mismatching buffer at acquire likewise (shm_get_buffer).
        self.present
            .buffers
            .retain(|b| b.in_use || (b.width == width && b.height == height));

        // Reuse the YOUNGEST free buffer (least stale, so the age-1 reconcile
        // copies the least) and purge the rest - foot keeps only the youngest free
        // buffer and drops the others (shm.c). The retain above already dropped
        // every free buffer of the wrong size. Lifting the target out first leaves
        // a retain that keeps exactly the compositor-held (in_use) ones, and the
        // target back on the end - the index the fresh-buffer path below returns.
        //
        // On a tie, take the one holding the last presented frame. Only the
        // pre-apply makes that tie - it leaves the buffer it brought up to date
        // at age 0 beside the one it copied from - and the two hold the same
        // pixels, so either would compose correctly; but the loser is purged
        // below, and purging the last frame costs the next one a full repaint
        // for nothing.
        let last_id = self.present.last_present;
        let youngest = self
            .present
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.in_use)
            .min_by_key(|(_, b)| (b.age, last_id != Some(b.serial)))
            .map(|(i, _)| i);
        if let Some(i) = youngest {
            let target = self.present.buffers.swap_remove(i);
            self.present.buffers.retain(|b| b.in_use);
            self.present.buffers.push(target);
            let idx = self.present.buffers.len() - 1;
            self.age_other_buffers(idx);
            return Ok(idx);
        }

        // No free buffer of the right size: map a new one. The grid buffers are
        // the ones foot makes scrollable (`term_init` creates their chain with
        // `scrollable` true), so they get the oversized pool an SHM scroll walks
        // through; `map_scrollable` falls back to an exact one where that cannot
        // work, and the frame then keeps the memmove.
        let size = (width * height * 4) as usize;
        let pixels = Pixels::map_scrollable(size)?;

        let shm = self.shm.as_ref().unwrap();
        let pool = shm.create_pool(pixels.fd(), pixels.pool.len as i32, qh, ());
        let buffer = pool.create_buffer(
            pixels.offset as i32,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );

        self.present.next_serial += 1;
        self.present.buffers.push(PoolBuffer {
            serial: self.present.next_serial,
            buffer,
            pool,
            pixels: Arc::new(pixels),
            width,
            height,
            in_use: false,
            age: u32::MAX, // fresh: forces a full repaint on first use
            dirty: Vec::new(),
        });
        let idx = self.present.buffers.len() - 1;
        self.age_other_buffers(idx);
        Ok(idx)
    }

    /// Age the compositor-held buffers by one frame, foot's `shm_get_buffer`
    /// (`if (buf->busy) buf->public.age++`). `acquire_buffer` has already purged
    /// every free buffer except the target `idx`, so the non-target buffers left
    /// are exactly the in-use (busy) ones - aging those is foot's busy-only
    /// increment. The target keeps its age (its staleness) and is reset to 0 after
    /// commit (see `present`), so a buffer's age is the number of frames since it
    /// last held the rendered content - what the reconcile needs. Saturating so the
    /// fresh-buffer sentinel stays "very old".
    fn age_other_buffers(&mut self, idx: usize) {
        for (i, b) in self.present.buffers.iter_mut().enumerate() {
            if i != idx && b.in_use {
                b.age = b.age.saturating_add(1);
            }
        }
    }

    /// Hand the just-released buffer at `idx` to a render thread to be brought
    /// up to the last presented frame: foot's `render_buffer_release_callback`.
    ///
    /// foot's gauntlet, and its reasons: the pre-apply has to be on, no job may
    /// be outstanding, there has to be a last frame at age 0 of the same size to
    /// copy from, and the buffer has to be the one frame behind - an older one
    /// would cost a whole-frame copy, which is not worth doing ahead of a frame
    /// that may never come. Any of them failing leaves the copy to the frame
    /// that reuses the buffer, which is where it was all along.
    fn post_preapply(&mut self, idx: usize) {
        if !self.present.preapply || self.present.posted_preapply.is_some() {
            return;
        }
        let Some(src_idx) = self.present.last_present_index() else {
            return;
        };
        let (dst, src) = (&self.present.buffers[idx], &self.present.buffers[src_idx]);
        if dst.age != 1 || src.age != 0 || (dst.width, dst.height) != (src.width, src.height) {
            return;
        }
        // The last frame is a different buffer: the released one cannot be the
        // buffer that holds it, having just come back at age 1.
        debug_assert_ne!(src.serial, dst.serial);
        let task = Preapply {
            dst: Arc::clone(&dst.pixels),
            src: Arc::clone(&src.pixels),
            rects: src.dirty.clone(),
            width: dst.width,
        };
        self.present.posted_preapply = Some(Preapplied {
            dst: dst.serial,
            src: src.serial,
        });
        self.render_workers.post_task(Box::new(task));
    }

    /// Wait for the posted pre-apply and record what it did: foot's
    /// `render_wait_for_preapply_damage` plus the bookkeeping its worker ends
    /// the `-3` case with. Called before anything touches the pool's pixels.
    fn collect_preapply(&mut self) {
        let Some(Preapplied {
            dst: dst_id,
            src: src_id,
        }) = self.present.posted_preapply.take()
        else {
            // Nothing posted, so nothing to wait for - which is every frame
            // until the pre-apply latches on, and every frame after it on a
            // compositor that hands the buffer back too late to post one. foot
            // skips its wait on the same unlocked read of
            // `preapplied_damage.buf` (`grid_render`).
            return;
        };
        self.render_workers.wait_task();
        // Either buffer may be gone - a suspend frees every released one. The
        // job ran on the mappings it held either way; there is just nothing left
        // to record.
        let (Some(dst), Some(src)) = (self.present.index_of(dst_id), self.present.index_of(src_id))
        else {
            return;
        };
        let [dst, src] = self
            .present
            .buffers
            .get_disjoint_mut([dst, src])
            .expect("the pre-apply names two different buffers");
        // It holds the last presented frame now, so it *is* one (foot:
        // `buf->age = 0; last_buf = buf`). Its damage list becomes the frame's
        // too, which foot leaves stale: `dirty` means "what changed to arrive at
        // the frame this buffer holds" to an age-1 restore, and both buffers now
        // hold that frame.
        //
        // Nothing reads it before the next present overwrites it - being the
        // youngest free buffer, this is the one `acquire_buffer` hands back, and
        // it composes in place. So this is the invariant kept true rather than a
        // copy anything needs; leaving it stale would put a wrong-pixels bug
        // behind whatever changes the pool's choice of target next.
        dst.dirty.clear();
        dst.dirty.extend_from_slice(&src.dirty);
        dst.age = 0;
        self.present.last_present = Some(dst_id);
    }

    /// Apply a change of the `Suspended` toplevel state, acting only on an edge.
    ///
    /// The state feeds the visibility report (DECSET 2033), as in foot, and in
    /// addition drives the render side. That second use is a deliberate divergence
    /// from foot, which acts on suspension for the report alone
    /// (`wayland.c::xdg_surface_configure`); see port.rst
    /// `toplevel-suspended-free-buffers`. A hidden window should not hold
    /// `width*height*4` bytes per pooled buffer just to re-present frames the
    /// compositor discards: drop the render-side buffers and pause presenting. The
    /// grid (and the child) are untouched.
    fn set_suspended(&mut self, suspended: bool) {
        if suspended == self.suspended {
            return;
        }
        self.suspended = suspended;
        // Straight to the PTY (foot's `term_to_slave`), not `term.reply` - see
        // `Terminal::suspended_changed`.
        if let Some(report) = self.term.suspended_changed(suspended) {
            self.queue_to_pty(report);
        }
        if suspended {
            // Free every released buffer (their `Drop` munmaps). In-use buffers
            // stay: the compositor typically holds the attached buffer for the
            // whole hidden period (workspace previews) and releases it on the
            // next attach; `wl_buffer::Release` reaps one that comes back early.
            self.present.buffers.retain(|b| b.in_use);
            // A hidden surface may never fire its pending frame callback, which
            // would hold the present gate shut forever on resume. Drop the
            // marker; the `Done` handler skips the orphaned callback by id.
            self.present.frame_callback = None;
            // Quiesce the text blink timer (it re-arms from the next `present`
            // that paints a blinking cell), forcing its phase visible so the
            // resume repaint cannot show hidden SGR-5 text for up to a
            // half-period. The cursor blink runs on as it does in foot, whose
            // `term_cursor_blink_update` arms and disarms it on the enable and
            // the visual focus alone, with no hand in the suspended state.
            self.timers.blink.stop();
        } else {
            // A safety net rather than a requirement: a fresh buffer starts
            // "very old" (full repaint) and a surviving released buffer still
            // holds the last presented frame with the grid's accumulated dirty
            // flags pending, so a plain dirty present would also render
            // correctly. `dirty` itself is set by the resume configure
            // (`xdg_surface::Configure`).
            self.present.force_full = true;
        }
    }
}

/// Reusable per-frame buffers for the present path, hoisted out of
/// [`compose_frame`]
/// the way [`render::RenderScratch`] is out of the paint pass - but not on the
/// same grounds. `RenderScratch` mirrors a lifetime foot has: `buf->dirty[]`
/// survives a buffer's trip through the reuse chain, cleared rather than fini'd
/// (shm.c). That region is Hypothesis's `buffers[idx].dirty`, not anything held here;
/// everything here answers to something foot builds fresh - the local region in
/// `reapply_old_damage`, the `scroll_damage` list it frees each frame, and the
/// rect arrays pixman allocates inside a region op.
///
/// foot can afford that: a `pixman_region32_t` keeps one rect inline (`data ==
/// NULL`) and its ops allocate only once a result outgrows a single box, so the
/// usual frame - one run of full rows, no scroll damage - costs it nothing. A
/// region here is a `Vec<BoxI>`, which heaps from the first box, the same trade
/// `RegionScratch` documents on the selection side. This buys it back.
///
/// Each buffer is cleared and refilled per frame; capacities are reclaimed to
/// the grid on resize ([`PresentScratch::resize`]) rather than kept as a
/// process-lifetime high-water mark.
#[derive(Default)]
struct PresentScratch {
    /// This frame's scroll spans, drained from the terminal
    /// ([`Terminal::take_scroll_damage_into`]).
    scrolls: Vec<crate::terminal::ScrollDamage>,
    /// Rows whose every cell is dirty, as `[start_row, end_row)` intervals
    /// ([`Terminal::scan_full_dirty_rows`]).
    full_rows: Vec<(i32, i32)>,
    /// The cells of the last frame's damage in each screen row, a count per row
    /// ([`copied_cells`]): what the copy brings into a row it keeps.
    copied: Vec<u32>,
    /// The rows of `full_rows` left out of the copy: those the paint would leave
    /// too few cells of to be worth what the copy brings into them
    /// (`PaintedCells::settle_rows`).
    left_out: Vec<(i32, i32)>,
    /// `left_out` as content-width pixel bands ([`full_row_holes`]).
    holes: Vec<BoxI>,
    /// The last frame's damage minus `holes`: what the age-1 reconcile copies.
    /// A separate buffer because neither operand of the subtraction can double
    /// as its destination - both are borrowed across the walk.
    reduced: Vec<BoxI>,
    /// [`coalesce_rects`](region::coalesce_rects)'s sorted box list and
    /// per-region box buffers.
    coalesce: CoalesceScratch,
}

impl PresentScratch {
    /// Reclaim/right-size to a `rows`x`cols` grid, the same policy as
    /// [`render::RenderScratch::resize`]: release the capacity a larger window
    /// left behind and re-reserve a grid-derived baseline, so idle memory
    /// follows the current window size.
    fn resize(&mut self, rows: i32, cols: i32) {
        debug_assert!(rows >= 1 && cols >= 1);
        let rows = rows as usize;
        let cols = cols as usize;
        // At most one full-row interval per row, and one hole band per interval.
        self.full_rows = Vec::with_capacity(rows);
        self.left_out = Vec::with_capacity(rows);
        // One count per row, so this one is a fit, not a baseline.
        self.copied = Vec::with_capacity(rows);
        self.holes = Vec::with_capacity(rows);
        // The rest hold damage boxes, so they take the renderer's own baseline
        // (`RenderScratch::resize`): a row's run-rects plus the scroll rects. For
        // `reduced` that is a floor rather than a ceiling - a hole biting into the
        // middle of a band leaves the spans either side of it, so the remainder
        // can outgrow the minuend.
        let boxes = rows + cols;
        self.reduced = Vec::with_capacity(boxes);
        self.coalesce.resize(boxes);
        // NOTE: how many scroll spans a frame carries follows what the
        // application did, not how big the window is - so no baseline, just let
        // it go and regrow. `Terminal::resize` drops the terminal's half of the
        // pair in the same relayout; `take_scroll_damage_into` swaps the two, so
        // releasing this one alone would just take the retained buffer back.
        self.scrolls = Vec::new();
    }
}

/// The buffer geometry a frame is composed against: the buffer's size, and the
/// grid's cell box and origin within it. One `Copy` value, so [`compose_frame`]
/// takes it the way it takes a slice rather than as seven integers read off
/// [`Layout`] - which holds the Wayland outputs, so cannot leave this layer or
/// reach a test.
#[derive(Clone, Copy)]
struct FrameGeom {
    width: i32,
    height: i32,
    cols: i32,
    rows: i32,
    cell_w: i32,
    cell_h: i32,
    /// Grid origin within the buffer: non-zero only for a centred maximized /
    /// fullscreen window (foot's `term->margins.left`/`top`). Every painted
    /// rect, scroll move and damage box is offset by it.
    margin_x: i32,
    margin_y: i32,
}

impl From<&Layout> for FrameGeom {
    fn from(layout: &Layout) -> Self {
        Self {
            width: layout.width,
            height: layout.height,
            cols: layout.cols,
            rows: layout.rows,
            cell_w: layout.cell_w,
            cell_h: layout.cell_h,
            margin_x: layout.margin_x,
            margin_y: layout.margin_y,
        }
    }
}

/// The per-frame visibility inputs the paint pass reads off the window: whether
/// it is focused, which phase each blink timer is in, and whether the visual
/// bell flash is on. Read together by [`present`] and handed to
/// [`compose_frame`] as one value, so a test drives the same paint from the
/// same inputs.
#[derive(Clone, Copy)]
struct FramePhase {
    focused: bool,
    blink_on: bool,
    cursor_blink_on: bool,
    flash_on: bool,
}

/// What the target buffer holds coming into a frame, relative to the last
/// presented one: foot's `buffer.age` and `last_buf` pair as the pool resolves
/// it, so [`compose_frame`] takes the restore source rather than an age to
/// re-derive it from. An integer age beside an optional previous frame could
/// name the one state the pool rules out - a previous frame at age 0, which is
/// the target itself, so the copy would alias - and a variant per case cannot.
#[derive(Clone, Copy)]
enum Restore<'a> {
    /// No usable last presented frame (the first frame, or the last one was
    /// another size): the frame is painted in full.
    None,
    /// Age 0: the target *is* the last presented frame; nothing to bring over.
    InPlace,
    /// Age 1: bring over the rects the last frame painted (`dirty`, foot's
    /// `old->dirty[0]`), minus the rows this frame repaints in full.
    Rects { pixels: &'a [u8], dirty: &'a [BoxI] },
    /// Older: too stale to reconcile rect-wise; bring the last frame over whole.
    Whole { pixels: &'a [u8] },
}

impl Presenter {
    /// Where the buffer with this serial is, if the pool still holds it. Every
    /// identity kept outside the pool ([`Self::last_present`], [`Preapplied`])
    /// is looked up rather than trusted: a buffer can go between one use of it
    /// and the next, a suspend freeing every released buffer and a resize the
    /// wrong-sized ones.
    ///
    /// Serials rather than `wl_buffer` ids because an SHM scroll re-creates the
    /// protocol object ([`Self::instantiate_offset`]); an id would go stale
    /// there, and - since a miss reads as "the buffer went" - would silently
    /// cost the next frame a full repaint instead of faulting.
    fn index_of(&self, serial: u64) -> Option<usize> {
        self.buffers.iter().position(|b| b.serial == serial)
    }

    /// The same, for the one identity that arrives as a protocol object: a
    /// `wl_buffer::Release` names the buffer the compositor is done with.
    fn index_of_wl(&self, id: &ObjectId) -> Option<usize> {
        self.buffers.iter().position(|b| b.buffer.id() == *id)
    }

    /// Re-create the `wl_buffer` over the window's new position and release the
    /// pages it walked past - foot's `instantiate_offset` plus the trim around
    /// it in `shm_scroll_forward` / `shm_scroll_reverse` (shm.c).
    ///
    /// foot does this inside each scroll; here it waits until the frame is
    /// composed, so a frame that replayed several scroll spans pays one
    /// re-creation rather than one per span. Nothing observes the buffer in
    /// between: it is attached after this, and the window it names is the one
    /// the frame just painted.
    ///
    /// No pool identity moves with it. The `wl_buffer` is a fresh protocol
    /// object with a fresh id, which is exactly why the pool keys on
    /// [`PoolBuffer::serial`] instead (see [`Self::index_of`]).
    fn instantiate_offset(&mut self, idx: usize, offset: usize, qh: &QueueHandle<State>) {
        let buf = &mut self.buffers[idx];
        let was = buf.pixels.offset;
        if was == offset {
            return;
        }
        let (start, len) = vacated_range(was, offset, buf.pixels.len);
        buf.pixels.pool.punch_hole(start, len);

        buf.buffer.destroy();
        let moved = buf.pixels.at_offset(offset);
        buf.pixels = Arc::new(moved);
        buf.buffer = buf.pool.create_buffer(
            offset as i32,
            buf.width,
            buf.height,
            buf.width * 4,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
    }

    /// Where the last presented frame is, foot's `render.last_buf`.
    fn last_present_index(&self) -> Option<usize> {
        self.last_present.and_then(|serial| self.index_of(serial))
    }

    /// Count how stale the target came back and, past a run of
    /// [`IMMEDIATE_RELEASE_FRAMES`] stale ones, latch the pre-apply on: foot's
    /// `frames_since_last_immediate_release` and the branch it sits in
    /// (`grid_render`). `can_preapply` is foot's `workers.count > 0`.
    ///
    /// A stale target means the compositor held onto the buffer we presented
    /// last, so the frame has to bring this one up to date before it can paint -
    /// which is the copy the pre-apply moves off the frame path (see
    /// [`Preapply`]).
    ///
    /// Latched, never cleared, and nothing counted once it is on. The frames it
    /// works on come back fresh; the ones it cannot help with still come back
    /// stale (a compositor that moves on to holding two buffers releases them at
    /// age 2, which `post_preapply` will not take) and counting those would only
    /// be measuring toward a decision already taken. foot spells that guard into
    /// each branch that touches the counter; hoisting it is the same condition,
    /// and it keeps the count from running for the window's lifetime.
    fn note_target_age(&mut self, age: TargetAge, can_preapply: bool) {
        if self.preapply {
            return;
        }
        match age {
            // Nothing to be stale against; foot counts this branch neither way.
            TargetAge::NoLastFrame => {}
            TargetAge::Fresh => self.frames_since_immediate_release = 0,
            TargetAge::Stale => {
                self.frames_since_immediate_release += 1;
                if self.frames_since_immediate_release <= IMMEDIATE_RELEASE_FRAMES {
                    return;
                }
                if can_preapply {
                    self.preapply = true;
                } else if !self.warned_slow_release {
                    // Only reachable with the render threads turned off
                    // (`render_workers: Some(0)`), which is what leaves the copy
                    // in the frame with nowhere else to put it.
                    self.warned_slow_release = true;
                    eprintln!(
                        "hypothesis: compositor is not releasing buffers immediately; \
                         expect lower rendering performance"
                    );
                }
            }
        }
    }

    /// What the acquired target `idx` holds relative to the last presented
    /// frame, with the target's pixels and `dirty` list lent to compose into.
    /// A last frame of another size is no use, so counts as none.
    ///
    /// This is also where foot decides to start pre-applying frame damage on a
    /// render thread, off the same branch: a target that comes back stale means
    /// the compositor did not release the last frame's buffer in time to reuse
    /// it, and enough of those in a row is what turns the pre-apply on.
    /// `can_preapply` is foot's `workers.count > 0` half of that test.
    fn frame_target(
        &mut self,
        idx: usize,
        width: i32,
        height: i32,
        can_preapply: bool,
    ) -> (Restore<'_>, Target<'_>, &mut Vec<BoxI>) {
        let last = self
            .last_present_index()
            .filter(|&i| (self.buffers[i].width, self.buffers[i].height) == (width, height));
        let age = self.buffers[idx].age; // staleness before this present
        // The arms below are foot's chain, so each says which of its three it is
        // before it goes on to build the restore - one decision, not two that
        // have to agree.
        let (restore, dst) = match last {
            Some(last_idx) if age != 0 => {
                self.note_target_age(TargetAge::Stale, can_preapply);
                let [src, dst] = self
                    .buffers
                    .get_disjoint_mut([last_idx, idx])
                    .expect("only an age-0 target can be the last presented buffer");
                let restore = if age == 1 {
                    Restore::Rects {
                        pixels: src.as_slice(),
                        dirty: &src.dirty,
                    }
                } else {
                    Restore::Whole {
                        pixels: src.as_slice(),
                    }
                };
                (restore, dst)
            }
            // Nothing to bring over: no last frame, or the target is it.
            // `acquire_buffer` can hand back the very buffer that was presented
            // last, once the compositor has released it. That case is exactly
            // the age-0 one: `age_other_buffers` ages only the buffers it is not
            // presenting to and a present resets the target to 0, so the last
            // presented buffer is the only one with age 0 - with the pre-apply
            // the one exception, which leaves the buffer it brought up to date
            // at age 0 beside the one it copied from. The two hold the same
            // pixels by then, so either is the last frame and `InPlace` is right
            // for whichever `acquire_buffer` picked.
            last => {
                self.note_target_age(
                    if last.is_some() {
                        TargetAge::Fresh
                    } else {
                        TargetAge::NoLastFrame
                    },
                    can_preapply,
                );
                debug_assert!(last.is_none_or(|last_idx| {
                    last_idx == idx || (self.buffers[last_idx].age == 0 && self.preapply)
                }));
                let restore = last.map_or(Restore::None, |_| Restore::InPlace);
                (restore, &mut self.buffers[idx])
            }
        };
        let (pixels, dirty) = dst.target();
        (restore, pixels, dirty)
    }
}

/// Compose a frame into `target`, foot's `grid_render` adapted to a CPU
/// blitter: bring the target up to the last presented frame
/// (`reapply_old_damage`), replay scroll moves as pixel-block copies
/// (`grid_render_scroll`), paint the dirty cells (`render_cell` via the `clean`
/// bit) but those already showing what they would paint, overlay the flash, and
/// leave in `out_dirty` exactly what changed - foot's `buf->dirty[0]`, at once
/// the damage to emit and the diff a later age-1 reuse copies. Clears the dirty
/// flags as it paints. Returns whether a dirty cell blinks, painted or left as
/// it is, which the caller arms the text-blink timer on (foot's `render_cell`
/// arm).
///
/// `painted` is the record of what each cell shows ([`render::PaintedCells`]),
/// kept in step with the pixels here: sized to the grid, moved by the scroll
/// replay, and dropped by a full repaint and by the flash. WARNING: anything
/// else drawn over the cells here has to move or drop it too, or the next frame
/// leaves cells alone that no longer show what their entries say.
///
/// Everything here is plain memory: the target and the previous frame are byte
/// slices, the geometry a value. [`present`] wraps it with buffer acquisition,
/// the timer syscalls and the Wayland submission, and the incremental-render
/// test calls it on ordinary vectors - one implementation of the frame, so
/// what the test checks against a full render is the production reconcile,
/// not a copy of it. foot draws no such line (`grid_render` acquires, composes,
/// attaches and commits in one function): the operations and their order are
/// foot's, the boundary is Hypothesis's.
///
/// `force_full` carries the caller's own reasons for a full repaint (relayout /
/// scale / zoom, the flash edges); the terminal's (`render_full`) and the
/// pool's (no usable previous frame) are folded in here, so the whole decision
/// is made in one place.
#[allow(clippy::too_many_arguments)]
fn compose_frame(
    term: &mut Terminal,
    font: &Font,
    geom: FrameGeom,
    force_full: bool,
    restore: Restore<'_>,
    target: &mut Target<'_>,
    out_dirty: &mut Vec<BoxI>,
    phase: FramePhase,
    render_scratch: &mut render::RenderScratch,
    painted: &mut render::PaintedCells,
    render_workers: &mut render::Workers,
    present_scratch: &mut PresentScratch,
) -> bool {
    let FrameGeom {
        width,
        height,
        cols,
        cell_w,
        cell_h,
        margin_x,
        margin_y,
        ..
    } = geom;
    // A full repaint no longer clears the buffer: `render_margin` paints the
    // bands around the grid and `render` paints the cells inside it, and the two
    // tile the buffer only while they agree on how big the grid is. They size
    // themselves from different copies of it - the bands from this geometry, the
    // cells from the terminal's - which `relayout` writes in one pass, so they
    // cannot part. Were they to, a full repaint would leave a band of the
    // previous frame on screen in place of the background.
    debug_assert_eq!((geom.cols, geom.rows), (term.cols, term.rows));
    // The grid's own width, without the margin slivers - what both the hole
    // bands and the scrolled-block damage span.
    let content_w = cols * cell_w;

    // 1. Per-frame dirtying not implied by a cell write: the cursor cell it left
    //    + occupies, the cells whose selection highlight changed, and the
    //    neighbours of overflowing glyphs. foot's grid_render dirties only the
    //    cursor at its top (right after shm_get_buffer); it runs
    //    selection_dirty_cells and the overflowing_glyphs pre-pass AFTER
    //    reapply_old_damage and the scroll loop (render.c). hypothesis hoists all
    //    three to the top, so the reconcile scan below sees what they dirtied
    //    and foot's does not (port.rst: cosmetic-accepted).
    term.dirty_cursor();
    term.selection_dirty_cells();
    // Expand the dirty set to neighbours of cells whose glyph overflows its box
    // (foot's overflowing_glyphs pre-pass), so a changed overhang re-renders the
    // whole run and leaves no stale sliver.
    term.dirty_overflow_neighbors();

    // What each cell was last painted from, for this grid: read by the
    // reconcile below, moved by the scroll replay, and kept up by `render`,
    // which requires it sized here.
    painted.fit(geom.rows, geom.cols);

    // 2. Forced full repaint: the caller's reasons (relayout/scale/zoom, the
    //    visual-bell flash), reset/reverse-video/alt-screen (render_full), or no
    //    usable previous frame to reconcile against.
    let mut full = force_full | term.take_render_full() | matches!(restore, Restore::None);

    // This frame's scroll spans (foot's `grid->scroll_damage`): the reconcile
    // below branches on whether the frame scrolled, dropping them when every
    // cell is dirty, and step 4 replays what is left as pixel moves. Nothing
    // between here and there adds to the terminal's list.
    term.take_scroll_damage_into(&mut present_scratch.scrolls);

    // foot's reapply_old_damage scan: find the rows whose every cell is dirty,
    // and whether that is the whole viewport. Made for the age-1 reconcile, and
    // for a frame that scrolled. Read before the copy below: the rows left out
    // of it are repainted whole, and a whole-viewport repaint promotes the frame
    // to `full` (copy nothing, foot's `full_repaint_needed` early-out). Skipped
    // when already `full` - and the rows are read only after this scan, so the
    // scratch coming in with a previous frame's rows in it is harmless.
    //
    // Unlike foot, a full row is left out only when the scan of the painted-cell
    // record spares too few of its cells for what the copy brings into it
    // (`copied_cells`, `PaintedCells::settle_rows`), and the frame is promoted
    // only when every row is left out, each of them fully dirty as foot
    // requires (port.rst: render-skip-unchanged-cells). foot leaves no row out
    // when this frame scrolled (its damage region is not valid until the scroll
    // is replayed), and as the record cannot be read before the replay moves it
    // either, no row is left out here then.
    present_scratch.left_out.clear();
    // Whether a cell the scan spares blinks, reported with the paint's.
    let mut scan_blink = false;
    let scrolled = !present_scratch.scrolls.is_empty();
    if !full && (scrolled || matches!(restore, Restore::Rects { .. })) {
        let every_row = term.scan_full_dirty_rows(&mut present_scratch.full_rows);
        // Every cell dirty: the scroll's moves are moot, each cell being
        // repainted or left showing what it would paint, so drop them as foot's
        // `force_full_repaint` does, and reconcile as a frame that did not
        // scroll. That also spares the frame a record the replay would have moved
        // off what it describes: a program erasing and writing again a screen of
        // output taller than the screen (Ink, once its output passes the screen
        // height) scrolls by what does not fit, to show what it showed. Whatever
        // the restore: a target reused in place, or brought up whole, would have
        // its pixels moved off the record just the same.
        //
        // A frame like that is foot's full repaint, worth reconciling only where
        // the program wrote the screen again as it was, so it is reconciled
        // strictly (`PaintedCells::settle_rows`).
        let scroll_dropped = scrolled && every_row;
        if scroll_dropped {
            present_scratch.scrolls.clear();
        }
        // No row to leave out is the common case (typing, a cursor blink): skip
        // counting the copy, which would go unread.
        if let Restore::Rects { dirty, .. } = restore
            && present_scratch.scrolls.is_empty()
            && !present_scratch.full_rows.is_empty()
        {
            copied_cells(dirty, geom, &mut present_scratch.copied);
            scan_blink = painted.settle_rows(
                term,
                &present_scratch.full_rows,
                &present_scratch.copied,
                phase.blink_on,
                &mut present_scratch.left_out,
                scroll_dropped,
            );
            full = present_scratch.left_out[..] == [(0, geom.rows)];
        }
    }

    // 3. reapply_old_damage: bring the target up to the last presented frame,
    //    by buffer age (foot's reapply_old_damage):
    //      full  -> repaint everything + clear the background (margins)
    //      age 0 -> target already holds the last presented frame (reuse)
    //      age 1 -> copy the last frame's painted rects, minus the rows this frame
    //               repaints in full (foot subtracts them from old->dirty[0])
    //      age>1 -> copy the whole last presented frame
    // The margin background, honouring DECSCNM reverse video as foot's
    // `render_margin` does (`_bg = !term->reverse ? colors.bg : colors.fg`,
    // render.c). Both the full-repaint clear and the repaint a window move
    // forces paint it, so the rule is stated once.
    let margin_bg = if term.reverse_video {
        term.colors.fg
    } else {
        term.colors.bg
    };
    if full {
        term.mark_all_dirty();
        // Only the margins: every cell is repainted with its own background by
        // `render` below - all of them, as nothing is brought up to the last
        // frame for a cell to be left showing.
        render_margin(target.pixels(), geom, margin_bg);
        painted.forget();
    } else {
        match restore {
            // `None` was promoted to `full` above; `InPlace` has nothing to do.
            Restore::None | Restore::InPlace => {}
            Restore::Rects { pixels, dirty } => {
                // Copy the last frame's painted rects, minus the rows this frame
                // repaints in full: foot's reapply_old_damage subtracts the
                // full-dirty-row region from old->dirty[0], since copying old
                // pixels into rows the paint pass overdraws is wasted bandwidth.
                // Which rows those are was decided above: none when this frame
                // scrolled.
                let rects = if present_scratch.left_out.is_empty() {
                    dirty
                } else {
                    // The full-dirty rows become content-width hole bands (foot's
                    // `dirty` region is content-width); subtracting them from the
                    // last frame's damage leaves only what this frame won't repaint.
                    full_row_holes(
                        &present_scratch.left_out,
                        cell_h,
                        content_w,
                        margin_x,
                        margin_y,
                        &mut present_scratch.holes,
                    );
                    // A source box's pixels past the hole bands - the maximized /
                    // fractional-scale margin sliver, where no content-width hole
                    // reaches - survive the subtraction, exactly as foot's
                    // content-width subtract leaves the margins in `old->dirty[0]`.
                    region::subtract_two(
                        dirty,
                        &present_scratch.holes,
                        &mut present_scratch.reduced,
                    );
                    &present_scratch.reduced
                };
                copy_rects(target.pixels(), pixels, width, rects);
            }
            Restore::Whole { pixels } => target.pixels().copy_from_slice(pixels),
        }
    }

    // 4. Replay scroll damage, either by moving the window through its pool
    //    (foot's SHM scroll - no pixels move at all for a full-height region) or
    //    by moving the pixels through the window.
    //    Skipped on a full repaint: foot's `force_full_repaint` frees
    //    `scroll_damage` (so it never replays scroll there), and the cleared buffer
    //    is fully repainted by `render` below regardless - the moves would be
    //    wasted work over uniform background.
    let mut window_moved = false;
    if !full {
        for sd in &present_scratch.scrolls {
            // What the pixels show moves with them.
            painted.scroll(sd);
            // foot's choice, and it counts lines because lines are bytes: take
            // the window when what that has to touch - the scroll itself, plus
            // the two regions it must put back - comes to less than half the
            // screen, and the pixels otherwise (`grid_render_scroll`). Nothing
            // machine-specific in it; `shm_scroll` declines on its own if the
            // pool cannot serve.
            if sd.lines + sd.region.start + (geom.rows - sd.region.end) < geom.rows / 2
                && target.shm_scroll(geom, sd)
            {
                window_moved = true;
            } else {
                scroll_pixels(target.pixels(), width, height, cell_h, margin_y, sd);
            }
        }
        // The margins sit at fixed places in the window, so moving the window
        // carried them off: what shows through them now came from further down
        // the pool, and the rows scrolled in have never been painted at all.
        // foot repaints them for the same reason once `shm_scroll` succeeds
        // (`grid_render_scroll` -> `render_margin`).
        if window_moved {
            render_margin(target.pixels(), geom, margin_bg);
        }
    }

    // 5. Paint the dirty cells. `render` clears+refills `render_scratch.damage`
    //    (the painted-cell rects), and - like foot's `render_cell` - sets each
    //    painted cell's `clean`/`confined` bits and clears `row.dirty` in place.
    let painted_blink = scan_blink
        | render::render(
            term,
            font,
            target.pixels(),
            width,
            height,
            margin_x,
            margin_y,
            phase.focused,
            phase.blink_on,
            phase.cursor_blink_on,
            render_scratch,
            painted,
            render_workers,
        );
    if phase.flash_on {
        render::flash_overlay(target.pixels());
        // Every cell then shows a tint its entry does not describe. `present`
        // forces the frame after a flash full, which drops the record anyway;
        // dropped here as well so the record's promise is kept by the function
        // that broke it, whoever composes the next frame.
        painted.forget();
    }
    // Damage only the block whose pixels physically moved, foot's
    // `grid_render_scroll` / `grid_render_scroll_reverse` `wl_surface_damage_buffer`
    // rect (`render.c`). The erased rows are NOT damaged here: `erase_line` marked
    // them dirty, so render painted them just above and emitted their own cell
    // damage. `dst_row` is the moved block's destination, matching `scroll_pixels`:
    // a forward scroll lands content at the region top, a reverse scroll `lines`
    // rows down. A region scrolled out whole (`lines >= rows`) moved nothing - its
    // cells cover it (foot's `lines >= region_size` early-out). Appended to the
    // painted rects render just produced; `coalesce_rects` rejoins the moved block
    // with the adjacent erased-row rects, as foot's `pixman_region32_union_rect`
    // into `buf->dirty[0]` does.
    //
    // NOTE: foot gives that union the *full* buffer width, where the
    // `wl_surface_damage_buffer` beside it uses the content width - its memmove
    // moves whole strides, as `scroll_pixels` does, so the margin slivers shift
    // too. One list serves both purposes here, so content width it is
    // (port.rst: cosmetic-accepted).
    if !full {
        for sd in &present_scratch.scrolls {
            let region_rows = sd.region.end - sd.region.start;
            if sd.lines >= region_rows {
                continue;
            }
            let dst_row = if sd.reverse {
                sd.region.start + sd.lines
            } else {
                sd.region.start
            };
            let y = margin_y + dst_row * cell_h;
            let h = (region_rows - sd.lines) * cell_h;
            render_scratch.damage.push(BoxI {
                x1: margin_x,
                y1: y,
                x2: margin_x + content_w,
                y2: y + h,
            });
        }
        // The margins repainted after a window move changed too, so they are
        // damage like anything else - both to the compositor and to the next
        // age-1 restore, which copies this list. foot unions the same bands into
        // `buf->dirty[0]` from `render_margin`. Pushed here rather than beside
        // the repaint because `render` rewrites this list as it paints.
        if window_moved {
            render_scratch.damage.extend(
                margin_bands(geom)
                    .into_iter()
                    .filter(|b| b.x2 > b.x1 && b.y2 > b.y1),
            );
        }
    }

    // 6. The damage. A full repaint damages the whole surface; otherwise the
    //    scroll regions + the cells we painted (what actually changed on screen),
    //    coalesced. `out_dirty` is rewritten, never appended to.
    if full {
        // NOTE: a full repaint damages the whole surface as a single box. This is
        // NOT a missed optimization to emit `render`'s per-cell rects instead.
        // foot's full-repaint path (`force_full_repaint` -> `term_damage_view`)
        // marks every row AND every cell dirty, so `render_row` emits damage over
        // every cell and `render_margin` damages the margin slivers: foot's
        // emitted damage covers the whole surface too, just as many boxes. Here
        // `full` always implies `mark_all_dirty` + `render_margin`, so every
        // pixel genuinely changed - each cell by its paint, the slivers by the
        // margin fill - and the per-cell box set would union back to the whole
        // surface anyway. One box is correct and cheaper than N. Leave as-is.
        out_dirty.clear();
        out_dirty.push(BoxI {
            x1: 0,
            y1: 0,
            x2: width,
            y2: height,
        });
    } else {
        region::coalesce_rects(
            &render_scratch.damage,
            &mut present_scratch.coalesce,
            out_dirty,
        );
    }
    painted_blink
}

/// Present a frame: acquire a retained shm buffer, [`compose_frame`] into it
/// against the last presented one, arm the blink timers, and hand it to the
/// compositor. The pool and protocol half of foot's `grid_render`; everything
/// that touches pixels is in `compose_frame`.
fn present(state: &mut State, qh: &QueueHandle<State>) -> Result<(), BoxError> {
    let geom = FrameGeom::from(&state.layout);

    // The full-repaint reasons this side owns: relayout/scale/zoom (`force_full`,
    // cleared as it is read) and the visual-bell flash, which tints every pixel,
    // both while on and on the frame it turns off. The terminal's own reason and
    // the pool's are folded in by `compose_frame`. `|` rather than `||`: both
    // flags are updated whatever the outcome.
    let flash_on = state.timers.flash_on;
    let force_full = std::mem::take(&mut state.present.force_full)
        | flash_on
        | std::mem::replace(&mut state.present.flash_was_on, flash_on);
    let phase = FramePhase {
        focused: state.kbd_focus,
        blink_on: state.timers.blink.on,
        cursor_blink_on: state.timers.cursor_blink.on,
        flash_on,
    };

    // A render thread may have been bringing a released buffer up to the last
    // frame since the last present (see `Preapply`). Collect it before the pool
    // hands out - or drops - anything it holds: foot's
    // `render_wait_for_preapply_damage` at the top of `grid_render`.
    state.collect_preapply();

    // Acquire the target buffer - foot's `shm_get_buffer` at the top of
    // `grid_render`, ahead of the dirty pre-passes as there.
    let idx = state.acquire_buffer(qh, geom.width, geom.height)?;

    let State {
        present,
        term,
        font,
        render_scratch,
        painted,
        render_workers,
        present_scratch,
        timers,
        surface,
        ..
    } = state;
    // The emitted rects go straight into the target's `dirty` (reusing its
    // allocation) - the diff a future age-1 reuse copies.
    let (restore, mut target, out_dirty) =
        present.frame_target(idx, geom.width, geom.height, render_workers.count() > 0);
    let painted_blink = compose_frame(
        term,
        font,
        geom,
        force_full,
        restore,
        &mut target,
        out_dirty,
        phase,
        render_scratch,
        painted,
        render_workers,
        present_scratch,
    );
    // Where the window ended up: unchanged unless a scroll moved it through the
    // pool, in which case the `wl_buffer` handed over below has to describe the
    // new place.
    let window_offset = target.offset;
    present.instantiate_offset(idx, window_offset, qh);

    // Arm the text blink timer lazily when this frame painted a blinking cell
    // (foot's `render_cell` arm); its tick self-disarms once no such cell is
    // left - see [`Blink::arm_if_idle`] for why arming never disarms. The
    // cursor blink is not a frame's to arm: `cursor_blink_update` runs it off
    // the enable and the visual focus, as foot's `term_cursor_blink_update`.
    if painted_blink {
        timers.blink.arm_if_idle(BLINK_INTERVAL_MS);
    }

    // Attach + damage + commit.
    let surface = surface.as_ref().unwrap();
    surface.attach(Some(&present.buffers[idx].buffer), 0, 0);
    // The one place the frame leaves in `wl_surface_damage_buffer`'s `(x, y, w, h)`.
    for &BoxI { x1, y1, x2, y2 } in &present.buffers[idx].dirty {
        surface.damage_buffer(x1, y1, x2 - x1, y2 - y1);
    }
    present.frame_callback = Some(surface.frame(qh, ()));
    surface.commit();

    // The dirty flags were already cleared by `render` as it painted each cell
    // (foot sets `clean`/`confined` per cell + `row->dirty=false` during the
    // render). Reset this buffer's age and note it as last presented; its
    // `dirty` rects were set above.
    present.buffers[idx].in_use = true;
    present.buffers[idx].age = 0;
    present.last_present = Some(present.buffers[idx].serial);
    Ok(())
}

/// The MIME type the `offer` event handler recorded on a data offer, which
/// stashes it in the proxy's user data. Generic over the offer type: the
/// clipboard, primary-selection and drag-and-drop offers are three unrelated
/// Wayland interfaces carrying the same note to themselves.
fn offer_mime<T: Proxy>(offer: &T) -> OfferMime {
    offer
        .data::<std::sync::Mutex<OfferMime>>()
        .map(|m| *m.lock().unwrap())
        .unwrap_or_default()
}

/// Fill the area outside the cell grid with the default background: foot's
/// `render_margin` (render.c), which a full repaint runs in place of clearing
/// the buffer. The grid is painted cell by cell afterwards, every cell with its
/// own background, so a whole-buffer clear would write those pixels twice; the
/// four bands around it - the top and bottom across the full width, the left
/// and right beside the cell rows - are all the clear contributes. On a 4K
/// buffer that is the difference between a fill of a few thousand pixels and
/// one of eight million, on every resize, alt-screen switch, reset and flash.
///
/// The grid fits the buffer: `compose_frame` asserts it against the terminal's
/// own size and `fill_rect` asserts each band against the buffer. A grid that
/// did not would size the right and bottom bands negative, which `fill_rect`
/// carries no run-time guard against - the right band would ask it for a slice
/// of `usize::MAX` pixels and panic.
/// The four bands outside the grid, in buffer coordinates - the rectangles
/// foot's `render_margin` fills.
///
/// One definition because two callers have to agree on it: the paint, and the
/// damage a frame emits for the margins after a window move repaints them. Were
/// they to drift apart, the margin would be repainted and not reported (leaving
/// the compositor showing the old one) or reported and not repainted.
fn margin_bands(geom: FrameGeom) -> [BoxI; 4] {
    let FrameGeom {
        width,
        height,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x,
        margin_y,
    } = geom;
    let content_h = rows * cell_h;
    // Where the right and bottom bands begin (foot's `rmargin` / `bmargin`).
    let rmargin = margin_x + cols * cell_w;
    let bmargin = margin_y + content_h;
    [
        BoxI::from_xywh(0, 0, width, margin_y),
        BoxI::from_xywh(0, bmargin, width, height - bmargin),
        BoxI::from_xywh(0, margin_y, margin_x, content_h),
        BoxI::from_xywh(rmargin, margin_y, width - rmargin, content_h),
    ]
}

fn render_margin(buf: &mut [u8], geom: FrameGeom, color: u32) {
    let px = render::argb_pixel(color);
    let pixels = buf.as_chunks_mut::<4>().0;
    for band in margin_bands(geom) {
        render::fill_rect(pixels, geom.width, band, px);
    }
}

/// Convert full-dirty row intervals into content-width pixel hole rectangles for
/// the age-1 subtraction, mirroring how foot's `reapply_old_damage` builds its
/// content-width `dirty` band region. `rows` are ascending `[start_row, end_row)`
/// intervals (the rows left out of the copy, of those
/// `Terminal::scan_full_dirty_rows` finds); `cell_h` is the cell height and
/// `content_w` the grid width (`cols * cell_w`) - foot writes that as
/// `width - margins.left - margins.right`, the same number, since its right
/// margin is whatever the left one leaves of the padding. `out` is cleared
/// first, as everywhere else on this path, so one buffer serves every frame.
fn full_row_holes(
    rows: &[(i32, i32)],
    cell_h: i32,
    content_w: i32,
    margin_x: i32,
    margin_y: i32,
    out: &mut Vec<BoxI>,
) {
    out.clear();
    out.extend(rows.iter().map(|&(r0, r1)| BoxI {
        x1: margin_x,
        y1: margin_y + r0 * cell_h,
        x2: margin_x + content_w,
        y2: margin_y + r1 * cell_h,
    }));
}

/// Count the cells of `dirty`, the last frame's damage, in each screen row into
/// `out` (cleared, a count per row): what the age-1 copy brings into a row it
/// keeps. A box counts the cells it touches, its share of the margins none.
fn copied_cells(dirty: &[BoxI], geom: FrameGeom, out: &mut Vec<u32>) {
    let FrameGeom {
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x,
        margin_y,
        ..
    } = geom;
    out.clear();
    out.resize(rows as usize, 0);
    // The cells from `lo` to `hi` along one axis: from the one the first edge
    // falls in to the one past the last the span covers.
    let span = |lo: i32, hi: i32, origin: i32, size: i32, count: i32| {
        let px = |p: i32| (p - origin).clamp(0, size * count);
        (px(lo) / size, (px(hi) + size - 1) / size)
    };
    for b in dirty {
        let (c0, c1) = span(b.x1, b.x2, margin_x, cell_w, cols);
        let (r0, r1) = span(b.y1, b.y2, margin_y, cell_h, rows);
        for count in &mut out[r0 as usize..r1 as usize] {
            *count += (c1 - c0) as u32;
        }
    }
}

/// Copy the given boxes from one ARGB8888 buffer to another, both `width` px
/// wide. Used by the age-1 reconcile to bring a stale target up to the last
/// presented frame by copying just what that frame painted.
///
/// Every box lands inside both buffers: they are grid-derived, the grid
/// fits the buffer (`dest_covering`), and a source of a different size demotes
/// the frame to a full repaint before reaching here.
fn copy_rects(dst: &mut [u8], src: &[u8], width: i32, rects: &[BoxI]) {
    let stride = (width * 4) as usize;
    for &BoxI { x1, y1, x2, y2 } in rects {
        debug_assert!(x1 >= 0 && y1 >= 0 && x1 < x2 && y1 < y2);
        debug_assert!(x2 as usize * 4 <= stride);
        debug_assert!(y2 as usize * stride <= src.len().min(dst.len()));
        let x0 = (x1 * 4) as usize;
        let row_bytes = ((x2 - x1) * 4) as usize;
        for row in y1..y2 {
            let off = row as usize * stride + x0;
            let end = off + row_bytes;
            dst[off..end].copy_from_slice(&src[off..end]);
        }
    }
}

/// Move a scrolled region's pixels within the buffer, foot's `grid_render_scroll`
/// (the memmove path). The scrolled-out rows are left for the cell renderer to
/// repaint (they were erased and marked dirty). `buf` is ARGB8888, `width`/
/// `height` device pixels, `cell_h` the cell height.
pub fn scroll_pixels(
    buf: &mut [u8],
    width: i32,
    height: i32,
    cell_h: i32,
    margin_y: i32,
    sd: &crate::terminal::ScrollDamage,
) {
    let region_rows = sd.region.end - sd.region.start;
    if sd.lines >= region_rows {
        return; // whole region scrolled out; nothing to move, all repainted
    }
    let stride = (width * 4) as usize;
    let move_rows = region_rows - sd.lines;
    let move_px = (move_rows * cell_h) as usize;
    let (dst_row, src_row) = if sd.reverse {
        // Scroll down: content moves toward the bottom of the region.
        (sd.region.start + sd.lines, sd.region.start)
    } else {
        // Scroll up: content moves toward the top of the region.
        (sd.region.start, sd.region.start + sd.lines)
    };
    // The grid is offset by the top margin (centred maximized/fullscreen window);
    // the scrolled band moves within the grid, so position it past that margin.
    // The side margins are uniform background, so moving the full buffer width
    // over them is harmless and avoids an extra horizontal clip.
    let dst_y = (margin_y + dst_row * cell_h) as usize;
    let src_y = (margin_y + src_row * cell_h) as usize;
    // The band cannot reach past the buffer: `compute_layout` keeps
    // `margin_y + rows * cell_h <= height` on every path, which on the
    // fractional-viewport one is what `dest_covering` exists for.
    debug_assert!(dst_y + move_px <= height as usize && src_y + move_px <= height as usize);
    // copy_within handles overlapping source/destination (memmove semantics).
    buf.copy_within(
        src_y * stride..src_y * stride + move_px * stride,
        dst_y * stride,
    );
}

/// Anonymous, writable shm-backing file via `memfd_create` (foot's approach:
/// `shm.c` uses `memfd_create(..., MFD_CLOEXEC | MFD_ALLOW_SEALING)`; Hypothesis
/// does not need sealing). An anonymous in-memory file has no path - nothing
/// to create, unlink or race against (a named temp file in the `/tmp` fallback
/// could be a pre-planted symlink). The name is only a debugging label
/// (visible in `/proc/self/fd`), not a filesystem path.
fn shm_file() -> std::io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"hypothesis-shm".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// A toplevel window icon (xdg-toplevel-icon-v1): the immutable icon object plus
/// the shm buffers backing its pixel data, kept alive together for the
/// toplevel's lifetime. The protocol forbids freeing a buffer while the icon
/// that references it lives, and the pixels must stay unmodified once attached.
struct WindowIcon {
    /// Held so the icon outlives `set_icon` (the compositor keeps the toplevel's
    /// icon even after this is destroyed, but the backing buffers must persist).
    icon: icon::XdgToplevelIconV1,
    _buffers: Vec<IconBuffer>,
}

impl Drop for WindowIcon {
    fn drop(&mut self) {
        // Destroy the icon object before the field drop frees its buffers: the
        // protocol requires every buffer to outlive the icon that references it
        // (a `no_buffer` error otherwise). Destroying the icon is allowed even
        // while a toplevel still displays it - the toplevel keeps the icon until
        // it is reset. Matters when a scale change rebuilds and replaces this.
        self.icon.destroy();
    }
}

/// One shm-backed buffer of a [`WindowIcon`], mirroring [`PoolBuffer`]'s mapping
/// ownership (own `mmap`, `destroy` + `munmap` on drop) but never reused or
/// rewritten - icon pixels are immutable once attached.
struct IconBuffer {
    buffer: wl_buffer::WlBuffer,
    /// The icon's pixels, kept mapped for the buffer's lifetime. Not shared with
    /// anything, unlike a [`PoolBuffer`]'s.
    _pixels: Pixels,
}

impl Drop for IconBuffer {
    fn drop(&mut self) {
        // The compositor's half only; the mapping goes with `_pixels`.
        self.buffer.destroy();
    }
}

/// Paint Hypothesis's procedural window icon into a `size`x`size` ARGB8888 buffer: an
/// opaque black field with a 50%-grey border, and a 75%-grey shell prompt `>_`
/// scaled to fill the field and centred (the `>` is three squares stepped into a
/// chevron, the `_` a single bar). The glyph is sized from `size` so it fills the
/// icon at any requested size rather than sitting small in a corner. Pure (no
/// Wayland), so it is unit-tested directly.
fn paint_icon(buf: &mut [u8], size: i32) {
    const BLACK: u32 = 0xff_00_00_00; // opaque black (0xAARRGGBB)
    const GREY: u32 = 0xff_bf_bf_bf; // opaque 75% grey (0xbf == 191 ~= 0.75*255), the prompt
    const BORDER: u32 = 0xff_80_80_80; // opaque 50% grey (0x80 == 128 ~= 0.5*255), the border

    // Fill the clipped rectangle (x, y, w, h) with `argb`.
    let mut fill = |x: i32, y: i32, w: i32, h: i32, argb: u32| {
        for yy in y.max(0)..(y + h).min(size) {
            for xx in x.max(0)..(x + w).min(size) {
                let off = ((yy * size + xx) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&argb.to_le_bytes());
            }
        }
    };

    fill(0, 0, size, size, BLACK); // black field

    // 50%-grey border, ~1/16 of the edge thick.
    let border = (size / 16).max(1);
    fill(0, 0, size, border, BORDER); // top
    fill(0, size - border, size, border, BORDER); // bottom
    fill(0, 0, border, size, BORDER); // left
    fill(size - border, 0, border, size, BORDER); // right

    // Shell prompt `>_`, built on a square `unit` grid: the glyph spans 5 units
    // wide (a 2-unit `>` chevron, a 1-unit gap, a 2-unit `_` bar) and 3 units
    // tall. Size the unit so the glyph fills ~3/4 of the icon. Centre it
    // horizontally, but sit it low - its bottom margin matches the side gap - so
    // the prompt rests near the baseline like a real terminal prompt.
    let unit = (size * 3 / 20).max(1);
    let glyph_w = 5 * unit;
    let glyph_h = 3 * unit;
    let x0 = (size - glyph_w) / 2;
    let y0 = size - x0 - glyph_h;
    // `>`: three squares stepping right then back, forming the chevron.
    fill(x0, y0, unit, unit, GREY);
    fill(x0 + unit, y0 + unit, unit, unit, GREY);
    fill(x0, y0 + 2 * unit, unit, unit, GREY);
    // `_`: a bar on the baseline - one square tall and two squares wide, set a
    // one-unit space to the right of the chevron.
    fill(x0 + 3 * unit, y0 + 2 * unit, 2 * unit, unit, GREY);
}

/// Allocate an shm buffer of `size`x`size` and paint the procedural icon into it.
fn icon_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    size: i32,
) -> Result<IconBuffer, BoxError> {
    let stride = size * 4;
    let len = (stride * size) as usize;
    let pixels = Pixels::map(len)?;
    // SAFETY: sole owner of the mapping here, and the buffer is not handed to
    // the compositor (which only ever reads it) until below.
    paint_icon(unsafe { pixels.as_mut_slice() }, size);

    let pool = shm.create_pool(pixels.fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, size, size, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(IconBuffer {
        buffer,
        _pixels: pixels,
    })
}

/// Record a requested icon size from an `icon_size` event into the accumulated
/// set. Sizes accumulate (deduped) rather than replacing: a compositor renders the
/// icon at several sizes simultaneously - small in the titlebar, larger in a task
/// switcher - so every size it has ever asked for is kept available at once.
/// Non-positive and duplicate sizes are ignored. Returns whether `size` was newly
/// added. Pulled out as a free function so it is unit-tested without a live
/// Wayland connection.
fn icon_size_insert(sizes: &mut Vec<i32>, size: i32) -> bool {
    if size > 0 && !sizes.contains(&size) {
        sizes.push(size);
        true
    } else {
        false
    }
}

impl State {
    /// (Re)build the procedural window icon and assign it to the toplevel, with a
    /// buffer for *every* size the compositor has requested via `icon_size`
    /// (accumulated in [`State::icon_sizes`]). The compositor may request any size,
    /// and renders several at once - small in the titlebar, larger in a task
    /// switcher - so the icon carries them all and the compositor picks per
    /// context. Driven by [`State::icon_dirty`] (raised only when the requested
    /// size set grows) and run from the main loop once the surface is
    /// `configured`. A no-op until the toplevel, manager and shm exist - or if no
    /// size was requested (the size comes from the request; there is no assumed
    /// default or ladder).
    fn update_window_icon(&mut self, qh: &QueueHandle<Self>) {
        self.icon_dirty = false;
        // Clone the proxies (cheap) so the `self.window_icon` store below doesn't
        // conflict with the immutable borrow of these fields.
        let (Some(mgr), Some(shm), Some(toplevel)) = (
            self.icon_mgr.clone(),
            self.shm.clone(),
            self.toplevel.clone(),
        ) else {
            return;
        };
        // No size requested -> nothing to size the icon by, so build nothing.
        if self.icon_sizes.is_empty() {
            return;
        }
        let icon = mgr.create_icon(qh, ());
        // One buffer per requested size; the loop below only ever skips a size
        // (non-positive, or one that fails to rasterize), never adds one.
        let mut buffers = Vec::with_capacity(self.icon_sizes.len());
        for &size in &self.icon_sizes {
            if size <= 0 {
                continue;
            }
            // Rasterise at exactly the requested size (1:1); `paint_icon` scales its
            // drawing to fill the buffer.
            match icon_buffer(&shm, qh, size) {
                Ok(b) => {
                    icon.add_buffer(&b.buffer, 1);
                    buffers.push(b);
                }
                Err(e) => eprintln!("hypothesis: window icon {size}px: {e}"),
            }
        }
        // An icon with no buffer would reset the toplevel to its default; skip.
        if buffers.is_empty() {
            icon.destroy();
            return;
        }
        mgr.set_icon(&toplevel, Some(&icon));
        self.window_icon = Some(WindowIcon {
            icon,
            _buffers: buffers,
        });
        // set_icon is double-buffered on the toplevel surface, so it applies on
        // the next commit. Rather than commit out-of-band here (which could race
        // the xdg configure handshake), mark dirty and let `present` apply it on
        // the next frame, through the usual `configured` + frame-callback gating.
        self.dirty = true;
    }
}

/// Window geometry + HiDPI scale machinery, grouped out of [`State`].
struct Layout {
    // Buffer dimensions, in *device* pixels (logical x scale).
    width: i32,
    height: i32,
    // Last logical size from the xdg configure (device px = logical x scale).
    logical_w: i32,
    logical_h: i32,
    /// Whether the compositor fixes our size (maximized/fullscreen/tiled). When
    /// set we must fill the configured size exactly -- the xdg-shell geometry has
    /// to match it -- so the buffer is *not* snapped down to whole cells (the
    /// sub-cell remainder is painted as background), down to `compute_axis`'s
    /// one-cell floor. Floating windows still snap, so the window hugs the
    /// character grid. Mirrors foot's maximized/tiled path.
    fixed_size: bool,
    /// Effective (buffer) scale in 1/120ths (see [`SCALE_UNIT`]), and the
    /// machinery to derive it from the outputs the surface is mapped on (HiDPI).
    /// `wl_output` carries an integer scale and `wl_surface.enter/leave` says
    /// which outputs we overlap; the fractional protocol (when present) supplies
    /// a fractional scale that supersedes it. A whole-integer value (120, 240,
    /// ...) uses the cheap `set_buffer_scale` path; a fractional one (e.g. 180 =
    /// 1.5x) uses the viewport path (`use_viewport`). Stored integer so all
    /// scale-driven geometry is exact integer math.
    scale_120: i32,
    /// Whether the current frame uses the viewport (fractional) path rather than
    /// the integer `set_buffer_scale` path. Set by `apply_scale` from
    /// `want_viewport`; `relayout` and `compute_layout` read it to pick the
    /// geometry math.
    use_viewport: bool,
    /// Logical (unscaled) font size: the renderer loads the font at
    /// `base_font_px x scale`. Set from `--font`, changed by Ctrl+=/Ctrl+-.
    base_font_px: f32,
    /// The configured (startup) logical font size, kept so Ctrl+0 can restore it
    /// after any zoom. Mirrors foot's `font-reset`, which reloads the configured
    /// size (`term_font_size_reset` -> `load_fonts_from_conf`).
    default_font_px: f32,
    outputs: Vec<wl_output::WlOutput>,
    output_scale: HashMap<ObjectId, i32>,
    /// Each output's current-mode size in device pixels (the monitor
    /// resolution), from `wl_output.mode`. Feeds the `CSI 15/19 t` screen reports
    /// via [`State::sync_screen_size`].
    output_px: HashMap<ObjectId, (i32, i32)>,
    /// Registry name to output object id; used to prune stale outputs on
    /// `wl_registry::GlobalRemove`.
    output_names: HashMap<u32, ObjectId>,
    surface_outputs: Vec<ObjectId>,
    cols: i32,
    rows: i32,
    cell_w: i32,
    cell_h: i32,
    /// Whether the compositor-pinned size should *centre* the grid: maximized or
    /// fullscreen, but NOT tiled. foot centres only these (``center_when`` default
    /// ``CENTER_MAXIMIZED_AND_FULLSCREEN``, ``render_resize``); a tiled or floating
    /// window leaves the sub-cell slack at the right/bottom (default ``pad`` 0).
    centered: bool,
    /// Grid origin within the buffer, in device pixels (foot's
    /// ``margins.left``/``top``). Half the sub-cell slack when ``centered``, else 0.
    margin_x: i32,
    margin_y: i32,
}

/// Pointer interaction state, grouped out of [`State`]: the cursor position
/// (cell + pixel), the currently held X button (0 = none), and the drag-select /
/// click-counting (single/double/triple) bookkeeping.
struct Pointer {
    col: i32,
    row: i32,
    px_x: i32,
    px_y: i32,
    /// The last surface-local position the compositor reported, kept so a
    /// resize can map it to a cell again (foot's `seat->mouse.x`/`y`, held in
    /// device px there).
    surface_x: f64,
    surface_y: f64,
    axis_accum: [f64; 2],
    /// High-res accumulator (value120 units, 120 = one full detent) per axis.
    /// Mirrors foot's `seat->mouse.aggregated_120`.  Populated by
    /// `AxisValue120`; flushed and reset each `Frame`.
    axis_accum_120: [i32; 2],
    // Per-axis: index 0 = vertical, 1 = horizontal.  foot uses one flag for
    // all axes (input.c `have_discrete`), so a vertical AxisDiscrete
    // suppresses horizontal continuous Axis events in the same frame.  We
    // track per-axis to avoid losing horizontal scroll on mice that have both
    // a notch wheel and a tilt axis.  Intentional divergence
    // (port.rst: axis-have-discrete).
    axis_have_discrete: [bool; 2],
    /// Pressed mouse buttons in press order. Mirrors foot's `seat->mouse.buttons`:
    /// motion uses the oldest pressed button, while release looks up the matching
    /// button and uses its stored press-time client ownership.
    buttons: Vec<MouseButtonTracker>,
    selecting: bool,
    /// The cell where the current left-button press landed, to tell a click
    /// (press+release on the same cell, no drag) from a drag-select - used to
    /// trigger OSC-8 click-to-open only on a true click.
    press_cell: (i32, i32),
    click_count: u32,
    last_button_ms: i64,
    last_released_button: i32,
}

#[derive(Clone, Copy)]
struct MouseButtonTracker {
    button: i32,
    send_to_client: bool,
    // Captured at press time so a ?1000 mode change mid-drag cannot create
    // an unmatched mouse_up or suppress a mouse_up that had a prior
    // mouse_down.  foot re-evaluates term_mouse_grabbed() independently at
    // release (input.c); we snapshot instead.  Intentional divergence
    // (port.rst: mouse-grab-release-reeval).
    grabbed: bool,
}

impl Pointer {
    fn press_button(&mut self, button: i32, send_to_client: bool, grabbed: bool) {
        // A duplicate press for a button already held can arrive when the
        // compositor drops the pointer-leave that should have ended the prior
        // press: foot observed this under GNOME (mutter), where a drag ends with no
        // pointer-leave, so the button stays tracked and the next press finds it
        // still listed. Mirror foot's `wl_pointer_button` (input.c) workaround - drop
        // the stale tracker so the new press owns that button (foot warns "multiple
        // button press events ... (compositor bug?)").
        if let Some(pos) = self.buttons.iter().position(|b| b.button == button) {
            self.buttons.remove(pos);
        }
        self.buttons.push(MouseButtonTracker {
            button,
            send_to_client,
            grabbed,
        });
    }

    fn release_button(&mut self, button: i32) -> Option<MouseButtonTracker> {
        let pos = self.buttons.iter().position(|b| b.button == button)?;
        Some(self.buttons.remove(pos))
    }

    fn primary_button(&self) -> i32 {
        self.buttons.first().map_or(0, |b| b.button)
    }

    fn primary_button_send_to_client(&self) -> bool {
        self.buttons.first().is_some_and(|b| b.send_to_client)
    }

    fn clear_buttons(&mut self) {
        self.buttons.clear();
    }

    fn reset_axes(&mut self) {
        self.axis_accum = [0.0; 2];
        self.axis_accum_120 = [0; 2];
        self.axis_have_discrete = [false; 2];
    }

    // Mirrors foot's `wl_pointer_axis` aggregation: accumulate
    // `mouse_scroll_multiplier(term, seat) * value` and emit whole lines once a
    // cell-height of travel builds up. `multiplier` is foot's
    // `mouse_scroll_multiplier` (see `scroll_multiplier`).
    fn axis_lines(&mut self, axis: usize, value: f64, cell_h: i32, multiplier: f64) -> i32 {
        self.axis_accum[axis] = value.mul_add(multiplier, self.axis_accum[axis]);
        // A zero cell height would make the threshold 0.0: the compare below lets
        // it through, the division yields an infinity, and the remainder poisons
        // `axis_accum` with a NaN for the rest of the session. `Font::load` never
        // leaves a cell shorter than a pixel (`cell_box`).
        debug_assert!(cell_h >= 1);
        let threshold = f64::from(cell_h);
        if self.axis_accum[axis].abs() < threshold {
            return 0;
        }
        let lines = (self.axis_accum[axis] / threshold) as i32;
        self.axis_accum[axis] = (lines as f64).mul_add(-threshold, self.axis_accum[axis]);
        lines
    }
}

/// Clipboard (`wl_data_device`) and primary selection
/// (`zwp_primary_selection`) objects, grouped out of [`State`]. Holds the
/// managers/devices, the latest foreign offers (paste sources when we don't own
/// the data), our active data sources (kept alive while they own a selection),
/// and the text we copied (served back when an app requests our selection).
#[derive(Default)]
struct Clipboard {
    data_device_mgr: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    primary_mgr: Option<primary_manager::ZwpPrimarySelectionDeviceManagerV1>,
    primary_device: Option<primary_device::ZwpPrimarySelectionDeviceV1>,
    clipboard_offer: Option<wl_data_offer::WlDataOffer>,
    primary_offer: Option<primary_offer::ZwpPrimarySelectionOfferV1>,
    // The in-flight drag-and-drop offer, held between `wl_data_device` enter and
    // drop (foot's `clipboard.data_offer` for a DnD). Distinct from the selection
    // offers above: it is delivered by the enter event, not selection.
    dnd_offer: Option<wl_data_offer::WlDataOffer>,
    // Whether we accepted `dnd_offer` (over the grid with a usable MIME). Mirrors
    // foot's `clipboard.window` gate: only an accepted offer is read on drop.
    dnd_accepted: bool,
    clipboard_source: Option<wl_data_source::WlDataSource>,
    primary_source: Option<primary_source::ZwpPrimarySelectionSourceV1>,
    clipboard_text: Option<String>,
    primary_text: Option<String>,
}

/// One blink: the timer that drives it, the phase it is in, and whether that
/// timer is running. foot groups the same three per blink - `struct { state;
/// fd; } blink` and the `cursor_blink` beside it on `struct terminal` - and
/// holding them together here is what keeps a change to blink bookkeeping from
/// having to be made twice.
struct Blink {
    timer: TimerFd,
    /// Whether the blinking thing is in its visible phase.
    on: bool,
}

impl Blink {
    /// A stopped blink in its visible phase, which is where foot starts both.
    fn new(timer: TimerFd) -> Self {
        Self { timer, on: true }
    }

    /// Stop blinking and leave the phase visible. For the text blink this is
    /// foot's `fdm_blink` self-disarm (`blink.state = BLINK_ON`, then `fdm_del`
    /// of `blink.fd`), which `term_reset`'s hard tail writes out a second time.
    /// For the cursor it is `cursor_blink_disarm_timer`: the `fdm_del` and
    /// `fd = -1`, then the phase put back to `CURSOR_BLINK_ON` - a cursor that
    /// doesn't blink is always drawn - with a `cursor_refresh` when that
    /// changed it, which is the caller's (`cursor_blink_update`).
    ///
    /// The phase goes back unconditionally, the timer's own `disarm` skipping
    /// the `timerfd_settime` when it is already down. That pairs with
    /// [`tick`](Self::tick) ignoring a tick that arrives after a disarm: between
    /// them, a stopped blink is always in its visible phase.
    fn stop(&mut self) {
        self.timer.disarm();
        self.on = true;
    }

    /// Start the text blink at `rate_ms` unless it already is - the lazy arm
    /// `present` makes off a frame that painted a blinking cell, foot's from
    /// `render_cell`. Arming never disarms: a frame that paints no blinking
    /// cell must not stop a still-blinking screen. Whatever phase a stopped
    /// blink was left in is the visible one, so it starts there.
    fn arm_if_idle(&mut self, rate_ms: i32) {
        if !self.timer.armed {
            self.timer.arm_ms(rate_ms, rate_ms);
        }
    }

    /// Force the visible phase and start the interval over: the
    /// `state = CURSOR_BLINK_ON` and `cursor_blink_rearm_timer` pair, which
    /// foot writes twice over, under opposite gates its callers keep - the
    /// arming half of `term_cursor_blink_update` on a timer that is down, and
    /// the "prevent blinking while typing" of `fdm_ptmx` on one that is up.
    fn start(&mut self, rate_ms: i32) {
        self.on = true;
        self.timer.arm_ms(rate_ms, rate_ms);
    }

    /// Flip the phase for a tick, having drained the timer that woke us.
    /// `false` for a tick that has nothing to flip.
    ///
    /// A tick can arrive with the timer already stopped: `poll` reports every
    /// ready fd of one wait at once, and the Wayland events are dispatched
    /// first, so a suspend that stops both blinks lands ahead of a tick that
    /// was ready in the same snapshot. The blink is stopped and its phase
    /// already visible by then, so flipping would put it back to invisible with
    /// nothing running to bring it back.
    fn tick(&mut self) -> bool {
        if !self.timer.drain() {
            return false;
        }
        self.on = !self.on;
        true
    }
}

/// Timers and their associated state, grouped out of [`State`]. Each `*_timer`
/// is a [`TimerFd`] polled in the main loop; the flags track what each drives.
struct Timers {
    // Key repeat (driven by `repeat_timer`).
    repeat_timer: TimerFd,
    repeat_rate: i32,  // keys/second (0 = disabled)
    repeat_delay: i32, // milliseconds before repeat starts
    repeat_key: u32,   // Wayland keycode currently repeating (0 = none)

    // Text blink (SGR 5).
    blink: Blink,

    // Cursor blink, on its own timer with its own phase and rate, so a blinking
    // cursor need not be in lockstep with blinking text - as foot keeps them.
    cursor_blink: Blink,

    // Visual bell: a brief screen flash (driven by a one-shot `flash_timer`).
    flash_timer: TimerFd,
    flash_on: bool,

    // Synchronized output: while the terminal has it enabled, frames are held.
    // `sync_timer` is a one-shot safety net that force-releases the hold if the
    // application never ends the update.
    sync_timer: TimerFd,

    // Delayed render (foot's `delayed_render_timer`): a small debounce that
    // coalesces a multi-write client update into one frame, avoiding an
    // intermediate-state flicker frame when the renderer is idle. `render_lower`
    // is restarted on every PTY read (the quiet-period debounce); `render_upper`
    // is a one-shot cap so a continuous stream still renders, reset only when a
    // frame is presented. A frame is presented when either fires.
    render_lower: TimerFd,
    render_upper: TimerFd,

    // Interactive-resize settle (foot's `resize_timeout_fd`): a one-shot re-armed
    // on every configure of a drag, so it fires only once the drag pauses. That
    // is when the child is told its new size and the pre-drag grid goes back.
    // foot creates and destroys the timerfd around a drag; Hypothesis keeps it with
    // the rest, armed or not.
    resize_timer: TimerFd,
}

impl Timers {
    /// Cancel a pending delayed-render debounce: disarm the quiet-period and cap
    /// timers. Every path that renders, or that suppresses rendering, comes
    /// through here - foot resets its cap only when it renders (`fdm_ptmx`), so
    /// leaving one armed would fire a redundant follow-up present.
    fn cancel_render_debounce(&mut self) {
        self.render_lower.disarm();
        self.render_upper.disarm();
    }
}

/// Framebuffer / present-pipeline state: the reusable shm buffers plus the
/// bookkeeping `present()` uses to throttle and reconcile frames (foot keeps the
/// equivalent on `struct wl_window` / `term->render`).
struct Presenter {
    /// Pending frame callback: while `Some`, a frame is in flight and we defer
    /// presenting (throttling to the compositor's pace). Cleared when the
    /// callback fires. Mirrors foot's `window->frame_callback`.
    frame_callback: Option<wl_callback::WlCallback>,
    /// Reusable memory-mapped shm buffers, each retaining its last rendered
    /// pixels. `present` paints only the dirty cells directly into a free one
    /// (foot-style retained buffers), reconciling it against the last presented
    /// frame first (`reapply_old_damage`). Freed for reuse on `wl_buffer::Release`,
    /// which is also where that reconcile may be started early, on a render
    /// thread (see [`Preapply`]).
    /// Avoids per-frame `ftruncate`/`write`/`create_pool` syscalls.
    buffers: Vec<PoolBuffer>,
    /// The buffer holding the last presented frame (foot's `render.last_buf`),
    /// identified by object id. `present` reconciles the target buffer against
    /// it (a no-op copy when the same buffer is reused in place). A finished
    /// pre-apply moves it to the buffer it brought up to date, as foot's worker
    /// does (`last_buf = buf`).
    last_present: Option<u64>,
    /// Source of [`PoolBuffer::serial`]: bumped per buffer created, so a serial
    /// is never reused within a run.
    next_serial: u64,
    /// Flash state at the last present, to detect the visual bell turning off
    /// (the flash tints the whole buffer, so its edges force a full repaint).
    flash_was_on: bool,
    /// One-shot "repaint everything next present" flag (relayout / scale / zoom).
    force_full: bool,
    /// Whether a released buffer is brought up to the last presented frame on a
    /// render thread, as soon as the compositor hands it back, rather than in
    /// the frame that reuses it: foot's `render.preapply_last_frame_damage`.
    /// Latched on for good by [`Presenter::frame_target`] once the compositor
    /// has held buffers for [`IMMEDIATE_RELEASE_FRAMES`] frames running.
    preapply: bool,
    /// Frames in a row whose target came back stale - foot's
    /// `render.frames_since_last_immediate_release`, which is what latches
    /// `preapply` above.
    frames_since_immediate_release: u32,
    /// The buffers a posted pre-apply named, `Some` from the post until
    /// [`State::collect_preapply`] takes it. The job itself is on the pool.
    posted_preapply: Option<Preapplied>,
    /// Whether the "compositor is holding buffers" warning has been printed, so
    /// it is printed once: foot's function-static `have_warned`.
    warned_slow_release: bool,
}

/// The two buffers a posted pre-apply names, for the bookkeeping the main thread
/// applies when it collects the job.
///
/// foot's worker does that itself at the end of the `-3` case (`buf->age = 0`,
/// `shm_unref(last_buf)`, `last_buf = buf`); a render thread here has no pool in
/// hand, so it copies the pixels and nothing else.
struct Preapplied {
    /// The just-released buffer being brought up to date, foot's `buf`.
    dst: u64,
    /// The last presented frame it is being brought up to, foot's `last_buf`.
    src: u64,
}

/// Frames in a row whose target came back stale before the pre-apply is turned
/// on: foot's `frames_since_last_immediate_release > 10` (render.c).
const IMMEDIATE_RELEASE_FRAMES: u32 = 10;

/// How stale the target buffer came back, which is what decides whether the
/// pre-apply is worth turning on ([`Presenter::note_target_age`]).
///
/// foot's three-way chain at the top of `grid_render`, in the order it tests it.
/// The first is not "fresh": a frame with no last frame to be stale against
/// counts neither way.
#[derive(Clone, Copy)]
enum TargetAge {
    /// No usable last presented frame - foot's `force_full_repaint` branch.
    NoLastFrame,
    /// The compositor handed the last frame's buffer straight back (foot's
    /// `buf->age == 0`), so there is nothing to bring over.
    Fresh,
    /// It is still holding that buffer, so the frame has to reconcile against it
    /// first (foot's `buf->age > 0`).
    Stale,
}

/// A just-released buffer being brought up to the last presented frame on a
/// render thread: foot's `-3` worker job (`render_worker_thread`), posted by
/// `render_buffer_release_callback`.
///
/// What it buys is latency, not work: the copy happens either way, but doing it
/// when the compositor hands the buffer back takes it off the path between the
/// frame callback and the commit, which is the part a compositor times its
/// deadline against. It is worth doing only when the compositor holds buffers in
/// the first place - a compositor that releases immediately hands back the
/// buffer that is already the last frame, and there is nothing to copy.
///
/// It holds the two mappings rather than the pool's buffers, so the pool can
/// drop either while it runs (see [`Pixels`]).
struct Preapply {
    /// Where the pixels go: the released buffer, which held the frame before the
    /// last one (foot only posts an age-1 buffer, and so does this).
    dst: Arc<Pixels>,
    /// Where they come from: the last presented frame.
    src: Arc<Pixels>,
    /// The rects the last frame painted, foot's `last_buf->dirty[0]`. An age-1
    /// buffer differs from the last frame in exactly those, so copying them
    /// makes it the last frame outright.
    ///
    /// foot's worker re-tests `buf->age` and copies the whole frame for anything
    /// older, which cannot happen: its caller has already returned unless the
    /// age is 1. Only the branch that runs is ported.
    rects: Vec<BoxI>,
    /// Both buffers' width, their common stride (the sizes are checked equal
    /// before the job is posted, as foot checks them).
    width: i32,
}

impl render::Task for Preapply {
    fn run(self: Box<Self>) {
        // SAFETY: nothing else reads or writes `dst` while this job is
        // outstanding. It is a released buffer, so the compositor is not reading
        // it; the pool will not hand it out again until `present` has collected
        // this job (`State::collect_preapply`), which it does before it acquires
        // a target. `src` is only read, here and wherever else it is held.
        let dst = unsafe { self.dst.as_mut_slice() };
        copy_rects(dst, self.src.as_slice(), self.width, &self.rects);
    }
}

/// Fractional-scaling protocol objects (wp-viewporter + fractional-scale-v1)
/// plus the compositor's latest preferred scale: one subsystem to a struct, as
/// [`Layout`], [`Timers`], [`Presenter`], [`Clipboard`] and [`Pointer`] also
/// are on [`State`]. The managers are bound globals; the per-surface
/// `viewport` decouples buffer pixels from logical size (`set_destination`)
/// and `fractional_scale` reports the preferred scale.
#[derive(Default)]
struct Fractional {
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional_mgr: Option<fractional_mgr::WpFractionalScaleManagerV1>,
    /// Per-surface objects, kept alive for the surface's lifetime.
    viewport: Option<wp_viewport::WpViewport>,
    fractional_scale: Option<fractional_scale::WpFractionalScaleV1>,
    /// Latest `wp_fractional_scale_v1.preferred_scale` (already in 1/120 units,
    /// the protocol's own encoding -- stored verbatim). `None` until the first
    /// event arrives, when Hypothesis falls back to the integer output scale.
    preferred_120: Option<i32>,
}

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    // Bound purely for `ack_global_remove` (v2): a removed global stays alive
    // until every client acknowledges it, and the protocol requires the ack even
    // for a global the client never bound. foot pairs this with its own
    // `fixes_version` (`wayland.c::handle_global`); the proxy carries its bound
    // version here, so the pair would be redundant.
    fixes: Option<wl_fixes::WlFixes>,
    // Server-side window decorations via xdg-decoration. We request SERVER_SIDE
    // so the compositor draws the titlebar/border; Hypothesis draws no client-side
    // decorations of its own, so without this the window is borderless on
    // compositors that default to CSD (GNOME/KDE). Both absent if the manager
    // isn't advertised; the toplevel decoration is held so the negotiated mode
    // persists for the window's lifetime.
    decoration_mgr: Option<decoration_mgr::ZxdgDecorationManagerV1>,
    toplevel_decoration: Option<toplevel_decoration::ZxdgToplevelDecorationV1>,
    // xdg-activation manager, used to raise/focus our window from a token a
    // notification daemon supplies (see `activate_with_token`), and to mint our
    // own token when the daemon supplies none or when a BEL raises the urgency
    // hint (see `set_urgent`). Absent if the compositor doesn't advertise the
    // manager, in which case both paths silently do nothing.
    activation_mgr: Option<activation::XdgActivationV1>,
    // Whether a self-requested activation token is in flight (foot's
    // `win.urgency_token_is_pending`). A second request while one is pending is
    // dropped rather than queued, so a burst of activations can't flood the
    // Wayland socket with token objects.
    urgency_token_pending: bool,
    // Audible/system bell on BEL, via xdg-system-bell-v1: `ring` our surface so
    // the compositor produces the desktop's configured bell feedback (a sound,
    // typically). Independent of the visual flash. Absent if the compositor
    // doesn't advertise the manager (then BEL stays visual-only -- no client-side
    // fallback, like foot).
    system_bell_mgr: Option<system_bell::XdgSystemBellV1>,
    // Per-window icon via xdg-toplevel-icon-v1: the manager, the icon sizes it
    // advertises (`icon_size` events, finished by `done`), and the live icon we
    // build from them. The icon + its shm buffers are held in `window_icon` for
    // the toplevel's lifetime (the protocol forbids freeing a buffer while its
    // icon lives). Absent if the compositor doesn't advertise the manager.
    icon_mgr: Option<icon_mgr::XdgToplevelIconManagerV1>,
    /// Every distinct icon size the compositor has requested via `icon_size`,
    /// accumulated (deduped) across all rounds - never dropped, since the
    /// compositor renders several sizes at once (titlebar, task switcher, ...) and
    /// needs them all available. The live icon carries a buffer for each.
    icon_sizes: Vec<i32>,
    window_icon: Option<WindowIcon>,
    /// Set when the icon needs (re)building: the compositor finished a round of
    /// `icon_size` requests (`done`). The main loop consumes it once the surface
    /// is `configured`, keeping the build lazy rather than eager at `done` time.
    icon_dirty: bool,
    surface: Option<wl_surface::WlSurface>,
    // Kept alive past toplevel creation: the viewport path states the window
    // geometry explicitly via `xdg_surface.set_window_geometry` (the buffer is
    // device px and unscaled, so the compositor can't infer the logical size).
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    /// Fractional-scaling protocol objects + the latest preferred scale. The two
    /// managers stay `None` until the compositor advertises them, and scaling is
    /// then integer only. See [`Fractional`].
    fractional: Fractional,
    seat: Option<wl_seat::WlSeat>,
    keyboard_obj: Option<wl_keyboard::WlKeyboard>,
    pointer_obj: Option<wl_pointer::WlPointer>,
    keyboard: Keyboard,
    kbd_focus: bool,
    /// The compositor reports the window activated (`xdg_toplevel`
    /// `Activated`), latched from the last configure - foot's
    /// `term->visual_focus`. Gates the cursor blink timer, where the keyboard
    /// focus gates the cursor's drawing (foot's `term_cursor_blink_update`
    /// against its `render_cursor`). See `set_visual_focus`.
    visual_focus: bool,
    ptr_focus: bool,
    // Mouse-pointer shape via the wp_cursor_shape protocol (for OSC 22). Absent
    // if the compositor doesn't advertise the manager.
    cursor_shape_mgr: Option<cursor_shape_mgr::WpCursorShapeManagerV1>,
    cursor_shape_device: Option<cursor_shape_device::WpCursorShapeDeviceV1>,
    /// Version the manager was bound at (foot's `shape_manager_version`), or 0
    /// with no manager. Gates the shapes added after v1.
    cursor_shape_version: u32,
    applied_pointer_shape: PointerShape,

    /// Clipboard + primary-selection objects and our copied text.
    clipboard: Clipboard,
    /// Serial of the most recent input event (needed by `set_selection`).
    last_serial: u32,

    /// Pointer position + drag-selection / click-counting state.
    pointer: Pointer,

    /// Window geometry: device-pixel buffer size, logical size, output scale
    /// (HiDPI), grid dimensions and cell size.
    layout: Layout,
    /// The metrics the last `relayout` applied, which the next compares against
    /// to know whether it is a resize at all. See [`WindowMetrics`].
    metrics: WindowMetrics,

    configured: bool,
    running: bool,
    /// The default Wayland app-id (foot's `conf->app_id`): from `-a`/`--app-id`,
    /// else [`WINDOW_APP_ID`]. Used as the initial app-id, the notification
    /// app-name/icon fallback, and the value an empty OSC 176 reverts to.
    default_app_id: String,
    /// Keep the window open after the child exits (`-H`/`--hold`): foot's
    /// `hold-at-exit`. When set, a PTY EOF does not end the loop.
    hold: bool,
    dirty: bool,
    /// The compositor reports the window hidden (`xdg_toplevel` `Suspended`:
    /// minimized, on another workspace, fully occluded). Presenting is paused
    /// and the pixel buffers are released until it clears. See `set_suspended`.
    suspended: bool,
    /// The compositor reports a drag-resize in progress (`xdg_toplevel`
    /// `Resizing`), latched from the last configure - foot's `win->is_resizing`.
    /// While set, `relayout` applies each size to the screen only and leaves the
    /// child to be told once the drag settles.
    resizing: bool,

    /// Framebuffer / present-pipeline state (buffers, last frame, flash/full
    /// flags, frame callback). See [`Presenter`].
    present: Presenter,

    /// Reusable per-frame render scratch (damage/overflow/per-row units), so a
    /// steady stream of frames allocates nothing. Reclaimed to the grid on
    /// resize (`relayout`). See [`render::RenderScratch`].
    render_scratch: render::RenderScratch,

    /// What each screen cell was last painted from, which `render` reads to
    /// leave alone a dirty cell already showing what it would paint. Unlike the
    /// scratch above it carries from frame to frame. See [`render::PaintedCells`].
    painted: render::PaintedCells,

    /// The threads that paint the grid's rows, foot's `term->render.workers`:
    /// started once here, as foot starts its in `term_init`, and stopped when
    /// the window goes away. See [`render::Workers`].
    render_workers: render::Workers,

    /// Reusable per-frame present scratch (scroll spans, the age-1 reconcile's
    /// row/hole/remainder lists, the region machinery's working buffers), so a
    /// steady stream of frames allocates nothing. Reclaimed to the grid on
    /// resize (`relayout`). See [`PresentScratch`].
    present_scratch: PresentScratch,

    /// Timer fds + the blink/flash/sync/repeat state they drive.
    timers: Timers,

    /// Slave-bound output and its paste hold-back (foot's `ptmx_buffers` /
    /// `ptmx_paste_buffers` / `is_sending_paste_data`).
    pty_out: PtyOut,

    /// Clipboard/primary sends that a slow reader didn't accept in one write.
    /// Each fd is non-blocking; the remainder is drained from the poll loop on
    /// `POLLOUT`, so a stalled reader never blocks the event loop. Mirrors foot's
    /// async send (`send_clipboard_or_primary` + `fdm_send`, selection.c).
    pending_writes: Vec<PendingWrite>,
    /// In-flight foreign-selection reads (paste / OSC 52 query / DnD drop),
    /// drained from the poll loop. The receive-side mirror of
    /// `pending_writes`; foot's set of live `clipboard_receive` contexts.
    pending_reads: Vec<PendingRead>,

    /// Supervised `notify-send --wait` helpers, one per shown notification (foot's
    /// `term->active_notifications`). Their stdout fds are polled each loop
    /// iteration; on close we route activation/close back to the client.
    ///
    /// Every entry here is one the terminal still knows about: a reset takes the
    /// record away rather than flagging it, so a reader cannot address a
    /// notification the client has been made to forget (see
    /// [`reset_notifications`](Self::reset_notifications)).
    active_notifications: Vec<ActiveNotification>,

    /// Helper processes with no record left, waiting to be collected - foot's
    /// `reaper.c`, which does the same job off a SIGCHLD `signalfd`. A reset
    /// puts them here; [`reap_detached`](Self::reap_detached) empties it.
    reaping: Vec<std::process::Child>,

    /// OSC 99 icon cache, keyed by `g=` id (foot's `notification_icons`): a
    /// symbolic name, or a temp file of raw bytes the entry owns.
    notification_icons: Vec<NotifIcon>,

    term: Terminal,
    pty: Pty,
    font: Font,
}

impl State {
    /// A BEL: the half of foot's `term_bell` that is the window layer's, called
    /// once per bell the terminal counted - though only the system bell really
    /// rings that many times, the urgency hint below collapsing a burst into one
    /// request.
    ///
    /// The notification and the flash are the terminal's, `Terminal::bell`
    /// raising them as the BEL is parsed so they keep their place in the batch;
    /// the mode 1042 gate is there too, so a bell that reaches this has already
    /// passed it. Running a configured command is deliberately unported
    /// (port.rst: bell-command-missing). The urgency hint and the system bell are
    /// independent of each other, so their order is not observable - it is
    /// `term_bell`'s only so they read side by side.
    fn ring_bell(&mut self, qh: &QueueHandle<Self>) {
        // Urgency hint: ask the compositor to demand attention, but only while
        // unfocused - a bell from the window you are looking at is not news.
        // Opt-in, like foot's `bell.urgent` (default off).
        //
        // When the compositor does not implement xdg-activation the request is
        // dropped. foot falls back to painting its margins red; Hypothesis has no
        // margin painting to hang that on, so the hint is simply lost (see
        // `bell-urgent-no-red-margins` in `doc/port.rst`).
        //
        // `set_urgent` is a no-op while a token it asked for is still pending,
        // so a burst asks once however many bells it holds. foot guards
        // `wayl_win_set_urgent` the same way, and says why: to avoid flooding
        // the Wayland socket.
        if BELL_URGENT && !self.kbd_focus {
            self.set_urgent(qh);
        }
        // Audible/system bell: hand our surface to the compositor so it produces
        // the desktop's configured bell feedback. Unconditional, like foot's
        // `bell.system_bell` (default on; Hypothesis has no runtime config).
        if let (Some(mgr), Some(surface)) = (&self.system_bell_mgr, &self.surface) {
            mgr.ring(Some(surface));
        }
    }

    /// React to a new window size from the compositor (in *logical* pixels;
    /// `xdg_toplevel.configure` reports logical, not device, size). `fixed_size`
    /// is whether the compositor pins the size (maximized/fullscreen/tiled), in
    /// which case the buffer fills it exactly rather than snapping to the grid.
    fn resize(&mut self, logical_w: i32, logical_h: i32, fixed_size: bool, centered: bool) {
        self.layout.logical_w = logical_w;
        self.layout.logical_h = logical_h;
        self.layout.fixed_size = fixed_size;
        self.layout.centered = centered;
        self.relayout();
    }

    /// Whether `scale_120` should be served via the viewport (fractional) path
    /// rather than the integer `set_buffer_scale` path: only when both protocol
    /// managers exist *and* the scale is not a whole integer (not a multiple of
    /// [`SCALE_UNIT`]). Otherwise `compute_layout` takes the integer branch.
    fn want_viewport(&self, scale_120: i32) -> bool {
        self.fractional.viewporter.is_some()
            && self.fractional.fractional_mgr.is_some()
            && scale_120 % SCALE_UNIT != 0
    }
    /// Recompute cols/rows and the device-pixel buffer from the current logical
    /// size and scale. Called on configure and on output-scale change.
    fn relayout(&mut self) {
        let (cols, rows, width, height, geo_w, geo_h) = compute_layout(
            self.layout.logical_w,
            self.layout.logical_h,
            self.layout.scale_120,
            self.layout.cell_w,
            self.layout.cell_h,
            self.layout.fixed_size,
            self.layout.use_viewport,
        );
        let grid_changed = cols != self.layout.cols || rows != self.layout.rows;
        // Whether this layout is a resize at all: foot's `render_resize` returns
        // before doing anything unless the buffer size, the scale or the cell size
        // changed. Hypothesis has no such return - `relayout` also runs for a configure
        // that changes nothing but the activation state, one of which arrives on
        // every focus change - so what sits below foot's return is gated on the
        // same comparison, against the set the last `relayout` applied.
        //
        // The cell size is the term that is easy to miss: it is why foot forces a
        // resize after every font reload ("the surface buffer dimensions may not
        // have been updated", `wayl_win_scale_changed`). A maximized window's
        // buffer fills the output whatever the cells inside it measure, so a zoom
        // there changes neither buffer nor scale. The forced resize also damages
        // the whole view whether or not the cells moved; `reload_font` does that
        // part for itself.
        let scale = self.layout.scale_120 as f32 / SCALE_UNIT as f32;
        let metrics = WindowMetrics {
            buffer: (width, height),
            scale,
            cell: (self.layout.cell_w, self.layout.cell_h),
        };
        let resized = metrics != self.metrics;
        self.metrics = metrics;
        if resized {
            // Cancel an application's synchronized update, foot's first act past
            // that return. The held frame is of the window that has just gone, so
            // holding it any longer shows old content at the new size until the
            // application ends the update - or the safety timer does, a second on.
            self.end_sync_update();
        }
        // The tiers of "something moved", each holding the one before it:
        // `resized` (foot's early-out), `changed` adding the cell count, `moved`
        // adding where the grid sits. The count is a term of its own rather than a
        // consequence of `resized`: `compute_axis` takes it from the device size
        // but rounds the buffer up to the buffer scale, so two counts can share a
        // buffer once a cell is narrower than that scale. No font is (a cell box
        // is device px, and scales with it), but nothing below should rest on it
        // - `resize_interactive` stashes the grid, and pauses the ptmx with it, on
        // the count and nothing else, so a configure that stashed without arming
        // the settle timer would leave the child unresized and its output paused
        // for the rest of the drag.
        let changed = resized || grid_changed;
        // Where the grid sits inside the buffer, held against the outgoing pair:
        // it moves on configures that resize nothing, the two that bracket a drag
        // (`grid_margins` un-centres for the duration).
        let margin = grid_margins(
            self.layout.centered,
            self.resizing,
            width - cols * self.layout.cell_w,
            height - rows * self.layout.cell_h,
        );
        let moved = changed || margin != (self.layout.margin_x, self.layout.margin_y);
        self.layout.cols = cols;
        self.layout.rows = rows;
        self.layout.width = width;
        self.layout.height = height;
        (self.layout.margin_x, self.layout.margin_y) = margin;
        // Viewport / window-geometry wiring, both from the one logical size
        // `compute_axis` derived. On the viewport (fractional) path the buffer is
        // device px with `set_buffer_scale(1)`, so the compositor can't infer the
        // logical size from it -- the viewport destination maps the whole device
        // buffer onto it. The window geometry is set to the same size on BOTH
        // paths (matching foot's unconditional `set_window_geometry`): this also
        // guarantees that cycling viewport->integer (e.g. dragging onto an
        // integer output) overwrites the prior frame's logical geometry rather
        // than leaving it stale. Both requests are double-buffered and land on
        // the next `surface.commit` in `present`.
        {
            if self.layout.use_viewport
                && let Some(vp) = &self.fractional.viewport
            {
                vp.set_destination(geo_w, geo_h);
            }
            if let Some(xs) = &self.xdg_surface {
                xs.set_window_geometry(0, 0, geo_w, geo_h);
            }
            // The smallest window the grid can fill: one cell, in the logical px
            // the geometry above is in - and, on either path, the geometry a
            // one-cell window reports. foot sets it from the same `render_resize`
            // that sets the geometry (`xdg_toplevel_set_min_size`, its
            // `min_cols`/`min_rows` of one), less the CSD border and titlebar
            // terms, which Hypothesis has no equivalent of - decoration is
            // server-side here.
            //
            // Advisory only: a compositor is free to configure a smaller size
            // anyway, and a tiling one dividing a short output between enough
            // windows will - `compute_axis` floors what it lays out at this same
            // `min_logical` for that case.
            if let Some(tl) = &self.toplevel {
                tl.set_min_size(
                    min_logical(self.layout.cell_w, self.layout.scale_120),
                    min_logical(self.layout.cell_h, self.layout.scale_120),
                );
            }
        }
        // Keep the terminal's cell size and full window pixel size current for the
        // CSI 14/16 t reports (sub-param 2 of 14 t is the window incl. margins).
        self.term
            .set_cell_size(self.layout.cell_w, self.layout.cell_h);
        self.term
            .set_window_size(self.layout.width, self.layout.height);
        // The display scale (foot's `term->scale`): the field holds foot's float
        // ratio, not the 1/120ths the layout works in. The font carries a copy of
        // its own - the scale its cell box was built at, which the renderer reads
        // - and both come from `scale_120`, with `apply_scale` reloading the font
        // before it lays out, so the two cannot differ here.
        debug_assert_eq!(self.font.scale(), scale);
        self.term.set_scale(scale);
        // Applying the size splits in two while the compositor reports a
        // drag-resize, as foot's `render_resize` and `send_dimensions_to_client`
        // do (render.c): the screen follows every intermediate size, the child is
        // told once the drag settles.
        if self.resizing {
            // `resize_interactive` takes foot's own early-out for a configure that
            // leaves the grid where it was, so hand it every size.
            self.term.resize_interactive(rows, cols);
            // Re-arm per configure that changed something, so the timer measures
            // the gap since the last size rather than the length of the drag. One
            // that changed nothing leaves the pending deadline where it is: foot
            // arms from `send_dimensions_to_client`, below the return it takes for
            // one, and cancelling there would starve a child whose drag ends on a
            // repeated size - which a compositor sends readily, roughly every
            // second configure of a headless sway drag repeating the one before it.
            if changed {
                self.timers.resize_timer.arm_ms(RESIZE_DELAY_MS, 0);
            }
        } else {
            // Told on any resize, not on a change in the cell count alone: foot's
            // `render_resize` reaches `tiocswinsz` for whatever passes its
            // early-out, and the winsize pixel fields - the text area, cols by
            // cell width - move with the cell box while the count stays put. In
            // practice that takes a window a few cells across, a zoom otherwise
            // moving the count as well; a settle with nothing new costs the ioctl
            // alone, the kernel raising no `SIGWINCH` for a winsize it holds.
            //
            // The configure that settles a drag has work at unchanged dimensions
            // too - it is what puts the pre-drag grid back - which is what foot's
            // `RESIZE_FORCE` buys past an early-out Hypothesis does not have. The rest
            // of what that forced pass does is not wanted (port.rst:
            // `drag-end-forced-resize`).
            if changed || self.term.resizing_interactively() {
                self.settle_resize();
            }
            self.timers.resize_timer.disarm();
        }
        if grid_changed {
            // Reclaim/right-size the render and present scratches to the new
            // grid (foot reallocates its size-dependent buffers on resize rather
            // than keeping a process-lifetime high-water mark).
            self.render_scratch.resize(rows, cols);
            self.present_scratch.resize(rows, cols);
            // The glyph caches too: two screenfuls, one of them headroom
            // (`Font::glyph_cap`).
            self.font.set_grid_cells((rows * cols) as usize);
            // The same reclaim for the buffers that live on the render threads,
            // which this thread cannot reach: their damage is sized for the grid
            // just left, and their glyph views describe a window that has gone.
            // Inside this arm rather than beside it, because `relayout` also runs
            // for a configure that changes nothing but the activation state - one
            // arrives on every focus change - and nothing the pool holds is stale
            // then.
            self.render_workers.reclaim();
        }
        // Every retained buffer's pixels are invalid once the window, the cells, or
        // where the grid sits inside them have moved - so repaint whole. A
        // configure that moved none of the three leaves the last frame good to
        // reconcile against, and one of those arrives on every focus change; the
        // `xdg_surface` ack still asks for the commit some compositors want.
        if moved {
            self.present.force_full = true;
            self.dirty = true;
            // Map the pointer to a cell again: the position is only otherwise
            // read on enter and motion, so a click after a resize the mouse
            // took no part in (a keyboard shortcut, a tiling compositor) would
            // land on the cell the old grid had there - one that may no longer
            // exist, once the grid has shrunk out from under a pointer that
            // stays inside the window. foot's `render_resize` does the same
            // for every seat over the window (`mouse_coord_pixel_to_cell`).
            if self.ptr_focus {
                self.update_pointer(self.pointer.surface_x, self.pointer.surface_y);
            }
        }
    }

    /// Apply the size a drag-resize settled at: put the grid the drag stashed
    /// back at that size and tell the child, once. foot's `tiocswinsz` plus
    /// `delayed_reflow_of_normal_grid` (render.c), which its settle timer and its
    /// settling configure both reach.
    ///
    /// Reached with nothing stashed when a resize moved no grid dimension, and
    /// then rebuilds nothing: `Terminal::resize` leaves the grid alone and sends
    /// the in-band notification, and the kernel raises no `SIGWINCH` for a
    /// winsize it already holds (`tty_do_resize`) - which a cell-size change
    /// keeps from being the case, its pixel fields being the text area. foot
    /// sends its `TIOCSWINSZ` just as unconditionally.
    fn settle_resize(&mut self) {
        self.term.resize(self.layout.rows, self.layout.cols);
        self.pty.set_winsize(
            self.layout.rows as u16,
            self.layout.cols as u16,
            self.layout.cell_w as u16,
            self.layout.cell_h as u16,
        );
        // The grid on screen was a truncation of the stash, so every cell of it is
        // suspect. `relayout` sets both of these for a configure that moved
        // something; the settle timer needs them here, and so does the configure
        // that ends a drag at an unchanged size, where a floating window's
        // margins do not move either.
        self.present.force_full = true;
        self.dirty = true;
    }

    /// Pick the effective scale and apply it if it changed. Precedence: the
    /// fractional protocol's preferred scale if present, else the max integer
    /// `wl_output.scale` over the surface's outputs (so straddling a 1x and 2x
    /// monitor stays crisp), else 1x. All in 1/120ths so the comparison is exact
    /// integer.
    ///
    /// The non-fractional fallback is hypothesis's own policy and is NOT foot parity:
    /// foot's `term_update_scale` (terminal.c) picks, in order, the
    /// fractional preferred scale, then the `wl_compositor` v6 preferred buffer
    /// scale, then the integer scale of the most-recently-entered output
    /// (`tll_back(win->on_outputs)->scale`) - not a max over outputs. hypothesis has
    /// no `preferred_buffer_scale` step and deliberately takes the max instead.
    fn recompute_scale(&mut self) {
        // The surface's output set or an output's mode may have changed; refresh
        // the screen size for the CSI 15/19 t reports. Unconditional (independent
        // of whether the scale below actually changes).
        self.sync_screen_size();
        let desired = self.fractional.preferred_120.unwrap_or_else(|| {
            // No fractional scale: max integer output scale over the surface's
            // outputs. With no outputs known (e.g. a transient where the surface
            // has left all outputs), keep the current integer scale rather than
            // snapping to 1x and forcing a font reload (the prior behaviour).
            self.layout
                .surface_outputs
                .iter()
                .filter_map(|id| self.layout.output_scale.get(id))
                .copied()
                .max()
                .unwrap_or(self.layout.scale_120 / SCALE_UNIT)
                .max(1)
                * SCALE_UNIT
        });
        if desired != self.layout.scale_120 {
            self.apply_scale(desired);
        }
    }

    /// Take the surface off output `id` and recompute the scale + screen size.
    /// Both the real `wl_surface::Leave` and `global_remove`'s synthesized leave
    /// land here, as foot's `handle_global_remove` calls `surface_leave` (wayland.c).
    fn surface_left(&mut self, id: &ObjectId) {
        self.layout.surface_outputs.retain(|o| o != id);
        self.recompute_scale();
    }

    /// Push the current output's pixel size to the terminal for the `CSI 15/19 t`
    /// screen reports. foot uses the first entry of its `on_outputs` list; Hypothesis
    /// takes the first of the surface's outputs whose mode is known, or 0x0 when
    /// on no output (or no mode yet), which makes the terminal reply `;0;0` there
    /// - matching foot's empty-`on_outputs` case.
    fn sync_screen_size(&mut self) {
        let (w, h) = self
            .layout
            .surface_outputs
            .iter()
            .find_map(|id| self.layout.output_px.get(id).copied())
            .unwrap_or((0, 0));
        self.term.set_screen_size(w, h);
    }

    /// Switch to buffer scale `scale_120` (1/120ths): choose the integer vs
    /// viewport path, tell the compositor, reload the font at the new device
    /// size, and re-lay-out. On the viewport path the surface keeps
    /// `set_buffer_scale(1)` and the destination is applied in `relayout`; on the
    /// integer path it uses `set_buffer_scale(n)` and, if we were previously on
    /// the viewport path, unsets the stale destination so it can't clamp the
    /// integer-path buffer.
    fn apply_scale(&mut self, scale_120: i32) {
        // Whether we were on the viewport path before this change (only the gated
        // destination-unset below consults it).
        let was_viewport = self.layout.use_viewport;
        let use_viewport = self.want_viewport(scale_120);
        self.layout.scale_120 = scale_120;
        self.layout.use_viewport = use_viewport;
        if let Some(surface) = &self.surface {
            if use_viewport {
                // Fractional protocol requires buffer scale 1 while the viewport
                // drives sizing.
                surface.set_buffer_scale(1);
            } else {
                surface.set_buffer_scale(scale_120 / SCALE_UNIT);
                // Leaving the viewport path: drop the destination (-1, -1 is the
                // protocol's "unset" sentinel) so it doesn't clamp the buffer.
                if was_viewport && let Some(vp) = &self.fractional.viewport {
                    vp.set_destination(-1, -1);
                }
            }
        }
        self.reload_font();
    }

    /// Re-derive the font at the current device size (`base_font_px x scale`),
    /// refresh the cell metrics, and re-lay-out. Used after a scale change or a
    /// zoom. The font px is the lone float in the scale path (swash sizes in f32,
    /// and `--font` permits fractional sizes); cell metrics come back integer.
    fn reload_font(&mut self) {
        let scale = self.layout.scale_120 as f32 / SCALE_UNIT as f32;
        let device_px = self.layout.base_font_px * scale;
        self.font.set_pixel_size(device_px, scale);
        self.layout.cell_w = self.font.metrics.cell_width;
        self.layout.cell_h = self.font.metrics.cell_height;
        // The glyph views on the render threads hold entries rasterized at the
        // size just left, which this thread cannot reach to drop. They do drop
        // them on their own the next time that thread paints (`GlyphView` checks
        // the font's cache generation), so this is for the memory alone: a worker
        // that a small grid never wakes again would otherwise hold a screenful of
        // bitmaps at a size no longer shown.
        self.render_workers.reclaim();
        self.relayout();
        // Repaint whole whatever `relayout` measured. The glyphs were rasterized
        // again, and a zoom step (a fraction of a pixel) can leave the cell box as
        // it was, which `relayout` takes as nothing having moved - then nothing
        // is repainted, and the old rasterization stays until something else
        // dirties the cells. foot forces its resize past the same early-out
        // after every font reload (`term_set_fonts`, `RESIZE_FORCE`), which ends
        // in `term_damage_view`.
        self.present.force_full = true;
        self.dirty = true;
    }

    /// Change the logical font size by `delta` px (Ctrl+=/Ctrl+-), clamped, and
    /// reflow. Like foot's `font-increase`/`font-decrease`.
    fn zoom(&mut self, delta: f32) {
        let size = (self.layout.base_font_px + delta).clamp(FONT_PX_MIN, FONT_PX_MAX);
        if size == self.layout.base_font_px {
            return;
        }
        self.layout.base_font_px = size;
        self.reload_font();
        // Cell metrics changed: pixel coords now map to different cells, so
        // the press-cell used for click counting is stale.  Reset so the next
        // click is counted as fresh (count=1).
        self.pointer.click_count = 0;
    }

    /// Reset the logical font size to the configured default (Ctrl+0), undoing
    /// any zoom, and reflow. Like foot's `font-reset` (`term_font_size_reset`).
    fn font_reset(&mut self) {
        if self.layout.base_font_px == self.layout.default_font_px {
            return;
        }
        self.layout.base_font_px = self.layout.default_font_px;
        self.reload_font();
        // See `zoom`: cell metrics changed, so the click-count press-cell is stale.
        self.pointer.click_count = 0;
    }

    /// Update the cached pointer position (pixel + cell) from surface coords.
    ///
    /// `wl_pointer` motion/enter/button coords are surface-local (logical) px at
    /// any buffer scale, but the grid (cell metrics, the buffer) is in device px,
    /// so scale the incoming coords up by `scale_120 / 120` before the cell
    /// divide. foot does the same shape (`wl_fixed_to_int(x) * term->scale`,
    /// input.c): truncate to whole logical px first, then multiply by the
    /// scale - but foot's `term->scale` (a `struct terminal` field) is a float set
    /// to the fractional `win->scale` on the fractional path, so it keeps fractional
    /// precision. hypothesis's `scale_120 / 120` integer math floors twice, so it only
    /// approximates foot on the fractional path; on the integer-HiDPI path the
    /// scale is whole and the two agree. This makes `px_x`/`px_y` (hence the
    /// SGR-pixel mouse report) device px too, and corrects cell hit-testing.
    fn update_pointer(&mut self, x: f64, y: f64) {
        self.pointer.surface_x = x;
        self.pointer.surface_y = y;
        let scale_120 = self.layout.scale_120;
        // Make the coords grid-relative by subtracting the grid origin (the centring
        // margin of a maximized / fullscreen window), matching foot: both the cell
        // map (`mouse_coord_pixel_to_cell`: `(x - margins.left) / cell_width`) and
        // the SGR-pixel report (`mouse.x - margins.left`) work in margin-relative
        // device px. `.max(0)` folds a position in the left/top margin to the grid
        // edge, as foot's `< margins.left -> col 0` does.
        self.pointer.px_x =
            (x.max(0.0) as i32 * scale_120 / SCALE_UNIT - self.layout.margin_x).max(0);
        self.pointer.px_y =
            (y.max(0.0) as i32 * scale_120 / SCALE_UNIT - self.layout.margin_y).max(0);
        // Clamp to a valid cell, like foot's `mouse_coord_pixel_to_cell`: a
        // position in the right/bottom margin sliver (the buffer can exceed
        // cols*cell_w under a fractional scale or a fixed window size) maps to the
        // edge cell, not to "off grid". Hypothesis draws no CSD, so the whole surface is
        // the grid and every pointer event maps to a cell - foot has no off-grid
        // case for the grid surface either.
        self.pointer.col = (self.pointer.px_x / self.layout.cell_w).clamp(0, self.layout.cols - 1);
        self.pointer.row = (self.pointer.px_y / self.layout.cell_h).clamp(0, self.layout.rows - 1);
    }

    /// Apply the effective mouse-pointer shape via the `wp_cursor_shape`
    /// protocol, using the latest pointer serial. A no-op when the compositor
    /// lacks the protocol or the pointer isn't over the surface. The Wayland
    /// pointer shape must be (re)set on every `enter`, so this always issues the
    /// request when focused; use [`refresh_pointer_shape`](Self::refresh_pointer_shape)
    /// to set only on a change.
    ///
    /// With no `wp_cursor_shape_v1` Hypothesis leaves the pointer as the compositor
    /// left it, where foot falls back to a client-side XCURSOR theme surface
    /// (`render_xcursor_*`) and can also hide the pointer; that fallback is not
    /// ported. port.rst: cursor-shape-no-xcursor-fallback.
    fn apply_pointer_shape(&mut self) {
        let shape = self.effective_pointer_shape();
        self.applied_pointer_shape = shape;
        if !self.ptr_focus {
            return;
        }
        if let Some(dev) = &self.cursor_shape_device {
            dev.set_shape(self.last_serial, pointer_shape_to_wp(shape));
        }
    }

    /// Re-evaluate the effective pointer shape and apply it only if it changed
    /// from what's currently shown. Used on state changes (mouse-tracking mode,
    /// held modifiers) where re-sending an unchanged shape would be wasteful;
    /// unlike `enter`, those don't require a re-set.
    fn refresh_pointer_shape(&mut self) {
        if self.ptr_focus && self.effective_pointer_shape() != self.applied_pointer_shape {
            self.apply_pointer_shape();
        }
    }

    /// The mouse-pointer shape to show right now over the grid, based on foot's
    /// `term_xcursor_update_for_seat` grid branch. An OSC-22 request other than
    /// `default` wins (foot's `CURSOR_SHAPE_CUSTOM`); with none set, the I-beam
    /// ("text") is shown whenever the mouse is "grabbed" by us for selection --
    /// i.e. no application mouse tracking is active, or the override modifier is
    /// held while focused (foot's `term_mouse_grabbed`) -- falling back to the
    /// arrow only when an app has enabled mouse reporting. NOTE: for an explicit
    /// `default`/`left_ptr` OSC-22 request hypothesis diverges from foot - see
    /// [`grid_pointer_shape`] for the details.
    fn effective_pointer_shape(&self) -> PointerShape {
        grid_pointer_shape(
            self.term.pointer_shape,
            self.cursor_shape_version,
            self.term.mouse_active(),
            self.kbd_focus,
            self.override_mods_held(),
        )
    }

    /// Whether the held modifiers override a client's mouse grab:
    /// [`override_mods_held`] over this seat's modifiers and the configured
    /// override.
    fn override_mods_held(&self) -> bool {
        override_mods_held(
            self.keyboard.mods(),
            crate::keybind::BINDINGS.mouse_override_mod,
        )
    }

    /// foot's `term_mouse_grabbed` for this seat: [`mouse_grabbed`] over the
    /// terminal's mouse mode, the keyboard focus and the held modifiers.
    fn mouse_grabbed(&self) -> bool {
        mouse_grabbed(
            self.term.mouse_active(),
            self.kbd_focus,
            self.override_mods_held(),
        )
    }

    /// Begin auto-repeating `key`; each tick re-runs that key's action.
    fn start_repeat(&mut self, key: u32) {
        self.timers.repeat_key = key;
        // foot's start_repeater: no repeat while the rate is 0, and the repeat
        // interval is computed in nanoseconds (1e9 / rate) for sub-millisecond
        // accuracy - Hypothesis's old ms interval (1000 / rate) rounded (e.g. rate 33
        // -> 30 ms vs 30.30 ms).
        let rate = i64::from(self.timers.repeat_rate);
        if rate > 0 {
            self.timers.repeat_timer.arm_ns(
                i64::from(self.timers.repeat_delay) * 1_000_000,
                1_000_000_000 / rate,
            );
        }
    }

    /// Stop any in-progress auto-repeat.
    fn stop_repeat(&mut self) {
        self.timers.repeat_key = 0;
        self.timers.repeat_timer.disarm();
    }

    /// The master has hung up (EOF or a read error): give it up, foot's
    /// `ptmx = -1` beside the `fdm_del` in `fdm_ptmx`'s hangup branch. There is
    /// nothing further to read from it, and with `-H`/`--hold` the window
    /// outlives it by however long the user leaves it open.
    ///
    /// The terminal's own end is not decided here. That is the client exiting,
    /// which reaches [`client_terminated`](Self::client_terminated) off SIGCHLD -
    /// as foot waits for it, so a child that closes its side of the PTY and
    /// lives on keeps its window, and is neither waited for nor signalled.
    fn on_ptmx_hangup(&mut self) {
        self.pty.close_master();
    }

    /// The client has exited, foot's `fdm_client_terminated`: the terminal goes
    /// with it unless `-H`/`--hold`, where the status the reap recorded is all
    /// there is to keep. The master is left alone either way - what the child
    /// wrote on its way out is still to be read, and under hold it is still to
    /// be *shown*, so the read path collects the hangup as before. (foot closes
    /// its ptmx in `term_shutdown`, but only on the path that is tearing the
    /// window down anyway.)
    fn client_terminated(&mut self) {
        if !self.hold {
            self.running = false;
        }
    }

    /// The SIGCHLD pass: collect the children that have exited, foot's `fdm_reap`
    /// (reaper.c) walking the list its `reaper_add` callers built.
    fn reap_children(&mut self, qh: &QueueHandle<Self>) {
        // The client. `try_reap` reports one collected on an earlier pass as
        // well, and ending the terminal twice ends it once.
        if self.pty.try_reap() {
            self.client_terminated();
        }
        // The helpers still tracked, foot's `notif_done` - the callback its reaper
        // runs for a `notify-send` child (notify.c), where the reports go back to
        // the client and the record is freed.
        self.finalize_exited_notifications(qh);
        // The helpers a reset let go of: foot hands each to the same reaper as it
        // spawns it (`spawn.c`).
        if !self.reaping.is_empty() {
            self.reap_detached();
        }
    }

    /// Finalise every tracked helper that has both closed its stdout and exited,
    /// foot's `notif_done`. Reached from the SIGCHLD pass, where foot's reaper
    /// runs it, and from the drain on the EOF that takes a helper's pipe out of
    /// the poll set - after which no wake is owed to it, so whichever of the two
    /// comes second has to be the one that finalises.
    ///
    /// NOTE: gated on EOF as well as on the exit, where foot's callback has the
    /// exit alone. A helper's own SIGCHLD cannot get ahead of its output - data in
    /// its pipe keeps the wait from sleeping, and a wait that does not sleep
    /// delivers no signal - but another child's can: the wait sleeps, that signal
    /// wakes it, and in the gap before `try_wait` runs this helper writes its last
    /// line and exits. Finalising it then would drop the token that line carried.
    /// Unlikely (two children exiting within microseconds of each other), but the
    /// gate costs nothing: a helper skipped for it still has its pipe in the set,
    /// and the drain that reaches EOF finalises it from there (port.rst:
    /// `notif-done-before-eof`).
    ///
    /// Re-scanning after each removal repeats `try_wait` on the entries before it,
    /// one `waitpid(WNOHANG)` each, which a list this short does not warrant
    /// avoiding.
    fn finalize_exited_notifications(&mut self, qh: &QueueHandle<Self>) {
        while let Some(i) = self
            .active_notifications
            .iter_mut()
            .position(|an| an.eof && matches!(an.child.try_wait(), Ok(Some(_)) | Err(_)))
        {
            let an = self.active_notifications.remove(i);
            self.finalize_notification(an, qh);
        }
    }

    /// Key auto-repeat tick: re-emit the held key's action (if any).
    fn on_repeat_tick(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        self.timers.repeat_timer.drain();
        if self.timers.repeat_key != 0 {
            let modes = self.term.key_modes();
            if let Some(action) = self.keyboard.key_action(self.timers.repeat_key, modes) {
                self.dispatch_key_action(action, conn, qh);
            }
        }
    }

    /// foot's `term_cursor_blink_update`: arm the cursor blink when it should
    /// run and is down, disarm it when it should not and is up. The one place
    /// either happens, called where foot calls it - after the modes and the
    /// reset that write the enable (`Terminal::cursor_blinks`, its `decset ||
    /// deccsusr`), and on visual focus in / out. foot's `shutdown.in_progress`
    /// term has no counterpart: the loop ends outright, timers and all.
    fn cursor_blink_update(&mut self) {
        let enable = self.term.cursor_blinks();
        let activate = enable && self.visual_focus;
        let blink = &mut self.timers.cursor_blink;
        if activate && !blink.timer.armed {
            blink.start(CURSOR_BLINK_RATE_MS);
        } else if !activate && blink.timer.armed {
            // `cursor_blink_disarm_timer`'s `cursor_refresh`, for a phase the
            // disarm is putting back: the cursor cell is dirtied by the
            // present, so the repaint is all it needs here.
            if !blink.on {
                self.dirty = true;
            }
            blink.stop();
        }
    }

    /// foot's `term_visual_focus_in` / `term_visual_focus_out`: latch the
    /// `Activated` state of a configure and re-run the cursor blink on it. A
    /// configure that does not change it is ignored, as both of foot's return
    /// early. foot's `render_refresh_csd` beside them has no counterpart.
    fn set_visual_focus(&mut self, focused: bool) {
        if self.visual_focus == focused {
            return;
        }
        self.visual_focus = focused;
        self.cursor_blink_update();
    }

    /// Text-blink tick: flip the text phase and repaint only if blinking text is
    /// on screen, else self-disarm.
    fn on_blink_tick(&mut self) {
        if !self.timers.blink.tick() {
            return;
        }
        // On a phase flip, dirty every blinking cell so the renderer repaints them
        // (foot's blink-timer scan).
        if self.term.dirty_blink_cells() {
            self.dirty = true;
        } else {
            // No blinking text any more.
            self.timers.blink.stop();
        }
    }

    /// Cursor-blink tick: flip the cursor phase and repaint - foot's
    /// `fdm_cursor_blink`, the inversion of the state and its `cursor_refresh`.
    /// The cursor cell is dirtied each present by `dirty_cursor`, so the flip
    /// only needs a repaint trigger here. Whether the cursor should still be
    /// blinking is not asked: the timer runs only while it should
    /// (`cursor_blink_update`), so a tick that arrives is one to act on.
    fn on_cursor_blink_tick(&mut self) {
        if !self.timers.cursor_blink.tick() {
            return;
        }
        self.dirty = true;
    }

    /// Visual-bell flash tick: end the flash and repaint untinted.
    fn on_flash_tick(&mut self) {
        self.timers.flash_timer.drain();
        self.timers.flash_on = false;
        self.dirty = true;
    }

    /// End an application's synchronized update (DECSET 2026 / DCS `= 1 s`) and
    /// disarm its safety timer, so the next frame presents. foot's
    /// `term_disable_app_sync_updates` (terminal.c), down to returning early when
    /// no update is open.
    fn end_sync_update(&mut self) {
        if !self.term.sync_updates {
            return;
        }
        self.term.sync_updates = false;
        self.timers.sync_timer.disarm();
        self.dirty = true;
    }

    /// Synchronized-output safety tick: an app left a sync update open past the
    /// timeout - force-release the frame hold. foot's
    /// `fdm_app_sync_updates_timeout` reads its timer and calls straight into the
    /// same end, which is all there is to do here either.
    fn on_sync_tick(&mut self) {
        if self.timers.sync_timer.drain() {
            self.end_sync_update();
        }
    }

    /// Interactive-resize settle tick: the drag has gone `RESIZE_DELAY_MS`
    /// without a configure that changed something, so treat the size it stopped
    /// at as the one meant. foot's `fdm_tiocswinsz` (render.c) does exactly
    /// this, and does not wait for the `resizing` state to clear - a drag held
    /// still reaches the child without the user letting go.
    ///
    /// A fire the timer no longer owns is skipped: `relayout` can have settled
    /// the drag, disarming it, between poll(2) computing `revents` and here.
    fn on_resize_tick(&mut self) {
        if self.timers.resize_timer.drain() {
            self.settle_resize();
        }
    }

    /// Queue non-paste bytes for the slave on the live master:
    /// [`PtyOut::queue`], the one routing site for non-paste data (the paste
    /// hold-back diversion and its ordering invariant live there).
    fn queue_to_pty(&mut self, data: &[u8]) {
        self.pty_out.queue(self.pty.live_master(), data);
    }

    /// Queue paste-channel bytes for the slave on the live master:
    /// [`PtyOut::queue_paste`].
    fn queue_paste_to_pty(&mut self, data: &[u8]) {
        self.pty_out.queue_paste(self.pty.live_master(), data);
    }

    /// Carry out a key's action: write bytes to the PTY, run a clipboard op, or
    /// zoom. Shared by the initial key press and the auto-repeat tick.
    fn dispatch_key_action(
        &mut self,
        action: KeyAction,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match action {
            KeyAction::Bytes(bytes) => {
                self.queue_to_pty(bytes.as_bytes());
            }
            KeyAction::Copy => {
                if let Some(text) = self.term.selection_to_text() {
                    self.copy_to_clipboard(qh, text);
                }
            }
            KeyAction::Paste => self.paste(conn, PasteKind::Clipboard),
            KeyAction::PastePrimary => self.paste(conn, PasteKind::Primary),
            KeyAction::FontIncrease => self.zoom(ZOOM_STEP_PX),
            KeyAction::FontDecrease => self.zoom(-ZOOM_STEP_PX),
            KeyAction::FontReset => self.font_reset(),
        }
    }

    /// Take ownership of the clipboard, offering `text` to other apps. Mirrors
    /// foot's `selection_to_clipboard`.
    fn copy_to_clipboard(&mut self, qh: &QueueHandle<Self>, text: String) {
        let (Some(mgr), Some(dev)) = (
            self.clipboard.data_device_mgr.clone(),
            self.clipboard.data_device.clone(),
        ) else {
            return;
        };
        let source = mgr.create_data_source(qh, ());
        for mime in OFFER_MIME_TYPES {
            source.offer((*mime).to_string());
        }
        dev.set_selection(Some(&source), self.last_serial);
        if let Some(old) = self.clipboard.clipboard_source.replace(source) {
            old.destroy();
        }
        self.clipboard.clipboard_text = Some(text);
    }

    /// Release ownership of the clipboard (OSC 52 set with empty/invalid data).
    fn clear_clipboard(&mut self) {
        if let Some(dev) = &self.clipboard.data_device {
            dev.set_selection(None, self.last_serial);
        }
        if let Some(old) = self.clipboard.clipboard_source.take() {
            old.destroy();
        }
        self.clipboard.clipboard_text = None;
    }

    /// Release ownership of the primary selection.
    fn clear_primary(&mut self) {
        if let Some(dev) = &self.clipboard.primary_device {
            dev.set_selection(None, self.last_serial);
        }
        if let Some(old) = self.clipboard.primary_source.take() {
            old.destroy();
        }
        self.clipboard.primary_text = None;
    }

    /// Carry out the OSC 52 clipboard actions the terminal queued: copy decoded
    /// text into the clipboard/primary, clear a selection, or answer a query by
    /// replying `ESC]52;<src>;<base64> ST/BEL` with the selection's contents.
    /// Mirrors foot's `osc_to_clipboard`/`osc_from_clipboard`.
    fn run_clipboard_ops(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        for op in std::mem::take(&mut self.term.clipboard) {
            // foot refuses OSC 52 for an unfocused window (`osc_to_clipboard`
            // / `osc_from_clipboard`: "client tried to read/write clipboard
            // data while window was unfocused"): a background terminal may
            // neither snoop nor overwrite the user's selection. Drop the op -
            // foot likewise returns without queueing anything.
            if !self.kbd_focus {
                let dir = match &op {
                    ClipboardOp::Set { .. } => "write",
                    ClipboardOp::Query { .. } => "read",
                };
                eprintln!("hypothesis: OSC 52 clipboard {dir} ignored while unfocused");
                continue;
            }
            match op {
                ClipboardOp::Set {
                    clipboard,
                    primary,
                    text: Some(t),
                } => {
                    if clipboard {
                        self.copy_to_clipboard(qh, t.clone());
                    }
                    if primary {
                        self.copy_to_primary(qh, t);
                    }
                }
                ClipboardOp::Set {
                    clipboard,
                    primary,
                    text: None,
                } => {
                    if clipboard {
                        self.clear_clipboard();
                    }
                    if primary {
                        self.clear_primary();
                    }
                }
                ClipboardOp::Query {
                    sources,
                    default_clipboard,
                    bel,
                } => {
                    // Try each requested selection in the order the client listed
                    // them and reply from the first that holds data (foot's
                    // `osc_from_clipboard`). An explicit target with no data stays
                    // silent; an EMPTY target (`default_clipboard`) always replies
                    // with `c`, even with no data, like foot. Our own stored text
                    // answers immediately; a foreign offer is drained
                    // asynchronously, the reply sent on completion.
                    //
                    // Both fallbacks are synchronous in foot, so the captured
                    // `bel` is the right flavour (see `OfferAction::Osc52Reply`).
                    let empty_reply = |s: &mut Self, src: u8| {
                        let mut reply = osc52_prefix(src);
                        reply.extend_from_slice(osc52_terminator(bel));
                        s.queue_to_pty(&reply);
                    };
                    if self.pty_out.is_sending_paste_data {
                        // A receive is already in flight: reply without data
                        // rather than mix the two streams - foot's
                        // `osc_from_clipboard` fallback (its FIXME: "we should
                        // wait for the paste to end, then continue with the
                        // OSC-52 reply"). foot sends this via `term_to_slave`,
                        // i.e. queued behind the in-flight paste; so does
                        // `queue_to_pty` here.
                        let found = sources
                            .iter()
                            .copied()
                            .find(|&(primary, _)| self.selection_has_data(primary));
                        if let Some((_, src)) = found {
                            empty_reply(self, src);
                        } else if default_clipboard {
                            empty_reply(self, b'c');
                        }
                    } else {
                        let mut replied = false;
                        for (primary, src) in sources {
                            if self.read_selection(
                                conn,
                                primary,
                                OfferAction::Osc52Reply { src, bel },
                            ) {
                                replied = true;
                                break;
                            }
                        }
                        // foot's empty-target query always replies, even with no
                        // data in any selection.
                        if !replied && default_clipboard {
                            empty_reply(self, b'c');
                        }
                    }
                }
            }
        }
    }
}

/// The desktop-notification subsystem (OSC 9 / 777 / 99): spawning and
/// supervising the `notify-send` helpers, the OSC 99 icon cache, and routing
/// activation/close reports back to the client.
impl State {
    /// Carry out the desktop-notification ops the terminal queued (OSC 9/777/99).
    /// This is the full port of foot's notification path: a `notify-send --wait`
    /// helper per shown notification, *supervised* (its stdout is polled, the
    /// process reaped on close) so that activation/close events can be routed
    /// back to the client, the window raised on click, and `p=close`/`p=alive`/
    /// `--replace-id`/icon-caching all work. foot makes the command a config
    /// template; Hypothesis is config-less, so the invocation is hardcoded to foot's
    /// default arguments.
    fn run_notification_ops(&mut self) {
        for op in std::mem::take(&mut self.term.notification_ops) {
            match op {
                NotificationOp::Show(note) => self.show_notification(*note),
                NotificationOp::Close { id } => self.close_notification(&id),
                NotificationOp::QueryAlive { id } => self.reply_alive(&id),
                NotificationOp::CacheIcon { id, symbolic, data } => {
                    self.cache_icon(id, symbolic, &data);
                }
                NotificationOp::Reset => self.reset_notifications(),
            }
        }
    }

    /// Spawn (and track) a `notify-send --wait` helper for a notification (foot's
    /// `notify_notify`). `o=unfocused` is suppressed while focused, while
    /// `o=invisible` is suppressed until the surface leaves every output.
    fn show_notification(&mut self, note: Notification) {
        let visible = !self.layout.surface_outputs.is_empty();
        if !notification_should_show(note.when, self.kbd_focus, visible) {
            return;
        }

        // notify-send's summary is mandatory, so a body-only notification
        // promotes its body to the summary (foot's `notify_notify`); see
        // `promote_title_body`.
        let (title, body) = promote_title_body(&note);

        // The icon, in foot's resolution order (see `resolve_icon`).
        let icon = self.resolve_icon(&note);

        // `--replace-id`: if a live helper shares this `i=`, reuse its daemon id
        // and silence the old one's reports (foot's `replaces_id` loop).
        let mut replace_id = 0u32;
        if let Some(id) = &note.id {
            for active in &mut self.active_notifications {
                if active.external_id != 0 && active.id.as_deref() == Some(id.as_str()) {
                    replace_id = active.external_id;
                    active.report_activated = false;
                    active.report_closed = false;
                }
            }
        }

        let mut cmd = std::process::Command::new("notify-send");
        cmd.arg("--wait");
        // OSC 99 `f=` overrides the app-name; otherwise our window app-id.
        cmd.arg("--app-name")
            .arg(note.app_id.as_deref().unwrap_or(&self.default_app_id));
        // foot passes `--icon ${app-id}`: the window's own icon as a fallback.
        cmd.arg("--icon").arg(&self.default_app_id);
        if let Some(category) = &note.category {
            cmd.arg("--category").arg(category);
        }
        cmd.arg("--urgency")
            .arg(match note.urgency.unwrap_or(Urgency::Normal) {
                Urgency::Low => "low",
                Urgency::Normal => "normal",
                Urgency::Critical => "critical",
            });
        if let Some(ms) = note.expire_ms {
            cmd.arg("--expire-time").arg(ms.to_string());
        }
        if let Some(icon) = &icon {
            cmd.arg("--hint")
                .arg(format!("STRING:image-path:{}", icon.arg()));
        }
        if note.mute {
            cmd.arg("--hint").arg("BOOLEAN:suppress-sound:true");
        } else if let Some(sound) = &note.sound {
            cmd.arg("--hint").arg(format!("STRING:sound-name:{sound}"));
        }
        if replace_id != 0 {
            cmd.arg("--replace-id").arg(replace_id.to_string());
        }
        // The implicit `default` action makes the body clickable (-> focus);
        // custom buttons follow as 1-indexed actions (foot's action expansion).
        cmd.arg("--action").arg("default=Activate");
        for (i, label) in note.actions.iter().enumerate() {
            cmd.arg("--action").arg(format!("{}={}", i + 1, label));
        }
        cmd.arg("--print-id");
        // `--` so a title/body beginning with '-' is not read as a flag.
        cmd.arg("--").arg(title);
        if let Some(body) = body {
            cmd.arg(body);
        }
        // SAFETY: `reset_child_signals` is async-signal-safe, which is the whole
        // contract for a `pre_exec` closure. foot's `spawn.c` does the same to
        // every child it starts.
        unsafe {
            cmd.pre_exec(|| pty::reset_child_signals());
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());

        let Ok(mut child) = cmd.spawn() else {
            // notify-send absent: a one-off icon temp file drops with `icon`.
            return;
        };
        let stdout = child.stdout.take().expect("stdout was spawned piped");
        // NOTE: helpers are uncapped, matching foot's `notify_notify` (only
        // `--replace-id`/focus throttle either); not a defect to cap.
        self.active_notifications.push(ActiveNotification {
            id: note.id,
            child,
            stdout,
            revents: 0,
            eof: false,
            stdout_buf: Vec::new(),
            external_id: 0,
            activated: false,
            activated_button: 0,
            xdg_token: None,
            button_count: note.actions.len() as u32,
            focus: note.focus,
            report_activated: note.report_activated,
            report_closed: note.report_closed,
            icon,
        });
    }

    /// Resolve a notification's icon in foot's priority: a cached icon (`g=`),
    /// then a symbolic name (`n=`), then a one-off temp file written from raw
    /// `p=icon` bytes, which the notification owns until it closes.
    fn resolve_icon(&self, note: &Notification) -> Option<IconArg> {
        // A `g=` that misses the cache resolves to no icon at all rather than
        // falling through to the next form: foot's `notify_notify` branches on
        // which field is *set*, not on which one resolves, so a miss leaves its
        // `icon_name_or_path` empty and the notification goes out bare. Nothing
        // emptied the cache before a reset could, which is what made the miss
        // reachable and the fall-through worth spelling out.
        if let Some(cache_id) = &note.icon_cache_id {
            return self
                .notification_icons
                .iter()
                .find(|i| &i.id == cache_id)
                .map(|entry| IconArg::Named(entry.icon.arg().into_owned()));
        }
        if let Some(symbolic) = &note.icon {
            return Some(IconArg::Named(symbolic.clone()));
        }
        IconArg::from_data(&note.icon_data)
    }

    /// Populate/replace an OSC 99 icon-cache entry (foot's `notify_icon_add`): a
    /// symbolic name is stored directly; raw bytes are written to a temp file and
    /// referenced by `file://` path. Evicts the oldest entry FIFO when full.
    fn cache_icon(&mut self, id: String, symbolic: Option<String>, data: &[u8]) {
        // A re-used id replaces the old entry (foot's `notify_icon_del` before
        // `notify_icon_add`); its temp file, if any, drops with it.
        self.notification_icons.retain(|i| i.id != id);
        let Some(icon) = symbolic
            .map(IconArg::Named)
            .or_else(|| IconArg::from_data(data))
        else {
            return;
        };
        if self.notification_icons.len() >= NOTIFICATION_ICON_CACHE_MAX {
            self.notification_icons.remove(0);
        }
        self.notification_icons.push(NotifIcon { id, icon });
    }

    /// Programmatically close every live helper with this OSC 99 id (foot's
    /// `notify_close`, default branch): SIGINT the `notify-send --wait` process;
    /// it exits, and the poll loop finalises it (reports + reap) on stdout EOF.
    fn close_notification(&self, id: &str) {
        for active in &self.active_notifications {
            if active.id.as_deref() == Some(id) {
                unsafe {
                    libc::kill(active.child.id() as libc::pid_t, libc::SIGINT);
                }
            }
        }
    }

    /// Reply to an OSC 99 `p=alive` query with the ids of the still-live helpers
    /// (foot's alive branch). Notifications without an `i=` report as `0`.
    ///
    /// Written straight to the PTY (`queue_to_pty`), not via `term.reply`: this
    /// reply is produced while draining `notification_ops`, *after* the poll loop
    /// already flushed `term.reply` this iteration, and `term.reply` is the
    /// channel for the VT parser's *synchronous* answers (DA/DSR/mouse). Routing
    /// it there would leave the reply buffered until some unrelated fd/timer woke
    /// the loop - an indefinite hang for a client blocking on the reply on an
    /// otherwise-idle terminal. foot's `term_to_slave` likewise writes at once.
    fn reply_alive(&mut self, id: &str) {
        let mut reply = format!("\x1b]99;i={id}:p=alive;");
        for (i, active) in self.active_notifications.iter().enumerate() {
            if i > 0 {
                reply.push(',');
            }
            reply.push_str(active.id.as_deref().unwrap_or("0"));
        }
        reply.push_str("\x1b\\");
        self.queue_to_pty(reply.as_bytes());
    }

    /// Finalise an exited notification helper (foot's `notif_done`): raise the
    /// window if it was activated and `a=focus`, send the activation / close
    /// reports back to the client, and unlink its one-off icon temp file. Called
    /// from the SIGCHLD pass with the child already collected, which is where
    /// foot's reaper calls `notif_done` - the stdout drain is a separate handler
    /// there too (`fdm_notify_stdout`).
    ///
    /// Reports go via `queue_to_pty` (an immediate PTY write, foot's
    /// `term_to_slave`), not `term.reply`: like the `p=alive` reply these are
    /// generated long after the parser consumed the request, so the synchronous
    /// reply channel is the wrong home (see [`reply_alive`](Self::reply_alive)).
    fn finalize_notification(&mut self, mut an: ActiveNotification, qh: &QueueHandle<Self>) {
        if an.activated && an.focus {
            // With no token from the daemon, mint our own and let the compositor
            // choose between focusing and merely demanding attention - better
            // than dropping the request, which is all Hypothesis used to do.
            match an.xdg_token.take() {
                Some(token) => self.activate_with_token(&token),
                None => {
                    if !self.set_urgent(qh) {
                        eprintln!("hypothesis: cannot focus window: no activation token available");
                    }
                }
            }
        }
        if an.activated && an.report_activated {
            let id = an.id.as_deref().unwrap_or("0");
            let button = if an.activated_button > 0 {
                an.activated_button.to_string()
            } else {
                String::new()
            };
            let reply = format!("\x1b]99;i={id};{button}\x1b\\");
            self.queue_to_pty(reply.as_bytes());
        }
        if an.report_closed {
            let id = an.id.as_deref().unwrap_or("0");
            let reply = format!("\x1b]99;i={id}:p=close;\x1b\\");
            self.queue_to_pty(reply.as_bytes());
        }
        // `an` drops here with its one-off icon file (foot's `notify_free`).
    }

    /// Drain tracked notification helpers' stdout, foot's `fdm_notify_stdout`
    /// (notify.c): the id the daemon assigned, and any action the user triggered.
    /// The other half of foot's split - `notif_done`, which routes the reports and
    /// frees the record - is
    /// [`finalize_exited_notifications`](Self::finalize_exited_notifications),
    /// run from [`reap_children`](Self::reap_children) where foot's reaper runs it,
    /// and from here on EOF.
    ///
    /// EOF is a state the entry carries rather than the end of its life: the last
    /// line a helper writes (the `xdgtoken=...`) often has no trailing newline, so
    /// only the `consume_stdout(true)` that EOF triggers parses it, and the record
    /// has to outlive its stdout to hold what that parsed. The fd leaves the poll
    /// set there instead, foot's `fdm_del` on the same hangup.
    ///
    /// One read per wake, and only while stdout is open: the pipe is blocking, so
    /// a read-until-EAGAIN loop could block on a helper that has not finished.
    ///
    /// Readiness is read from the entry's own
    /// [`revents`](ActiveNotification::revents), which the loop hands over the
    /// moment `poll` returns. Nothing here has to know where in the `pollfd`
    /// array a helper sat, so a reset that freed every record and a notification
    /// shown since are both harmless.
    fn poll_notifications(&mut self, qh: &QueueHandle<Self>) {
        // Drain first, then finalise: each pass borrows only what it needs, so no
        // entry has to leave the list to be read (draining touches the entry
        // alone; finalising needs the whole window).
        let mut reached_eof = false;
        for an in &mut self.active_notifications {
            // Taken, not read: an entry shown since the poll carries a zero here
            // and one already drained must not act on the same wake twice.
            let revents = std::mem::take(&mut an.revents);
            // Drain stdout while it is open and the fd fired (foot's
            // `fdm_notify_stdout`). One read per wake: the pipe is blocking, so a
            // read-until-EAGAIN loop could block; poll already told us it is ready.
            if !an.eof && revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut buf = [0u8; 512];
                match an.stdout.read(&mut buf) {
                    Ok(0) => {
                        an.eof = true; // helper closed stdout (it is exiting)
                        an.consume_stdout(true); // flush the trailing (newline-less) line
                        reached_eof = true;
                    }
                    Ok(n) => {
                        an.stdout_buf.extend_from_slice(&buf[..n]);
                        an.consume_stdout(false);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        an.eof = true;
                        an.consume_stdout(true);
                        reached_eof = true;
                    }
                }
            }
        }
        // A helper whose pipe just closed may already have been collected - by a
        // SIGCHLD pass that another child's exit brought on while its last line
        // was still unread. Its pipe leaves the set with EOF, so this is the last
        // wake it gets; one that has not exited yet still has its own SIGCHLD to
        // come, which finds it from `reap_children`.
        if reached_eof {
            self.finalize_exited_notifications(qh);
        }
    }

    /// Forget every tracked notification and empty the icon cache, foot's
    /// `term_reset` common path (its `notify_free` loop over
    /// `active_notifications`, then `notify_icon_free` over
    /// `notification_icons`).
    ///
    /// The record goes, as `notify_free` frees it: the stdout pipe closes with
    /// it (foot's `fdm_del` of `stdout_fd`) and the one-off icon temp file
    /// unlinks. The helper keeps running and its notification stays on screen -
    /// only the pid is kept, moved to [`reaping`](Self::reaping) so the child
    /// can be collected. Nothing reads a record that is gone, which is what
    /// makes the "a forgotten notification never reports back" property
    /// structural rather than a filter every reader has to remember.
    fn reset_notifications(&mut self) {
        for an in std::mem::take(&mut self.active_notifications) {
            self.reaping.push(an.child);
        }
        self.notification_icons.clear();
    }

    /// Collect the helpers a reset let go of, foot's `reaper.c` - which collects
    /// them with one `waitpid(-1, WNOHANG)` per SIGCHLD and dispatches by pid.
    /// Each is asked instead, the children being owned here rather than held as
    /// bare pids: a `try_wait` that finds one still running simply leaves it for
    /// the next pass.
    fn reap_detached(&mut self) {
        self.reaping
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
    }

    /// Let go of the notification helpers on the way out, foot's `term_destroy`
    /// (its `notify_free` loop over `active_notifications`, then
    /// `notify_icon_free` over `notification_icons`).
    ///
    /// The helpers are left running, so a notification raised before the window
    /// closed stays on the desktop to be read or clicked. They used to be
    /// SIGINT'd here, which foot does for `p=close` alone (`notify.c`
    /// `notify_close`) and never on the way out: `notify_free` drops the helper's
    /// stdout and the record, and the child is the reaper's business. Nothing is
    /// stranded by letting them be - they are reparented to init as this process
    /// exits, and `notify-send --wait` ends when the notification does. The ones
    /// still waiting to be collected go the same way, uncollected.
    ///
    /// Dropping the entries is the whole of the work: the one-off icon temp
    /// files unlink with the owners that go with them, as `notify_free` unlinks
    /// `icon_path`.
    fn cleanup_notifications(&mut self) {
        self.active_notifications.clear();
        self.notification_icons.clear();
        self.reaping.clear();
    }
}

impl State {
    /// Raise/focus our window using an activation token someone else minted
    /// (foot's `wayl_activate`): the token is ready to use, so we activate the
    /// surface directly. Today that is only a notification daemon's token.
    fn activate_with_token(&self, token: &str) {
        if let (Some(mgr), Some(surface)) = (&self.activation_mgr, &self.surface) {
            mgr.activate(token.to_string(), surface);
        }
    }

    /// Ask for our own activation token and activate ourselves with it, foot's
    /// `wayl_win_set_urgent`. Called for a BEL while unfocused, and when a
    /// notification is activated with `a=focus` but the daemon minted no token
    /// of its own.
    ///
    /// Self-activation carries no seat or serial, so it has none of the recent
    /// user interaction a compositor requires to grant focus. That is the point:
    /// the compositor is left to decide, and demanding attention (urgency /
    /// "needs attention" / a taskbar highlight) is the usual answer.
    ///
    /// Returns whether a request went out. The notification path uses that to
    /// log a dropped focus request; the BEL path ignores it, having no fallback
    /// (see `bell-urgent-no-red-margins` in `doc/port.rst`).
    fn set_urgent(&mut self, qh: &QueueHandle<Self>) -> bool {
        if self.urgency_token_pending {
            return true;
        }
        let (Some(mgr), Some(surface)) = (&self.activation_mgr, &self.surface) else {
            return false;
        };
        let token = mgr.get_activation_token(qh, ());
        token.set_surface(surface);
        token.commit();
        self.urgency_token_pending = true;
        true
    }
}

impl State {
    /// Take ownership of the primary selection (the drag-to-select buffer).
    /// Mirrors foot's `selection_to_primary`.
    fn copy_to_primary(&mut self, qh: &QueueHandle<Self>, text: String) {
        let (Some(mgr), Some(dev)) = (
            self.clipboard.primary_mgr.clone(),
            self.clipboard.primary_device.clone(),
        ) else {
            return;
        };
        let source = mgr.create_source(qh, ());
        for mime in OFFER_MIME_TYPES {
            source.offer((*mime).to_string());
        }
        dev.set_selection(Some(&source), self.last_serial);
        if let Some(old) = self.clipboard.primary_source.replace(source) {
            old.destroy();
        }
        self.clipboard.primary_text = Some(text);
    }

    /// Copy a freshly-completed mouse selection to whichever selection(s) the
    /// configured [`SELECTION_TARGET`] names (foot's `selection-target`, applied
    /// in `selection_finalize`). Foot defaults to the primary selection only.
    fn commit_selection(&mut self, qh: &QueueHandle<Self>, text: String) {
        match SELECTION_TARGET {
            SelectionTarget::None => {}
            SelectionTarget::Primary => self.copy_to_primary(qh, text),
            SelectionTarget::Clipboard => self.copy_to_clipboard(qh, text),
            SelectionTarget::Both => {
                self.copy_to_primary(qh, text.clone());
                self.copy_to_clipboard(qh, text);
            }
        }
    }

    /// Begin draining a foreign selection offer without blocking the event
    /// loop, mirroring foot's `begin_receive_clipboard` (`selection.c`): make a
    /// pipe, hand the owner the write end via `recv`, and register the
    /// non-blocking read end in `pending_reads` for the poll loop to drain
    /// (foot registers it with its fdm on EPOLLIN). `action` runs on
    /// completion.
    fn start_offer_read(
        &mut self,
        conn: &Connection,
        recv: impl FnOnce(BorrowedFd),
        mime: OfferMime,
        action: OfferAction,
    ) {
        // Every receive streams to the PTY as it arrives (foot's `fdm_receive`):
        // the decoder (by MIME) carries at most a partial URI line, the sink (by
        // action) a deferred `\r` or partial base64 group.
        let pastes = matches!(action, OfferAction::Paste | OfferAction::DndFinish(_));
        // The pipe comes first so its failure can follow foot's per-path shape:
        // a failed DnD drop is abandoned silently - foot's `drop` pipes before
        // any framing, and its failure path frees the context with the offer
        // destroyed later, never finished (no `receive` was ever issued for
        // it, and a `finish` would tell a move-action source the transfer
        // succeeded).
        let mut fds = [0i32; 2];
        let piped = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0;
        if !piped {
            if let OfferAction::DndFinish(offer) = &action {
                offer.destroy();
            } else {
                // A paste / OSC 52 query completes empty instead: in foot the
                // framing has already gone out when its pipe (inside
                // `text_from_clipboard`) fails, and the failure calls `done()`
                // - byte-for-byte what `complete_now` emits around no data.
                action.complete_now(&mut self.pty_out, self.pty.live_master(), &self.term, &[]);
            }
            return;
        }
        // Bracketed framing: foot emits the opening `ESC[200~` at paste *start*,
        // before any data and on every path (`selection_from_{clipboard,primary}`
        // and the DnD `drop`, `text/uri-list` included), and captures the state
        // the content is sanitised with (`ctx->bracketed`). The closing marker
        // re-checks the live state at completion (`OfferAction::done`, foot's
        // `receive_offer_done`).
        let bracketed = pastes && self.term.bracketed_paste;
        if bracketed {
            self.queue_paste_to_pty(b"\x1b[200~");
        }
        // The OSC 52 reply is framed the same way: prefix before the receive
        // begins (foot's `osc_from_clipboard`), terminator at completion.
        if let OfferAction::Osc52Reply { src, .. } = &action {
            self.queue_paste_to_pty(&osc52_prefix(*src));
        }
        let [rd, wr] = fds;
        recv(unsafe { BorrowedFd::borrow_raw(wr) });
        let _ = conn.flush(); // push the receive request to the compositor
        unsafe { libc::close(wr) };
        let rd = unsafe { OwnedFd::from_raw_fd(rd) };
        set_nonblocking(rd.as_fd());
        self.pty_out.begin_paste();
        let decoder = if mime == OfferMime::UriList {
            OfferDecoder::Uri {
                line: Vec::new(),
                add_space: false,
                // Captured at begin time, like foot's `quote_paths`.
                quote: !self.term.alt_screen,
            }
        } else {
            OfferDecoder::Plain
        };
        let sink = if matches!(action, OfferAction::Osc52Reply { .. }) {
            OfferSink::Osc52 {
                carry: [0; 3],
                len: 0,
            }
        } else {
            OfferSink::Paste {
                pending_cr: false,
                bracketed,
            }
        };
        self.pending_reads.push(PendingRead {
            fd: rd,
            deadline_ms: monotonic_ms() + OFFER_INACTIVITY_MS,
            done: false,
            action,
            decoder,
            sink,
        });
    }

    /// Drain the in-flight foreign-selection reads from the poll loop: foot's
    /// `fdm_receive` + `fdm_receive_timeout`. Entries `< polled` had a pollfd
    /// this iteration (at `fds[base..]`); later ones were pushed after the
    /// poll and wait for the next. A readable entry is read until it would
    /// block, re-arming its inactivity deadline (foot re-arms its 2 s timerfd
    /// on every wakeup); EOF, a hard error or deadline expiry completes it
    /// ([`PendingRead::finish`]). One `text/uri-list` edge vs foot: foot's
    /// timeout skips its `finish` hook and drops an unterminated final URI,
    /// where Hypothesis still decodes it (port.rst: clipboard-receive-edges).
    fn drain_offer_reads(&mut self, fds: &[libc::pollfd], base: usize, polled: usize) {
        let now = monotonic_ms();
        let master = self.pty.live_master();
        for (i, pr) in self.pending_reads.iter_mut().enumerate() {
            if i < polled
                && fds[base + i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            {
                pr.deadline_ms = now + OFFER_INACTIVITY_MS;
                pr.stream(&mut self.pty_out, master);
            }
            if !pr.done && now >= pr.deadline_ms {
                eprintln!(
                    "hypothesis: no selection data received in {} s, aborting",
                    OFFER_INACTIVITY_MS / 1000
                );
                pr.done = true;
            }
        }
        // Completed entries leave the list in order, each finishing into the
        // output; the remaining pollfd indices stay valid because the loop
        // above has already consulted them.
        for pr in self.pending_reads.extract_if(.., |pr| pr.done) {
            pr.finish(&mut self.pty_out, master, &self.term);
        }
        // All paste data is out (the list was non-empty on entry, so this is
        // exactly "the last receive just completed"): release the held-back
        // non-paste bytes. Concurrent receives (a drop landing during a
        // keyboard paste) wait for each other here, where foot releases on the
        // first completion (port.rst: paste-hold-until-all-receives-done).
        if self.pending_reads.is_empty() {
            self.pty_out.end_paste(master);
        }
    }

    /// Whether the clipboard (or, with `primary`, the primary selection)
    /// holds anything: our own stored text, or a foreign offer. The probe
    /// behind foot's `selection_{clipboard,primary}_has_data`, which checks
    /// only that the offer exists - MIME usability does not matter, since
    /// `read_selection` completes (with empty data) even for an offer with no
    /// usable type.
    ///
    /// Keep this a pure function of `primary`: `ClipboardOp::Query` lists each
    /// selection once on the strength of that (see its WARNING).
    fn selection_has_data(&self, primary: bool) -> bool {
        if primary {
            self.clipboard.primary_text.is_some() || self.clipboard.primary_offer.is_some()
        } else {
            self.clipboard.clipboard_text.is_some() || self.clipboard.clipboard_offer.is_some()
        }
    }

    /// Read the clipboard (or, with `primary`, the primary selection) and
    /// dispatch it per `action`: our own stored text completes immediately (no
    /// Wayland round-trip, no self-deadlock against our own data-source
    /// handler), a foreign offer is drained asynchronously
    /// (`start_offer_read`) with `action` firing on completion. An offer with
    /// no usable MIME type completes immediately with empty data - foot never
    /// checks the MIME before starting (`selection_from_{clipboard,primary}`
    /// and `osc_from_clipboard` gate on offer presence only), so the action
    /// still runs. Returns whether there was a selection at all (`false`: no
    /// offer). Shared by `paste` and the OSC 52 query in `run_clipboard_ops`.
    ///
    /// WARNING: the `false` return must leave everything untouched, so that
    /// calling again with the same `primary` answers the same.
    /// `ClipboardOp::Query` lists each selection once on the strength of that
    /// (see its WARNING).
    fn read_selection(&mut self, conn: &Connection, primary: bool, action: OfferAction) -> bool {
        let master = self.pty.live_master();
        // Our own stored text when we own the selection.
        let own = if primary {
            &self.clipboard.primary_text
        } else {
            &self.clipboard.clipboard_text
        };
        if let Some(text) = own {
            if let OfferAction::Osc52Reply { src, .. } = &action {
                // The own-text shortcut has no foot counterpart (port.rst:
                // paste-own-text-shortcut): foot receives its own offer
                // through the normal asynchronous pipe, so its reply ends with
                // the live terminator sampled at completion -
                // `OfferAction::done`, not `complete_now`'s captured
                // synchronous form (see `OfferAction::Osc52Reply`).
                self.pty_out.queue_paste(master, &osc52_prefix(*src));
                self.pty_out
                    .queue_paste(master, &base64::encode(text.as_bytes()));
                action.done(&mut self.pty_out, master, &self.term);
            } else {
                action.complete_now(&mut self.pty_out, master, &self.term, text.as_bytes());
            }
            return true;
        }
        // Otherwise drain the foreign offer over a pipe, requesting the best
        // MIME type it advertised (tracked in the offer's user-data); a
        // `text/uri-list` decodes to (quoted, off the alt screen) paths on
        // completion. The two protocol families' offer types are unrelated, so
        // this last step still branches.
        if primary {
            let Some(offer) = self.clipboard.primary_offer.clone() else {
                return false;
            };
            let mime = offer_mime(&offer);
            let Some(mime_str) = mime.as_str() else {
                action.complete_now(&mut self.pty_out, master, &self.term, &[]);
                return true;
            };
            self.start_offer_read(
                conn,
                |fd| offer.receive(mime_str.to_string(), fd),
                mime,
                action,
            );
        } else {
            let Some(offer) = self.clipboard.clipboard_offer.clone() else {
                return false;
            };
            let mime = offer_mime(&offer);
            let Some(mime_str) = mime.as_str() else {
                action.complete_now(&mut self.pty_out, master, &self.term, &[]);
                return true;
            };
            self.start_offer_read(
                conn,
                |fd| offer.receive(mime_str.to_string(), fd),
                mime,
                action,
            );
        }
        true
    }

    /// Paste from the clipboard or primary selection into the PTY. When we own
    /// the selection the stored text is injected directly (avoiding a Wayland
    /// round-trip to ourselves); otherwise the foreign offer is drained
    /// asynchronously and pastes when it completes.
    fn paste(&mut self, conn: &Connection, kind: PasteKind) {
        // A paste request while a receive is already in flight is ignored -
        // foot's `selection_from_{clipboard,primary}` ("We're already
        // pasting..."): key auto-repeat against a slow selection owner would
        // otherwise pile up concurrent receives.
        if self.pty_out.is_sending_paste_data {
            return;
        }
        let primary = matches!(kind, PasteKind::Primary);
        self.read_selection(conn, primary, OfferAction::Paste);
    }

    /// Handle a drag-and-drop offer entering our surface, mirroring foot's
    /// `enter`. Accept the best advertised text MIME with a COPY action when the
    /// offer is over our grid and usable, else reject it (foot rejects when the
    /// pointer isn't over the grid or no text type was offered). The offer object
    /// is held until the matching drop/leave. A stale offer (no intervening
    /// leave) is destroyed first.
    fn dnd_enter(
        &mut self,
        serial: u32,
        surface: &wl_surface::WlSurface,
        offer: Option<wl_data_offer::WlDataOffer>,
    ) {
        use wl_data_device_manager::DndAction;
        if let Some(old) = self.clipboard.dnd_offer.take() {
            old.destroy();
        }
        let Some(offer) = offer else { return };
        let mime = offer_mime(&offer);
        // Hypothesis has a single grid surface, so "over the grid" is just our
        // surface - and, like foot's `enter` (which skips a terminal whose
        // `is_sending_paste_data` is set), a window already receiving paste
        // data rejects the drop the same way as a drag outside the grid.
        let over_grid =
            self.surface.as_ref() == Some(surface) && !self.pty_out.is_sending_paste_data;
        self.clipboard.dnd_accepted = if let (true, Some(mime_str)) = (over_grid, mime.as_str()) {
            offer.accept(serial, Some(mime_str.to_string()));
            offer.set_actions(DndAction::Copy, DndAction::Copy);
            true
        } else {
            offer.accept(serial, None);
            offer.set_actions(DndAction::empty(), DndAction::empty());
            false
        };
        self.clipboard.dnd_offer = Some(offer);
    }

    /// The drag left without dropping (foot's `leave`): drop the held offer.
    fn dnd_leave(&mut self) {
        self.clipboard.dnd_accepted = false;
        if let Some(offer) = self.clipboard.dnd_offer.take() {
            offer.destroy();
        }
    }

    /// The drag was dropped on us (foot's `drop`): drain the offer
    /// asynchronously; the paste (`text/uri-list` decoded to paths, bracketed
    /// when enabled) plus the `finish`/`destroy` run on completion. An offer
    /// we rejected at enter shouldn't reach drop; bail out destroying it if it
    /// does (foot warns).
    fn dnd_drop(&mut self, conn: &Connection) {
        let accepted = std::mem::take(&mut self.clipboard.dnd_accepted);
        let Some(offer) = self.clipboard.dnd_offer.take() else {
            return;
        };
        let mime = offer_mime(&offer);
        let Some(mime_str) = mime.as_str().filter(|_| accepted) else {
            offer.destroy();
            return;
        };
        let action = OfferAction::DndFinish(offer.clone());
        self.start_offer_read(
            conn,
            |fd| offer.receive(mime_str.to_string(), fd),
            mime,
            action,
        );
    }

    /// Update the click counter for a press on `button`.
    /// Mirrors foot's button-count state: the count continues when the same
    /// button is pressed within the multi-click window after its last release,
    /// using `CLOCK_MONOTONIC` instead of Wayland event timestamps; pointer motion
    /// to a different cell resets it separately.
    fn record_button_press(&mut self, button: i32) {
        let now = monotonic_ms();
        let quick = now.saturating_sub(self.pointer.last_button_ms) <= MULTI_CLICK_MS;
        if quick && self.pointer.last_released_button == button {
            self.pointer.click_count += 1;
        } else {
            self.pointer.click_count = 1;
        }
        self.pointer.last_button_ms = now;
    }

    fn click_selection_kind(&self) -> SelectionKind {
        match self.pointer.click_count {
            1 => SelectionKind::Char,
            2 => SelectionKind::Word,
            3 => SelectionKind::Quote,
            _ => SelectionKind::Line,
        }
    }
}

/// An in-flight foreign-selection read: the receive pipe's read end plus what
/// to do with the data once the owner finishes writing. The poll-loop analogue
/// of foot's `clipboard_receive` context (`selection.c`): the read end is
/// non-blocking and drained from the poll loop (`State::drain_offer_reads`),
/// so a slow owner never stalls the terminal. Only used for *foreign*
/// selections, so the writer is another process - no risk of deadlocking
/// against our own data-source handler.
struct PendingRead {
    /// Non-blocking read end of the receive pipe (closed on drop).
    fd: OwnedFd,
    /// Monotonic-ms inactivity deadline, re-armed on every received chunk -
    /// foot's 2 s per-receive timerfd (`fdm_receive_timeout`).
    deadline_ms: i64,
    /// Finished (EOF / hard error / timeout): run the finish hooks and drop.
    done: bool,
    action: OfferAction,
    /// Chunk decoder by MIME type (foot's `ctx->decoder`).
    decoder: OfferDecoder,
    /// Decoded-byte consumer by action (foot's `ctx->cb`).
    sink: OfferSink,
}

impl PendingRead {
    /// Read the pipe until it would block, running each chunk through the
    /// decoder and sink straight to the PTY (foot's `fdm_receive` ->
    /// `ctx->decoder` -> `ctx->cb`). Sets `done` on EOF or a hard error; the
    /// carried tails and the closing framing are emitted in
    /// [`Self::finish`].
    fn stream(&mut self, out: &mut PtyOut, master: Option<BorrowedFd>) {
        let decoder = &mut self.decoder;
        let sink = &mut self.sink;
        // Decode each chunk straight into the output buffer (the paste channel
        // bypasses the hold-back queue), flushing per chunk until the master
        // fills - foot's write-as-you-go `term_paste_data_to_slave`, backlog
        // skip included (see `PtyOut::write_with`). On a hard error the
        // decoded prefix is already out, so completing is right either way
        // (`done` is always false on entry: a completed entry leaves
        // `pending_reads` on the wake it completes).
        self.done = read_nonblocking_with(self.fd.as_fd(), |chunk| {
            out.write_with(master, |buf| decoder.feed(chunk, sink, buf));
        });
    }

    /// Complete a drained offer: flush the decoder and sink carries (foot's
    /// `ctx->finish` and the `done` callback's final quartet), then run the
    /// shared completion ([`OfferAction::done`]). Runs with whatever arrived
    /// - on EOF, on a hard read error and on the inactivity timeout alike.
    fn finish(self, out: &mut PtyOut, master: Option<BorrowedFd>, term: &Terminal) {
        let Self {
            mut decoder,
            mut sink,
            action,
            ..
        } = self;
        out.write_with(master, |buf| decoder.finish(&mut sink, buf));
        action.done(out, master, term);
    }
}

/// The OSC 52 reply prefix, up to and including the separator before the
/// base64 payload.
fn osc52_prefix(src: u8) -> Vec<u8> {
    format!("\x1b]52;{};", src as char).into_bytes()
}

/// The OSC 52 reply terminator for the given BEL/ST flavour.
fn osc52_terminator(bel: bool) -> &'static [u8] {
    if bel { b"\x07" } else { b"\x1b\\" }
}

/// What a [`PendingRead`] does with the received data on completion.
enum OfferAction {
    /// Paste into the PTY.
    Paste,
    /// Reply to an OSC 52 query: `ESC ] 52 ; <src> ; <base64>` + ST/BEL.
    ///
    /// `bel` is the query's own terminator, captured at parse. Which flavour a
    /// reply ends with follows foot's *observable* timing, case by case:
    ///
    /// - The foreign receive completes asynchronously, sampling the live
    ///   `osc_bel` (`OfferAction::done` - foot's `from_clipboard_done` runs
    ///   on a later loop iteration and reads `term->vt.osc.bel` then).
    /// - The own-text reply likewise samples live: foot has no own-text
    ///   shortcut - it receives its own offer through the normal async pipe
    ///   (port.rst: paste-own-text-shortcut).
    /// - No-usable-MIME and failed-pipe replies use the captured `bel`
    ///   (`complete_now` / the in-flight and empty fallbacks): foot
    ///   completes those inline during OSC dispatch, where the live value
    ///   still names the query - Hypothesis defers clipboard ops past chunk
    ///   parsing, so only the capture does.
    Osc52Reply { src: u8, bel: bool },
    /// A drag-and-drop drop: paste, then `finish` + `destroy` the offer.
    DndFinish(wl_data_offer::WlDataOffer),
}

/// How each action completes into the slave output. Both take the output,
/// the live master and the terminal (for the bracketed mode and the OSC 52
/// terminator, sampled at completion) explicitly rather than `&mut State`, so
/// `read_selection` can run them while it still borrows the clipboard text
/// they write.
impl OfferAction {
    /// Complete a selection receive, streamed and buffered alike: the single
    /// site for the closing `ESC[201~` and the DnD offer teardown, like foot,
    /// where every path funnels into `receive_offer_done` (DnD via its
    /// `receive_dnd_done` wrapper, which finishes/destroys the offer first).
    /// The actions that stream also start through `start_offer_read`; this is
    /// the tail every completion shares.
    /// The closer re-checks the *live* bracketed state, not the one captured
    /// at receive start: foot samples `term->bracketed_paste` at completion.
    fn done(&self, out: &mut PtyOut, master: Option<BorrowedFd>, term: &Terminal) {
        if let Self::DndFinish(offer) = self {
            offer.finish();
            offer.destroy();
        }
        if matches!(self, Self::Osc52Reply { .. }) {
            // The OSC 52 reply is not a paste: it ends with the reply
            // terminator instead of a marker. Like the closer, the BEL/ST
            // choice samples the *live* state - foot's `from_clipboard_done`
            // reads `term->vt.osc.bel` at completion, so an OSC parsed during
            // the receive retargets the terminator (the synchronous replies
            // use the captured `bel` instead; see `OfferAction::Osc52Reply`).
            out.queue_paste(master, osc52_terminator(term.vt.osc_bel));
        } else if term.bracketed_paste {
            out.queue_paste(master, b"\x1b[201~");
        }
    }

    /// Complete a selection read whose start and completion coincide: our own
    /// stored text, or a foreign offer with no usable MIME type (empty
    /// `data`). The framing is the same as a foreign receive - opener (or OSC
    /// 52 reply prefix) now, content, then the live-checked closer or the
    /// query's captured terminator (foot's `selection_from_clipboard` +
    /// `receive_offer_done`; for the no-MIME case
    /// `text_from_clipboard`'s `DATA_OFFER_MIME_UNSET` check calls `done()`
    /// straight away, so a bracketed paste still delivers its
    /// `ESC[200~ ESC[201~` pair).
    fn complete_now(
        &self,
        out: &mut PtyOut,
        master: Option<BorrowedFd>,
        term: &Terminal,
        data: &[u8],
    ) {
        match self {
            Self::Paste | Self::DndFinish(_) => {
                // This arm is exactly `start_offer_read`'s `pastes` predicate
                // (foot's `drop` brackets a DnD paste like a keyboard paste),
                // so only the mode gates the framing.
                let bracketed = term.bracketed_paste;
                if bracketed {
                    out.queue_paste(master, b"\x1b[200~");
                }
                out.paste(master, data, bracketed);
                self.done(out, master, term);
            }
            Self::Osc52Reply { src, bel } => {
                // A synchronous reply, whole and terminated with the query's
                // captured `bel` - foot completes these cases inline during
                // OSC dispatch (see `OfferAction::Osc52Reply`).
                out.queue_paste(master, &osc52_prefix(*src));
                out.queue_paste(master, &base64::encode(data));
                out.queue_paste(master, osc52_terminator(*bel));
            }
        }
    }
}

/// Read from `fd` until the read would block, handing each chunk to `sink`.
/// Returns whether the stream finished: EOF, or a hard error - the data read
/// so far has already been delivered then, matching foot's `fdm_receive`,
/// whose streaming has passed it on by the time an error breaks its read loop.
fn read_nonblocking_with(fd: BorrowedFd, mut sink: impl FnMut(&[u8])) -> bool {
    let mut chunk = [0u8; 4096];
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        match n.cmp(&0) {
            std::cmp::Ordering::Greater => sink(&chunk[..n as usize]),
            std::cmp::Ordering::Equal => return true, // EOF: writer closed
            std::cmp::Ordering::Less => {
                let err = std::io::Error::last_os_error();
                match err.kind() {
                    std::io::ErrorKind::WouldBlock => return false,
                    std::io::ErrorKind::Interrupted => {} // retry
                    _ => return true,
                }
            }
        }
    }
}

/// A clipboard/primary-selection send that a slow reader didn't accept in one
/// write. The `OwnedFd` keeps the pipe open until the write completes (the entry
/// is dropped) or a hard error gives up. Mirrors foot's `fdm_send` continuation
/// state: `data` is the unwritten remainder as of the first write (foot's
/// `clipboard_send::data`), `off` how much of it has gone out since.
struct PendingWrite {
    fd: OwnedFd,
    data: Vec<u8>,
    off: usize,
}

/// Begin a clipboard/primary-selection send without blocking the event loop.
/// Sets the fd non-blocking and attempts one write straight from the stored
/// `text`; if the reader took it all the fd is closed here (dropped), otherwise
/// only the remainder is copied into `pending` and finished from the poll loop
/// on `POLLOUT`. foot's `send_clipboard_or_primary` (selection.c) does exactly
/// this, `xstrdup`ing `&selection[async_idx]` on `ASYNC_WRITE_REMAIN`. That
/// copy is what lets the stored text be replaced or cleared (`Cancelled`) while
/// a slow reader is still draining.
fn start_clipboard_send(pending: &mut Vec<PendingWrite>, fd: OwnedFd, text: &[u8]) {
    set_nonblocking(fd.as_fd());
    match write_nonblocking(fd.as_fd(), text, 0) {
        Some(off) if off < text.len() => {
            pending.push(PendingWrite {
                fd,
                data: text[off..].to_vec(),
                off: 0,
            });
        }
        _ => {} // complete, or a hard error: drop fd, closing the pipe
    }
}

/// Set a file descriptor non-blocking (foot sets `O_NONBLOCK` on the send fd
/// before its first `async_write`). Best-effort: a failed `fcntl` just leaves
/// the fd blocking, which the partial-write path below still handles correctly.
fn set_nonblocking(fd: BorrowedFd) {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Write `data[off..]` to `fd` until it would block, returning the new offset
/// (`== data.len()` means complete). `None` on a hard error (the caller drops
/// the fd and gives up). A zero-length `write` (reader gone) reports complete.
fn write_nonblocking(fd: BorrowedFd, data: &[u8], mut off: usize) -> Option<usize> {
    // NOTE: deliberately *not* unified with `PtyOut::flush`'s partial-write loop -
    // the zero-write and EINTR semantics differ per channel (see the note there).
    while off < data.len() {
        let n = unsafe {
            libc::write(
                fd.as_raw_fd(),
                data.as_ptr().add(off).cast::<libc::c_void>(),
                data.len() - off,
            )
        };
        match n.cmp(&0) {
            std::cmp::Ordering::Greater => off += n as usize,
            std::cmp::Ordering::Equal => return Some(data.len()),
            std::cmp::Ordering::Less => match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::Interrupted => {} // retry
                std::io::ErrorKind::WouldBlock => return Some(off),
                _ => return None,
            },
        }
    }
    Some(off)
}

/// Map a Linux/evdev mouse button code to an X button number (0 = unknown).
fn wl_button_to_x(button: u32) -> i32 {
    match button {
        0x110 => 1,  // BTN_LEFT
        0x112 => 2,  // BTN_MIDDLE
        0x111 => 3,  // BTN_RIGHT
        0x113 => 8,  // BTN_SIDE
        0x114 => 9,  // BTN_EXTRA
        0x115 => 10, // BTN_FORWARD
        0x116 => 11, // BTN_BACK
        0x117 => 12, // BTN_TASK
        _ => 0,
    }
}

/// Launch `xdg-open <url>` detached, to open an OSC-8 hyperlink in the user's
/// default handler. Takes the URI as raw bytes (foot stores and launches the
/// unvalidated OSC payload byte-for-byte), so a non-UTF-8 link opens too.
/// Double-forks so the launcher is reparented to init: the event loop only reaps
/// the shell child, so a directly-forked launcher would linger as a zombie. All
/// allocation happens before `fork()`; the child path calls only
/// async-signal-safe libc functions.
pub fn open_url(url: &[u8]) {
    let prog = CString::new("xdg-open").unwrap();
    // A URL with an embedded NUL can't be passed to exec - drop it.
    let Ok(arg) = CString::new(url) else {
        return;
    };
    let argv = [prog.as_ptr(), arg.as_ptr(), std::ptr::null()];
    let devnull = CString::new("/dev/null").unwrap();

    // SAFETY: the child runs only async-signal-safe calls (setsid/open/dup2/
    // close/_exit) on memory built above, plus `execvp` - which is not on that
    // list, since its PATH search may allocate. A fork from a threaded process
    // gives the child one thread and every lock frozen as it stood, so that
    // allocation would deadlock had another thread held the allocator.
    //
    // `fork` is what rules that out, not anything here: it takes the allocator's
    // locks before the clone and resets them in the child (glibc runs
    // `__run_prefork_handlers` ahead of `_Fork`), so a thread part way through an
    // allocation delays the fork rather than freezing a held lock into it.
    // `_Fork` skips those handlers and would *not* be safe here. foot's `spawn`
    // (spawn.c) forks and `execvp`s the same way with its render threads running.
    //
    // Note it is not enough that no worker is painting: a pre-apply job
    // (`State::post_preapply`) runs on a render thread while the event loop
    // does, and frees its `Box<Preapply>` when it ends.
    unsafe {
        match libc::fork() {
            0 => {
                // Intermediate child: fork the launcher, then exit immediately so
                // the grandchild (xdg-open) is orphaned onto init.
                if libc::fork() == 0 {
                    libc::setsid();
                    let fd = libc::open(devnull.as_ptr(), libc::O_RDWR);
                    if fd >= 0 {
                        libc::dup2(fd, 0);
                        libc::dup2(fd, 1);
                        libc::dup2(fd, 2);
                        if fd > 2 {
                            libc::close(fd);
                        }
                    }
                    libc::execvp(prog.as_ptr(), argv.as_ptr());
                    libc::_exit(127);
                }
                libc::_exit(0);
            }
            pid if pid > 0 => {
                // Reap the intermediate child (it _exit(0)s at once); the
                // grandchild reparents to init, which reaps it.
                let mut status = 0;
                libc::waitpid(pid, &raw mut status, 0);
            }
            _ => {} // fork failed; nothing sensible to do
        }
    }
}

/// Round `n` up to the nearest multiple of `m` (`m >= 1`). Used to keep the
/// buffer a multiple of the buffer scale, as Wayland requires.
fn round_up(n: i32, m: i32) -> i32 {
    div_ceil(n, m) * m
}

/// Round a non-negative division up (`den >= 1`). (`i32::div_ceil` is still
/// unstable - `int_roundings` - and these are small pixel counts, so there is no
/// overflow concern in doing it by hand.)
fn div_ceil(num: i32, den: i32) -> i32 {
    debug_assert!(num >= 0 && den >= 1);
    (num + den - 1) / den
}

/// Round a non-negative division to the nearest integer (ties away from zero,
/// matching the fractional-scale spec's "halfway away from zero" for toplevels).
/// All window dimensions are non-negative, so the simple `+den/2` form suffices.
fn div_round(num: i32, den: i32) -> i32 {
    (num + den / 2) / den
}

/// The smallest logical (viewport destination) extent whose buffer still covers
/// a grid `dev` device pixels wide/tall.
///
/// `compute_layout`'s viewport path re-derives the buffer as
/// `div_round(dest * scale_120, SCALE_UNIT)`, so scaling `dev` down by the plain
/// ratio - rounding to nearest on the way down and again on the way up - can
/// lose a pixel: at scale 1.75 a 17-row grid of 30px cells goes 510 -> 291 ->
/// 509, one short of the grid the buffer has to hold. Inverting that second
/// `div_round` instead gives the least destination that covers `dev`:
/// `dest * scale_120 + SCALE_UNIT / 2 >= dev * SCALE_UNIT`. Wherever the plain
/// ratio already covers, this is the same value.
fn dest_covering(dev: i32, scale_120: i32) -> i32 {
    div_ceil(dev * SCALE_UNIT - SCALE_UNIT / 2, scale_120)
}

/// The least logical extent that still holds one whole cell on an axis: both the
/// floor [`compute_axis`] lays out at and the minimum [`State::relayout`]
/// advertises to the compositor (`xdg_toplevel.set_min_size`). One function for
/// the two, so the size we lay out and the size we ask for cannot part.
fn min_logical(cell: i32, scale_120: i32) -> i32 {
    dest_covering(cell, scale_120)
}

/// Derive the cell grid, device-pixel buffer, and logical window geometry from
/// a logical window size, buffer `scale_120` (1/120ths), and the (scaled) cell
/// metrics.
///
/// Returns `(cols, rows, buf_width, buf_height, geo_width, geo_height)`. The
/// device pixels available are `round(logical x scale)`; whole cells are fit
/// into that. There are two paths (chosen by `use_viewport`):
///
/// - **Integer path** (`use_viewport == false`; `scale_120` is a whole multiple
///   of [`SCALE_UNIT`]): today's behaviour. The buffer snaps to the grid, then
///   rounds up to a multiple of the integer buffer scale (a Wayland buffer-scale
///   requirement); the <=(scale-1)px margin is harmless background. `geo_*` are
///   the buffer over that scale, which is how the compositor reads its size.
///
/// - **Viewport path** (`use_viewport == true`; fractional `scale_120`): the
///   logical extent is the *primary* quantity - the viewport destination as
///   well as the geometry - and the buffer is derived as `round(geo x scale)`,
///   so `buf == round(geo x scale)` holds exactly and the compositor resamples
///   nothing (the pixel-perfect 1:1 invariant). Deriving it from a cell-snapped
///   buffer instead would drift the ratio off `scale` and blur. `cols`/`rows`
///   stay derived from the device extent (not the re-quantised buffer) so the
///   buffer can't oscillate across configures.
///
/// In both, a compositor-fixed size (maximized/fullscreen/tiled) fills the
/// configured size exactly (the xdg-shell geometry must match it); a floating
/// window hugs whole cells. Neither goes below one cell, whatever the configure
/// asked for.
///
/// The two axes share every rule and nothing crosses between them, so the work
/// is [`compute_axis`] and this is a call per axis.
fn compute_layout(
    logical_w: i32,
    logical_h: i32,
    scale_120: i32,
    cell_w: i32,
    cell_h: i32,
    fixed_size: bool,
    use_viewport: bool,
) -> (i32, i32, i32, i32, i32, i32) {
    let (cols, buf_w, geo_w) = compute_axis(logical_w, scale_120, cell_w, fixed_size, use_viewport);
    let (rows, buf_h, geo_h) = compute_axis(logical_h, scale_120, cell_h, fixed_size, use_viewport);
    (cols, rows, buf_w, buf_h, geo_w, geo_h)
}

/// One axis of [`compute_layout`] - see there for the two paths and what the
/// arguments mean. Returns `(cells, buf, geo)`: the whole cells that fit, the
/// device-pixel buffer extent, and the logical extent to report as the window
/// geometry - which on the viewport path is the destination as well.
///
/// `cell` is a font's cell box, so at least one device pixel.
fn compute_axis(
    logical: i32,
    scale_120: i32,
    cell: i32,
    fixed_size: bool,
    use_viewport: bool,
) -> (i32, i32, i32) {
    debug_assert!(cell >= 1);
    // Never lay out below one cell, as foot clamps the configured size before
    // deriving anything from it (`render_resize`: `width = max(width,
    // min_width)`, at its `min_cols`/`min_rows` of one). The minimum is advisory
    // on the wire, so a compositor is free to configure under it - a tiling one
    // dividing a short output between enough windows will - and a fixed-size
    // configure is otherwise taken verbatim, which would leave the grid wider
    // than the buffer it is drawn into: the margin bands and the scroll memmove
    // both run off the end of a buffer that short.
    let logical = logical.max(min_logical(cell, scale_120));
    let dev = div_round(logical * scale_120, SCALE_UNIT);
    // The floor is the least extent whose device pixels cover a whole cell, so
    // one always fits here.
    let cells = dev / cell;
    debug_assert!(cells >= 1);

    let (buf, geo) = if use_viewport {
        // The destination leads and the buffer follows it. Fixed: the configured
        // logical size itself. Floating: the whole-cell device extent expressed
        // back in logical px.
        let dest = if fixed_size {
            logical
        } else {
            dest_covering(cells * cell, scale_120)
        };
        (div_round(dest * scale_120, SCALE_UNIT), dest)
    } else {
        // The buffer leads here, in device px. Fixed: the device size itself.
        // Floating: the whole-cell extent, rounded up to a multiple of the buffer
        // scale. The logical size is what the compositor divides that by, so the
        // geometry comes back out the same way.
        //
        // A fractional scale never reaches this branch: `preferred_120` is set
        // only while the fractional-scale object lives, which needs the viewporter
        // as well, so `want_viewport` sends every non-whole scale the other way.
        let iscale = scale_120 / SCALE_UNIT;
        debug_assert!(iscale >= 1);
        let buf = if fixed_size {
            dev
        } else {
            round_up(cells * cell, iscale)
        };
        (buf, buf / iscale)
    };
    // The cells fit the buffer: the present path memmoves and copies whole cell
    // rows inside it and the margin bands tile whatever is left over, so neither
    // may reach past the end. On the fractional path this is what
    // `dest_covering` exists for; on the others it is the floor above. The floor
    // also puts a whole cell in the geometry, which the compositor rejects at
    // zero.
    debug_assert!(cells * cell <= buf && geo >= 1);
    // The buffer is exactly what the compositor scales the geometry back to, so
    // it resamples nothing - the pixel-perfect 1:1 invariant, and on both paths:
    // the viewport one derives `buf` through this very expression, and `round_up`
    // leaves the other a whole multiple of the scale, which divides back out
    // losing nothing.
    debug_assert_eq!(buf, div_round(geo * scale_120, SCALE_UNIT));
    (cells, buf, geo)
}

/// The window metrics that decide whether a layout is a resize at all: the
/// device-pixel buffer, the display scale and the cell box. foot's
/// `render_resize` returns without doing anything when none of the three moved,
/// and its callers force the call past that return when the cell box did - a font
/// reload can leave the buffer size alone (`wayl_win_scale_changed`).
///
/// A struct rather than a hand-written comparison so a term cannot be dropped
/// from it without also dropping the field, which the tests notice. Held on
/// `State` as the set last applied, so `relayout` compares against what it did
/// rather than against copies other code keeps - the terminal's scale and cell
/// box, say, which are written back on a schedule of their own.
#[derive(Clone, Copy, PartialEq)]
struct WindowMetrics {
    buffer: (i32, i32),
    scale: f32,
    cell: (i32, i32),
}

/// Where the sub-cell slack (`slack_x`, `slack_y` device px, the window less the
/// cells that fit it) goes: split into a left/top margin when the grid is to be
/// centred, else left at the right/bottom. foot's `render_resize`:
/// `margins.left = total_x_pad / 2` against its default `pad` of 0.
///
/// Never centred mid-drag, gated on `is_resizing` as foot gates it: the slack
/// changes with every configure of a drag, and half of a changing number moves
/// the content about under the pointer. The configure that settles the drag
/// centres it, `relayout` running for every configure carrying a size.
fn grid_margins(centered: bool, resizing: bool, slack_x: i32, slack_y: i32) -> (i32, i32) {
    if centered && !resizing {
        (slack_x / 2, slack_y / 2)
    } else {
        (0, 0)
    }
}

/// The states of an `xdg_toplevel.configure` `states` array, which is a packed
/// list of native-endian `u32` state values (a `wl_array` of uints). A value
/// the protocol binding does not know (a state from a newer version) is left
/// out, as nothing here could ask for it.
fn configure_states(states: &[u8]) -> impl Iterator<Item = xdg_toplevel::State> {
    states
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|c| xdg_toplevel::State::try_from(u32::from_ne_bytes(*c)).ok())
}

/// Whether an `xdg_toplevel.configure` `states` array pins our size, i.e. holds
/// maximized, fullscreen, or any tiled-edge state.
fn configure_fixes_size(states: &[u8]) -> bool {
    use xdg_toplevel::State::{
        Fullscreen, Maximized, TiledBottom, TiledLeft, TiledRight, TiledTop,
    };
    configure_states(states).any(|s| {
        matches!(
            s,
            Maximized | Fullscreen | TiledLeft | TiledRight | TiledTop | TiledBottom
        )
    })
}

/// Whether an `xdg_toplevel.configure` `states` array asks for the grid to be
/// *centred*: maximized or fullscreen only. foot centres the grid for exactly
/// these states under its default `center_when` (``render_resize``); a tiled-only
/// configure pins the size but is not centred.
fn configure_is_centered(states: &[u8]) -> bool {
    use xdg_toplevel::State::{Fullscreen, Maximized};
    configure_states(states).any(|s| matches!(s, Maximized | Fullscreen))
}

/// Whether an `xdg_toplevel.configure` `states` array carries `Resizing`: the
/// user is dragging a window edge, so this size is one of many on the way to the
/// one they mean. foot collects the same state into `win->configure.is_resizing`
/// (`xdg_toplevel_configure`, wayland.c).
fn configure_is_resizing(states: &[u8]) -> bool {
    configure_states(states).any(|s| s == xdg_toplevel::State::Resizing)
}

/// Whether an `xdg_toplevel.configure` `states` array carries `Activated`:
/// the window is the compositor's active one - foot's `is_activated`, which
/// it reads as `visual_focus`.
fn configure_is_activated(states: &[u8]) -> bool {
    configure_states(states).any(|s| s == xdg_toplevel::State::Activated)
}

/// Whether an `xdg_toplevel.configure` `states` array carries `Suspended`
/// (xdg-shell v6+): the window is hidden (minimized, on another workspace,
/// fully occluded) and should stop drawing.
fn configure_is_suspended(states: &[u8]) -> bool {
    configure_states(states).any(|s| s == xdg_toplevel::State::Suspended)
}

/// Milliseconds on the monotonic clock (`CLOCK_MONOTONIC`); for relative
/// deadlines only - the epoch is boot time, not the wall clock.
fn monotonic_ms() -> i64 {
    // tv_sec/tv_nsec are time_t/c_long: i64 on 64-bit, i32 on 32-bit. Widen
    // through `Into<i64>` - a no-op on 64-bit (no same-type cast) and a real
    // widening on 32-bit, where it also keeps `tv_sec * 1000` from overflowing.
    fn widen(v: impl Into<i64>) -> i64 {
        v.into()
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    widen(ts.tv_sec) * 1000 + widen(ts.tv_nsec) / 1_000_000
}

/// A monotonic `timerfd` the event loop polls, and whether it is running.
/// Created once, disarmed with a zero `itimerspec` and closed with the loop's
/// `State`: foot creates its blink timers on arm and `fdm_del`s them on disarm,
/// which the loop cannot tell apart from a disarmed one, so the persistent fd
/// is kept for its fixed `pollfd` slot and `armed` stands in for foot's
/// `fd >= 0` - policy the owner sets through `arm_*` and `disarm`, not
/// something read back from the fd.
struct TimerFd {
    fd: OwnedFd,
    /// Set by `arm_*`, cleared by `disarm` and by the `drain` of a one-shot's
    /// fire, after which the kernel holds no deadline either.
    armed: bool,
    /// Whether the last arm had no interval, so its one fire disarms it.
    one_shot: bool,
}

impl TimerFd {
    /// Create a non-blocking, close-on-exec monotonic timerfd, disarmed.
    fn new() -> Result<Self, BoxError> {
        let fd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            armed: false,
            one_shot: true,
        })
    }

    /// Arm: first fire after `delay_ms`, then every `interval_ms` (0 = one-shot).
    fn arm_ms(&mut self, delay_ms: i32, interval_ms: i32) {
        self.arm_ns(
            i64::from(delay_ms) * 1_000_000,
            i64::from(interval_ms) * 1_000_000,
        );
    }

    /// Arm with nanosecond precision, for intervals that do not round to whole
    /// milliseconds (key repeat's `1e9 / rate`) or that are shorter than one
    /// (the 0.5 ms render debounce).
    fn arm_ns(&mut self, delay_ns: i64, interval_ns: i64) {
        self.settime(delay_ns, interval_ns);
        self.armed = true;
        self.one_shot = interval_ns == 0;
    }

    /// Disarm (a zero `it_value`); a later `arm_*` starts it afresh. Nothing to
    /// do for a timer that is down, so callers need not guard the syscall.
    fn disarm(&mut self) {
        if !self.armed {
            return;
        }
        self.settime(0, 0);
        self.armed = false;
    }

    /// Drain the 8-byte expiration count once fired. Returns whether a count
    /// was read, which is whether the fire is the owner's to act on: poll(2)
    /// reports every ready fd of one wait at once, and a disarm or a re-arm
    /// dispatched from the same snapshot (`timerfd_settime` discards the
    /// expirations pending on the fd) leaves nothing to read, so the fire it
    /// reported is stale - foot's timer handlers return on that `EAGAIN`
    /// without acting. A one-shot whose expiration was read is down from here
    /// on, and is recorded so.
    fn drain(&mut self) -> bool {
        let mut buf = [0u8; 8];
        let n = unsafe { libc::read(self.as_raw_fd(), buf.as_mut_ptr().cast::<libc::c_void>(), 8) };
        if n != 8 {
            return false;
        }
        if self.one_shot {
            self.armed = false;
        }
        true
    }

    /// Both values split into sec + nsec so a long delay stays within
    /// `tv_nsec`'s `[0, 1e9)` range.
    fn settime(&self, delay_ns: i64, interval_ns: i64) {
        let split = |ns: i64| libc::timespec {
            tv_sec: (ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (ns % 1_000_000_000) as libc::c_long,
        };
        let spec = libc::itimerspec {
            it_value: split(delay_ns),
            it_interval: split(interval_ns),
        };
        unsafe {
            libc::timerfd_settime(self.as_raw_fd(), 0, &raw const spec, std::ptr::null_mut())
        };
    }
}

impl AsRawFd for TimerFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            // An output was unplugged or disabled.  Prune it from both maps
            // and from surface_outputs so scale recalculation is not skewed by
            // a stale entry.  Mirrors foot's wayland.c global_remove handler.
            if let Some(id) = state.layout.output_names.remove(&name) {
                // foot synthesizes a `surface_leave` here (Sway 1.4 does not unmap
                // first); without it an unplugged high-DPI output leaves a stale
                // scale / CSI 15;19 t size. Prune the per-output maps first so the
                // recompute cannot read them.
                state.layout.output_scale.remove(&id);
                state.layout.output_px.remove(&id);
                if let Some(pos) = state.layout.outputs.iter().position(|o| o.id() == id) {
                    let output = state.layout.outputs.remove(pos);
                    // `release` is the only way to give the output back: dropping
                    // a proxy sends nothing, so an unreleased output holds its
                    // compositor-side resource and its object ID for the rest of
                    // the session, one more per replug. The request is v3 and up;
                    // foot falls back to a client-side destroy below that
                    // (`monitor_destroy`), which has no equivalent here, so a
                    // v1/v2 output can only be dropped.
                    if output.version() >= 3 {
                        output.release();
                    }
                }
                if state.layout.surface_outputs.contains(&id) {
                    state.surface_left(&id);
                }
            }
            // Acknowledge once the internal cleanup is done, whether or not the
            // global was one of ours: the compositor cannot retire the global
            // until every client has acked it, and an unbound global still needs
            // the ack. foot funnels each of its handler's exits through the
            // `ack_remove` label for this (`wayland.c::handle_global_remove`).
            if let Some(fixes) = &state.fixes
                && fixes.version() >= 2
            {
                fixes.ack_global_remove(registry, name);
            }
        }
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    // v6: the `Suspended` toplevel state; v7 is foot's cap
                    // (`wayland.c::handle_global` binds up to the `constrained_*`
                    // states version). Every event past v1 either feeds the
                    // existing `states` parsers or falls through the toplevel
                    // dispatch's `_ => {}` arm, so no new handling is needed.
                    state.wm_base = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "wl_fixes" => {
                    // Bound at the smaller of the advertised and preferred
                    // versions, as foot binds it (`wayland.c::handle_global`).
                    // `ack_global_remove` arrived in v2, so a v1 global is bound
                    // and then never used; the call site checks.
                    state.fixes = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wl_seat" => {
                    // v8: axis_value120 (high-res scroll).
                    state.seat = Some(registry.bind(name, version.min(8), qh, ()));
                }
                "wl_output" => {
                    // Bound for its `scale` event (HiDPI). v2+ emits `scale`;
                    // default to 1 until it arrives.
                    let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
                    state.layout.output_scale.insert(output.id(), 1);
                    state.layout.output_names.insert(name, output.id());
                    state.layout.outputs.push(output);
                }
                "wl_data_device_manager" => {
                    // Require v3, matching foot (`wayland.c` registry handler +
                    // `verify_iface_version`). Drag-and-drop uses the v3 requests
                    // `wl_data_offer.set_actions` (dnd_enter) and `.finish`
                    // (`OfferAction::done`); binding a v1/v2 manager and then issuing
                    // them is a fatal protocol error. foot skips the bind on a lower
                    // compositor, degrading to no clipboard / DnD rather than
                    // crashing, so do the same.
                    if version >= 3 {
                        state.clipboard.data_device_mgr = Some(registry.bind(name, 3, qh, ()));
                    }
                }
                "zwp_primary_selection_device_manager_v1" => {
                    state.clipboard.primary_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_cursor_shape_manager_v1" => {
                    // v2: the `dnd_ask` and `all_resize` shapes. foot binds the
                    // smallest of the implemented and preferred versions here
                    // (`wayland.c::handle_global`), keeping `shape_manager_version`
                    // to gate those two shapes on an older compositor.
                    state.cursor_shape_version = version.min(2);
                    state.cursor_shape_mgr =
                        Some(registry.bind(name, state.cursor_shape_version, qh, ()));
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_activation_v1" => {
                    state.activation_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_system_bell_v1" => {
                    state.system_bell_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_toplevel_icon_manager_v1" => {
                    state.icon_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_viewporter" => {
                    state.fractional.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional.fractional_mgr =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
            state.dirty = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // `states` is parsed outside the size guard: a suspend-only
            // configure may carry size 0x0.
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                state.set_suspended(configure_is_suspended(&states));
                // Latched before the size is applied, so `relayout` sees this
                // configure's state - foot latches it into `win->is_resizing` in
                // `xdg_surface_configure`, ahead of its `render_resize` call.
                state.resizing = configure_is_resizing(&states);
                if width > 0 && height > 0 {
                    state.resize(
                        width,
                        height,
                        configure_fixes_size(&states),
                        configure_is_centered(&states),
                    );
                }
                // After the resize, where foot's `xdg_surface_configure` calls
                // `term_visual_focus_in` / `_out`.
                state.set_visual_focus(configure_is_activated(&states));
            }
            xdg_toplevel::Event::Close => state.running = false,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            // Keyboard capability added/removed.
            //
            // NOTE: capability loss clears only local state, leaving the terminal
            // teardown to a prior compositor leave - like foot's
            // `seat_handle_capabilities`. Intentional parity, not a missing teardown.
            let has_keyboard = caps.contains(wl_seat::Capability::Keyboard);
            if has_keyboard && state.keyboard_obj.is_none() {
                state.keyboard_obj = Some(seat.get_keyboard(qh, ()));
            } else if !has_keyboard && let Some(kbd) = state.keyboard_obj.take() {
                release_keyboard(&kbd);
                state.kbd_focus = false;
                state.stop_repeat();
            }

            // Pointer capability added/removed.
            let has_pointer = caps.contains(wl_seat::Capability::Pointer);
            if has_pointer && state.pointer_obj.is_none() {
                let ptr = seat.get_pointer(qh, ());
                // A cursor-shape device for this pointer (for OSC 22), if the
                // compositor supports the protocol.
                if let Some(mgr) = &state.cursor_shape_mgr {
                    state.cursor_shape_device = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                state.pointer_obj = Some(ptr);
            } else if !has_pointer && let Some(ptr) = state.pointer_obj.take() {
                if let Some(dev) = state.cursor_shape_device.take() {
                    dev.destroy();
                }
                release_pointer(&ptr);
                state.ptr_focus = false;
                state.pointer.clear_buttons();
            }
        }
    }
}

/// Release a `wl_keyboard` if the protocol version supports it (v3+).
fn release_keyboard(kbd: &wl_keyboard::WlKeyboard) {
    if kbd.version() >= 3 {
        kbd.release();
    }
}

/// Release a `wl_pointer` if the protocol version supports it (v3+).
fn release_pointer(ptr: &wl_pointer::WlPointer) {
    if ptr.version() >= 3 {
        ptr.release();
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                state.keyboard.set_keymap_from_fd(fd.as_fd(), size as usize);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                state
                    .keyboard
                    .update_modifiers(mods_depressed, mods_latched, mods_locked, group);
                // The grabbed-state I-beam depends on the override modifier
                // (foot re-runs term_xcursor_update on modifier changes), so the
                // grid cursor flips between I-beam and arrow while an app has
                // mouse tracking on and the override mod is pressed/released.
                state.refresh_pointer_shape();
            }
            wl_keyboard::Event::Key {
                key,
                serial,
                state: WEnum::Value(key_state),
                ..
            } => match key_state {
                wl_keyboard::KeyState::Pressed => {
                    state.last_serial = serial;
                    let modes = state.term.key_modes();
                    if let Some(action) = state.keyboard.key_action(key, modes) {
                        // foot repeats any matched binding (copy/paste/font/...,
                        // not just text): its only repeat gate is the keymap's
                        // per-key repeat flag (xkb_keymap_key_repeats), so a key
                        // the layout marks non-repeating never repeats, even if it
                        // produces output, while a held paste shortcut does.
                        if state.keyboard.key_repeats(key) {
                            state.start_repeat(key);
                        }
                        // foot only cancels the selection on the "normal" key
                        // path - keys that generate bytes/escape sequences
                        // (`input.c`: `if (handled && !keysym_is_modifier(sym))`,
                        // reached *after* the binding table). Copy/Paste/
                        // Font-zoom are matched bindings that `goto maybe_repeat`
                        // and so skip `selection_cancel`; this lets you copy and
                        // then paste while keeping the selection (and its
                        // highlight) intact.
                        let clears_selection = matches!(action, KeyAction::Bytes(_));
                        state.dispatch_key_action(action, conn, qh);
                        if clears_selection && state.term.has_selection() {
                            state.term.selection_clear();
                            state.dirty = true; // repaint to drop the highlight
                        }
                    }
                }
                wl_keyboard::KeyState::Released if state.timers.repeat_key == key => {
                    state.stop_repeat();
                }
                _ => {}
            },
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                // A keyboard enter with no surface is a compositor bug (the
                // argument is not nullable), seen on Hyprland (foot #2438).
                // wayland-client hands it over as a null proxy rather than a
                // protocol error, so ignore it as foot's `keyboard_enter` does:
                // the focus it announces is of no surface of ours.
                if surface.id().is_null() {
                    eprintln!(
                        "hypothesis: compositor sent keyboard_enter event with a NULL surface"
                    );
                    return;
                }
                state.last_serial = serial;
                state.kbd_focus = true;
                state.term.focus_changed(true);
                state.dirty = true; // repaint solid cursor
            }
            wl_keyboard::Event::Leave { .. } => {
                state.kbd_focus = false;
                state.stop_repeat();
                // Drop stale modifier state so a held Ctrl/Alt doesn't "stick".
                state.keyboard.update_modifiers(0, 0, 0, 0);
                // Drop a half-entered Compose / dead-key sequence (foot's
                // keyboard_leave calls xkb_compose_state_reset) so it cannot leak
                // into the next focus.
                state.keyboard.reset_compose();
                state.term.focus_changed(false);
                state.dirty = true; // repaint hollow cursor
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.timers.repeat_rate = rate;
                state.timers.repeat_delay = delay;
                if rate == 0 {
                    state.stop_repeat();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.last_serial = serial;
                state.ptr_focus = true;
                state.update_pointer(surface_x, surface_y);
                // Wayland requires the cursor be (re)set on each enter.
                state.apply_pointer_shape();
            }

            wl_pointer::Event::Leave { .. } => {
                // Pointer left the surface: forget focus and any held button so a
                // drag can't get stuck. foot's wl_pointer_leave also finalizes an
                // in-progress selection (mouse_button_state_reset +
                // selection_finalize, input.c), so a drag that leaves the
                // surface commits to primary instead of resuming on re-entry.
                state.ptr_focus = false;
                state.pointer.clear_buttons();
                state.pointer.reset_axes();
                if state.pointer.selecting {
                    state.pointer.selecting = false;
                    state.term.selection_finalize();
                    if let Some(text) = state.term.selection_to_text() {
                        state.commit_selection(qh, text);
                    }
                }
            }

            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if !state.ptr_focus {
                    return;
                }
                let (old_row, old_col) = (state.pointer.row, state.pointer.col);
                state.update_pointer(surface_x, surface_y);
                // Foot resets the mouse click count as soon as motion reaches a
                // different cell, before either selection update or client report.
                let cell_changed = old_row != state.pointer.row || old_col != state.pointer.col;
                if cell_changed {
                    state.pointer.click_count = 0;
                }
                if state.pointer.selecting {
                    // A local selection drag: extend it and repaint. foot only
                    // forwards a drag to selection_update when the pointer reaches
                    // a new cell - or, for a freshly started selection whose end is
                    // not yet set, when it is over the grid (input.c) - so an
                    // in-cell jiggle does not re-run the per-cell region diff
                    // (`selection_modify`) on every raw motion event.
                    if cell_changed || state.term.selection_end_unset() {
                        state
                            .term
                            .selection_update(state.pointer.row, state.pointer.col);
                        state.dirty = true;
                    }
                    return;
                }
                // Coalesce motion to one report per cell (foot does the same),
                // except in SGR-pixels mode where every pixel matters. This
                // keeps ?1002/?1003 from flooding the PTY with duplicates.
                if !cell_changed && !state.term.mouse_pixel_motion() {
                    return;
                }
                let mods = state.keyboard.mods();
                if state.mouse_grabbed() {
                    return;
                }
                let held_button = state.pointer.primary_button();
                if held_button != 0 && !state.pointer.primary_button_send_to_client() {
                    return;
                }
                state.term.mouse_motion(
                    held_button,
                    MouseEvent {
                        pos: Coord {
                            col: state.pointer.col,
                            row: state.pointer.row,
                        },
                        pos_px: Coord {
                            col: state.pointer.px_x,
                            row: state.pointer.px_y,
                        },
                        mods: client_mouse_mods(state.kbd_focus, mods),
                    },
                );
            }

            wl_pointer::Event::Button {
                button,
                serial,
                time: _,
                state: WEnum::Value(button_state),
                ..
            } => {
                state.last_serial = serial;
                let x_button = wl_button_to_x(button);
                if x_button == 0 {
                    return;
                }
                let mods = state.keyboard.mods();
                let binds = crate::keybind::BINDINGS;
                let grabbed = state.mouse_grabbed();
                let mouse_mods = mods.without(binds.mouse_override_mod);
                let (row, col, py, px) = (
                    state.pointer.row,
                    state.pointer.col,
                    state.pointer.px_y,
                    state.pointer.px_x,
                );
                let ev = MouseEvent {
                    pos: Coord { col, row },
                    pos_px: Coord { col: px, row: py },
                    mods: client_mouse_mods(state.kbd_focus, mods),
                };

                match button_state {
                    wl_pointer::ButtonState::Pressed => {
                        state.record_button_press(x_button);
                        let mut consumed = false;
                        if grabbed && x_button == 1 {
                            consumed = true;
                            state.pointer.press_cell = (row, col);
                            let (kind, spaces_only) = if mouse_mods == binds.block_select_mod
                                && state.pointer.click_count == 1
                            {
                                (SelectionKind::Block, false) // Ctrl+single-left
                            } else if mouse_mods == Mods::NONE {
                                (state.click_selection_kind(), false)
                            } else if mouse_mods == binds.block_select_mod
                                && state.pointer.click_count >= 2
                            {
                                // Ctrl+double-left: word-wise, whitespace-only delimiter.
                                (SelectionKind::Word, true)
                            } else {
                                consumed = false;
                                (SelectionKind::None, false)
                            };
                            if consumed {
                                state.term.selection_start(row, col, kind, spaces_only);
                                state.pointer.selecting = true;
                                state.dirty = true;
                            }
                        } else if grabbed && x_button == 2 && mouse_mods == Mods::NONE {
                            // Middle-click pastes the primary selection.
                            consumed = true;
                            state.paste(conn, PasteKind::Primary);
                        } else if grabbed && x_button == 3 {
                            // Right-click extends the existing selection (re-
                            // anchoring its far end), then a drag grows it.
                            if mouse_mods == Mods::NONE {
                                consumed = true;
                                if state.term.has_selection() {
                                    state.term.selection_extend(row, col);
                                    state.pointer.selecting = true;
                                    state.dirty = true;
                                }
                            } else if mouse_mods == binds.block_select_mod
                                && !state.term.has_block_selection()
                            {
                                consumed = true;
                                if state.term.has_selection() {
                                    state.term.selection_extend_char_wise(row, col);
                                    state.pointer.selecting = true;
                                    state.dirty = true;
                                }
                            }
                        }
                        // `send_to_client` and `grabbed` are fully resolved
                        // before press_button is called, so the tracker is
                        // always created with correct flags from the start.
                        let send_to_client = !consumed;
                        state
                            .pointer
                            .press_button(x_button, send_to_client, grabbed);
                        if send_to_client && !grabbed {
                            state.term.mouse_down(x_button, ev);
                        }
                    }
                    wl_pointer::ButtonState::Released => {
                        let Some(released) = state.pointer.release_button(x_button) else {
                            return;
                        };
                        state.pointer.last_released_button = x_button;
                        // Ctrl + left-click (no drag) on an OSC-8 hyperlink opens
                        // it, instead of leaving the trivial 1-cell selection the
                        // press began. A drag (release cell != press cell) is a
                        // normal selection. (Ctrl + drag is still block-select.)
                        let link_click = x_button == 1
                            && mouse_mods == binds.open_url_mod
                            && state.pointer.click_count > 0
                            && (row, col) == state.pointer.press_cell;
                        let uri = if link_click {
                            state.term.osc8_uri_at(row, col)
                        } else {
                            None
                        };

                        if let Some(uri) = uri {
                            open_url(&uri);
                            state.term.selection_clear();
                            state.pointer.selecting = false;
                            state.dirty = true;
                        } else if state.pointer.selecting {
                            // Finish any local selection drag regardless of which
                            // button released or which modifiers are now held.
                            // foot calls selection_finalize() on every grid button
                            // release before the client mouse-up path.
                            state.pointer.selecting = false;
                            state.term.selection_finalize();
                            if let Some(text) = state.term.selection_to_text() {
                                state.commit_selection(qh, text);
                            }
                        } else if released.send_to_client && !released.grabbed {
                            state.term.mouse_up(x_button, ev);
                        }
                    }
                    _ => {}
                }
            }

            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                if state.pointer.axis_have_discrete[0] {
                    return;
                }
                let mult = scroll_multiplier(state);
                let lines = state
                    .pointer
                    .axis_lines(0, value, state.layout.cell_h, mult);
                handle_mouse_scroll(state, true, lines);
            }

            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::HorizontalScroll),
                value,
                ..
            } => {
                if state.pointer.axis_have_discrete[1] {
                    return;
                }
                let mult = scroll_multiplier(state);
                let lines = state
                    .pointer
                    .axis_lines(1, value, state.layout.cell_h, mult);
                handle_mouse_scroll(state, false, lines);
            }

            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
                ..
            } => {
                let vertical = axis == wl_pointer::Axis::VerticalScroll;
                let idx = usize::from(!vertical);
                state.pointer.axis_have_discrete[idx] = true;
                // foot's wl_pointer_axis_discrete applies the multiplier to the
                // vertical axis only (horizontal wheel is treated as buttons).
                let mult = if vertical {
                    scroll_multiplier(state)
                } else {
                    1.0
                };
                handle_mouse_scroll(state, vertical, (discrete as f64 * mult) as i32);
            }

            // High-resolution scroll (wl_pointer v8, `axis_value120`).
            // 120 units = one full notch / detent.  Accumulate and emit a line
            // scroll for every 120 units so fractional detents on trackpads
            // are not lost.  Mirrors foot's `wl_pointer_axis_value120`
            // (input.c) -- uses per-axis have_discrete
            // (port.rst: axis-have-discrete).
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => {
                let vertical = axis == wl_pointer::Axis::VerticalScroll;
                let idx = usize::from(!vertical);
                state.pointer.axis_have_discrete[idx] = true;
                // foot's wl_pointer_axis_value120: a notch is 120 units; the
                // multiplier shrinks the per-line threshold to 120/mult so one
                // notch yields `mult` lines (applied to both axes).
                let per_line = (120.0 / scroll_multiplier(state)).round().max(1.0) as i32;
                state.pointer.axis_accum_120[idx] += value120;
                let lines = state.pointer.axis_accum_120[idx] / per_line;
                if lines != 0 {
                    state.pointer.axis_accum_120[idx] -= lines * per_line;
                    handle_mouse_scroll(state, vertical, lines);
                }
            }

            wl_pointer::Event::AxisStop {
                axis: WEnum::Value(axis),
                ..
            } => {
                let idx = usize::from(axis != wl_pointer::Axis::VerticalScroll);
                state.pointer.axis_accum[idx] = 0.0;
            }

            wl_pointer::Event::Frame => {
                state.pointer.axis_have_discrete = [false; 2];
            }

            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor is done reading this buffer: mark it free so `present`
        // can reuse it (it is destroyed only when dropped from the pool). While
        // suspended, drop it instead - a hidden window must not keep the
        // mapping around until the next acquire on resume (`set_suspended`).
        if matches!(event, wl_buffer::Event::Release) {
            if state.suspended {
                state
                    .present
                    .buffers
                    .retain(|b| b.buffer.id() != buffer.id());
            } else if let Some(idx) = state.present.index_of_wl(&buffer.id()) {
                state.present.buffers[idx].in_use = false;
                // foot hooks the release the same way (`shm_get_buffer` is given
                // `render_buffer_release_callback`), to start bringing the
                // buffer up to date now rather than in the frame that reuses it.
                state.post_preapply(idx);
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor is ready for the next frame: drop the in-flight marker.
        // The loop re-presents below if the surface is still dirty. Only the
        // marker's own callback counts: entering suspend orphans the pending
        // callback (`set_suspended`, `wl_callback` has no destructor request)
        // and its `Done` can still arrive after resume has registered a new one
        // - clearing then would open the present gate early and double-present.
        if let wl_callback::Event::Done { .. } = event
            && state
                .present
                .frame_callback
                .as_ref()
                .is_some_and(|cb| cb.id() == callback.id())
        {
            state.present.frame_callback = None;
        }
    }
}

// --- Output scale (HiDPI) ---------------------------------------------------

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // The output's integer scale factor. Stored against its id; the
            // active scale is recomputed once the batch is `Done`.
            wl_output::Event::Scale { factor } => {
                state.layout.output_scale.insert(output.id(), factor.max(1));
            }
            // The output's current mode gives the monitor's pixel size, for the
            // `CSI 15/19 t` screen reports. Only the `Current` mode counts; the
            // raw mode dimensions are used (output transform/rotation is not
            // applied - a deliberate simplification). Applied on the next `Done`.
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                state
                    .layout
                    .output_px
                    .insert(output.id(), (width.max(0), height.max(0)));
            }
            // Skip once the surface is destroyed at shutdown, as foot's
            // `update_terms_on_monitor` skips `shutdown.in_progress` terminals.
            // Before the surface exists the recompute is a no-op anyway.
            wl_output::Event::Done if state.surface.is_some() => state.recompute_scale(),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Track which outputs we overlap; the buffer scale is the max of theirs.
        match event {
            wl_surface::Event::Enter { output } => {
                let id = output.id();
                if !state.layout.surface_outputs.contains(&id) {
                    state.layout.surface_outputs.push(id);
                }
                state.recompute_scale();
            }
            wl_surface::Event::Leave { output } => {
                state.surface_left(&output.id());
            }
            _ => {}
        }
    }
}

// --- Clipboard (wl_data_device) ---------------------------------------------

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // The current clipboard offer (or none). Replace what we track.
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = state.clipboard.clipboard_offer.take() {
                    old.destroy();
                }
                state.clipboard.clipboard_offer = id;
            }
            // Drag-and-drop receive: a drag entered/moved/left/dropped on us.
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                ..
            } => state.dnd_enter(serial, &surface, id),
            wl_data_device::Event::Leave => state.dnd_leave(),
            wl_data_device::Event::Drop => state.dnd_drop(conn),
            // `DataOffer` (a new offer object) needs nothing - its MIME types
            // arrive as `wl_data_offer::Offer` events, which we don't inspect -
            // and `Motion` is unused (drops paste at the drag-start position).
            _ => {}
        }
    }

    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE
            => (wl_data_offer::WlDataOffer, std::sync::Mutex::<OfferMime>::default()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for State {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // An app wants our clipboard text - send it without blocking the
            // event loop (a slow reader is drained from the poll loop).
            wl_data_source::Event::Send { fd, .. } => {
                if let Some(text) = &state.clipboard.clipboard_text {
                    start_clipboard_send(&mut state.pending_writes, fd, text.as_bytes());
                }
            }
            // Another client took the clipboard: drop our ownership.
            wl_data_source::Event::Cancelled => {
                if state.clipboard.clipboard_source.as_ref() == Some(source) {
                    state.clipboard.clipboard_text = None;
                    state.clipboard.clipboard_source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

// --- Primary selection (zwp_primary_selection_v1) ---------------------------

impl Dispatch<primary_device::ZwpPrimarySelectionDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &primary_device::ZwpPrimarySelectionDeviceV1,
        event: primary_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Only `Selection` (the current primary offer, or none) matters:
        // `DataOffer` needs nothing (see the clipboard device above).
        if let primary_device::Event::Selection { id } = event {
            if let Some(old) = state.clipboard.primary_offer.take() {
                old.destroy();
            }
            state.clipboard.primary_offer = id;
        }
    }

    event_created_child!(State, primary_device::ZwpPrimarySelectionDeviceV1, [
        primary_device::EVT_DATA_OFFER_OPCODE
            => (primary_offer::ZwpPrimarySelectionOfferV1, std::sync::Mutex::<OfferMime>::default()),
    ]);
}

impl Dispatch<primary_source::ZwpPrimarySelectionSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &primary_source::ZwpPrimarySelectionSourceV1,
        event: primary_source::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            primary_source::Event::Send { fd, .. } => {
                if let Some(text) = &state.clipboard.primary_text {
                    start_clipboard_send(&mut state.pending_writes, fd, text.as_bytes());
                }
            }
            primary_source::Event::Cancelled => {
                if state.clipboard.primary_source.as_ref() == Some(source) {
                    state.clipboard.primary_text = None;
                    state.clipboard.primary_source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

// A data offer advertises its MIME types via `Offer` events (before we learn it
// is the selection); record the preferred one in the offer's `Mutex` user-data.
impl Dispatch<wl_data_offer::WlDataOffer, std::sync::Mutex<OfferMime>> for State {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        mime: &std::sync::Mutex<OfferMime>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            mime.lock().unwrap().prefer(OfferMime::from_str(&mime_type));
        }
    }
}

impl Dispatch<primary_offer::ZwpPrimarySelectionOfferV1, std::sync::Mutex<OfferMime>> for State {
    fn event(
        _: &mut Self,
        _: &primary_offer::ZwpPrimarySelectionOfferV1,
        event: primary_offer::Event,
        mime: &std::sync::Mutex<OfferMime>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let primary_offer::Event::Offer { mime_type } = event {
            mime.lock().unwrap().prefer(OfferMime::from_str(&mime_type));
        }
    }
}

/// Pick the grid mouse-pointer shape, matching foot's
/// `term_xcursor_update_for_seat` grid branch (terminal.c). `osc22` is
/// the program's OSC-22 user cursor: `Some(shape)` is honoured verbatim - foot's
/// `CURSOR_SHAPE_CUSTOM`, chosen BEFORE the grabbed I-beam branch, so an explicit
/// `Some(Default)` (`default`/`left_ptr`/`arrow`) shows the arrow even while
/// grabbed. With `None` (no user cursor, foot's NULL `mouse_user_cursor`) the
/// I-beam ([`PointerShape::Text`]) is shown whenever the mouse is "grabbed" by us
/// for selection -- no app mouse tracking active, or the override modifier held
/// while focused (foot's `term_mouse_grabbed`) -- and the arrow otherwise.
///
/// A user cursor the bound protocol version cannot express counts as no user
/// cursor at all, so the grid logic applies. That is the same one test foot makes
/// here - `cursor_string_to_server_shape(name, shape_manager_version) != 0` -
/// minus the XCURSOR fall-back Hypothesis doesn't have (port.rst:
/// `cursor-shape-no-xcursor-fallback`).
fn grid_pointer_shape(
    osc22: Option<PointerShape>,
    bound_version: u32,
    mouse_active: bool,
    kbd_focus: bool,
    override_held: bool,
) -> PointerShape {
    if let Some(shape) = osc22.filter(|s| shape_since_version(*s) <= bound_version) {
        return shape;
    }
    if mouse_grabbed(mouse_active, kbd_focus, override_held) {
        PointerShape::Text
    } else {
        PointerShape::Default
    }
}

/// foot's `term_mouse_grabbed`: local mouse handling owns the pointer when no
/// client mouse mode is active, or while the keyboard-focused terminal has the
/// selection-override modifier held.
fn mouse_grabbed(mouse_active: bool, kbd_focus: bool, override_held: bool) -> bool {
    !mouse_active || (kbd_focus && override_held)
}

/// Whether `mods` holds every selection-override modifier - foot's
/// `override_mods_pressed` in `term_mouse_grabbed`. A `Mods::NONE` override is a
/// subset of anything, so it is gated on some modifier being down (foot's
/// `mods != 0`): an empty override set then means "never override" rather than
/// "always", which made mouse tracking unusable. The same gate covers a seat
/// with no keymap, where [`Keyboard::mods`](crate::input::Keyboard::mods) is
/// `NONE` (foot's `xkb_keymap != NULL`), since a held modifier can't be seen
/// without one.
///
/// NOTE: with an empty override set the test passes for *any* held modifier,
/// so Ctrl+click still overrides a client's grab. foot's commit says the empty
/// set never overrides, but that is what its code does. Kept as foot has it.
fn override_mods_held(mods: Mods, override_mods: Mods) -> bool {
    mods != Mods::NONE && mods.contains(override_mods)
}

/// foot's `scrollback.multiplier` default: scroll this many lines per wheel notch.
/// Hypothesis has no scrollback or config to change it, so it uses foot's default.
pub const SCROLL_MULTIPLIER: f64 = 3.0;

/// foot's `mouse_scroll_multiplier` gate, as plain inputs (testable without a
/// `State`): the multiplier applies on the normal screen, or on the alt screen
/// only while the terminal owns the mouse (`grabbed`) and alt-scroll (mode 1007)
/// is on; otherwise 1.0 (e.g. an alt-screen app doing its own mouse reporting).
pub fn scroll_multiplier_for(alt_screen: bool, grabbed: bool, alt_scrolling: bool) -> f64 {
    if !alt_screen || (grabbed && alt_scrolling) {
        SCROLL_MULTIPLIER
    } else {
        1.0
    }
}

/// The scroll multiplier for the current state (foot's `mouse_scroll_multiplier`).
fn scroll_multiplier(state: &State) -> f64 {
    scroll_multiplier_for(
        state.term.alt_screen,
        state.mouse_grabbed(),
        state.term.alt_scrolling,
    )
}

/// foot's `term_mouse_*` only includes modifier bits in client reports while the
/// terminal has keyboard focus. Logo/Super has no bit to carry: foot's
/// `term_mouse_down`/`_up`/`_motion` take `(shift, alt, ctrl)` and encode them
/// as `shift?4 + alt?8 + ctrl?16`.
pub fn client_mouse_mods(kbd_focus: bool, mods: Mods) -> Modifiers {
    Modifiers {
        shift: kbd_focus && mods.contains(Mods::SHIFT),
        alt: kbd_focus && mods.contains(Mods::ALT),
        ctrl: kbd_focus && mods.contains(Mods::CTRL),
    }
}

fn handle_mouse_scroll(state: &mut State, vertical: bool, amount: i32) {
    if amount == 0 {
        return;
    }
    let x_button = match (vertical, amount < 0) {
        (true, true) => 4,
        (true, false) => 5,
        (false, true) => 6,
        (false, false) => 7,
    };
    let amount = amount.unsigned_abs();
    let mods = state.keyboard.mods();
    let binds = crate::keybind::BINDINGS;
    let grabbed = state.mouse_grabbed();
    let mouse_mods = mods.without(binds.mouse_override_mod);

    if grabbed {
        state.pointer.click_count = 1;
        if vertical && mouse_mods == crate::keybind::Mods::CTRL {
            if x_button == 4 {
                state.zoom(ZOOM_STEP_PX);
            } else {
                state.zoom(-ZOOM_STEP_PX);
            }
        } else if vertical && let Some(seq) = state.term.alt_scroll_keys(x_button == 4) {
            for _ in 0..amount {
                state.queue_to_pty(seq);
            }
        }
        // Mirror foot's `mouse_scroll`: stamp the wheel button as the last
        // released button so a following real click doesn't chain a multi-click
        // off the scroll (the click count resets when the buttons differ).
        state.pointer.last_released_button = x_button;
    } else {
        let ev = MouseEvent {
            pos: Coord {
                col: state.pointer.col,
                row: state.pointer.row,
            },
            pos_px: Coord {
                col: state.pointer.px_x,
                row: state.pointer.px_y,
            },
            mods: client_mouse_mods(state.kbd_focus, mods),
        };
        for _ in 0..amount {
            state.term.mouse_down(x_button, ev);
        }
        state.term.mouse_up(x_button, ev);
    }
}

/// The `wp_cursor_shape_device_v1` version a shape first appeared in. Sending one
/// to a device bound below it is a protocol error, so this gates what
/// [`grid_pointer_shape`] will honour (foot passes `shape_manager_version` into
/// `cursor_string_to_server_shape`, which skips the names added after v1).
///
/// Kept beside [`pointer_shape_to_wp`]: a shape added to the enum needs an entry
/// in both.
fn shape_since_version(shape: PointerShape) -> u32 {
    match shape {
        PointerShape::DndAsk | PointerShape::AllResize => 2,
        _ => 1,
    }
}

/// Map Hypothesis's abstract [`PointerShape`] onto the `wp_cursor_shape` enum.
fn pointer_shape_to_wp(shape: PointerShape) -> cursor_shape_device::Shape {
    use cursor_shape_device::Shape;
    match shape {
        PointerShape::Default => Shape::Default,
        PointerShape::ContextMenu => Shape::ContextMenu,
        PointerShape::Help => Shape::Help,
        PointerShape::Pointer => Shape::Pointer,
        PointerShape::Progress => Shape::Progress,
        PointerShape::Wait => Shape::Wait,
        PointerShape::Cell => Shape::Cell,
        PointerShape::Crosshair => Shape::Crosshair,
        PointerShape::Text => Shape::Text,
        PointerShape::VerticalText => Shape::VerticalText,
        PointerShape::Alias => Shape::Alias,
        PointerShape::Copy => Shape::Copy,
        PointerShape::Move => Shape::Move,
        PointerShape::NoDrop => Shape::NoDrop,
        PointerShape::NotAllowed => Shape::NotAllowed,
        PointerShape::Grab => Shape::Grab,
        PointerShape::Grabbing => Shape::Grabbing,
        PointerShape::EResize => Shape::EResize,
        PointerShape::NResize => Shape::NResize,
        PointerShape::NeResize => Shape::NeResize,
        PointerShape::NwResize => Shape::NwResize,
        PointerShape::SResize => Shape::SResize,
        PointerShape::SeResize => Shape::SeResize,
        PointerShape::SwResize => Shape::SwResize,
        PointerShape::WResize => Shape::WResize,
        PointerShape::EwResize => Shape::EwResize,
        PointerShape::NsResize => Shape::NsResize,
        PointerShape::NeswResize => Shape::NeswResize,
        PointerShape::NwseResize => Shape::NwseResize,
        PointerShape::ColResize => Shape::ColResize,
        PointerShape::RowResize => Shape::RowResize,
        PointerShape::AllScroll => Shape::AllScroll,
        PointerShape::ZoomIn => Shape::ZoomIn,
        PointerShape::ZoomOut => Shape::ZoomOut,
        PointerShape::DndAsk => Shape::DndAsk,
        PointerShape::AllResize => Shape::AllResize,
    }
}

// --- Fractional scale (wp_fractional_scale_v1) ------------------------------

impl Dispatch<fractional_scale::WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &fractional_scale::WpFractionalScaleV1,
        event: fractional_scale::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor's preferred scale, in 1/120ths (1.5x arrives as 180).
        // Stored verbatim; it's the authoritative scale source over wl_output.
        if let fractional_scale::Event::PreferredScale { scale } = event {
            state.fractional.preferred_120 = Some(scale as i32);
            state.recompute_scale();
        }
    }
}

delegate_noop!(State: ignore wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wp_viewport::WpViewport);
delegate_noop!(State: ignore fractional_mgr::WpFractionalScaleManagerV1);

// Set-only region object (used once for the surface's opaque region); no events.
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore cursor_shape_mgr::WpCursorShapeManagerV1);
delegate_noop!(State: ignore cursor_shape_device::WpCursorShapeDeviceV1);
delegate_noop!(State: ignore activation::XdgActivationV1);

impl Dispatch<activation_token::XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        token_obj: &activation_token::XdgActivationTokenV1,
        event: activation_token::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Hypothesis mints exactly one kind of token - the urgency one from
        // `set_urgent` - so `done` always means: activate ourselves with it,
        // then drop the one-shot object.
        //
        // foot keeps a per-window list of outstanding tokens (`win.xdg_tokens`)
        // for two jobs that don't arise here. It matches a `done` back to the
        // request that made it, which it needs because it also mints tokens for
        // its URL launcher; wayland-rs dispatches per object, so a second minter
        // would tell itself apart through this impl's user-data (`()` today)
        // rather than a list. And `wayl_win_destroy` destroys any token still in
        // flight, which matters because one foot process can hold several
        // windows; Hypothesis is one window per process, so the connection closing at
        // exit covers it.
        if let activation_token::Event::Done { token } = event {
            state.urgency_token_pending = false;
            state.activate_with_token(&token);
            token_obj.destroy();
        }
    }
}

delegate_noop!(State: ignore system_bell::XdgSystemBellV1);
// The icon object carries no events (set-only); the manager's events are handled
// below to collect the compositor's preferred icon sizes.
delegate_noop!(State: ignore icon::XdgToplevelIconV1);

impl Dispatch<icon_mgr::XdgToplevelIconManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &icon_mgr::XdgToplevelIconManagerV1,
        event: icon_mgr::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // A requested size: add it to the accumulated set (deduped) so every
        // size the compositor has asked for stays available at once. Flag a
        // (re)build only when the set actually grows - the icon depends solely
        // on the requested sizes (rasterised 1:1, no scale) and the set never
        // shrinks, so a size that adds nothing needs no rebuild. Deferred to
        // the main loop, once `configured`. `Done` (end of the request round)
        // needs nothing: this growth check already flagged any needed rebuild.
        if let icon_mgr::Event::IconSize { size } = event
            && icon_size_insert(&mut state.icon_sizes, size)
        {
            state.icon_dirty = true;
        }
    }
}
delegate_noop!(State: ignore decoration_mgr::ZxdgDecorationManagerV1);
// We request SERVER_SIDE and can't draw CSD, so the negotiated-mode `configure`
// event is intentionally ignored.
delegate_noop!(State: ignore toplevel_decoration::ZxdgToplevelDecorationV1);
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: wl_fixes::WlFixes);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(State: ignore primary_manager::ZwpPrimarySelectionDeviceManagerV1);

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "bench/display_bench.rs"]
mod display_bench;
