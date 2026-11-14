//! Terminal core: the cell grid plus the action functions the VT parser drives.
//!
//! Ported from foot's `terminal.c` (the `term_*` grid actions) and `terminal.h`
//! (the `struct terminal` state), trimmed to Hypothesis's scope. Rendering, PTY,
//! input, scrollback and sixel are intentionally absent.
//!
//! foot is the source of truth.

mod cell;
mod csi;
mod dcs;
mod grid;
mod kitty_gfx;
mod osc;
mod precompose;
mod selection;
mod vt;

pub use cell::{
    Attributes, CELL_COMB_CHARS_HI, CELL_COMB_CHARS_LO, CELL_SPACER, Cell, ColorSource, Coord,
    Cursor, CursorStyle, IMAGE_PLACEHOLDER_CHAR, MAX_CELL_COLS, Modifiers, MouseEvent,
    PointerShape, ScrollRegion, SelectionKind, UnderlineRangeData, UnderlineStyle,
};
pub use grid::Row;
pub use kitty_gfx::Gfx;
pub use kitty_gfx::is_placeholder;
use selection::{RegionScratch, Selection, SelectionRange};

use std::cmp::{max, min};
use std::collections::HashMap;
use std::fmt::Write as _;

use crate::input::KeyModes;
use crate::render::Palette;
use crate::utf8proc::{char_width, grapheme_break};
use cell::{Charset, CharsetDesignator, Charsets, CursorOrigin, MouseReporting, MouseTracking};
use grid::Grid;
use int_hasher::BuildIntHasher;
use unicode_data::emoji_vs;
use vt::Vt;

/// VT100 special graphics charset, code points 0x60-0x7e. From foot's `term_print`.
const VT100_GRAPHIC: [char; 31] = [
    '\u{25c6}', '\u{2592}', '\u{2409}', '\u{240c}', '\u{240d}', '\u{240a}', '\u{00b0}',
    '\u{00b1}', // ` - g
    '\u{2424}', '\u{240b}', '\u{2518}', '\u{2510}', '\u{250c}', '\u{2514}', '\u{253c}',
    '\u{23ba}', // h - o
    '\u{23bb}', '\u{2500}', '\u{23bc}', '\u{23bd}', '\u{251c}', '\u{2524}', '\u{2534}',
    '\u{252c}', // p - w
    '\u{2502}', '\u{2264}', '\u{2265}', '\u{03c0}', '\u{2260}', '\u{00a3}',
    '\u{00b7}', //             x - ~
];

/// An OSC 52 clipboard action produced by the parser for `window.rs` (which
/// owns the Wayland clipboard) to carry out. Mirrors the dispatch side of
/// foot's `osc_to_clipboard`/`osc_from_clipboard`.
#[derive(Debug, Clone)]
pub enum ClipboardOp {
    /// Set the clipboard and/or primary selection to `text` (the decoded OSC 52
    /// payload). `None` clears the targeted selection(s).
    Set {
        clipboard: bool,
        primary: bool,
        text: Option<String>,
    },
    /// Query a selection: reply `ESC]52;<src>;<base64> ST/BEL` with its text.
    /// `sources` lists the requested selections in first-mention order, each
    /// `(primary, src)` where `primary` picks the buffer to read and `src` is
    /// the char to echo; `window.rs` replies with the first one that holds
    /// data. With an explicit target it stays silent if none have data;
    /// `default_clipboard` (the target field was empty) makes it always reply with
    /// `c`, even on an empty clipboard, matching foot's `osc_from_clipboard` (which
    /// sets `from_clipboard = true` for the empty target without a has-data check).
    /// `bel` records the request terminator so the reply can match it.
    ///
    /// At most two entries, one per selection, however many the client listed:
    /// a repeat could only be reached after the earlier mention produced no
    /// data, and whether a selection holds data turns on the selection alone -
    /// so `osc_selection` lists each once. That is also what stops an OSC
    /// payload, which has no size cap, from sizing this list. foot needs no
    /// list at all: `osc_from_clipboard` carries the same state as two bools
    /// and leaves its loop on the first hit, having the seat in hand to ask
    /// each selection for data as it scans - which the parser here cannot,
    /// hence a list handed over to the side that can.
    ///
    /// WARNING: that rests on the two `window.rs` functions it is read through,
    /// `selection_has_data` and `read_selection`, staying pure in `primary` and
    /// leaving everything untouched when they find nothing. Give either a side
    /// effect on that path and the dedupe silently drops a source that would
    /// have been tried.
    Query {
        sources: Vec<(bool, u8)>,
        default_clipboard: bool,
        bel: bool,
    },
}

/// When a notification should be shown relative to window focus/visibility (OSC
/// 99 `o=`, foot's `enum notify_when`). foot's `notify_when` actually defaults to
/// `NOTIFY_ALWAYS` (notify.h); the suppress-while-focused behaviour is a separate
/// config field, `inhibit_when_focused` (default true, config.c), which foot ORs
/// with `when != NOTIFY_ALWAYS` at the gate (notify.c). Hypothesis has no such config
/// field, so it folds foot's `inhibit_when_focused = true` into a
/// [`NotifyWhen::Unfocused`] default here - same net effect (a notification for
/// the window you're already looking at is suppressed), different field default.
/// [`NotifyWhen::Invisible`] is gated separately by the Wayland surface's output
/// visibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotifyWhen {
    /// OSC 99 `o=always`. foot's default gate (`inhibit_when_focused=true`) still
    /// suppresses while focused, so this behaves like [`NotifyWhen::Unfocused`].
    Always,
    /// Show only while the window is unfocused (the default).
    #[default]
    Unfocused,
    /// Show only while the window is not visible on any output.
    Invisible,
}

/// Notification urgency (OSC 99 `u=`, foot's `enum notify_urgency`), mapped to
/// `notify-send -u low|normal|critical` by `window.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

/// A request from the terminal layer to the windowing layer about the visual
/// bell, drained from [`Terminal::flash_pending`] each poll iteration.
///
/// foot keeps the flash as terminal state - `term->flash.active`, which the
/// renderer reads - and drives it through one timer on `term->flash.fd`. Here
/// the timer and the flag both live in `window.rs`, so what foot does by
/// assigning that field the terminal has to say out loud: `term_flash` becomes
/// [`Start`](Self::Start), and `term_reset`'s `flash.active = false` becomes
/// [`Cancel`](Self::Cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashOp {
    /// Flash for this many milliseconds (foot's `term_flash(term, ms)`).
    Start(u32),
    /// Stop a flash that is already on screen (foot's `term->flash.active =
    /// false` in `term_reset`'s hard tail).
    Cancel,
}

/// A request from the terminal layer to the windowing layer about desktop
/// notifications, drained from [`Terminal::notification_ops`] each poll
/// iteration. Ports the surface of foot's notification entry points
/// (`notify_notify`, `notify_close`, the `p=alive` reply, `notify_icon_add`):
/// the terminal is a pure state machine, so anything touching processes, the
/// Wayland connection or the filesystem is expressed as an op for `window.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationOp {
    /// Show a notification (foot's `notify_notify`). `window.rs` spawns and, for
    /// the interactive cases, *tracks* a `notify-send` child.
    Show(Box<Notification>),
    /// Programmatically close the notification(s) with this OSC 99 `i=` id
    /// (foot's `notify_close`): `window.rs` signals the tracked helper(s).
    Close { id: String },
    /// Reply to an OSC 99 `p=alive` query (foot's `kitty_notification` alive
    /// branch): `window.rs` knows which helpers are still alive and writes the
    /// `ESC ] 99 ; i=<id> : p=alive ; <live ids> ST` reply back to the slave.
    QueryAlive { id: String },
    /// Populate/replace an entry in the OSC 99 icon cache (foot's
    /// `notify_icon_add`): a `g=` cache id plus either a symbolic name or raw
    /// image bytes that `window.rs` writes to a temp file.
    CacheIcon {
        id: String,
        symbolic: Option<String>,
        data: Vec<u8>,
    },
    /// Forget every tracked notification and empty the icon cache - the
    /// `tll_foreach(term->active_notifications) notify_free` and the
    /// `notify_icon_free` loop `term_reset` runs in its common path, so a soft
    /// reset makes this request too. The notifications themselves are left on
    /// screen, as foot leaves them; what ends is the terminal's interest in
    /// them, which is what stops a click on one minted before the reset from
    /// typing an OSC 99 report into whatever is running after it.
    Reset,
}

/// A desktop notification produced for `window.rs` to deliver via `notify-send`.
/// Requested via OSC 9 (iTerm2), OSC 777 (urxvt `notify`) or OSC 99 (kitty).
/// OSC 9/777 port foot's `osc_notify` (`title` + optional `body`, no metadata);
/// OSC 99 ports the full `kitty_notification` payload - metadata that maps to a
/// `notify-send` invocation plus the *interactive* fields (`actions`, the report
/// flags, `focus`) that make `window.rs` track the helper and route activation /
/// close events back to the client. The non-OSC-99 fields are `None`/default for
/// OSC 9/777.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: Option<String>,
    /// OSC 99 `i=` id - identifies the notification for `--replace-id`,
    /// activation/close reports and `p=close`/`p=alive`.
    pub id: Option<String>,
    /// OSC 99 `u=` -> `notify-send -u`.
    pub urgency: Option<Urgency>,
    /// OSC 99 `w=` expire timeout in ms -> `notify-send -t`.
    pub expire_ms: Option<i32>,
    /// OSC 99 `f=` app-name (base64) -> `notify-send --app-name`; falls back to
    /// Hypothesis's window app-id when absent.
    pub app_id: Option<String>,
    /// OSC 99 `t=` category (base64) -> `notify-send -c`.
    pub category: Option<String>,
    /// OSC 99 `n=` symbolic icon name (base64), shortest-wins, special names
    /// mapped to freedesktop equivalents. Resolved against the icon cache when
    /// `icon_cache_id`/`icon_data` are also present.
    pub icon: Option<String>,
    /// OSC 99 `g=` icon cache id (foot's `icon_cache_id`): reference a
    /// previously cached icon, or (with `icon`/`icon_data`) the slot to populate.
    pub icon_cache_id: Option<String>,
    /// OSC 99 `p=icon` raw image bytes (foot's `icon_data`). Opaque - written to
    /// a temp file by `window.rs`, never decoded.
    pub icon_data: Vec<u8>,
    /// OSC 99 `s=` named sound (base64) -> `notify-send -h string:sound-name:..`.
    /// `None` for the daemon default or when muted (see `mute`).
    pub sound: Option<String>,
    /// OSC 99 `s=silent` -> suppress the notification sound (`notify-send -h
    /// boolean:suppress-sound:true`).
    pub mute: bool,
    /// OSC 99 `o=` focus gating. OSC 9/777 leave this at the
    /// [`NotifyWhen::Unfocused`] default, which stands in for foot's
    /// `inhibit_when_focused = true` (foot's own `osc_notify` leaves `.when`
    /// zero-init = `NOTIFY_ALWAYS` and relies on that separate config field).
    pub when: NotifyWhen,
    /// OSC 99 button labels (`p=buttons`). Custom actions, 1-indexed when
    /// reported back; a click on the body is the implicit `default` action.
    pub actions: Vec<String>,
    /// OSC 99 `a=focus` (foot's `focus`, default on): raise our window when the
    /// notification is activated.
    pub focus: bool,
    /// OSC 99 `a=report`: send an activation event back to the client on click.
    pub report_activated: bool,
    /// OSC 99 `c=1`: send a close event back to the client when dismissed.
    pub report_closed: bool,
}

impl Notification {
    /// A bare title + optional body with no OSC 99 metadata - the OSC 9 / 777
    /// `osc_notify` shape. Like foot's `osc_notify`, `focus` is on (a click
    /// raises the window) but nothing is reported back to the client. foot's
    /// `osc_notify` leaves `.when` zero-init = `NOTIFY_ALWAYS` and suppresses
    /// while focused via its separate `inhibit_when_focused = true` config; hypothesis
    /// has no such field, so it sets [`NotifyWhen::Unfocused`] here for the same
    /// net effect (see [`NotifyWhen`]).
    pub(crate) fn simple(title: String, body: Option<String>) -> Self {
        Self {
            title,
            body,
            id: None,
            urgency: None,
            expire_ms: None,
            app_id: None,
            category: None,
            icon: None,
            icon_cache_id: None,
            icon_data: Vec::new(),
            sound: None,
            mute: false,
            when: NotifyWhen::Unfocused,
            actions: Vec::new(),
            focus: true,
            report_activated: false,
            report_closed: false,
        }
    }
}

/// An OSC 99 (kitty) notification being assembled across one or more escapes,
/// keyed by the `i=` id. Ports foot's single-slot `term->kitty_notification`:
/// the protocol lets a client stream a notification in chunks (title in one
/// escape, body in another, each tagged with the same id), completing it with
/// `d=1`. A different id discards the in-progress one. This is the *only*
/// protocol state Hypothesis keeps for notifications; it is dropped on RIS.
///
/// The assembled notification lives inline in [`note`](Self::note): metadata
/// merges write straight through to it and [`finish`](Self::finish) just moves
/// it out, so there is no parallel field list to keep in sync (foot's
/// `notification` struct likewise plays both the in-progress and final role).
/// Only `title`/`body` are staged in separate buffers, because they *accumulate*
/// across chunks (foot's `xstrjoin`) where every other field is last-writer-wins.
#[derive(Debug)]
pub struct KittyBuilder {
    note: Notification,
    /// Staged title/body, `None` until a chunk of that kind is received - foot's
    /// `notif->title`/`body` are `char*` and NULL until set, and the show gate is
    /// `!= NULL`, so an empty (`""`) title chunk still fires. `Option` preserves
    /// that "received-but-empty vs never-received" distinction a `String` loses.
    title: Option<String>,
    body: Option<String>,
}

impl KittyBuilder {
    fn new(id: Option<&[u8]>) -> Self {
        // Start from the OSC 9/777 defaults (foot's `notify_notify`: focus on so
        // a click raises the window, Unfocused gating); only the `i=` id differs
        // at construction. The staged title/body buffers fill in as chunks arrive.
        let mut note = Notification::simple(String::new(), None);
        // The id is restricted to `[a-zA-Z0-9_-+.]` and is charset-validated at
        // parse time (the `b'i'` arm in `osc.rs`, matching foot's
        // `verify_kitty_id_is_valid` in osc.c): an out-of-charset id is dropped
        // to `None` before it reaches here. So `id` is always pure ASCII and the
        // decode below is infallible (`from_utf8_lossy` never substitutes).
        note.id = id.map(|b| String::from_utf8_lossy(b).into_owned());
        Self {
            note,
            title: None,
            body: None,
        }
    }

    /// Whether this in-progress notification is the continuation of `id` (foot's
    /// id-match test: both absent, or both present and equal).
    fn matches(&self, id: Option<&[u8]>) -> bool {
        self.note.id.as_deref().map(str::as_bytes) == id
    }

    /// Bytes buffered so far, so an OSC 99 that never ends can be cut off (see
    /// `osc.rs` `NOTIFY_MAX`). Counts every accumulating field, including the raw
    /// icon bytes a notification may otherwise carry onto the icon cache.
    fn accumulated_bytes(&self) -> usize {
        self.title.as_ref().map_or(0, String::len)
            + self.body.as_ref().map_or(0, String::len)
            + self.note.icon_data.len()
            + self.note.category.as_ref().map_or(0, String::len)
            + self.note.actions.iter().map(String::len).sum::<usize>()
    }

    /// The cached-icon id plus a populating payload, if this notification carries
    /// one (foot updates the cache on `d=1` when `g=` is set together with a
    /// symbolic name or raw data). Consumed before [`finish`](Self::finish).
    fn take_icon_cache_update(&mut self) -> Option<NotificationOp> {
        let id = self.note.icon_cache_id.clone()?;
        if self.note.icon.is_none() && self.note.icon_data.is_empty() {
            return None;
        }
        Some(NotificationOp::CacheIcon {
            id,
            symbolic: self.note.icon.clone(),
            data: std::mem::take(&mut self.note.icon_data),
        })
    }

    /// Finish assembly into a deliverable [`Notification`], or `None` if no
    /// title/body chunk was received at all (foot shows when `title != NULL ||
    /// body != NULL` - e.g. an icon-cache-only chunk produces nothing, but an
    /// empty `p=title` chunk still fires). The staged buffers move into the inline
    /// notification; a body that is absent or empty collapses to `None`.
    fn finish(mut self) -> Option<Notification> {
        if self.title.is_none() && self.body.is_none() {
            return None;
        }
        self.note.title = self.title.unwrap_or_default();
        self.note.body = self.body.filter(|b| !b.is_empty());
        Some(self.note)
    }
}

/// A pending scroll the renderer must replay as a pixel-block move within the
/// buffer (foot's `struct damage` / `grid->scroll_damage`). Recorded by
/// `scroll_partial`/`scroll_reverse_partial`; consumed by the renderer's
/// `grid_render_scroll`, so scrolled rows move without being re-rasterized.
#[derive(Debug, Clone, Copy)]
pub struct ScrollDamage {
    pub region: ScrollRegion,
    pub lines: i32,
    /// `false` = scroll up (content moves up), `true` = scroll down (reverse).
    pub reverse: bool,
}

/// Per-frame render-dirty bookkeeping, grouped out of the main terminal state
/// (foot keeps the equivalent under `term->render`). The dirty-marking methods
/// themselves stay on [`Terminal`] - they mutate grid cells, so they need the
/// grid alongside this state.
#[derive(Debug)]
struct RenderState {
    /// Set when the whole screen must be repainted (and the buffer background
    /// re-cleared, covering the margins): reset, reverse-video (DECSCNM),
    /// alt-screen switch. Mirrors foot's `term_damage_all`/`force_full_repaint`.
    /// (Per-cell colour changes use [`Terminal::dirty_color`] instead.)
    render_full: bool,
    /// Pending scroll moves for the renderer to replay as pixel-block copies
    /// (`grid_render_scroll`). Drained each present by `window.rs`.
    scroll_damage: Vec<ScrollDamage>,
    /// The cursor cell painted last frame (foot's `render.last_cursor`), so the
    /// renderer can dirty it when the cursor moves. `None` if it was hidden.
    ///
    /// The row is held as a grid *identity* (an index into `Grid::rows`, foot's
    /// `struct row *`), not a screen position, so it tracks the same cell across a
    /// scroll for free: scrolling permutes only the ring, never the objects, so the
    /// remembered object - and the cell the renderer scrolled its pixels into - is
    /// still found at whatever screen row the ring now maps it to.
    last_cursor: Option<LastCursor>,
}

/// A reference to the cell the cursor occupied last frame, by grid row *identity*
/// (index into `Grid::rows`) plus column - foot's `render.last_cursor` (`struct
/// row *` + `int col`). The identity survives scrolls; see [`RenderState::last_cursor`].
#[derive(Debug, Clone, Copy)]
struct LastCursor {
    row: usize,
    col: i32,
}

impl RenderState {
    /// Initial state: the first frame is a full repaint (nothing painted yet).
    fn new() -> Self {
        Self {
            render_full: true,
            scroll_damage: Vec::new(),
            last_cursor: None,
        }
    }

    /// Repaint every cell next frame, and drop what the last one left behind:
    /// the pending scroll moves and the cursor cell it painted. foot's
    /// `term_damage_all` with the two statements that sit beside it in
    /// `term_reset`'s tail (`tll_free` of `scroll_damage`,
    /// `render.last_cursor.row = NULL`).
    ///
    /// Only the repaint is load-bearing. `present` takes the scroll moves every
    /// frame and replays them only when it is *not* repainting everything, and
    /// the old cursor cell is repainted with the rest either way. The other two
    /// are here because foot writes them, and because a caller that swaps or
    /// rebuilds a grid leaves both naming rows of a grid that is gone.
    ///
    /// Which is what decides between this and the flag alone: a site that can
    /// replace a grid or permute its rows *must* drop the other two, since they
    /// name rows that are gone, and comes here to do it; a site that only
    /// repaints the rows it already has may set `render_full` by itself, as
    /// `osc_reset_table` does for a palette reset.
    ///
    /// `resize` is the one site that owes the drops and does not call this. Its
    /// repaint belongs to the window layer (`relayout` sets
    /// `present.force_full`), and it frees the scroll buffer rather than
    /// clearing it, so it writes both by hand for reasons of its own.
    fn damage_all(&mut self) {
        self.render_full = true;
        self.scroll_damage.clear();
        self.last_cursor = None;
    }
}

/// Registry of combining-character clusters. A grid cell whose `wc` falls in
/// `[CELL_COMB_CHARS_LO, CELL_COMB_CHARS_HI]` is not a Unicode scalar but a key
/// into this registry, naming a base character followed by its combining marks
/// (the renderer shapes the whole run into one composited glyph).
///
/// Mirrors foot's `term->composed`. foot uses a hash-keyed BST; Hypothesis only needs
/// a stable `u32` key per distinct cluster, so a dedup'd vector suffices: the
/// key *is* the insertion index (offset by `CELL_COMB_CHARS_LO`). Entries are
/// never removed - live cells reference them by index, exactly as in foot.
#[derive(Debug, Default)]
pub struct Composed {
    /// `entries[i]` is the cluster for key `CELL_COMB_CHARS_LO + i`.
    entries: Vec<ComposedEntry>,
    /// Reverse map for deduplication: a 64-bit content hash of a cluster to its
    /// index. Keyed by the hash, *not* the chars, so the cluster bytes live only
    /// in `entries` - foot likewise keys its composed BST by a hash rather than
    /// duplicating `chars`. A hash hit is confirmed against the entry; a
    /// collision (astronomically unlikely with a 64-bit hash over a bounded
    /// cluster count) simply skips dedup for the new cluster, which still gets
    /// its own slot and renders correctly. The key being a hash already, the map
    /// folds it once with [`BuildIntHasher`] rather than putting it through the
    /// default; foot goes further and hashes not at all, comparing
    /// `composed->key` down its tree.
    ///
    /// The clusters are untrusted - the program on the PTY picks them - and the
    /// fold is invertible, so colliding keys can be produced on purpose. Each one
    /// must first be printed and interned, which costs far more than the slower
    /// probe it causes, so this is accepted.
    index: HashMap<u64, u32, BuildIntHasher>,
}

/// One interned cluster: foot's `struct composed` less the BST key and links
/// that [`Composed::index`] stands in for.
#[derive(Debug)]
struct ComposedEntry {
    /// The base char and its combining marks.
    seq: Box<[char]>,
    /// The EFFECTIVE display width (cells) - foot's `composed->forced_width > 0
    /// ? forced_width : width`, resolved here at intern time where foot resolves
    /// it at every read. The renderer reads it to size the cell; a VS-15 /
    /// VS-16 selector or an OSC-66 forced width makes the cluster's width differ
    /// from its base char's.
    width: i32,
    /// The OSC-66 forced width (foot's `composed->forced_width`; 0 = none). Kept
    /// apart from the effective width so interning distinguishes the same code
    /// points at different forced widths, and a combining mark folded onto a
    /// forced cluster inherits it (foot's `kitty_text_size` /
    /// `term_process_and_print_non_ascii`).
    forced_width: i32,
    /// The FNV-1a hash of `seq` alone, kept so a mark folded onto this cluster
    /// extends the hash by one step instead of rehashing the run - foot's
    /// `composed_key_from_key(composed->key, wc)`, which likewise derives the
    /// extended chain's key from the stored one.
    chars_hash: u64,
}

/// foot's 255-code-point cap on a cluster (`wanted_count > 255` in
/// `term_process_and_print_non_ascii`).
const MAX_CLUSTER_LEN: usize = 255;

/// FNV-1a's 64-bit offset basis and prime.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Extend a running FNV-1a hash of a cluster's code points by one: foot's
/// `composed_key_from_key`, the step [`hash_chars`] folds a whole run with.
fn hash_extend(h: u64, c: char) -> u64 {
    (h ^ c as u64).wrapping_mul(FNV_PRIME)
}

/// The hash of a whole run of code points (foot's `composed_key_from_chars`).
fn hash_chars(seq: &[char]) -> u64 {
    seq.iter().fold(FNV_OFFSET, |h, &c| hash_extend(h, c))
}

/// The [`Composed`] dedup-map key: the code-point hash with the OSC-66 forced
/// width mixed in, so the same code points at two different forced widths hash
/// to distinct slots (foot keys interning on `forced_width`).
fn dedup_key(chars_hash: u64, forced_width: i32) -> u64 {
    (chars_hash ^ forced_width as u64).wrapping_mul(FNV_PRIME)
}

/// What a cluster extends: foot's `prefix_text` and `prefix_len` to
/// `composed_lookup_without_collision`. A registered cluster is named by its
/// slot ([`Composed::slot`]), so its run is read off the entry in place;
/// anything else is the caller's slice - a bare base character for a fresh
/// fold, or a whole OSC-66 run less its last code point.
#[derive(Clone, Copy)]
enum Prefix<'a> {
    Cluster(usize),
    Chars(&'a [char]),
}

impl Composed {
    /// Intern the cluster `prefix` + `wc` with effective display `width` and
    /// OSC-66 `forced_width` (0 = none), returning its cell `wc` key. Clusters
    /// with identical chars AND forced width share a key; the same chars at a
    /// different forced width get a distinct key (foot keys interning on
    /// `forced_width`). `None` only if the registry is full (the
    /// `CELL_COMB_CHARS` range is exhausted - practically unreachable), in which
    /// case foot drops the combining char; the caller does the same.
    ///
    /// foot's `composed_lookup_without_collision` with the key from
    /// `composed_key_from_key`: a candidate is compared against the prefix and
    /// `wc` where they already lie, and the joined run is built only when a new
    /// entry is pushed, so the hit path - most marks in running text - copies
    /// nothing. A registered prefix extends its entry's stored hash; a slice
    /// is hashed from scratch.
    fn intern(
        &mut self,
        prefix: Prefix<'_>,
        wc: char,
        width: i32,
        forced_width: i32,
    ) -> Option<u32> {
        let (prefix, prefix_hash): (&[char], u64) = match prefix {
            Prefix::Cluster(i) => {
                let entry = &self.entries[i];
                // foot's cap (`wanted_count > 255`): the run stays at 255 code
                // points by dropping its last one for `wc`, so the prefix is
                // the run less its tail, whose hash is not the stored one. A
                // run that long is broken already, so hash it from scratch.
                let len = entry.seq.len().min(MAX_CLUSTER_LEN - 1);
                let hash = if len == entry.seq.len() {
                    entry.chars_hash
                } else {
                    hash_chars(&entry.seq[..len])
                };
                (&entry.seq[..len], hash)
            }
            Prefix::Chars(chars) => (chars, hash_chars(chars)),
        };
        let chars_hash = hash_extend(prefix_hash, wc);
        // The key the lookup misses on is the key the new entry is filed under,
        // so both read it from here: were the two to drift apart, nothing would
        // ever dedup again and no test would notice.
        let key = dedup_key(chars_hash, forced_width);
        // A hash hit is a dedup hit only if the stored cluster's chars AND forced
        // width actually match (guards the rare collision; chars live in the
        // entry).
        if let Some(&j) = self.index.get(&key) {
            let cand = &self.entries[j as usize];
            let n = prefix.len();
            // Element by element rather than a slice compare: the common
            // prefix is a single base character, and a `memcmp` call for one
            // code point was a measurable share of the lookup.
            if cand.forced_width == forced_width
                && cand.seq.len() == n + 1
                && cand.seq[n] == wc
                && cand.seq[..n].iter().eq(prefix)
            {
                return Some(CELL_COMB_CHARS_LO + j);
            }
        }
        // A miss: a new entry at the next slot. The range check comes first, so
        // an exhausted registry copies nothing.
        let i = self.entries.len() as u32;
        if i > CELL_COMB_CHARS_HI - CELL_COMB_CHARS_LO {
            return None;
        }
        // The one copy of the run (foot's `xmalloc` + `memcpy` of the chain).
        let seq: Box<[char]> = prefix.iter().copied().chain([wc]).collect();
        self.index.insert(key, i);
        self.entries.push(ComposedEntry {
            seq,
            width,
            forced_width,
            chars_hash,
        });
        Some(CELL_COMB_CHARS_LO + i)
    }

    /// The registry slot cell value `wc` names, or `None` if `wc` is an ordinary
    /// scalar (or spacer) rather than a combining-cluster key.
    ///
    /// A key always names a live slot, so its accessors index rather than
    /// bounds-check: [`intern`](Self::intern) is the only thing that mints one,
    /// and it does so from `entries.len()` as the entry is pushed. Entries are
    /// never removed (see the type doc), so the table only grows past a key that
    /// was already valid.
    pub fn slot(wc: u32) -> Option<usize> {
        (CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI)
            .contains(&wc)
            .then(|| (wc - CELL_COMB_CHARS_LO) as usize)
    }

    /// The cluster a cell `wc` refers to. `None` if `wc` is not a cluster key.
    pub fn lookup(&self, wc: u32) -> Option<&[char]> {
        Self::slot(wc).map(|i| self.chars(i))
    }

    /// The effective display width (cells) of cluster key `wc` - foot's
    /// `forced_width > 0 ? forced_width : width`. `None` if `wc` is not a cluster
    /// key.
    pub fn width(&self, wc: u32) -> Option<i32> {
        Self::slot(wc).map(|i| self.width_at(i))
    }

    /// The cluster's run by slot, for a caller that has resolved the key once
    /// and kept it - the grapheme fold and the renderer, which each read the
    /// same cluster several times over. [`lookup`](Self::lookup) is this with
    /// the key resolved per call, for a caller holding only a cell value.
    pub fn chars(&self, slot: usize) -> &[char] {
        &self.entries[slot].seq
    }

    /// The cluster's effective display width by slot; see
    /// [`width`](Self::width).
    pub fn width_at(&self, slot: usize) -> i32 {
        self.entries[slot].width
    }

    /// The cluster's OSC-66 forced width (foot's `composed->forced_width`), 0
    /// for a cluster carrying none. A combining mark folded onto the cluster
    /// inherits it, so the forced width survives the fold.
    pub fn forced_width_at(&self, slot: usize) -> i32 {
        self.entries[slot].forced_width
    }
}

/// Built-in default window title, used until the window layer supplies the
/// configured one ([`Terminal::set_default_title`]) and as the `-T`/`config`
/// fallback (see `args.rs`). foot's equivalent default is its `conf->title`.
pub const DEFAULT_TITLE: &str = "hypothesis";

/// Whether OSC-8 hyperlinks are underlined. foot's `url.osc8-underline` defaults
/// to `url-mode` (underline only while URL mode is active); Hypothesis has no URL mode,
/// so the default is no underline (the link stays clickable). `config/user.rs`
/// `osc8_underline: Some(true)` selects foot's `always`. The link's URI is stored
/// regardless; this gates only the `url` underline bit (`term_print`).
const OSC8_UNDERLINE: bool = match crate::defaults::resolve().osc8_underline {
    Some(v) => v,
    None => false,
};

/// The configured cursor shape (foot's `conf->cursor.style`): the cursor's
/// initial shape and the DECSCUSR reset (`CSI 0 SP q`) target. `config/user.rs`
/// `cursor_style: Some(..)` overrides the built-in default (block);
/// `Some(CursorStyle::Hollow)` is foot's `cursor-style=hollow`.
const CURSOR_STYLE: CursorStyle = match crate::defaults::resolve().cursor_style {
    Some(v) => v,
    None => CursorStyle::Block,
};

/// Whether a program may change the window title via OSC 0/2 (foot's
/// `locked-title`). Off by default (programs may set it); `config/user.rs`
/// `locked_title: Some(true)` pins the title to whatever it is first set to (see
/// [`Terminal::set_window_title`]).
const LOCKED_TITLE: bool = match crate::defaults::resolve().locked_title {
    Some(v) => v,
    None => false,
};

/// Whether the cursor blinks by default (foot's `cursor.blink`, default off).
/// Seeds the DECSCUSR blink source at init and RIS, mirroring foot's
/// `deccsusr = conf->cursor.blink.enabled` (terminal.c); a program can still
/// toggle blink at runtime via DECSET 12 / DECSCUSR.
const CURSOR_BLINK: bool = match crate::defaults::resolve().cursor_blink {
    Some(v) => v,
    None => false,
};

/// Whether a BEL flashes the screen (the visual bell). foot defaults this off
/// (`conf->bell.flash = false`); configurable via `config/user.rs`
/// (`ConfigDefaults::visual_bell`). The audible/system bell is a separate path
/// (foot's `bell.system_bell`, default on), so this gates only the flash.
const VISUAL_BELL: bool = match crate::defaults::resolve().visual_bell {
    Some(v) => v,
    None => false,
};

/// How long a BEL flashes the screen for, milliseconds. foot's `term_bell` calls
/// `term_flash(term, 100)`.
const BELL_FLASH_MS: u32 = 100;

/// Whether a BEL raises a desktop notification (foot's `bell.notify`, default
/// off). Configurable via `config/user.rs` (`ConfigDefaults::bell_notify`).
const BELL_NOTIFY: bool = match crate::defaults::resolve().bell_notify {
    Some(v) => v,
    None => false,
};

/// A tab stop every 8 columns, the power-up default. Seeded at init, on resize
/// (foot's `render_resize`, which rebuilds the list the same way) and by RIS.
fn default_tab_stops(cols: i32) -> Vec<i32> {
    (0..cols).step_by(8).collect()
}

/// The state that rules out the fast ASCII printer: foot's
/// `bits_affecting_ascii_printer` (`terminal.h`), one bit per condition the
/// generic `term_print` handles and `ascii_printer_fast` does not, packed in a
/// byte as foot's union is, so choosing the printer is one test of the byte
/// against zero. Each bit is written where the state it tracks changes. The bit
/// positions are foot's, so the two records read against each other directly;
/// that leaves bit 0, foot's `sixels`, permanently clear, as Hypothesis has no sixel
/// support to set it.
#[derive(Debug, Default, Clone, Copy)]
struct AsciiPrinterBits(u8);

impl AsciiPrinterBits {
    /// foot's `sixels`, never set: bit 0 is held open so the bits below sit
    /// where foot's do.
    const _SIXELS: u8 = 1 << 0;
    /// An OSC-8 hyperlink pen is open (`vt.osc8.uri`).
    const OSC8: u8 = 1 << 1;
    /// The pen's underline style is more than a plain single line.
    const ULINE_STYLE: u8 = 1 << 2;
    /// The pen carries an SGR 58 underline colour.
    const ULINE_COLOR: u8 = 1 << 3;
    /// IRM (`CSI 4 h`).
    const INSERT_MODE: u8 = 1 << 4;
    /// The selected G-set is not ASCII.
    const CHARSET: u8 = 1 << 5;

    /// Set or clear the bits in `mask`.
    fn set(&mut self, mask: u8, on: bool) {
        if on {
            self.0 |= mask;
        } else {
            self.0 &= !mask;
        }
    }

    /// Whether nothing rules the fast printer out: foot's
    /// `bits_affecting_ascii_printer.value == 0`.
    fn is_clear(self) -> bool {
        self.0 == 0
    }
}

/// What an interactive (drag) resize saves on its first configure, so every
/// configure in the drag rebuilds the screen from the grid as it was when the
/// drag began rather than from the previous truncation. Mirrors foot's
/// `term->interactive_resizing` (terminal.h).
///
/// foot keeps the copy so its *final* reflow has the original text to reflow
/// ("To be able to do the final reflow correctly, we need a copy of the original
/// grid"). Hypothesis has no reflow and needs the copy anyway, for a second reason
/// foot gets for free: without it each intermediate size truncates what the one
/// before it left, so dragging narrow and back wide loses the text in between.
#[derive(Debug)]
struct InteractiveResize {
    /// The normal (non-alternate) grid, whole. The alternate grid gets no copy:
    /// foot resizes it from the live grid on every configure.
    grid: Grid,
    /// The screen rows `grid` was laid out for. foot stashes the columns beside
    /// them, for the grid struct it builds by hand; here
    /// [`Grid::resize_without_reflow`] reads the width off the grid itself.
    rows: i32,
    /// [`Terminal::hide_cursor`] before the drag set it.
    hide_cursor: bool,
    /// The selection endpoints, so a selection outlives the clipping each
    /// intermediate size does to it. Saved only while the normal grid is the one
    /// on screen, as foot's `term->grid == &term->normal` guard has it.
    selection: SelectionRange,
}

/// The terminal. Mirrors the (heavily trimmed) `struct terminal`.
#[derive(Debug)]
pub struct Terminal {
    pub vt: Vt,
    pub grid: Grid,
    /// The inactive screen buffer. foot keeps `normal`+`alt` grids and a `grid`
    /// pointer; Hypothesis keeps the active grid in `grid` and stashes the other
    /// here, `mem::swap`ping the two on an alternate-screen switch.
    inactive_grid: Grid,
    /// Whether the alternate screen buffer is active (DECSET 47/1047/1049).
    pub alt_screen: bool,
    /// Set while a drag-resize has a grid to give back. See [`InteractiveResize`].
    interactive_resizing: Option<InteractiveResize>,
    /// The current text selection (screen coordinates). See `selection.rs`.
    selection: Selection,
    /// Reusable buffers for the selection region walks. See [`RegionScratch`].
    region_scratch: RegionScratch,
    pub cols: i32,
    pub rows: i32,
    /// Cell size in device pixels, kept in sync by the windowing layer so the
    /// `CSI 14/16 t` window-report ops can answer with real pixel sizes
    /// (foot's `term->cell_width`/`cell_height`).
    pub cell_width: i32,
    pub cell_height: i32,
    /// Display scale (foot's `term->scale`), written by the windowing layer on
    /// every (re)layout alongside the cell size; `1.0` until the first layout.
    /// Nothing in the terminal reads it: foot's readers are all window-layer
    /// code, and the renderer takes the scale its cell box was built at from
    /// [`Font::scale`](crate::font::Font::scale). The two are written from the
    /// same layout value and asserted equal there (`window.rs` `relayout`); kept
    /// so a port of one of foot's readers finds the field where foot has it.
    pub scale: f32,
    /// Full window size in device pixels (foot's `term->width`/`term->height`),
    /// set by the window layer on every (re)layout. The cell grid may not tile it
    /// exactly (fixed-size/maximized leaves a sub-cell margin), so this is the
    /// answer to `CSI 14 t` sub-param 2 (the *window*) where the grid extent
    /// (`cols*cell_width` x `rows*cell_height`) answers the text area (sub-param 0).
    /// Window-owned, so it survives RIS like the cell size.
    win_width: i32,
    win_height: i32,
    /// The current output's size in device pixels (foot's first
    /// `on_outputs->dim.px_real`), set by the window layer; `0` when the surface
    /// is on no output. Answers `CSI 15 t` (screen px) and `CSI 19 t` (screen
    /// chars = screen / cell). Window-owned, so it survives RIS like the window
    /// size.
    screen_width: i32,
    screen_height: i32,
    pub scroll_region: ScrollRegion,

    charsets: Charsets,
    saved_charsets: Charsets,
    /// Whether a single shift (SS2/SS3) is pending: the next printed glyph uses
    /// the single-shifted set, then `charsets.selected` reverts to
    /// `charsets.saved`. Mirrors foot's one-shot `ascii_printer_single_shift`
    /// (the pending-ness lives in the printer pointer, *not* in the saved-cursor
    /// charset copy, so DECSC/DECRC behave as foot's do). Reverted right after
    /// `term_print`, in foot's `ascii_printer_single_shift` (which wraps the print
    /// path and reverts once it returns); cancelled by
    /// [`Terminal::charset_changed`].
    single_shift_pending: bool,
    /// See [`AsciiPrinterBits`]. Stands in for foot's `term->ascii_printer`
    /// pointer: while clear, a printed ASCII byte takes
    /// [`Terminal::print_ascii_fast`]; otherwise the generic `term_print`.
    ascii_bits: AsciiPrinterBits,

    origin: CursorOrigin,
    pub auto_margin: bool,
    insert_mode: bool,
    reverse_wrap: bool,
    pub hide_cursor: bool,
    pub application_cursor_keys: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub reverse_video: bool,
    /// Synchronized output (DECSET 2026 / DCS `= 1/2 s`). While set, the
    /// renderer holds frames so an application can batch a screen update
    /// atomically. Mirrors foot's `render.app_sync_updates.enabled`.
    pub sync_updates: bool,
    /// One-shot signal that a *begin* synchronized update was just received, so
    /// the window layer re-arms the safety timer on every begin (foot's
    /// `term_enable_app_sync_updates` re-arms the 1 s timer each call), not only
    /// on the off->on edge. Consumed and cleared by the event loop.
    ///
    /// A reset must not clear it. `sync_updates` outlives RIS (foot leaves it),
    /// and this is the only thing that arms the timeout releasing a stuck hold,
    /// so dropping the signal while the hold stands leaves nothing to end it.
    pub sync_begin_pending: bool,
    /// Grapheme cluster shaping (DECSET 2027). When off, ZWJ/flag/VS clusters
    /// no longer fold into one cell (only the legacy zero-width combining path
    /// remains). Mirrors foot's `term->grapheme_shaping`; Hypothesis has no config
    /// for it, so it defaults on and an app toggles it via mode 2027.
    pub grapheme_shaping: bool,

    pub mouse_tracking: MouseTracking,
    pub mouse_reporting: MouseReporting,
    pub focus_events: bool,
    /// Alternate-scroll mode (DECSET 1007): on the alternate screen, the mouse
    /// wheel sends cursor up/down keys (for pagers) instead of nothing. foot's
    /// `term->alt_scrolling`.
    pub alt_scrolling: bool,
    /// Whether the window currently has keyboard focus. Tracked so that
    /// enabling focus reporting (DECSET 1004) can emit the current state at
    /// once, like foot. Updated by [`Terminal::focus_changed`].
    pub kbd_focus: bool,

    /// Visibility reporting (DEC mode 2033). When on, the terminal reports
    /// whether it is observable (`CSI ? 999 ; 1|2 n`) once on enable and again
    /// whenever that changes. Mirrors foot's `term->visibility_reports`; reset
    /// by both the soft and the hard reset, as in foot's `term_reset`.
    visibility_reports: bool,
    /// Whether the compositor reports the window hidden (`xdg_toplevel`
    /// `Suspended`), the one input to the visibility report. Window state rather
    /// than terminal state - foot reads it straight off `term->window`, which
    /// Hypothesis mirrors here as it does `kbd_focus` - so it is preserved across RIS.
    /// Updated by [`Terminal::suspended_changed`].
    window_suspended: bool,

    /// Niche keyboard/bell DEC private modes, tracked so they round-trip through
    /// DECSET/DECRST + DECRQM like foot. `meta_esc_prefix`/`meta_eight_bit` drive
    /// `input.rs`'s Alt three-way (foot's `meta.{esc_prefix,eight_bit}`);
    /// `num_lock_modifier` gates the application keypad; `bell_action_enabled`
    /// gates all bell actions (foot's `term_bell` early-returns when off, so no
    /// flash, urgency, system bell, or notify fires).
    pub meta_esc_prefix: bool, // 1036 - metaSendsEscape
    pub meta_eight_bit: bool,      // 1034 - eightBitMeta
    pub num_lock_modifier: bool,   // 1035 - numLock as a modifier
    pub bell_action_enabled: bool, // 1042 - gates all bell actions

    /// In-band window-size notifications (DEC mode 2048). When on, the terminal
    /// reports its size (`CSI 48 ; rows ; cols ; height_px ; width_px t`) once on
    /// enable and again on every resize. Mirrors foot's `term->size_notifications`;
    /// survives RIS (foot's `term_reset` leaves it), so [`reset`](Self::reset)
    /// does not write it, like `alt_scrolling` / `sync_updates`.
    size_notifications: bool,

    /// Theme-change reporting (DEC mode 2031). Hypothesis is single-theme (dark), so
    /// the change report never fires (the theme never changes), but the flag
    /// round-trips through DECSET/DECRST + DECRQM and `CSI ? 996 n` always answers
    /// dark, matching foot. Survives RIS (foot's `term_reset` leaves it).
    report_theme_changes: bool,

    /// modifyOtherKeys level 2 (xterm XTMODKEYS `CSI > 4 ; 2 m`), foot's
    /// `modify_other_keys_2`. When set, modified keys that level 1 would send as
    /// legacy bytes are instead reported as `CSI 27 ; <mod> ; <sym> ~`. Default
    /// off (level 1); reset by RIS, like foot's `term_reset`.
    pub modify_other_keys_2: bool,

    /// XTSAVE / XTRESTORE shadow (`CSI ? Pm s` / `CSI ? Pm r`): the saved
    /// enabled-state of each DEC private mode, keyed by mode number. Mirrors
    /// foot's `term->xtsave` (a struct of bool fields). Survives RIS, like foot
    /// (whose `term_reset` never touches it).
    saved_dec_modes: HashMap<i32, bool>,

    /// Cursor shape (DECSCUSR). foot: `term->cursor_style`.
    pub cursor_style: CursorStyle,
    /// Cursor-blink enable, kept per source like foot's `cursor_blink.{decset,
    /// deccsusr}`: DECSET 12 and DECSCUSR's odd params toggle these
    /// independently, and the cursor blinks if *either* is set
    /// (see [`Terminal::cursor_blinks`]).
    cursor_blink_decset: bool,
    cursor_blink_deccsusr: bool,

    tab_stops: Vec<i32>,

    /// Bytes destined for the slave (PTY) - e.g. Device Attributes replies.
    /// Drained into `pty_out` and flushed to the master by the poll loop
    /// (`window.rs`) each iteration. Mirrors `term_to_slave`.
    pub reply: Vec<u8>,
    /// Pending OSC 52 clipboard actions, drained by `window.rs` each poll
    /// iteration (it owns the Wayland clipboard). See [`ClipboardOp`].
    pub clipboard: Vec<ClipboardOp>,
    /// Pending desktop-notification requests (OSC 9 / 777 / 99), drained by
    /// `window.rs` each poll iteration. See [`NotificationOp`].
    pub notification_ops: Vec<NotificationOp>,
    /// In-progress OSC 99 notification being assembled across escapes (kitty's
    /// chunked protocol). `None` between notifications. See [`KittyBuilder`].
    pub(crate) pending_notification: Option<KittyBuilder>,
    /// Mouse-pointer shape requested via OSC 22 (foot's `mouse_user_cursor`).
    /// `None` is "no user cursor" (foot's NULL), where the grid I-beam/arrow logic
    /// applies; `Some(_)` is an explicit OSC-22 cursor honoured even while the
    /// pointer is grabbed, including `Some(Default)` for `default`/`arrow`.
    /// `window.rs` applies it through the `wp_cursor_shape` protocol.
    pub pointer_shape: Option<PointerShape>,
    /// Set when `pointer_shape` changes so `window.rs` re-applies it.
    pub pointer_shape_dirty: bool,
    /// Current window title. Mirrors `term->window_title`, which foot never lets
    /// be NULL: it starts as the configured default (`default_title`) and OSC 0/2
    /// or a stack pop replaces it, so a `CSI 22 t` push always has something to
    /// save - including before any OSC has set a title.
    pub title: String,
    /// The configured default title (foot's `conf->title`), set once by the window
    /// layer via [`Terminal::set_default_title`] and preserved across RIS. RIS
    /// restores `title` to this, like foot's `term_reset`.
    default_title: String,
    /// Set when `title` changes so `window.rs` applies it - the same dirty-flag
    /// signal as `pointer_shape_dirty`, and what lets the window layer avoid
    /// shadowing the title and string-comparing it every poll iteration.
    pub title_dirty: bool,
    /// Whether a title has ever been applied (foot's `window_title_has_been_set`).
    /// Raised by the first successful
    /// [`set_window_title`](Self::set_window_title) - which the initial
    /// `set_default_title` triggers - and read only by the `locked-title` gate.
    title_has_been_set: bool,
    /// Saved titles for the `CSI 22/23 t` title stack (`window_title_stack`).
    title_stack: Vec<String>,
    /// Runtime window app-id override (OSC 176). `None` = the built-in default
    /// (`window.rs`'s `WINDOW_APP_ID`). Mirrors foot's `term->app_id`; reset to
    /// `None` by DECSTR, and so by RIS too - foot's `term_set_app_id(NULL)` sits
    /// in the common reset path, which the hard reset falls through.
    pub app_id: Option<String>,
    /// Set when `app_id` changes so `window.rs` re-applies it via the toplevel,
    /// exactly like `title_dirty`.
    pub app_id_dirty: bool,
    /// BELs (`0x07`) received but not yet rung; `window.rs` consumes the count
    /// and runs the two window-side bell actions once per bell. Mirrors the
    /// trigger side of foot's `term_bell`, less the two actions that go out as
    /// requests instead: the notification, on `notification_ops` so that it
    /// keeps its order among a program's own, and the flash, which foot holds as
    /// terminal state (`flash.active`) and which a reset can take back.
    ///
    /// A count rather than a flag because `term_bell` runs per BEL, off a byte
    /// at a time in foot's loop. A read burst here is parsed whole before the
    /// window layer looks, so two BELs in one write must not collapse into one
    /// ring.
    ///
    /// A reset must not clear it, for the same reason it leaves `reply` and
    /// `clipboard` alone: foot's `term_bell` has rung by the time `term_reset`
    /// runs, so a bell already delivered there is one already queued here. The
    /// flash is the one action a reset does take back, and it is the one the
    /// terminal still holds.
    pub bells_pending: u32,
    /// A pending visual-bell request for `window.rs`: start a flash or cancel one
    /// already running. See [`FlashOp`].
    ///
    /// One slot, and a plain assignment to it, because foot's `flash.active` is
    /// one flag written in sequence: of a BEL and a RIS arriving in the same
    /// batch, whichever came last is the one that stands, either way round.
    /// Arming the BEL's flash window-side instead would fix the outcome at
    /// armed-then-cancelled, whichever order the two arrived in.
    ///
    /// Two sequences start a flash, under different gates. A BEL, under the
    /// visual-bell config and DEC mode 1042 (foot's `term_bell`), and OSC 555
    /// (foot-private), under neither - foot's `osc_flash` calls `term_flash(50)`
    /// straight out.
    pub flash_pending: Option<FlashOp>,
    /// Set by RIS: re-do the text blink that lives in `window.rs`, a phase plus
    /// a timerfd there, which the hard tail resets by `blink.state = BLINK_ON`
    /// and the `fdm_del` beside it. Nothing clears it but the window layer
    /// taking it. The blink re-arms from a later frame that paints a blinking
    /// cell, as foot's `term_arm_blink_timer` does from `render_cell`.
    pub blink_reset_pending: bool,
    /// A `term_cursor_blink_update` call, owed to the window layer that holds
    /// the cursor blink's timer and phase. Raised where foot makes the call:
    /// DECSET/DECRST 12, DECSCUSR and the hard tail of RIS, each after writing
    /// the enable it reads. Nothing clears it but the window layer taking it,
    /// and the call is idempotent, so one flag serves a burst that raises it
    /// more than once.
    pub cursor_blink_update_pending: bool,
    /// Whether a BEL flashes the screen (foot's `bell.flash`). Initialised from
    /// the [`VISUAL_BELL`] config const. Config, not terminal state, so no reset
    /// writes it: foot has no field at all, `term_bell` reading
    /// `conf->bell.flash` on the spot. Held as a field (not the const directly)
    /// so tests can exercise the flashing path whatever the build defaults to;
    /// nothing the slave can send moves it.
    pub(crate) visual_bell: bool,
    /// Whether a BEL raises a desktop notification (foot's `bell.notify`), from
    /// the [`BELL_NOTIFY`] const and on the same terms as
    /// [`visual_bell`](Self::visual_bell) beside it.
    pub(crate) bell_notify: bool,
    /// Whether `term_print` underlines OSC-8 hyperlinks (sets the cell `url` bit).
    /// Initialised from the [`OSC8_UNDERLINE`] config const (foot's
    /// `url.osc8-underline`). Config, not terminal state, so no reset writes it:
    /// foot has no field at all, `term_print` reading `conf->url.osc8_underline`
    /// on the spot. Held as a field (not the const directly) so tests can
    /// exercise the always-underline path; nothing the slave can send moves it.
    pub(crate) osc8_underline: bool,
    /// The colour palette (256 table + default fg/bg + cursor). foot keeps this
    /// as `term->colors`; the renderer reads it and OSC 4/10/11/12/104/110/111/112
    /// mutate it. See `terminal/osc.rs`.
    pub colors: Palette,
    /// The fg/bg a reset restores (foot's `conf->colors.fg/bg`: the reset target,
    /// separate from the live `colors`). Seeded from config, then from
    /// `--foreground`/`--background` via [`Terminal::set_default_colors`]. OSC
    /// 110/111 and RIS restore `colors.fg`/`colors.bg` from these, so a CLI colour
    /// override survives a reset instead of reverting to the config default that
    /// `Palette::default` alone would read.
    default_fg: u32,
    default_bg: u32,
    /// XTerm colour stack (XTPUSHCOLORS / XTPOPCOLORS, `CSI # P`/`# Q`): each
    /// entry is a full palette snapshot. `color_stack_idx` is foot's 1-based
    /// "current slot" (`color_stack.idx`; 0 = empty). Mirrors foot's
    /// `term->color_stack`. Cleared by RIS, matching foot's hard `term_reset`
    /// (which frees the stack); a soft reset leaves it, like foot.
    color_stack: Vec<Palette>,
    color_stack_idx: usize,
    /// Combining-character clusters referenced by cells whose `wc` is a
    /// `CELL_COMB_CHARS` key. See [`Composed`]. Read by the renderer.
    pub composed: Composed,
    /// Regular-primary-face glyph coverage for the combining-mark pre-composition
    /// decision (foot consults `term->fonts[0]`'s charset in `fcft_precompose`).
    /// Owned plain data, installed by the window after the font loads via
    /// [`Terminal::set_font_coverage`]; defaults to "covers everything" so the
    /// headless/test paths pre-compose as before. See
    /// [`precompose::PrecomposeCoverage`].
    precompose_coverage: precompose::PrecomposeCoverage,
    /// Per-frame render-dirty bookkeeping (foot's `term->render`); see
    /// [`RenderState`]. Kept private - `window.rs` reaches it via accessors
    /// ([`Terminal::take_render_full`], [`Terminal::take_scroll_damage_into`]).
    render: RenderState,
    /// Kitty graphics protocol state: decoded images, their placements on each
    /// screen buffer, and the upload in progress. Ported from the `suckless-st`
    /// fork's `kittygfx.c`; see [`kitty_gfx`].
    pub gfx: Gfx,
}

impl Terminal {
    pub fn new(rows: i32, cols: i32) -> Self {
        // `parse_geometry` / `parse_size_chars` reject a zero extent and
        // `window::run` snaps a pixel size up to one whole cell.
        debug_assert!(rows >= 1 && cols >= 1);
        // Build the palette once; its config-derived fg/bg also seed the reset
        // target (`--foreground`/`--background` overrides it later via
        // `set_default_colors`).
        let colors = Palette::default();
        let (default_fg, default_bg) = (colors.fg, colors.bg);
        Self {
            vt: Vt::default(),
            grid: Grid::new(rows, cols),
            inactive_grid: Grid::new(rows, cols),
            alt_screen: false,
            interactive_resizing: None,
            selection: Selection::default(),
            region_scratch: RegionScratch::default(),
            cols,
            rows,
            cell_width: 0,
            cell_height: 0,
            scale: 1.0,
            win_width: 0,
            win_height: 0,
            screen_width: 0,
            screen_height: 0,
            scroll_region: ScrollRegion {
                start: 0,
                end: rows,
            },
            charsets: Charsets::default(),
            saved_charsets: Charsets::default(),
            single_shift_pending: false,
            ascii_bits: AsciiPrinterBits::default(),
            origin: CursorOrigin::Absolute,
            auto_margin: true,
            insert_mode: false,
            // foot defaults reverse-wrap (DEC mode 45) on (terminal.c).
            reverse_wrap: true,
            hide_cursor: false,
            application_cursor_keys: false,
            application_keypad: false,
            bracketed_paste: false,
            reverse_video: false,
            sync_updates: false,
            sync_begin_pending: false,
            grapheme_shaping: true,
            mouse_tracking: MouseTracking::None,
            mouse_reporting: MouseReporting::Normal,
            focus_events: false,
            // foot enables alternate-scroll by default (`config.c`
            // `alternate_scroll_mode = true`), so the wheel drives a pager out
            // of the box; an app can still toggle it via DECSET/DECRST 1007.
            alt_scrolling: true,
            // foot zero-inits kbd_focus (false); it goes true only in
            // term_kbd_focus_in from the keyboard-enter event (terminal.c),
            // so a fresh terminal never reports focus-in before the first enter.
            kbd_focus: false,
            visibility_reports: false,
            // Like `kbd_focus`, false until the compositor says otherwise: a
            // window is potentially visible until a configure marks it suspended.
            window_suspended: false,
            meta_esc_prefix: true,
            meta_eight_bit: true,
            num_lock_modifier: true,
            bell_action_enabled: true,
            size_notifications: false,
            report_theme_changes: false,
            modify_other_keys_2: false,
            saved_dec_modes: HashMap::new(),
            cursor_style: CURSOR_STYLE,
            cursor_blink_decset: false,
            cursor_blink_deccsusr: CURSOR_BLINK,
            tab_stops: default_tab_stops(cols),
            reply: Vec::new(),
            clipboard: Vec::new(),
            notification_ops: Vec::new(),
            pending_notification: None,
            pointer_shape: None,
            pointer_shape_dirty: false,
            title: DEFAULT_TITLE.to_string(),
            default_title: DEFAULT_TITLE.to_string(),
            title_dirty: false,
            title_has_been_set: false,
            title_stack: Vec::new(),
            app_id: None,
            app_id_dirty: false,
            bells_pending: 0,
            flash_pending: None,
            blink_reset_pending: false,
            cursor_blink_update_pending: false,
            visual_bell: VISUAL_BELL,
            bell_notify: BELL_NOTIFY,
            osc8_underline: OSC8_UNDERLINE,
            colors,
            default_fg,
            default_bg,
            color_stack: Vec::new(),
            color_stack_idx: 0,
            composed: Composed::default(),
            precompose_coverage: precompose::PrecomposeCoverage::default(),
            render: RenderState::new(),
            gfx: Gfx::default(),
        }
    }

    // --- helpers ----------------------------------------------------------

    #[inline]
    fn cursor(&self) -> Coord {
        self.grid.cursor.point
    }

    /// Set the OSC-22 user mouse cursor (`None` clears it, foot's NULL
    /// `mouse_user_cursor`). Flags it for `window.rs` to apply.
    pub(crate) fn set_pointer_shape(&mut self, shape: Option<PointerShape>) {
        if shape != self.pointer_shape {
            self.pointer_shape = shape;
            self.pointer_shape_dirty = true;
        }
    }

    /// Record the cell size (device pixels) for the `CSI 14/16 t` window-report
    /// ops. Called by the windowing layer whenever the font/scale changes.
    pub fn set_cell_size(&mut self, width: i32, height: i32) {
        self.cell_width = width;
        self.cell_height = height;
        // A graphics placement is laid out in pixels off its anchor cell, so a
        // new cell box moves and resizes it (the fork's `gfx_set_cell`). Its
        // pixels are not cells, so nothing else dirties them.
        if self.gfx.set_cell(width, height) {
            self.render.damage_all();
        }
    }

    /// Record the display scale (foot's `term_set_scale`). Called by the windowing
    /// layer on every (re)layout, alongside [`Terminal::set_cell_size`].
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// Record the full window size in device pixels (foot's `term->width`/
    /// `term->height`) for the `CSI 14 t` sub-param 2 window report. Called by the
    /// windowing layer on every (re)layout, alongside [`Terminal::set_cell_size`].
    pub fn set_window_size(&mut self, width: i32, height: i32) {
        self.win_width = width;
        self.win_height = height;
    }

    /// Record the current output's size in device pixels (foot's first
    /// `on_outputs->dim.px_real`) for the `CSI 15 t` / `CSI 19 t` screen reports;
    /// `0` means the surface is on no output (foot then replies `;0;0`). Called by
    /// the windowing layer when the surface's outputs or their modes change.
    pub fn set_screen_size(&mut self, width: i32, height: i32) {
        self.screen_width = width;
        self.screen_height = height;
    }

    /// Emit an in-band size notification (`CSI 48 ; rows ; cols ; height_px ;
    /// width_px t`) when mode 2048 is on. Mirrors foot's `term_send_size_
    /// notification`: the pixel size is the text area (grid extent =
    /// `rows*cell_height` x `cols*cell_width`, equal to foot's window-minus-
    /// margins). Called on enable and from `resize`; a no-op while the mode is off.
    fn send_size_notification(&mut self) {
        if !self.size_notifications {
            return;
        }
        let height = self.rows * self.cell_height;
        let width = self.cols * self.cell_width;
        let mut reply = StackBuf::new();
        let _ = write!(
            reply,
            "\x1b[48;{};{};{};{}t",
            self.rows, self.cols, height, width
        );
        self.to_slave(reply.as_bytes());
    }

    /// Record which code points the regular primary face covers, for the
    /// combining-mark pre-composition decision (foot consults `term->fonts[0]`'s
    /// charset in `fcft_precompose`). Called by the windowing layer once the font
    /// is loaded; `probe(ch)` answers "does the primary face have a glyph for
    /// `ch`?" (foot's `FcCharSetHasChar`). Coverage is fixed for the font's
    /// lifetime - the pixel size doesn't affect it - so this is set once.
    pub fn set_font_coverage(&mut self, probe: impl Fn(char) -> bool) {
        self.precompose_coverage = precompose::build_coverage(probe);
    }

    /// Set the window title (OSC 0/2, or a `CSI 23 t` stack restore). Mirrors
    /// foot's `term_set_window_title`: a no-op if unchanged (so re-setting the
    /// same title issues no Wayland request), otherwise stores it and raises
    /// `title_dirty` for the window layer to apply.
    pub(crate) fn set_window_title(&mut self, title: String) {
        // foot's `locked-title`: once a title has been set, ignore later changes
        // so a `-T`/configured title stays put against a program's OSC 0/2. The
        // gate is first, before the unchanged/printable checks, and keys off
        // `title_has_been_set` - which the initial `set_default_title` raises - so
        // the configured title is what gets locked (term_set_window_title,
        // terminal.c).
        if LOCKED_TITLE && self.title_has_been_set {
            return;
        }
        // foot's guard is `window_title != NULL && streq(...)`; `title_has_been_set`
        // stands in for the non-NULL check. Without it the initial
        // `set_default_title` (equal to the seeded `title`) returns early with the
        // flag still false, and `locked-title` never locks the first OSC 0/2.
        if self.title_has_been_set && self.title == title {
            return;
        }
        // foot rejects a title containing any non-printable code point
        // (term_set_window_title -> is_valid_utf8_and_printable, terminal.c), not
        // just invalid UTF-8 (the caller already rejected that). `char_printable`
        // ports foot's `isc32print` (`iswprint`) via stable Unicode categories.
        if title.chars().any(|c| !char_printable(c)) {
            return;
        }
        self.title = title;
        self.title_dirty = true;
        self.title_has_been_set = true;
    }

    /// Set the runtime window app-id (OSC 176; `None` resets to the built-in
    /// default). Ports foot's `term_set_app_id`, which does three things beyond a
    /// plain assignment: an empty app-id maps to the default (foot's `"" -> NULL`,
    /// which falls back to `conf->app_id`); a non-printable app-id is rejected and
    /// the current value kept (foot's `is_valid_utf8_and_printable`, the same check
    /// `set_window_title` uses); and the stored value is capped at 2048 bytes,
    /// which foot does because some compositors (sway, river) peg the CPU at 100%
    /// and stop sending frame callbacks on an over-long app-id. Like
    /// [`set_window_title`](Self::set_window_title) it raises `app_id_dirty` only
    /// when the value actually changes.
    fn set_app_id(&mut self, app_id: Option<String>) {
        // foot: `if (*app_id == '\0') app_id = NULL` - empty reverts to default.
        let mut app_id = app_id.filter(|s| !s.is_empty());
        if let Some(s) = &app_id {
            // Reject a non-printable app-id, keeping the current value - an
            // xdg_toplevel::set_app_id protocol concern foot guards against.
            if s.chars().any(|c| !char_printable(c)) {
                return;
            }
        }
        // Cap at 2048 bytes (foot truncates the stored copy). Truncate on a char
        // boundary so the result stays valid UTF-8 (foot cuts raw bytes; the app-id
        // is already validated UTF-8, and this only differs by <=3 bytes).
        if let Some(s) = &mut app_id
            && s.len() > 2048
        {
            let mut end = 2048;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
        }
        if self.app_id != app_id {
            self.app_id = app_id;
            self.app_id_dirty = true;
        }
    }

    /// Set the configured default title (foot's `conf->title`) and apply it as the
    /// current title, mirroring foot's init (`term_set_window_title(term,
    /// conf->title)`). The window layer calls this once after construction with the
    /// resolved title (`config/user.rs`, `-T`, else `DEFAULT_TITLE`). The stored
    /// default survives RIS, which restores `title` to it.
    pub(crate) fn set_default_title(&mut self, title: String) {
        self.default_title.clone_from(&title);
        self.set_window_title(title);
    }

    /// Apply the `--foreground`/`--background` overrides (foot copies `conf->colors`
    /// into `term->colors` at init). The window layer calls this once after
    /// construction; it updates both the live colour and the reset target, so OSC
    /// 110/111 and RIS restore the override rather than the config default. A `None`
    /// channel keeps the config/built-in default seeded in [`Terminal::new`].
    pub(crate) fn set_default_colors(&mut self, fg: Option<u32>, bg: Option<u32>) {
        if let Some(fg) = fg {
            self.default_fg = fg;
            self.colors.fg = fg;
        }
        if let Some(bg) = bg {
            self.default_bg = bg;
            self.colors.bg = bg;
        }
    }

    // --- incremental-render dirty management (foot render.c) ---------------

    /// Scan every cell, clearing `clean` on those for which `pred` returns true
    /// and setting `row.dirty` on any row with a match; returns whether any cell
    /// matched. The shared core of the per-cell dirty passes (foot dirties cells
    /// the same way across its damage / blink / colour scans).
    fn mark_cells_where(&mut self, mut pred: impl FnMut(&Cell) -> bool) -> bool {
        let mut any = false;
        for r in 0..self.rows {
            let row = self.grid.row_mut(r);
            let mut row_any = false;
            for cell in &mut row.cells {
                if pred(cell) {
                    cell.attrs.set_clean(false);
                    row_any = true;
                }
            }
            if row_any {
                row.dirty = true;
                any = true;
            }
        }
        any
    }

    /// Mark every cell dirty and every row dirty (foot's `term_damage_all` /
    /// `term_damage_view`). Forces a full repaint of the grid; the caller also
    /// re-clears the buffer background so the margins are covered.
    pub fn mark_all_dirty(&mut self) {
        self.mark_cells_where(|_| true);
    }

    /// Scan the viewport for the age-1 buffer reconcile, mirroring the loop in
    /// foot's `reapply_old_damage` (render.c). Read-only: the dirty bits stay set
    /// for the paint pass that follows. The merged, ascending `[start_row,
    /// end_row)` intervals of the rows whose every cell is dirty are written to
    /// `full_rows`, cleared first so `window.rs` can hand back one buffer per
    /// frame: the rows foot leaves out of its copy, its paint pass overdrawing
    /// them. The return is foot's `full_repaint_needed`: every visible row dirty
    /// AND every one of their cells dirty, so foot repaints the whole viewport
    /// and copies nothing. `window.rs` acts on both less often than foot does
    /// (port.rst: render-skip-unchanged-cells).
    pub fn scan_full_dirty_rows(&self, full_rows: &mut Vec<(i32, i32)>) -> bool {
        full_rows.clear();
        // foot seeds this true and clears it on the first clean row OR clean cell;
        // it stays true only when every cell of every row is dirty.
        let mut full_repaint_needed = true;
        for r in 0..self.rows {
            let row = self.grid.row(r);
            if !row.dirty {
                full_repaint_needed = false;
                continue;
            }
            // A single clean cell both excludes the row from the skip set and
            // rules out a full repaint (foot breaks the cell loop on the first
            // `attrs.clean`). The scan still continues to the next row, so every
            // fully-dirty row is collected even once a full repaint is ruled out.
            if row.cells.iter().any(|c| c.attrs.clean()) {
                full_repaint_needed = false;
                continue;
            }
            // Coalesce contiguous fully-dirty rows into one ascending interval.
            push_row_interval(full_rows, r);
        }
        full_repaint_needed
    }

    /// Dirty only the cells whose colour resolves through the changed entry, so
    /// a palette / default-colour change repaints just the affected cells.
    /// Mirrors foot's `term_damage_color`. `Default` matches every cell using a
    /// default-sourced fg/bg (reverse video can swap them, so both are dirtied).
    pub fn dirty_color(&mut self, src: ColorSource, idx: u32) {
        let hit = |s: ColorSource, v: u32| match src {
            ColorSource::Default => s == ColorSource::Default,
            ColorSource::Base256 => {
                matches!(s, ColorSource::Base16 | ColorSource::Base256) && v == idx
            }
            _ => false,
        };
        for r in 0..self.rows {
            let row = self.grid.row_mut(r);
            let mut row_any = false;
            for cell in &mut row.cells {
                let a = &cell.attrs;
                if hit(a.fg_src(), a.fg()) || hit(a.bg_src(), a.bg()) {
                    cell.attrs.set_clean(false);
                    row_any = true;
                }
            }
            // Coloured underlines live in row ranges, not the cell: dirty the
            // cells under any run whose colour resolves through the changed entry.
            // foot's `term_damage_color` underline pass matches on
            // `range->underline.color_src == src` ALONE (terminal.c), with
            // no index check, so a BASE256 palette change at index N dirties every
            // BASE256 underline - a recoloured-palette underline always repaints.
            // (Underline color_src is never BASE16, per foot's xassert, so a
            // direct equality matches foot exactly.) The row's borrow is split
            // by field: the runs are read from `extra` while the cells they
            // cover are dirtied in place, with no per-row span buffer (foot
            // dirties the cells in place too).
            let cells = &mut row.cells;
            for range in row.extra.iter().flat_map(|e| e.underline_ranges.iter()) {
                if range.data.color_src != src {
                    continue;
                }
                for c in range.start..=range.end {
                    if let Some(cell) = cells.get_mut(c as usize) {
                        cell.attrs.set_clean(false);
                    }
                }
                row_any = true;
            }
            if row_any {
                row.dirty = true;
            }
        }
    }

    /// The OSC-8 hyperlink URI at cell `(row, col)`, if the cell is part of a
    /// link. Returned owned (raw bytes, as foot stores them) for the window
    /// layer's click-to-open; a click is rare enough that the copy is irrelevant.
    pub fn osc8_uri_at(&self, row: i32, col: i32) -> Option<Vec<u8>> {
        self.grid.row(row).uri_at(col).map(<[u8]>::to_vec)
    }

    /// Dirty the cell the cursor left and the cell it now occupies, so both are
    /// repainted (the old loses the cursor, the new gains it). Called once per
    /// frame, exactly like foot's `dirty_old_cursor` + `dirty_cursor`.
    ///
    /// The old cell is addressed by grid identity (foot's `last_cursor.row` being a
    /// `struct row *`), so it tracks the same row across a scroll: the renderer
    /// moves the old cursor's pixels with the scrolled block, and dirtying the
    /// object re-cleans it at whatever screen row the ring now maps it to - no
    /// phantom left behind.
    pub fn dirty_cursor(&mut self) {
        // dirty_old_cursor: re-clean the cell the cursor occupied last frame, by
        // its grid identity (foot's `last_cursor.row`).
        if let Some(old) = self.render.last_cursor {
            self.grid.dirty_cell_by_id(old.row, old.col);
        }
        // dirty_cursor: dirty + remember the cell it occupies now (unless hidden).
        if self.hide_cursor {
            self.render.last_cursor = None;
        } else {
            let p = self.cursor();
            let id = self.grid.row_identity(p.row);
            self.grid.dirty_cell_by_id(id, p.col);
            self.render.last_cursor = Some(LastCursor {
                row: id,
                col: p.col,
            });
        }
    }

    /// Dirty every blinking cell, so a blink-phase flip repaints them. Mirrors
    /// foot's blink-timer scan (terminal.c). Returns whether any blink cell
    /// exists (foot disarms the timer when none remain).
    pub fn dirty_blink_cells(&mut self) -> bool {
        self.mark_cells_where(|cell| cell.attrs.blink())
    }

    /// Read and clear the "repaint the whole screen next frame" flag. Called by
    /// `window.rs` when composing a frame (foot's `force_full_repaint`).
    pub fn take_render_full(&mut self) -> bool {
        std::mem::take(&mut self.render.render_full)
    }

    /// Drain this frame's pending scroll-damage spans (foot's
    /// `grid->scroll_damage`) into `out`; the renderer replays them as
    /// pixel-block moves. The two buffers trade places, so the caller comes away
    /// with the spans and the terminal keeps an allocated (empty) list for the
    /// parser to push into - no element is copied and neither side can outgrow
    /// its buffer. Returning the `Vec` by value instead would hand the
    /// terminal's own buffer to a caller that drops it, so a scroll-heavy
    /// screen would reallocate every frame.
    pub fn take_scroll_damage_into(&mut self, out: &mut Vec<ScrollDamage>) {
        out.clear();
        std::mem::swap(out, &mut self.render.scroll_damage);
    }

    /// Force the whole grid into the "presented" state: mark every cell `clean`
    /// and every row not-dirty, without painting. The renderer ([`render`]) now
    /// sets `clean`/`confined` and clears `row.dirty` in place as it draws each
    /// cell (foot's `render_cell`), so the present path does not need this; it is
    /// a test/reset helper for settling a frame without a real render. It does
    /// not touch `confined` - that bit is owned by the renderer.
    ///
    /// [`render`]: crate::render::render
    #[cfg(test)]
    pub fn clear_render_dirty(&mut self) {
        for r in 0..self.rows {
            let row = self.grid.row_mut(r);
            if !row.dirty {
                continue;
            }
            for cell in &mut row.cells {
                cell.attrs.set_clean(true);
            }
            row.dirty = false;
        }
    }

    /// Overflow pre-pass (foot's `overflowing_glyphs`): for each dirty cell,
    /// also dirty the contiguous run of *clean* neighbours whose glyph overflows
    /// across the cell boundary, so a changed/shrinking glyph re-renders the
    /// whole overflowing run and leaves no stale sliver. Called once per frame,
    /// before rendering.
    ///
    /// A cell is treated as overflowing when its `confined` bit is `false` -
    /// either because the last render found its glyph bled past the box, or
    /// because it has been written since (a fresh cell defaults to
    /// `confined == false`, exactly as foot's zeroed cell). This is why
    /// over-writing or clearing an overflowing glyph (e.g. a flashing `*`/`o`
    /// that spills right) correctly repaints its right neighbour: the rewrite
    /// resets `confined` to `false`, so the neighbour is re-rendered and the
    /// stranded overhang is scrubbed. (foot relies on the same zero-default; the
    /// earlier inverted `overflows` bit, whose zero-default was the *non*-
    /// conservative "does not overflow", left that overhang behind.)
    ///
    /// **Horizontal and right-bleed only, like foot** (`render.c`
    /// `overflowing_glyphs` and the `confined` flag track rightward bleed into the
    /// next cell). This is sufficient because the renderer paints each cell under
    /// foot's clip rectangle (`render.rs` `Surface::set_cell_clip`) - the cell box
    /// extended at most one cell to the right, and the cell height vertically -
    /// so a glyph can bleed into at most one right neighbour and never into the
    /// rows above/below. Bounding the bleed to a single cell is exactly what lets
    /// this single-neighbour pre-pass leave no stale sliver.
    pub fn dirty_overflow_neighbors(&mut self) {
        let cols = self.cols as usize;
        for r in 0..self.rows {
            let row = self.grid.row_mut(r);
            if !row.dirty {
                continue;
            }
            let mut c = 0;
            while c < cols {
                if row.cells[c].attrs.clean() {
                    c += 1;
                    continue;
                }
                // A dirty cell. Walk left over clean cells that overflow (so
                // their glyph spills into/over this run), dirtying them. A clean
                // `confined` cell does not overflow, so it stops the walk
                // (foot's `if (c->attrs.confined) break`).
                let mut k = c;
                while k > 0 && row.cells[k - 1].attrs.clean() && !row.cells[k - 1].attrs.confined()
                {
                    k -= 1;
                }
                for cell in &mut row.cells[k..c] {
                    cell.attrs.set_clean(false);
                }
                // Walk right, dirtying cells until (and including) the first
                // confined (non-overflowing) one - anything past it is
                // unaffected (foot's `if (cell->attrs.confined) break`).
                while c < cols {
                    let confined = row.cells[c].attrs.confined();
                    row.cells[c].attrs.set_clean(false);
                    c += 1;
                    if confined {
                        break;
                    }
                }
            }
        }
    }

    /// Queue bytes to send to the slave. Mirrors `term_to_slave`.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_slave(&mut self, data: &[u8]) {
        self.reply.extend_from_slice(data);
    }

    /// The modes that shape a key press's byte sequence, snapshotted for
    /// [`Keyboard::key_action`](crate::input::Keyboard::key_action). foot passes
    /// its key path the `struct terminal` itself and reads these off it
    /// (`input.c`); a snapshot stands in because the `Keyboard` is borrowed
    /// mutably from the same `State` that owns this terminal.
    pub fn key_modes(&self) -> KeyModes {
        KeyModes {
            app_cursor: self.application_cursor_keys,
            app_keypad: self.application_keypad,
            num_lock: self.num_lock_modifier,
            meta_esc_prefix: self.meta_esc_prefix,
            meta_eight_bit: self.meta_eight_bit,
            modify_other_keys_2: self.modify_other_keys_2,
        }
    }

    /// Whether the cursor should blink - enabled by DECSET 12 *or* a DECSCUSR
    /// odd parameter. Mirrors foot's `enable = decset || deccsusr`.
    pub fn cursor_blinks(&self) -> bool {
        self.cursor_blink_decset || self.cursor_blink_deccsusr
    }

    /// Set the cursor style + blink from a DECSCUSR (`CSI Ps SP q`) parameter.
    /// `Ps` 1/2 = block, 3/4 = underline, 5/6 = beam; odd values blink, even are
    /// steady. `Ps` 0 resets style *and* blink to the configured defaults
    /// ([`CURSOR_STYLE`]/[`CURSOR_BLINK`]): foot gates `deccsusr = param & 1` on
    /// `param > 0` (csi.c `case ' '`/`case 'q'`), so a reset never disables a
    /// configured blink. A block request (1/2) keeps a configured hollow shape
    /// rather than forcing block.
    pub(crate) fn set_cursor_style(&mut self, param: i32) {
        self.cursor_style = match param {
            0 => CURSOR_STYLE,
            // A block request keeps a configured hollow shape, else forces block
            // (foot's `conf->cursor.style == CURSOR_HOLLOW ? CURSOR_HOLLOW : CURSOR_BLOCK`).
            1 | 2 if CURSOR_STYLE == CursorStyle::Hollow => CursorStyle::Hollow,
            1 | 2 => CursorStyle::Block,
            3 | 4 => CursorStyle::Underline,
            5 | 6 => CursorStyle::Beam,
            _ => return,
        };
        self.cursor_blink_deccsusr = if param == 0 {
            CURSOR_BLINK
        } else {
            param & 1 == 1
        };
        self.cursor_blink_update_pending = true;
    }

    /// DECSET/DECRST 12 - cursor-blink enable from the AT&T 610 mode.
    pub(crate) fn set_cursor_blink_mode(&mut self, enable: bool) {
        self.cursor_blink_decset = enable;
        self.cursor_blink_update_pending = true;
    }

    fn selected_charset(&self) -> Charset {
        self.charsets.set[self.charsets.selected as usize]
    }

    /// Convert a (possibly origin-relative) row to an absolute screen row.
    /// Mirrors `term_row_rel_to_abs`.
    fn row_rel_to_abs(&self, row: i32) -> i32 {
        match self.origin {
            CursorOrigin::Absolute => min(row, self.rows - 1),
            CursorOrigin::Relative => {
                min(row + self.scroll_region.start, self.scroll_region.end - 1)
            }
        }
    }

    // --- C0 control execution (action_execute) ----------------------------

    // NOTE: the explicit no-op arms (`0x00`) mirror foot's `action_execute`
    // switch cases; identical bodies are deliberate transcription.
    #[allow(clippy::match_same_arms)]
    pub(crate) fn action_execute(&mut self, c: u8) {
        match c {
            0x00 => {}
            0x07 => self.bell(),
            0x08 => {
                // Backspace, with foot's reverse-wrap behaviour.
                if self.grid.cursor.lcf {
                    self.grid.cursor.lcf = false;
                } else if self.cursor().col == 0 && self.reverse_wrap && self.auto_margin {
                    if self.cursor().row > self.scroll_region.start {
                        let row = self.cursor().row - 1;
                        self.cursor_to(row, self.cols - 1);
                    }
                } else {
                    self.cursor_left(1);
                }
            }
            0x09 => self.tab_forward(),
            b'\n' | 0x0b | 0x0c => self.linefeed(),
            b'\r' => self.carriage_return(),
            0x0e => {
                // SO - shift out to G1
                self.charsets.selected = CharsetDesignator::G1;
                self.charset_changed();
            }
            0x0f => {
                // SI - shift in to G0
                self.charsets.selected = CharsetDesignator::G0;
                self.charset_changed();
            }
            _ => {}
        }
    }

    fn tab_forward(&mut self) {
        let start_col = self.cursor().col;
        let new_col = self.next_tab_stop(start_col);

        // If every cell from here to the next tab stop is empty, write a literal
        // TAB into the first cell and spaces into the rest, so tabs survive
        // copy/paste. Ported from foot's `vt.c` HT case (the renderer skips the
        // sub-0x20 TAB cell, so it still displays as blanks). foot seeds
        // `emit_tab_char` from the start cell and then checks (start_col,
        // new_col), so at the last column (new_col == start_col) it still stamps
        // the TAB marker when that cell is blank; test the start cell explicitly
        // rather than the (then-empty) [start_col, new_col) span.
        let row = self.grid.cur_row_mut();
        let is_blank = |wc: u32| wc == 0 || wc == b' ' as u32;
        let emit = is_blank(row.cells[start_col as usize].wc)
            && ((start_col + 1)..new_col).all(|c| is_blank(row.cells[c as usize].wc));
        if emit {
            row.dirty = true;
            // Mark each written cell un-clean, like foot's HT case (`vt.c`:
            // `clean = 0` on the TAB cell and every filler space).
            let tab = &mut row.cells[start_col as usize];
            tab.wc = b'\t' as u32;
            tab.attrs.set_clean(false);
            for c in (start_col + 1)..new_col {
                let cell = &mut row.cells[c as usize];
                cell.wc = b' ' as u32;
                cell.attrs.set_clean(false);
            }
        }

        let lcf = self.grid.cursor.lcf;
        self.cursor_right(new_col - start_col);
        self.grid.cursor.lcf = lcf;
    }

    fn tab_set(&mut self) {
        let col = self.cursor().col;
        if let Err(pos) = self.tab_stops.binary_search(&col) {
            self.tab_stops.insert(pos, col);
        }
    }

    /// The first tab stop strictly past `col`, or the last column. Mirrors the
    /// tab-stop scan foot uses both in `vt.c` (HT) and in `extract_one`.
    pub(super) fn next_tab_stop(&self, col: i32) -> i32 {
        self.tab_stops
            .iter()
            .copied()
            .find(|&t| t > col)
            .unwrap_or(self.cols - 1)
    }

    // --- ESC dispatch (action_esc_dispatch) -------------------------------

    pub(crate) fn action_esc_dispatch(&mut self, final_byte: u8) {
        match self.vt.private {
            0 => match final_byte {
                b'7' => self.save_cursor(),
                b'8' => self.restore_cursor(),
                b'c' => self.reset(),
                b'n' => {
                    // LS2 - lock G2 into GL
                    self.charsets.selected = CharsetDesignator::G2;
                    self.charset_changed();
                }
                b'o' => {
                    // LS3 - lock G3 into GL
                    self.charsets.selected = CharsetDesignator::G3;
                    self.charset_changed();
                }
                b'D' => self.linefeed(),
                b'E' => {
                    self.carriage_return();
                    self.linefeed();
                }
                b'H' => self.tab_set(),
                b'M' => self.reverse_index(),
                b'N' => self.single_shift(CharsetDesignator::G2), // SS2
                b'O' => self.single_shift(CharsetDesignator::G3), // SS3
                b'=' => self.application_keypad = true,
                b'>' => self.application_keypad = false,
                _ => {}
            },
            // Designate character set: ( ) * + select G0 G1 G2 G3
            p @ 0x28..=0x2b => {
                let idx = (p - 0x28) as usize;
                match final_byte {
                    b'0' => self.charsets.set[idx] = Charset::Graphic,
                    b'B' => self.charsets.set[idx] = Charset::Ascii,
                    _ => return,
                }
                self.charset_changed();
            }
            // DECALN - fill screen with 'E'
            0x23 if final_byte == b'8' => {
                self.scroll_region = ScrollRegion {
                    start: 0,
                    end: self.rows,
                };
                for r in 0..self.rows {
                    self.fill(r, 0, b'E', self.cols, false);
                }
                self.cursor_home();
            }
            _ => {}
        }
    }

    // --- printing (action_print / term_print) -----------------------------

    pub(crate) fn action_print(&mut self, c: u8) {
        self.reset_grapheme_state();
        // foot's `term->ascii_printer` dispatch: the fast printer whenever no
        // bit rules it out, else the generic one. A pending single shift is
        // foot's third printer (`ascii_printer_single_shift`), which prints
        // generically and then reverts the shift; here it is a flag that gates
        // the fast path the same way, so the revert below stays on the generic
        // path only.
        if self.ascii_bits.is_clear() && !self.single_shift_pending {
            self.print_ascii_fast(c as u32);
            return;
        }
        self.term_print(c as u32, 1, false);
        // foot reverts a pending single shift (SS2/SS3) only on the ASCII printer
        // path (`ascii_printer_single_shift`) - which is exactly here (`action_print`
        // handles ground-state 0x20..=0x7e). REP, the UTF-8 print path, and the
        // grapheme/precompose folds all reach `term_print` without the ASCII
        // printer, so they leave the shift pending: REP in particular repeats a
        // glyph through the shift but does not consume it.
        if self.single_shift_pending {
            self.charsets.selected = self.charsets.saved;
            self.charset_changed();
        }
    }

    /// Print one ASCII byte with nothing in the way: foot's `ascii_printer_fast`
    /// (`terminal.c`). This is [`Terminal::term_print`] with everything a clear
    /// [`AsciiPrinterBits`] rules out taken away - no charset translation, no
    /// insert shift, no wide-character wrap or spacers, no OSC-8 stamping and no
    /// underline range - which leaves the wrap, the cell store, the cursor
    /// advance, and an erase of any stale range at this one column. The cell
    /// written and the cursor left behind are exactly what the generic path
    /// produces under the same state; only the tests it would run are skipped.
    fn print_ascii_fast(&mut self, wc: u32) {
        debug_assert_eq!(self.selected_charset(), Charset::Ascii);
        debug_assert!(!self.insert_mode);
        debug_assert!(self.vt.osc8.uri.is_none());
        debug_assert!(self.vt.underline.is_trivial());

        self.print_linewrap();

        // Read the column after the wrap, which may have moved it.
        let col = self.cursor().col;
        let attrs = self.vt.attrs;
        // The plain copy leaves the cell dirty: see `term_print`.
        debug_assert!(!attrs.clean());
        self.vt.last_printed = wc;
        let row = self.grid.cur_row_mut();
        row.dirty = true;
        row.linebreak = true;
        let cell = &mut row.cells[col as usize];
        cell.wc = wc;
        cell.attrs = attrs;

        // A row with no range storage has nothing to erase; the test is foot's
        // `row->extra != NULL`, and it spares the two calls on nearly every row.
        if row.extra.is_some() {
            row.uri_range_erase(col, col);
            row.underline_range_erase(col, col);
        }

        self.print_advance(col);
    }

    /// Advance the cursor past a glyph printed at `col`, setting LCF at the
    /// right margin: the tail [`Terminal::term_print`] and
    /// [`Terminal::print_ascii_fast`] share (foot spells it out in both).
    fn print_advance(&mut self, mut col: i32) {
        col += 1;
        if col >= self.cols {
            debug_assert_eq!(col, self.cols);
            self.grid.cursor.lcf = true;
            col -= 1;
        } else {
            debug_assert!(!self.grid.cursor.lcf);
        }
        self.grid.cursor.point.col = col;

        self.vt.codepoint_merging_ok = true;
    }

    // The gate condition mirrors foot's `term_process_and_print_non_ascii`
    // (terminal.c) verbatim, including the `!grapheme_clustering &&` term that
    // short-circuit evaluation makes redundant; keeping it line-for-line with
    // foot aids cross-referencing, so suppress clippy's simplification here.
    #[allow(clippy::nonminimal_bool)]
    pub(crate) fn process_and_print_non_ascii(&mut self, wc: u32) {
        let width = char_width(wc);
        // Grapheme clustering (UAX #29). If `wc` keeps the cell to the left a
        // single grapheme cluster - a combining mark, a ZWJ join (family emoji),
        // a regional-indicator flag pair, or a VS-15/16 presentation selector -
        // it folds into that cell rather than starting a new one. foot does the
        // same via utf8proc when grapheme shaping is enabled (its default when
        // the font backend is capable); Hypothesis uses utf8proc (foot's c32width) for
        // both the boundary test and the resulting cell width. Returns true when
        // the char was folded; otherwise it prints as its own cell.
        //
        // foot ANDs in `term->grapheme_shaping` (mode 2027): when an app turns
        // clustering off, only the legacy zero-width combining path stays live.
        let grapheme_clustering = self.grapheme_shaping && self.vt.codepoint_merging_ok;
        if self.cursor().col > 0
            && (grapheme_clustering || (!grapheme_clustering && width == 0 && wc >= 0x300))
        {
            if self.try_grapheme_fold(wc, width, grapheme_clustering) {
                return;
            }
        } else {
            self.reset_grapheme_state();
        }
        if width <= 0 {
            return;
        }
        self.term_print(wc, width, false);
    }

    fn reset_grapheme_state(&mut self) {
        self.vt.grapheme_state = 0;
        self.vt.codepoint_merging_ok = false;
    }

    /// Try to fold `wc` into the grapheme cluster of the cell left of (or under)
    /// the cursor; returns `true` if it did. Generalises foot's combining-char
    /// branch in `term_process_and_print_non_ascii` (terminal.c) from
    /// combining-marks-only to full UAX #29 clusters: find the base cell
    /// (skipping wide-char spacers), test whether `cluster + wc` is still one
    /// grapheme, and if so either pre-compose base+mark into a single code point
    /// or extend the cluster, reprinting over the base cell at the cluster's
    /// display width (so a VS-16 / ZWJ / flag cluster widens it to 2 cells).
    /// `width` is `wc`'s own display width, which the caller has already looked
    /// up (foot computes `c32width(wc)` once at the top of the function and
    /// carries it into the fold).
    fn try_grapheme_fold(&mut self, wc: u32, width: i32, grapheme_clustering: bool) -> bool {
        let mut col = self.cursor().col;
        if !self.grid.cursor.lcf {
            col -= 1;
        }
        // Step back over any wide-character continuation spacers to the lead cell.
        let cur_row = self.cursor().row;
        {
            let row = self.grid.row(cur_row);
            while row.cells[col as usize].wc >= CELL_SPACER && col > 0 {
                col -= 1;
            }
        }

        let base_wc = self.grid.row(cur_row).cells[col as usize].wc;
        let Some(mark) = char::from_u32(wc) else {
            return false;
        };
        // The base cell is either an existing cluster (base + earlier marks) or a
        // plain code point. Only its ends and length are read here - foot's
        // `composed->chars[0]`, `chars[count - 1]` and `count`, taken off the
        // chain in place - so nothing is copied on this path. That matters: the
        // boundary test below fails for most non-ASCII text (two CJK or
        // box-drawing characters in a row), and copying the cluster into a
        // zeroed scratch first was a measurable share of printing such text.
        // The run is copied only when a new cluster is interned, as foot copies
        // it only into a newly allocated chain.
        let slot = Composed::slot(base_wc);
        let is_cluster = slot.is_some();
        // `base` is the cluster's first character (foot's `base`).
        let (base, last, base_len) = match slot.map(|i| self.composed.chars(i)) {
            Some(chars) => (chars[0], chars[chars.len() - 1], chars.len()),
            None => match char::from_u32(base_wc) {
                Some(c) => (c, c, 1),
                None => return false, // base is a spacer/empty/control: nothing to attach to
            },
        };
        // The UAX #29 boundary test: `wc` folds in only if utf8proc says there
        // is no grapheme break from the previous printed codepoint to this one.
        // The legacy zero-width combining path skips this test, also matching
        // foot.
        if grapheme_clustering && grapheme_break(last as u32, wc, &mut self.vt.grapheme_state) {
            self.reset_grapheme_state();
            return false;
        }

        // The grapheme width is the base character's width (foot's `base_width`);
        // a zero-width base (e.g. a NUL cell) has nothing to combine onto.
        let base_width = char_width(base as u32);
        if base_width <= 0 {
            return false;
        }

        // Pre-composition (foot's `fcft_precompose` path): only when the base is
        // not already a cluster. [`precompose`] is foot's exact table (vendored,
        // see that module). foot keeps the pre-composed form only when (1) its
        // width matches the base and (2) the *font* agrees: the pre-composed
        // glyph is in the regular primary face, OR the base or mark is not - so a
        // font that has the base and the mark but no pre-composed glyph keeps the
        // decomposed cluster and lets the shaper position the mark via GPOS,
        // rather than pulling the pre-composed glyph from a fallback font.
        // `Terminal` stays font-free: the window hands it the primary face's
        // coverage as plain data ([`Terminal::set_font_coverage`]), which
        // `use_precomposed` consults here. With no font set (headless/tests) the
        // coverage treats every code point as present, so this reduces to the
        // width-only check. Width is preserved, so no orphan spacer.
        if !is_cluster
            && let Some(pre) = unicode_data::precompose::precompose(base, mark)
            && char_width(pre as u32) == base_width
            && self.precompose_coverage.use_precomposed(base, mark, pre)
        {
            self.grid.cursor.point.col = col;
            self.grid.cursor.lcf = false;
            self.reset_grapheme_state();
            self.term_print(pre as u32, base_width, true);
            return true;
        }

        // No precomposition: extend the existing cluster (or start `[base, mark]`)
        // and reprint the composed key over the base cell. The extension itself,
        // including foot's 255-char cluster cap (the cluster stays at 255 code
        // points; rather than drop the incoming `mark`, foot drops the cluster's
        // current last code point and writes `mark` into that slot), is
        // `Composed::intern`'s.
        //
        // Reprint width: foot's GRAPHEME_WIDTH_DOUBLE (its default, in
        // `term_process_and_print_non_ascii`) accumulates the incoming mark's width
        // onto the cluster's running width, capped at 2: `min(grapheme_width +
        // width, 2)`, where `grapheme_width` is the base char's width for a fresh
        // cluster or the stored width of the cluster being extended. Both terms
        // come from `char_width` (utf8proc / foot's c32width) - the same table the
        // base cell was laid down with - so a fold never re-sizes the cell against a
        // different width source. (The `unicode-width` crate disagrees with utf8proc
        // on a set of code points, so measuring the whole cluster string with it
        // would mis-size against the base.) A base that is not itself a cluster has
        // no stored width, so it falls back to `base_width`.
        let grapheme_width = slot.map_or(base_width, |i| self.composed.width_at(i));
        let mut cluster_width = (grapheme_width + width).min(2);
        // VS-15 / VS-16 width override (foot's GRAPHEME_WIDTH_DOUBLE method +
        // `emoji_vs` table, in `term_process_and_print_non_ascii`): when the mark
        // just appended is a variation selector and the cluster is exactly
        // `base + VS` (two code points, so a one-code-point base), force text
        // width 1 for VS-15 or emoji width 2 for VS-16 if the base has that
        // variation sequence. A variation selector has `char_width` 0 (as does
        // foot's c32width), so the accumulation above leaves the base width
        // unchanged; without this override a VS-16 over a width-1 base would
        // wrongly stay one cell wide.
        if grapheme_clustering
            && (wc == 0xfe0e || wc == 0xfe0f)
            && base_len == 1
            && let Some((vs15, vs16)) = emoji_vs::lookup(base as u32)
        {
            if wc == 0xfe0e && vs15 {
                cluster_width = 1;
            } else if wc == 0xfe0f && vs16 {
                cluster_width = 2;
            }
        }
        // A mark folded onto an OSC-66 forced-width cluster inherits the forced
        // width (foot's `new_cc->forced_width = composed->forced_width`), and the
        // effective width is then the forced one, not the recomputed grapheme width
        // (foot's `forced_width > 0 ? forced_width : width`). A non-forced base
        // inherits 0, so the effective width is the grapheme width as before.
        let forced = slot.map_or(0, |i| self.composed.forced_width_at(i));
        let effective = if forced > 0 { forced } else { cluster_width };
        let prefix = slot.map_or_else(
            || Prefix::Chars(std::slice::from_ref(&base)),
            Prefix::Cluster,
        );
        let Some(composed_wc) = self.composed.intern(prefix, mark, effective, forced) else {
            // Registry exhausted: drop the mark, like foot, and clear the
            // grapheme state so the carried `grapheme_state` does not skew
            // the next codepoint's boundary test (foot's `term_reset_
            // grapheme_state` on the same bail-out, terminal.c).
            self.reset_grapheme_state();
            return true;
        };

        self.grid.cursor.point.col = col;
        self.grid.cursor.lcf = false;
        self.term_print(composed_wc, effective, true);
        true
    }

    /// Wrap to the next row if the cursor is past the right margin and
    /// auto-wrap is on: foot's `print_linewrap`. Split in two for the same
    /// reason foot's is a `static` the compiler folds into its callers: the
    /// test fails on nearly every call, and out of line it was a measurable
    /// share of the per-byte cost of printing ASCII. Kept this small, every
    /// caller inlines it.
    #[inline]
    fn print_linewrap(&mut self) {
        if self.grid.cursor.lcf && self.auto_margin {
            self.wrap_line();
        }
    }

    /// The wrap itself: the rare path of [`Terminal::print_linewrap`].
    fn wrap_line(&mut self) {
        self.grid.cur_row_mut().linebreak = false;
        self.grid.cursor.lcf = false;

        let row = self.cursor().row;
        if row == self.scroll_region.end - 1 {
            self.scroll(1); // refreshes cur_row itself
        } else {
            self.grid.cursor.point.row = min(row + 1, self.rows - 1);
            // foot's `print_linewrap` refreshes cur_row on this non-scroll branch.
            self.grid.sync_cur_row();
        }
        self.grid.cursor.point.col = 0;
    }

    fn print_insert(&mut self, width: i32) {
        if !self.insert_mode {
            return;
        }
        let col = self.cursor().col;
        let cols = self.cols;
        let move_count = max(0, cols - col - width) as usize;
        // A glyph that reaches the end of the row shifts nothing, and foot comes
        // out the same way - a `memmove` of zero bytes, then a dirty loop that
        // never runs. `copy_within` is stricter: it rejects a destination past
        // the slice even for an empty copy, so the same value that costs foot
        // nothing panics here. Return on the count rather than on how the count
        // came about, so this stays out of the business of deciding what fits.
        //
        // A double-width glyph printed in the last column with IRM on reaches
        // it, and so does OSC 66 with a `w=` wider than the columns left, which
        // is enough for any program to abort the terminal.
        if move_count == 0 {
            return;
        }
        let row = self.grid.cur_row_mut();
        row.dirty = true;
        row.cells.copy_within(
            col as usize..(col as usize + move_count),
            (col + width) as usize,
        );
        // Mark the shifted cells dirty so the renderer repaints them at their new
        // position. Only `[col+width, cols)` needs it (foot's `print_insert` loops
        // from `col+width`): the vacated `[col, col+width)` cells are overwritten
        // by the incoming glyph in `term_print` right after, so dirtying them here
        // would only repaint cells that get rewritten anyway.
        for cell in &mut row.cells[(col + width) as usize..] {
            cell.attrs.set_clean(false);
        }
    }

    fn print_spacer(&mut self, col: i32, remaining: u32) {
        // NOTE: dirty the row, which foot's `print_spacer` does not. `term_print`
        // reads `grid->cur_row` and sets `row->dirty` once, *after* the
        // wide-glyph wrap, so the spacers that pad the row being left behind
        // land on a row whose flag is still clear - and `grid_render` skips a
        // row on that flag, leaving whatever stood in those columns on screen
        // (port.rst: wide-wrap-spacers-not-repainted).
        //
        // In practice it takes a row that is already clean, so a cursor jump
        // into the last columns of a row presented in an earlier frame rather
        // than ordinary output. The flag could be set in the wrap instead, but
        // it belongs with the write: every other cell writer here dirties the
        // row it touches, and a third caller would otherwise have to remember.
        let row = self.grid.cur_row_mut();
        row.dirty = true;
        let cell = &mut row.cells[col as usize];
        cell.wc = CELL_SPACER + remaining;
        cell.attrs = Attributes::default();
        cell.attrs.set_clean(false);
    }

    /// Put a character at the cursor and advance. Mirrors `term_print`
    /// (without sixel/OSC-8/styled-underline bookkeeping).
    /// Translate a code point through the VT100 special graphics charset when it
    /// is selected (DEC line-drawing); other charsets/code points pass through.
    /// From foot's `term_print`.
    fn graphic_translate(&self, wc: u32) -> u32 {
        if self.selected_charset() == Charset::Graphic && (0x60..=0x7e).contains(&wc) {
            VT100_GRAPHIC[(wc - 0x60) as usize] as u32
        } else {
            wc
        }
    }

    /// If a wide character at `col` would cross the right margin, pad the
    /// remaining columns with spacers and wrap; returns the column to print at
    /// (`0` after a wrap, else `col` unchanged). From foot's `term_print`.
    fn print_wide_wrap(&mut self, col: i32, width: i32) -> i32 {
        if width > 1 && self.auto_margin && col + width > self.cols {
            for c in col..self.cols {
                self.print_spacer(c, 0);
            }
            self.grid.cursor.lcf = true;
            self.print_linewrap();
            return 0;
        }
        col
    }

    pub(crate) fn term_print(&mut self, wc: u32, width: i32, insert_mode_disable: bool) {
        debug_assert!(width > 0);
        let wc = self.graphic_translate(wc);

        self.print_linewrap();
        if !insert_mode_disable {
            self.print_insert(width);
        }

        let mut col = self.print_wide_wrap(self.cursor().col, width);

        let attrs = self.vt.attrs;
        let underline = self.vt.underline;
        let osc8_id = self.vt.osc8.id;
        let osc8_underline = self.osc8_underline;
        let span_end = (col + width - 1).min(self.cols - 1);
        self.vt.last_printed = wc;
        {
            let row = self.grid.cur_row_mut();
            row.dirty = true;
            row.linebreak = true;
            let cell = &mut row.cells[col as usize];
            cell.wc = wc;
            // The pen never carries the `clean` bit (nothing sets it there), so
            // the plain copy foot makes (`cell->attrs = term->vt.attrs`) leaves
            // the cell dirty. Asserted rather than cleared, on both print paths.
            debug_assert!(!attrs.clean());
            cell.attrs = attrs;
            // OSC-8 hyperlink: stamp the open link's URI across every column this
            // glyph occupies (so a click on either half of a wide char follows it),
            // and underline it when configured to; clear any stale link otherwise.
            // foot only sets `cell->attrs.url` when `conf->url.osc8_underline ==
            // OSC8_UNDERLINE_ALWAYS` (terminal.c); its default `OSC8_UNDERLINE_URL_MODE`
            // leaves the url bit unset in `term_print`. Hypothesis gates the bit on
            // `OSC8_UNDERLINE` (config), defaulting to foot's no-underline default;
            // the URI is stored either way, so the link stays clickable. `uri_range_put`
            // borrows the URI - it allocates only when a new run node is inserted, never
            // on the extend path, so a long link costs one allocation, not one per cell.
            match self.vt.osc8.uri.as_deref() {
                Some(uri) => {
                    cell.attrs.set_url(osc8_underline);
                    for c in col..=span_end {
                        row.uri_range_put(c, osc8_id, uri);
                    }
                }
                None => row.uri_range_erase(col, span_end),
            }
            // A styled/coloured underline is recorded as a row range at the lead
            // column; a plain single underline needs only the cell bit. Clear any
            // stale run otherwise. Mirrors foot's `term_print` (terminal.c).
            if underline.is_trivial() {
                row.underline_range_erase(col, span_end);
            } else {
                row.underline_range_put(col, underline);
            }
        }

        // Continuation spacers for the extra columns of a wide character.
        let mut i = 1;
        while i < width && (col + 1) < self.cols {
            col += 1;
            self.print_spacer(col, (width - i) as u32);
            i += 1;
        }

        self.print_advance(col);
    }

    /// Fill `count` cells at `(r, c)` with byte `data`. Mirrors `term_fill`.
    pub(crate) fn fill(&mut self, r: i32, c: i32, data: u8, count: i32, use_sgr_attrs: bool) {
        let attrs = if use_sgr_attrs {
            self.vt.attrs
        } else {
            Attributes::default()
        };
        let underline = if use_sgr_attrs {
            self.vt.underline
        } else {
            UnderlineRangeData::default()
        };
        // foot's `term_fill` stamps the OSC-8 URI per cell and then erases the
        // whole run when a link is open -- net: filled cells carry no clickable
        // hyperlink. When no link is open foot leaves existing URI runs untouched.
        // But under `url.osc8-underline=always` foot ALSO sets the cell `url`
        // (underline) bit in the same loop and never erases it - so with SGR attrs
        // and an open link the filled cells stay underlined though unclickable (the
        // "why print then erase" quirk in foot's term_fill). Reproduce both: erase
        // the URI run, and set the underline bit gated on `osc8_underline` exactly
        // as the printer does.
        let osc8_active = self.vt.osc8.uri.is_some();
        let url = use_sgr_attrs && osc8_active && self.osc8_underline;
        let row = self.grid.row_mut(r);
        row.dirty = true;
        // One cell built and filled, as in `erase_cell_range`: nothing here
        // varies across the run.
        let mut cell = Cell {
            wc: data as u32,
            attrs,
        };
        cell.attrs.set_clean(false);
        cell.attrs.set_url(url);
        row.cells[c as usize..(c + count) as usize].fill(cell);
        if osc8_active {
            row.uri_range_erase(c, c + count - 1);
        }
        // Styled/coloured-underline bookkeeping, matching foot's `term_fill`: its
        // per-cell loop calls `grid_row_underline_range_put` with the FIXED start
        // column `c` on every iteration (not the iterating column), so only `c`
        // ends up carrying the styled-underline row range - the rest of the fill is
        // left without it. Reproduce that quirk: stamp the range once at `c`.
        //
        // Divergence on DECALN (`use_sgr_attrs == false`): foot gates its erase on
        // the *live* pen (`term->vt.underline`), not on `use_sgr_attrs`, so DECALN
        // run with a styled/coloured underline pen active leaves stale ranges over
        // the 'E' cells (its per-cell put is gated on `use_sgr_attrs` too, so it
        // adds nothing either). Hypothesis derives `underline` from `use_sgr_attrs`, so
        // DECALN takes the trivial branch and scrubs those ranges - a clean
        // alignment screen. port.rst: decaln-styled-underline-keep.
        if underline.is_trivial() {
            row.underline_range_erase(c, c + count - 1);
        } else {
            row.underline_range_put(c, underline);
        }
    }

    // --- erase (term_erase + helpers) -------------------------------------

    fn erase_cell_range(&mut self, row: i32, start: i32, end: i32) {
        // Both ends land on the row and the range runs forward, as foot's
        // `erase_cell_range` asserts. What keeps that true is a long way from
        // here - `vt_param_get(0, 1)` never returns 0, and `compute_layout` keeps
        // at least one column - so state it rather than test for it.
        debug_assert!(start >= 0 && start <= end && end < self.cols);
        // A blank cell keeping only the current SGR background (foot's
        // `erase_cell_range`); everything else (incl. clean) defaults off. Built
        // once and filled, rather than composed per cell: with the default
        // background it is all-zero, which is the `memset` foot takes for that
        // case, and the two branches foot splits on `bg_src != COLOR_DEFAULT`
        // collapse into the one `fill`.
        let mut blank = Cell::default();
        blank.attrs.set_bg_src(self.vt.attrs.bg_src());
        blank.attrs.set_bg(self.vt.attrs.bg());
        let r = self.grid.row_mut(row);
        r.dirty = true;
        r.cells[start as usize..=end as usize].fill(blank);
        // Erased cells carry no underline or hyperlink; drop any runs over them
        // (foot's `erase_cell_range`, terminal.c: both range kinds cleared).
        r.underline_range_erase(start, end);
        r.uri_range_erase(start, end);
    }

    fn erase_line(&mut self, row: i32) {
        let cols = self.cols;
        self.erase_cell_range(row, 0, cols - 1);
        // A fully-erased row is a hard break, like foot's `erase_line`: this
        // keeps selection extraction from joining a cleared blank row onto the
        // next line.
        self.grid.row_mut(row).linebreak = true;
    }

    /// Erase an inclusive cell range, possibly spanning rows. Mirrors `term_erase`.
    pub(crate) fn erase(&mut self, start_row: i32, start_col: i32, end_row: i32, end_col: i32) {
        if start_row == end_row {
            self.erase_cell_range(start_row, start_col, end_col);
            return;
        }
        self.erase_cell_range(start_row, start_col, self.cols - 1);
        for r in (start_row + 1)..end_row {
            self.erase_line(r);
        }
        self.erase_cell_range(end_row, 0, end_col);
    }

    // --- cursor movement (term_cursor_*) ----------------------------------

    pub(crate) fn cursor_to(&mut self, row: i32, col: i32) {
        self.grid.cursor.lcf = false;
        self.grid.cursor.point.col = col;
        self.grid.cursor.point.row = row;
        self.reset_grapheme_state();
        // foot's `term_cursor_to` refreshes `cur_row` here (the one place absolute
        // cursor moves funnel through, like `term_cursor_up/down`).
        self.grid.sync_cur_row();
    }

    pub(crate) fn cursor_home(&mut self) {
        let row = self.row_rel_to_abs(0);
        self.cursor_to(row, 0);
    }

    pub(crate) fn cursor_col(&mut self, col: i32) {
        self.grid.cursor.lcf = false;
        self.grid.cursor.point.col = col;
        self.reset_grapheme_state();
    }

    pub(crate) fn cursor_left(&mut self, count: i32) {
        let move_amount = min(self.cursor().col, count);
        self.grid.cursor.point.col -= move_amount;
        self.grid.cursor.lcf = false;
        self.reset_grapheme_state();
    }

    pub(crate) fn cursor_right(&mut self, count: i32) {
        let move_amount = min(self.cols - self.cursor().col - 1, count);
        self.grid.cursor.point.col += move_amount;
        self.grid.cursor.lcf = false;
        self.reset_grapheme_state();
    }

    pub(crate) fn cursor_up(&mut self, count: i32) {
        let top = match self.origin {
            CursorOrigin::Absolute => 0,
            CursorOrigin::Relative => self.scroll_region.start,
        };
        // DECOM keeps the cursor inside the scroll region, so it never sits
        // above `top`; foot asserts the same invariant (terminal.c). If
        // this fired, a negative `move_amount` would move the cursor the wrong
        // way -- fix the escape, not this subtraction.
        debug_assert!(self.cursor().row >= top);
        let move_amount = min(self.cursor().row - top, count);
        self.cursor_to(self.cursor().row - move_amount, self.cursor().col);
    }

    pub(crate) fn cursor_down(&mut self, count: i32) {
        let bottom = match self.origin {
            CursorOrigin::Absolute => self.rows,
            CursorOrigin::Relative => self.scroll_region.end,
        };
        // Mirror of cursor_up: the cursor never sits below `bottom`
        // (terminal.c).
        debug_assert!(bottom >= self.cursor().row);
        let move_amount = min(bottom - self.cursor().row - 1, count);
        self.cursor_to(self.cursor().row + move_amount, self.cursor().col);
    }

    // --- scrolling (term_scroll_partial / reverse) ------------------------

    /// Scroll `region` up by `rows` lines. Mirrors `term_scroll_partial`
    /// (without selection/sixel/scrollback/view tracking).
    pub(crate) fn scroll_partial(&mut self, region: ScrollRegion, rows: i32) {
        debug_assert!(rows <= region.end - region.start);

        // Shift or cancel the selection with the scroll (foot's term_scroll_partial
        // selection handling), BEFORE the content moves - see selection_scroll.
        self.selection_scroll(region, rows, false);
        self.gfx_scroll(region, rows);
        self.grid.offset = (self.grid.offset + rows) & (self.grid.num_rows - 1);

        // Move the non-scrolling regions back into place.
        for r in (0..region.start).rev() {
            self.grid.swap_row(r - rows, r);
        }
        for r in (region.end..self.rows).rev() {
            self.grid.swap_row(r - rows, r);
        }

        for r in (region.end - rows)..region.end {
            self.erase_line(r);
        }

        // The scrolled rows keep their cells (and `clean` bits) - their pixels
        // are moved in the buffer by the renderer's `grid_render_scroll`, not
        // re-rasterized. Record the move; only the erased rows above are dirty.
        self.push_scroll_damage(region, rows, false);
        // The ring rotated under a stationary cursor row, so the cached cur_row
        // now names a different object - refresh it, like foot's term_scroll_partial.
        self.grid.sync_cur_row();
    }

    pub(crate) fn scroll(&mut self, rows: i32) {
        self.scroll_partial(self.scroll_region, rows);
    }

    /// Scroll `region` down by `rows` lines. Mirrors `term_scroll_reverse_partial`.
    pub(crate) fn scroll_reverse_partial(&mut self, region: ScrollRegion, rows: i32) {
        debug_assert!(rows <= region.end - region.start);

        // Shift or cancel the selection with the reverse scroll (foot's
        // term_scroll_reverse_partial), BEFORE the content moves.
        self.selection_scroll(region, rows, true);
        self.gfx_scroll(region, -rows);
        self.grid.offset = (self.grid.offset - rows) & (self.grid.num_rows - 1);

        for r in (region.end + rows)..(self.rows + rows) {
            self.grid.swap_row(r, r - rows);
        }
        for r in rows..(region.start + rows) {
            self.grid.swap_row(r, r - rows);
        }

        for r in region.start..(region.start + rows) {
            self.erase_line(r);
        }
        self.push_scroll_damage(region, rows, true);
        self.grid.sync_cur_row(); // like foot's term_scroll_reverse_partial
    }

    /// Record a pending scroll move for the renderer, coalescing it with the last
    /// one when it is the same direction over the same region (foot's
    /// `term_damage_scroll`): two consecutive scrolls of the same kind compose
    /// into a single pixel-block move of the summed line count. The total is
    /// capped at `u16::MAX` like foot, so it never overflows the move math (the
    /// renderer's `scroll_pixels` treats a count >= the region height as "whole
    /// region scrolled out", which the cell repaint then covers).
    fn push_scroll_damage(&mut self, region: ScrollRegion, lines: i32, reverse: bool) {
        if let Some(last) = self.render.scroll_damage.last_mut()
            && last.reverse == reverse
            && last.region == region
            && last.lines + lines <= u16::MAX as i32
        {
            last.lines += lines;
            return;
        }
        self.render.scroll_damage.push(ScrollDamage {
            region,
            lines,
            reverse,
        });
    }

    pub(crate) fn scroll_reverse(&mut self, rows: i32) {
        self.scroll_reverse_partial(self.scroll_region, rows);
    }

    // --- line discipline --------------------------------------------------

    pub(crate) fn carriage_return(&mut self) {
        let col = self.cursor().col;
        self.cursor_left(col);
    }

    pub(crate) fn linefeed(&mut self) {
        self.grid.cursor.lcf = false;
        if self.cursor().row == self.scroll_region.end - 1 {
            self.scroll(1);
        } else {
            self.cursor_down(1);
        }
        self.reset_grapheme_state();
    }

    pub(crate) fn reverse_index(&mut self) {
        if self.cursor().row == self.scroll_region.start {
            self.scroll_reverse(1);
        } else {
            self.cursor_up(1);
        }
    }

    // --- save/restore + charset shifts ------------------------------------

    pub(crate) fn save_cursor(&mut self) {
        self.grid.saved_cursor = self.grid.cursor;
        self.grid.saved_attrs = self.vt.attrs;
        self.saved_charsets = self.charsets;
    }

    pub(crate) fn restore_cursor(&mut self) {
        let saved = self.grid.saved_cursor;
        let row = min(saved.point.row, self.rows - 1);
        let col = min(saved.point.col, self.cols - 1);
        self.cursor_to(row, col);
        self.grid.cursor.lcf = saved.lcf;
        self.vt.attrs = self.grid.saved_attrs;
        self.charsets = self.saved_charsets;
        // Restoring the charset state supersedes a pending single shift, like
        // foot's `term_restore_cursor` resetting the ASCII printer.
        self.charset_changed();
    }

    /// Switch to or from the alternate screen buffer. Mirrors the `47/1047/1049`
    /// handling in foot's `csi.c`: the alt grid is stashed in `inactive_grid`
    /// and swapped in here. `save_restore` is true only for `1049`, which also
    /// saves the cursor on entry and restores it on exit.
    ///
    /// All side effects live inside the two transition branches, exactly as foot
    /// guards them with `if (enable && grid != &alt)` / `else if (!enable && grid
    /// == &alt)` (`csi.c`). A no-op switch - a redundant `?1049h` while already
    /// on the alt screen, or `?1049l`/`?47l` while already on normal - does
    /// nothing; crucially it must NOT clear an active selection or force a wasted
    /// repaint (foot keeps both).
    pub(crate) fn set_alt_screen(&mut self, enable: bool, save_restore: bool) {
        if enable && !self.alt_screen {
            // A switch onto the alt screen makes any selection meaningless.
            self.selection_clear();
            if save_restore {
                self.save_cursor();
            }
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
            self.alt_screen = true;

            // Cursor retains its position from the normal grid.
            let row = min(self.inactive_grid.cursor.point.row, self.rows - 1);
            let col = min(self.inactive_grid.cursor.point.col, self.cols - 1);
            self.cursor_to(row, col);

            // The whole screen content changes. foot frees the outgoing grid's
            // pending scroll moves here too (csi.c
            // `tll_free(term->normal.scroll_damage)`); with one shared list that
            // is the same statement. Dropping `last_cursor` is ours: foot never
            // writes it on a screen switch, and the identity it holds indexes
            // the grid being swapped out.
            self.render.damage_all();
            // The alternate screen is cleared on entry, and its placements with
            // it (the fork's `tswapscreen` calls `gfx_clear_screen(1)`).
            self.gfx_clear_alt_screen();

            self.erase(0, 0, self.rows - 1, self.cols - 1);
        } else if !enable && self.alt_screen {
            self.selection_clear();
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
            self.alt_screen = false;

            // Cursor retains its position from the alt grid.
            let row = min(self.inactive_grid.cursor.point.row, self.rows - 1);
            let col = min(self.inactive_grid.cursor.point.col, self.cols - 1);
            self.cursor_to(row, col);

            if save_restore {
                self.restore_cursor();
            }

            // As on entry (foot's `term_damage_view`). The alt screen's
            // placements are discarded with it, as `tswapscreen` does.
            self.render.damage_all();
            self.gfx_clear_alt_screen();
        }
    }

    pub(crate) fn single_shift(&mut self, idx: CharsetDesignator) {
        // SS2/SS3: use G2/G3 for the *next* printed glyph only, then revert to
        // the previously-selected set. Mirrors foot's `term_single_shift` +
        // `ascii_printer_single_shift` (terminal.c): the revert fires at the end
        // of `term_print`. An explicit charset change before that glyph cancels
        // the pending shift (see `charset_changed`).
        self.charsets.saved = self.charsets.selected;
        self.charsets.selected = idx;
        self.single_shift_pending = true;
    }

    /// The selected G-set changed: a locking shift (SI/SO/LS2/LS3), a G-set
    /// designation, a single shift's revert, DECRC or a reset. Refreshes the
    /// charset bit (foot's `bits_affecting_ascii_printer.charset =
    /// set[selected] != CHARSET_ASCII` followed by `term_update_ascii_printer`)
    /// and drops a pending single shift so it no longer reverts the charset on
    /// the next glyph, which is the effect that update has on foot's one-shot
    /// single-shift printer.
    fn charset_changed(&mut self) {
        self.single_shift_pending = false;
        let non_ascii = self.selected_charset() != Charset::Ascii;
        self.ascii_bits.set(AsciiPrinterBits::CHARSET, non_ascii);
    }

    pub(crate) fn set_origin(&mut self, relative: bool) {
        self.origin = if relative {
            CursorOrigin::Relative
        } else {
            CursorOrigin::Absolute
        };
    }

    pub(crate) fn set_insert_mode(&mut self, on: bool) {
        self.insert_mode = on;
        self.ascii_bits.set(AsciiPrinterBits::INSERT_MODE, on);
    }

    pub(crate) fn set_reverse_wrap(&mut self, on: bool) {
        self.reverse_wrap = on;
    }

    /// Enable/disable synchronized output (DECSET 2026 / DCS `= 1/2 s`). Mirrors
    /// foot's `term_{enable,disable}_app_sync_updates` - here just the flag; the
    /// event loop in `window.rs` carries out the frame-hold (and a safety timer).
    pub(crate) fn set_sync_updates(&mut self, on: bool) {
        self.sync_updates = on;
        // foot re-arms the safety timer on every begin (term_enable_app_sync
        // _updates calls timerfd_settime unconditionally), so a repeated
        // CSI ?2026h while already synchronized extends the timeout rather than
        // letting an earlier arm fire mid-update. Flag each begin for the loop.
        if on {
            self.sync_begin_pending = true;
        }
    }

    /// Reset the terminal to its initial state. Mirrors `term_reset(.., true)`
    /// (a hard reset / RIS).
    ///
    /// foot runs one body for both resets, with `if (!hard) return;` in the
    /// middle of it, so RIS is DECSTR plus a tail. This is the same:
    /// [`soft_reset`](Self::soft_reset), then that tail field by field in
    /// foot's order. Falling through the same way is what makes hard >= soft a
    /// property of the code rather than of two lists staying in step. Nothing is
    /// preserved by being remembered - a field outlives RIS by not being written
    /// here, which is how `term->composed` outlives it in foot.
    ///
    /// This replaced a whole-struct replace (`*self = Self::new(..)`) plus a
    /// list of what to restore over the top. That shape could not miss a field
    /// RIS must clear, but it silently wiped any field RIS must keep that
    /// nobody had thought to list - which cost the display scale, the
    /// pre-composition coverage, and the interned cluster registry, the last of
    /// them painting a new combining cluster with an older one's glyphs. The
    /// risk here is the mirror image, a field RIS should clear going unwritten,
    /// and that one is checkable: this reads against `term_reset` line by line,
    /// where a preserve-list had nothing in foot to be read against.
    pub(crate) fn reset(&mut self) {
        self.soft_reset();

        // Of `term_reset`'s hard-only tail, the active-theme tag and the sixel
        // state have no counterpart here (single-theme and unimplemented);
        // everything else does. The flash and the two blinks are `window.rs`'s
        // state rather than the terminal's, so they go out as requests - the
        // cursor's further down, where foot makes its call.
        self.flash_pending = Some(FlashOp::Cancel);
        self.blink_reset_pending = true;
        // `term_theme_apply` reseeds the palette from the config. The default
        // fg/bg are window-owned config (foot's `conf->colors`, from
        // `--foreground`/`--background`), so they outlive RIS and go back into
        // the live colours as well as the reset target.
        self.colors = Palette::default();
        self.colors.fg = self.default_fg;
        self.colors.bg = self.default_bg;
        // `free(term->color_stack.stack)` and its size / index. A `clear` would
        // keep the allocation, which at the 128-entry cap is a `Palette` apiece
        // - held for the life of the process, where foot gives it back.
        self.color_stack = Vec::new();
        self.color_stack_idx = 0;
        self.origin = CursorOrigin::Absolute;
        // `selection_cancel`, which the soft path runs only when it is leaving
        // the alt screen. foot has it between zeroing the cursors and erasing
        // the rows, which the `Grid::reset` below folds into one call - so it
        // goes ahead of both, the side that matters: unmarking a selected cell
        // needs the cell, and the erase blanks every one of them.
        self.selection_clear();
        // foot zeroes each grid's cursor and saved cursor, clears their `lcf`,
        // erases every row and frees the rows past `term->rows`, and steps over
        // `saved_attrs` - `Grid::reset`.
        //
        // foot's `term_reset` has no graphics state to clear; the fork's
        // `treset` calls `gfx_reset()` here, dropping every image and placement.
        self.gfx_reset();
        // The erased cell is built from the pen, as `erase_cell_range` builds
        // its own: the fall-through to `soft_reset` above put the pen back, so
        // this is the all-zero cell in practice, but the grid is not the place
        // to know that.
        let mut blank = Cell::default();
        blank.attrs.set_bg_src(self.vt.attrs.bg_src());
        blank.attrs.set_bg(self.vt.attrs.bg());
        self.grid.reset(blank, self.rows);
        self.inactive_grid.reset(blank, self.rows);
        self.cursor_style = CURSOR_STYLE;
        self.cursor_blink_decset = false;
        self.cursor_blink_deccsusr = CURSOR_BLINK;
        // `term_cursor_blink_update`, owed to the window layer that holds what
        // it acts on. `selection_cancel` follows it in foot, and is above here,
        // with the grids it unmarks.
        self.cursor_blink_update_pending = true;
        // Then `tll_free` of both grids' scroll damage, `render.last_cursor.row =
        // NULL` and `term_damage_all`, which land together here as they do in
        // foot, and after the grids as foot lands them after the rows are erased
        // and freed. Redundant as it stands - the soft path made the same call,
        // and nothing between the two records a scroll or moves the cursor - but
        // kept, because the tail is transcribed statement by statement, and
        // leaving out the ones a fallen-through soft path happens to cover is
        // how the two stop reading against each other.
        self.render.damage_all();

        // Past the transcription: state Hypothesis keeps that foot has elsewhere or
        // not at all.
        //
        // `region_scratch` needs no line. Every read of it is preceded by a
        // write, so nothing leaks across a reset, and its capacity is not worth
        // dropping either: a selection region is at most three boxes, so the
        // buffers are a couple of hundred bytes that the next drag step would
        // only allocate again.
        //
        // RIS = initial state, so the tab stops go back to the power-up default
        // (DEC STD 070; xterm's `ReallyReset` -> `TabReset`, and VTE). foot
        // leaves custom stops in place, which is a foot bug - deliberately more
        // correct than foot (port.rst: ris-tab-reset). DECSTR leaves them
        // untouched, matching foot.
        self.tab_stops = default_tab_stops(self.cols);
    }

    /// Soft terminal reset (DECSTR, `CSI ! p`). Closely mirrors the soft path of
    /// foot's `term_reset(.., false)`: it restores modes, margins, charsets and
    /// SGR attributes to their defaults, but - unlike RIS - leaves the screen
    /// content, cursor position and colours untouched. Switches back to the
    /// normal screen if the alternate one is active.
    ///
    /// Matches foot's soft path field for field, including its deliberate
    /// omissions (foot is the source of truth here, over the DEC spec / VTE):
    /// - Origin mode (DECOM, 6) is NOT reset - foot resets `origin` only in the
    ///   hard path (in `term_reset`, after its `if (!hard) return`). DEC STD
    ///   070 and VTE would reset it on DECSTR; we follow foot.
    /// - Synchronized output (2026) is NOT reset - foot's `term_reset` never
    ///   touches `render.app_sync_updates` (neither soft nor hard).
    /// - `modify_other_keys_2` IS reset (foot's common path, terminal.c),
    ///   dropping XTMODKEYS level 2 on a soft reset too.
    /// - The OSC-22 user mouse cursor IS cleared, via foot's
    ///   `term_set_user_mouse_cursor(term, NULL)` in the common path
    ///   (terminal.c), so DECSTR drops a program-set pointer shape.
    ///   `pointer_shape_dirty` is also set so the grid re-resolves I-beam vs
    ///   arrow after the mouse-tracking reset.
    ///
    /// The one thing here that foot does not do is the repaint at the top of the
    /// body, which is a fix rather than a divergence (port.rst:
    /// decstr-repaints-nothing).
    pub(crate) fn soft_reset(&mut self) {
        // Repaint the screen, which foot does not. Its common path both clears
        // DECSCNM and swaps back from the alt screen, each of which repaints
        // every cell differently while dirtying no row, and neither damages -
        // foot damages those two only when they happen by their own escape
        // sequence (port.rst: decstr-repaints-nothing). RIS reaches its own
        // `term_damage_all` further down `reset`; this is the soft path's.
        self.render.damage_all();
        if self.alt_screen {
            // foot's term_reset only flips the grid pointer back to normal and
            // cancels the selection (`if (term->grid == &term->alt) { term->grid =
            // &term->normal; selection_cancel(term); }`); it does NOT restore or
            // move the cursor (that is the 1047/1049 leave path, not a soft reset),
            // and the per-grid cursors are reset only on a HARD reset. Calling
            // set_alt_screen here would overwrite the normal grid's cursor with the
            // alt grid's. Just swap the grids, like foot.
            //
            // The cancel goes ahead of the swap, where foot has it after:
            // `selection_clear` unmarks the selected cells and reaches them
            // through the *active* grid, so on the far side of the swap it would
            // walk the normal grid and leave the marks standing in the alt one.
            // foot's `selection_cancel` has no per-cell bit to unmark, so its
            // order there is free; ours is not, and `set_alt_screen` already
            // cancels before it swaps on both of its branches.
            self.selection_clear();
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
            self.alt_screen = false;
        }
        self.application_cursor_keys = false; // DECCKM (1)
        self.application_keypad = false; // DECNKM (66)
        self.reverse_video = false; // DECSCNM (5)
        self.hide_cursor = false; // DECTCEM (25)
        self.reverse_wrap = true; // (45) - foot's term_reset sets this on
        self.auto_margin = true; // DECAWM (7)
        self.set_insert_mode(false); // IRM (4)
        self.bracketed_paste = false; // (2004)
        self.focus_events = false; // (1004)
        self.visibility_reports = false; // (2033) - foot's common term_reset path
        // NB: 2026 (sync) and DECOM (6) are deliberately NOT reset - foot's soft
        // path leaves both (see doc comment).
        self.grapheme_shaping = true; // (2027) - foot resets it before `if (!hard)`
        self.modify_other_keys_2 = false; // XTMODKEYS L2 - foot's common term_reset path
        self.mouse_tracking = MouseTracking::None;
        self.mouse_reporting = MouseReporting::Normal;
        self.set_pointer_shape(None); // OSC-22: foot's term_set_user_mouse_cursor(NULL) (terminal.c)
        self.pointer_shape_dirty = true; // re-evaluate grid I-beam vs arrow
        self.meta_esc_prefix = true; // (1036)
        self.meta_eight_bit = true; // (1034)
        self.num_lock_modifier = true; // (1035)
        self.bell_action_enabled = true; // (1042)

        self.charsets = Charsets::default();
        self.saved_charsets = Charsets::default();
        self.charset_changed();
        self.title_stack.clear();
        // foot's term_reset COMMON path (soft AND hard) reverts the window title to
        // the configured default: `term_set_window_title(term, conf->title)`. So a
        // soft reset, not just RIS, restores it. (xterm and VTE do NOT reset the
        // title on DECSTR; this deliberately matches foot.) set_window_title is a
        // no-op when unchanged, so it only raises title_dirty if it actually moved.
        self.set_window_title(self.default_title.clone());
        // foot's common path also resets the runtime app-id (term_set_app_id(NULL)).
        self.set_app_id(None);

        self.scroll_region = ScrollRegion {
            start: 0,
            end: self.rows,
        };

        // foot's common path clears the parser whole (`term->vt = (struct
        // vt){.state = 0}`, after freeing its OSC and OSC-8 buffers), so a soft
        // reset drops the SGR pen and its underline style/colour, closes an open
        // OSC-8 hyperlink, clears the last-printed char (a REP right after
        // DECSTR then repeats nothing) and breaks an in-progress grapheme
        // cluster - without which a combining char printed next would still
        // merge into the cell left of the unmoved cursor. The copy of the pen
        // saved by DECSC lives on the grid, which `term_reset` does not touch,
        // so it survives.
        //
        // The parser's own working state (sequence state, parameters, the OSC
        // and DCS buffers) rides along, and is dead either way: DECSTR arrives
        // as a CSI, so nothing can be half-collected, and each of those buffers
        // is cleared where its sequence starts rather than where it ends. The
        // `state` this writes is deader still - `feed` carries it in a local and
        // writes the field from the arm's return value on the byte that got
        // here - but that is `vt_from_slave`'s shape too, `current_state` and
        // all, so it is transcribed rather than trimmed.
        self.vt = Vt::default();
        // Everything the bits track was reset above (foot's `term_reset` zeroes
        // `bits_affecting_ascii_printer` in its common path).
        self.ascii_bits = AsciiPrinterBits::default();
        // Discard an in-progress OSC-99 notification chunk, foot's
        // `notify_free(&term->kitty_notification)`.
        self.pending_notification = None;
        // The two loops behind it, over `active_notifications` and
        // `notification_icons`. Both lists are the window layer's - the first
        // holds live child processes, the second temp files - so this is a
        // request rather than a clear (see [`NotificationOp::Reset`]).
        self.notification_ops.push(NotificationOp::Reset);
    }

    /// A BEL arrived: the half of foot's `term_bell` that is the terminal's.
    ///
    /// The urgency hint and the system bell are the window layer's and travel on
    /// `bells_pending`, neither being anything the terminal can see. The
    /// notification and the flash are raised here so that they keep their place
    /// in the batch: the notification queues among the ones the program raises
    /// for itself (one spawned window-side would come out ahead of every one of
    /// them), and the flash lands in the same slot a reset's cancel does, last
    /// write winning. Running a configured command, the action left over, is
    /// deliberately not ported (port.rst: bell-command-missing).
    ///
    /// The mode 1042 gate is `term_bell`'s own opening `if
    /// (!bell_action_enabled) return`, so it sits here rather than at the call
    /// site and no action escapes it.
    fn bell(&mut self) {
        if !self.bell_action_enabled {
            return;
        }
        self.bells_pending += 1;
        // foot's fixed "Bell" / "Bell in terminal" text, under `conf->bell.notify`.
        if self.bell_notify {
            self.notification_ops
                .push(NotificationOp::Show(Box::new(Notification::simple(
                    "Bell".to_owned(),
                    Some("Bell in terminal".to_owned()),
                ))));
        }
        // `if (conf->bell.flash) term_flash(term, 100)`.
        if self.visual_bell {
            self.flash_pending = Some(FlashOp::Start(BELL_FLASH_MS));
        }
    }

    // --- mouse reporting (terminal.c term_mouse_*) ------------------------

    /// Report a button press. `x_button` is the X button number (1=left,
    /// 2=middle, 3=right, 4/5=scroll). Mirrors `term_mouse_down`.
    pub fn mouse_down(&mut self, x_button: i32, ev: MouseEvent) {
        let Some(mut encoded) = encode_xbutton(x_button) else {
            return;
        };
        encoded += mod_bits(ev.mods);
        if self.mouse_tracking != MouseTracking::None {
            self.report_mouse(encoded, ev, false);
        }
    }

    /// Report a button release. Mirrors `term_mouse_up`.
    pub fn mouse_up(&mut self, x_button: i32, ev: MouseEvent) {
        // Scroll-wheel buttons have no release event.
        if x_button == 4 || x_button == 5 {
            return;
        }
        let Some(mut encoded) = encode_xbutton(x_button) else {
            return;
        };
        encoded += mod_bits(ev.mods);
        if self.mouse_tracking != MouseTracking::None {
            self.report_mouse(encoded, ev, true);
        }
    }

    /// Report pointer motion. `x_button` is the held button, or 0 if none.
    /// Mirrors `term_mouse_motion`.
    pub fn mouse_motion(&mut self, x_button: i32, ev: MouseEvent) {
        let mut encoded = if x_button != 0 {
            let Some(e) = encode_xbutton(x_button) else {
                return;
            };
            e
        } else {
            3 // "released"
        };
        encoded += MOUSE_MOTION + mod_bits(ev.mods);

        match self.mouse_tracking {
            MouseTracking::None | MouseTracking::Click => {}
            MouseTracking::Drag if x_button == 0 => {}
            MouseTracking::Drag | MouseTracking::Motion => {
                self.report_mouse(encoded, ev, false);
            }
        }
    }

    /// Encode and send a mouse report. Mirrors `report_mouse_click`.
    fn report_mouse(&mut self, encoded: i32, ev: MouseEvent, release: bool) {
        let (row, col) = (ev.pos.row, ev.pos.col);
        let (row_px, col_px) = (ev.pos_px.row, ev.pos_px.col);
        match self.mouse_reporting {
            MouseReporting::Normal => {
                let ec = MOUSE_BYTE_OFFSET + col + 1;
                let er = MOUSE_BYTE_OFFSET + row + 1;
                if ec > 255 || er > 255 {
                    return;
                }
                let btn = if release { 3 } else { encoded };
                self.to_slave(&[
                    0x1b,
                    b'[',
                    b'M',
                    (MOUSE_BYTE_OFFSET + btn) as u8,
                    ec as u8,
                    er as u8,
                ]);
            }
            MouseReporting::Sgr | MouseReporting::SgrPixels => {
                // Same SGR framing; ?1006 reports cell coords, ?1016 pixels.
                let (cx, cy) = if self.mouse_reporting == MouseReporting::SgrPixels {
                    (col_px.max(0) + 1, row_px.max(0) + 1)
                } else {
                    (col + 1, row + 1)
                };
                let final_ = if release { b'm' } else { b'M' };
                let mut buf = StackBuf::new();
                let _ = write!(buf, "\x1b[<{};{};{}{}", encoded, cx, cy, final_ as char);
                self.to_slave(buf.as_bytes());
            }
            MouseReporting::Urxvt => {
                let btn = if release { 3 } else { encoded };
                let mut buf = StackBuf::new();
                let _ = write!(
                    buf,
                    "\x1b[{};{};{}M",
                    MOUSE_BYTE_OFFSET + btn,
                    col + 1,
                    row + 1
                );
                self.to_slave(buf.as_bytes());
            }
        }
    }

    /// Whether the running program has enabled any mouse reporting. When true,
    /// pointer drags go to the program unless Shift is held (which forces local
    /// selection instead). Mirrors foot's shift-overrides-mouse behaviour.
    pub fn mouse_active(&self) -> bool {
        self.mouse_tracking != MouseTracking::None
    }

    /// Whether motion is reported per-pixel (SGR-pixels mode, DECSET 1016). When
    /// false the event loop coalesces motion to one report per cell, as foot
    /// does, so `?1002`/`?1003` don't flood the PTY with duplicate reports.
    pub fn mouse_pixel_motion(&self) -> bool {
        self.mouse_reporting == MouseReporting::SgrPixels
    }

    /// The byte sequence a mouse-wheel notch sends under alternate-scroll mode
    /// (DECSET 1007), or `None` when it isn't active. On the alternate screen
    /// (a pager) the wheel maps to cursor up/down keys, honouring DECCKM, the
    /// way foot's `alternate_scroll` synthesises arrow-key presses. `up` is a
    /// scroll up (button 4); otherwise scroll down (button 5).
    pub fn alt_scroll_keys(&self, up: bool) -> Option<&'static [u8]> {
        if !(self.alt_screen && self.alt_scrolling) {
            return None;
        }
        Some(match (up, self.application_cursor_keys) {
            (true, false) => b"\x1b[A",
            (true, true) => b"\x1bOA",
            (false, false) => b"\x1b[B",
            (false, true) => b"\x1bOB",
        })
    }

    /// Report a keyboard focus change (DECSET 1004). Mirrors foot's focus events.
    pub fn focus_changed(&mut self, focused: bool) {
        // Ignore an event that does not change state, matching foot
        // (term_kbd_focus_in: `if (term->kbd_focus) return;` / term_kbd_focus_out:
        // `if (!term->kbd_focus) return;`), so a redundant enter/leave never
        // re-emits the report. Hypothesis is single-seat, so foot's "another seat still
        // holds focus" check has no analog.
        if self.kbd_focus == focused {
            return;
        }
        self.kbd_focus = focused;
        if self.focus_events {
            self.to_slave(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// The current visibility report: `CSI ? 999 ; 1 n` potentially visible,
    /// `CSI ? 999 ; 2 n` not visible. foot's `term_send_visibility_report`.
    ///
    /// Only `xdg_toplevel` suspension answers "not visible"; anything else stays
    /// conservative and claims potential visibility. A terminal can be unobservable
    /// in ways no protocol reports (a covered monitor, a screen locker), so the
    /// report must never let an application skip drawing something the user can in
    /// fact see.
    fn visibility_report(&self) -> &'static [u8] {
        if self.window_suspended {
            b"\x1b[?999;2n"
        } else {
            b"\x1b[?999;1n"
        }
    }

    /// Take account of a change of window suspension (DECSET 2033), foot's
    /// `xdg_surface_configure` visibility branch: a report is due on the edge only,
    /// and only while an application asked for it.
    ///
    /// The report is returned rather than queued into `reply`, for the caller to
    /// write to the PTY at once. A compositor event produces it, not the parser,
    /// so the synchronous reply channel would leave it buffered until some
    /// unrelated fd or timer woke the loop - and a client that enabled 2033 to
    /// stop drawing while hidden is exactly the client idle enough for that wait
    /// to be unbounded. Same reasoning as `window.rs` `reply_alive`.
    #[must_use]
    pub fn suspended_changed(&mut self, suspended: bool) -> Option<&'static [u8]> {
        if self.window_suspended == suspended {
            return None;
        }
        self.window_suspended = suspended;
        self.visibility_reports.then(|| self.visibility_report())
    }

    /// The two screen buffers under the names foot gives them: `(normal, alt)`.
    /// Hypothesis keeps whichever is on screen in `grid`, so the pair swaps with
    /// [`Terminal::alt_screen`].
    fn screens(&self) -> (&Grid, &Grid) {
        if self.alt_screen {
            (&self.inactive_grid, &self.grid)
        } else {
            (&self.grid, &self.inactive_grid)
        }
    }

    /// [`Terminal::screens`], to write back through.
    fn screens_mut(&mut self) -> (&mut Grid, &mut Grid) {
        if self.alt_screen {
            (&mut self.inactive_grid, &mut self.grid)
        } else {
            (&mut self.grid, &mut self.inactive_grid)
        }
    }

    /// Whether a drag-resize has a grid stashed, i.e. what is on screen is a
    /// temporary truncation of it. foot tests
    /// `term->interactive_resizing.grid != NULL` for the same things: to pause
    /// the ptmx, to know a settled size still has work even at unchanged
    /// dimensions, and to assert nothing writes to the temporary.
    pub fn resizing_interactively(&self) -> bool {
        self.interactive_resizing.is_some()
    }

    /// Resize the grid to `rows`x`cols` for a size the window has settled at,
    /// preserving on-screen content (truncated to the new size). Ported from
    /// foot's `grid_resize_without_reflow`; Hypothesis has no scrollback, so there is
    /// no reflow.
    ///
    /// A grid stashed by [`Terminal::resize_interactive`] is put back first, so
    /// the settled size lands on the content as it was before the drag rather
    /// than on what the drag truncated it to. That is foot's non-`is_resizing`
    /// branch of `render_resize` and its `delayed_reflow_of_normal_grid`
    /// (render.c), which reach the same state by two routes: a configure that
    /// drops the `resizing` state, and the settle timer firing without one.
    pub fn resize(&mut self, rows: i32, cols: i32) {
        // `compute_layout` fits at least one cell either way, as foot's
        // `render_resize` asserts of its own `new_cols`/`new_rows`.
        debug_assert!(rows >= 1 && cols >= 1);
        // With a drag's grid stashed the dimensions can match and there still be
        // work: what is on screen is a truncation of the stash, not the stash.
        if self.interactive_resizing.is_some() || rows != self.rows || cols != self.cols {
            if let Some(stash) = &self.interactive_resizing {
                self.hide_cursor = stash.hide_cursor;
                if !self.alt_screen {
                    // Put back before the resize, so `selection_clip_to_screen`
                    // at the end reconciles the cells' `selected` bits against
                    // these coords - the order an ordinary resize goes through
                    // too.
                    self.set_selection_coords(stash.selection);
                }
            }
            self.resize_grids(rows, cols);
            self.interactive_resizing = None;
        }
        // foot sends the in-band notification from `tiocswinsz`, i.e. wherever
        // the child is told its size: never for a drag's intermediate ones, but
        // for a settle that leaves the grid where it was as much as for one that
        // moves it. The report carries the text area in pixels, which a cell-size
        // change moves on its own - and the caller's `TIOCSWINSZ` carries the
        // same fields, so what the child is told stays one thing.
        self.send_size_notification();
    }

    /// Resize the grid to an intermediate `rows`x`cols` from a drag in progress:
    /// foot's `is_resizing && resize_delay_ms > 0` branch of `render_resize`.
    ///
    /// The first call stashes the normal grid whole; this and every later one
    /// rebuild the screen from that stash, so shrinking and growing back within
    /// one drag restores the content instead of compounding the truncation. The
    /// child is told nothing until [`Terminal::resize`] applies the settled size.
    pub fn resize_interactive(&mut self, rows: i32, cols: i32) {
        debug_assert!(rows >= 1 && cols >= 1);
        // foot's "grid layout unaffected" early-out sits above its stash, so a
        // drag that has not moved the grid leaves the screen alone - and the ptmx
        // running, since nothing yet depends on the stash.
        if rows == self.rows && cols == self.cols {
            return;
        }
        if self.interactive_resizing.is_none() {
            self.interactive_resizing = Some(InteractiveResize {
                grid: self.screens().0.clone(),
                rows: self.rows,
                hide_cursor: self.hide_cursor,
                selection: if self.alt_screen {
                    SelectionRange::default()
                } else {
                    self.selection_coords()
                },
            });
            // What is on screen for the rest of the drag is a temporary, so a
            // caret drawn on it sits at a copied position over content that is not
            // the terminal's. foot hides it until the drag settles.
            self.hide_cursor = true;
        }
        self.resize_grids(rows, cols);
    }

    /// The size change itself, shared by [`Terminal::resize`] and
    /// [`Terminal::resize_interactive`]: rebuild both grids, then fix up
    /// everything else measured in rows or columns.
    fn resize_grids(&mut self, rows: i32, cols: i32) {
        let old_rows = self.rows;
        if self.alt_screen {
            self.selection_clear();
        } else {
            self.selection_finalize();
        }
        // Drop the pending scroll spans *and* their buffer, as foot's
        // `render_resize` does (`tll_free` on both grids' `scroll_damage`; Hypothesis
        // shares one list, so one drop covers both). The spans are dead either
        // way - a resize forces a full repaint, which skips the replay - and
        // releasing the buffer is what makes the window-side reclaim in
        // `PresentScratch::resize` bite: the two lists trade places every frame
        // (`take_scroll_damage_into`), so freeing one alone just takes the other's
        // buffer back on the next present.
        self.render.scroll_damage = Vec::new();

        // Both screen buffers must be resized; foot resizes `normal` and `alt`
        // together so switching screens after a resize stays consistent. Each grid
        // reads its own old width; the screen rows are not a grid dimension, so
        // they are passed in (foot's grid_resize_without_reflow).
        //
        // The normal grid is rebuilt from a drag's stash whenever there is one, so
        // a drag truncates the pre-drag content once rather than truncating its own
        // result over and over - and the rows it is truncating from are the stash's,
        // not the terminal's. foot gives the alternate grid no stash: it resizes
        // that one from the live grid on every configure.
        let (normal, alt) = self.screens();
        let (normal_rows, normal_src) = self
            .interactive_resizing
            .as_ref()
            .map_or((old_rows, normal), |stash| (stash.rows, &stash.grid));
        let mut new_normal = normal_src.resize_without_reflow(normal_rows, rows, cols);
        let mut new_alt = alt.resize_without_reflow(old_rows, rows, cols);

        self.rows = rows;
        self.cols = cols;
        // Preserve a custom DECSTBM scroll region that still fits, mirroring foot
        // (render.c): reset the start only when it no longer fits, and
        // reset the end to the new bottom when it exceeds the new height OR spanned
        // the old full height (so a full-screen region tracks the resize). Both use
        // a half-open [start, end), so a full-screen end equals `rows`.
        if self.scroll_region.start >= rows {
            self.scroll_region.start = 0;
        }
        if self.scroll_region.end > rows || self.scroll_region.end >= old_rows {
            self.scroll_region.end = rows;
        }
        self.tab_stops = default_tab_stops(cols);

        // The normal grid's cursor came from the stash when there was one, so it is
        // that grid's row count the "cursor was on the last row" test belongs to.
        clamp_cursor(&mut new_normal.cursor, normal_rows, rows, cols);
        clamp_cursor(&mut new_normal.saved_cursor, normal_rows, rows, cols);
        clamp_cursor(&mut new_alt.cursor, old_rows, rows, cols);
        clamp_cursor(&mut new_alt.saved_cursor, old_rows, rows, cols);
        // Clamping may have moved the cursor row, so re-sync each grid's cur_row
        // to the clamped position (identity ring, so it tracks the cursor row).
        new_normal.sync_cur_row();
        new_alt.sync_cur_row();

        let (normal, alt) = self.screens_mut();
        *normal = new_normal;
        *alt = new_alt;
        if !self.alt_screen {
            self.selection_clip_to_screen();
        }
        // The rebuilt grids hold fresh row objects, so a remembered row identity
        // no longer names a valid one. Forget it, like foot nulls `last_cursor.row`
        // on resize; the next frame is a full repaint regardless.
        self.render.last_cursor = None;
    }
}

/// Add screen row `row` to `intervals`, ascending `[start_row, end_row)` row
/// intervals, extending the last one when `row` follows it. Rows are added in
/// ascending order, so the last interval is the only one it can follow.
pub fn push_row_interval(intervals: &mut Vec<(i32, i32)>, row: i32) {
    debug_assert!(
        intervals.last().is_none_or(|&(_, end)| end <= row),
        "rows added out of order"
    );
    match intervals.last_mut() {
        Some((_, end)) if *end == row => *end = row + 1,
        _ => intervals.push((row, row + 1)),
    }
}

/// Whether `c` is printable, porting foot's `isc32print` (`iswprint`) without a
/// locale-dependent libc call. foot's `is_valid_utf8_and_printable` applies this
/// per code point to both the window title and the app-id; foot rejects every
/// non-printable code point, not just C0/C1/DEL; Hypothesis maps that to the stable
/// non-printable Unicode general categories: control (Cc), format (Cf - e.g.
/// U+200B ZWSP, ZWJ, U+FEFF BOM, the bidi marks) and the line/paragraph
/// separators (Zl/Zp - U+2028/U+2029). Everything else (letters, marks, numbers,
/// punctuation, symbols and the ordinary space separator) is printable.
/// Surrogates can't be a `char`; unassigned code points are deliberately left
/// printable, since that classification shifts with the Unicode version and
/// rejecting them would not be predictable.
fn char_printable(c: char) -> bool {
    use swash::text::{Category, Codepoint};
    !matches!(
        c.category(),
        Category::Control
            | Category::Format
            | Category::LineSeparator
            | Category::ParagraphSeparator
    )
}

// xterm/X10 mouse-report button-code bits. The low bits hold the button index;
// these higher bits flag a motion event or the button class. `MOUSE_BYTE_OFFSET`
// is then added when the code is serialized so the byte stays printable - it
// happens to equal `MOUSE_MOTION` (both 0x20), but the two play different roles.
const MOUSE_MOTION: i32 = 32; // bit 5: pointer-motion event
const MOUSE_WHEEL: i32 = 64; // bit 6: wheel / buttons 4-7
const MOUSE_EXTRA: i32 = 128; // bit 7: side buttons 8-11
const MOUSE_BYTE_OFFSET: i32 = 32; // added so a report byte is printable (>= ' ')

/// A fixed-size stack buffer for formatting short escape sequences (mouse
/// reports) without heap allocation. Mirrors foot's `char response[128]` +
/// `snprintf` (`terminal.c`). An overflowing fragment is dropped whole (rather
/// than truncated) and returns `Err`, which every call site discards - it never
/// happens for the bounded coordinate/button values here.
struct StackBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackBuf {
    fn new() -> Self {
        Self {
            buf: [0; 64],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        if end > self.buf.len() {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Encode an X button number into the mouse-report button bits.
/// Mirrors `encode_xbutton`.
fn encode_xbutton(x_button: i32) -> Option<i32> {
    match x_button {
        1..=3 => Some(x_button - 1),
        4..=7 => Some(x_button - 4 + MOUSE_WHEEL),
        8..=11 => Some(x_button - 8 + MOUSE_EXTRA),
        _ => None,
    }
}

/// Modifier bits added to a mouse-report button (`shift=4, alt=8, ctrl=16`).
fn mod_bits(mods: Modifiers) -> i32 {
    (if mods.shift { 4 } else { 0 })
        + (if mods.alt { 8 } else { 0 })
        + (if mods.ctrl { 16 } else { 0 })
}

/// Clamp a cursor to a resized grid. A cursor on the old last row sticks to the
/// new last row (so full-screen apps like `less` don't break). From
/// `grid_resize_without_reflow`.
fn clamp_cursor(cursor: &mut Cursor, old_rows: i32, new_rows: i32, new_cols: i32) {
    if cursor.point.row == old_rows - 1 {
        cursor.point.row = new_rows - 1;
    }
    cursor.point.row = min(cursor.point.row, new_rows - 1);
    cursor.point.col = min(cursor.point.col, new_cols - 1);
    cursor.lcf = false;
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
