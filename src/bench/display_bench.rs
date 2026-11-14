//! Display benchmarks: what a frame costs to compose, measured without a
//! compositor.
//!
//! Each workload is a list of byte batches, one per frame. A batch is fed to the
//! terminal and the frame is composed by `compose_frame` into retained memfd
//! pools, the path `present` takes less the Wayland requests: the scroll replay,
//! the damage reconcile, the cell paint, the SHM window moves and the hole punch
//! behind them are all included.
//!
//! What this leaves out is the compositor's pacing. A running terminal folds
//! every read that arrives within its debounce timers and frame callback into
//! one frame, so timing a flood of output mostly measures the parser; here
//! every batch is a frame, so the frame is what gets measured.
//!
//! `#[ignore]`d - the numbers are the point, and they need a release build:
//!
//! ```sh
//! make bench
//! ```
//!
//! Settings are read from the environment, each with a default:
//!
//! - `HYPOTHESIS_BENCH_GRIDS`: grids as `COLSxROWS`, each optionally `@SCALE`, an
//!   integer output scale, which multiplies the font size as it does a window's
//!   (a fractional scale takes the viewport path, which this does not model); comma
//!   separated (`80x24,200x50,202x48@2`, the last a 3840x2160 display at 2x,
//!   with the usual 19x45 px cell at 32 px).
//! - `HYPOTHESIS_BENCH_WORKERS`: render thread counts, comma separated, where
//!   `default` is what the configuration gives (`0,default`).
//! - `HYPOTHESIS_BENCH_BUFFERS`: buffers in rotation, comma separated (`1`). One is a
//!   compositor that releases each buffer before the next frame, so the frame
//!   reuses it in place. Two is one that holds on to the last frame, so each
//!   target is restored rect-wise from it (age 1), and three or more restore the
//!   whole frame.
//! - `HYPOTHESIS_BENCH_WORKLOADS`: workload names, comma separated (all of them).
//! - `HYPOTHESIS_BENCH_FRAMES`: frames per case (`200`).
//! - `HYPOTHESIS_BENCH_FONT_PX`: logical font size in pixels (`16`, a 10x23 px cell
//!   with the usual monospace fonts at 1x).
//! - `HYPOTHESIS_BENCH_PACE_US`: an untimed sleep after each frame (`0`). A running
//!   terminal composes at most once a refresh, so its render threads are asleep
//!   and its caches cooler when a frame starts than back-to-back frames leave
//!   them; `16667` paces frames as 60 Hz does.
//! - `HYPOTHESIS_BENCH_FILE`: a byte stream replayed as one more workload (`file`),
//!   cut into frames of `HYPOTHESIS_BENCH_CHUNK` bytes (`65536`), e.g. a `script(1)`
//!   capture of an editor session.
//!
//! Each case runs its frames twice on one terminal. The first pass rasterizes
//! every glyph and cluster the workload shows, and its mean is the `cold`
//! column; the rest of the columns are the second pass, the steady state, where
//! the glyph caches hold all of them. Without the split a workload that keeps
//! meeting new clusters (`random-writes` repeats ZWJ, skin-tone modifiers and
//! regional indicators) measures colour emoji rasterization and little else.
//! The screen is cleared between the two, so the second pass draws over a blank
//! screen rather than the first pass's frames.
//!
//! The `pixels` column is a checksum of the frame each case ends on. A change
//! that is meant to leave the output alone, an optimization, has to leave it
//! alone; it is also the same for every thread and buffer count of a workload,
//! since the frame must not depend on how it was painted.
//!
//! The `kinstr` column counts the user-space instructions the frame retired on
//! the calling thread (`perf_event_open`). It moves far less between runs than
//! time does, but sees only the calling thread, so it is left empty for cases
//! with render threads. Time comparisons between two builds need both run back
//! to back in one session, which `make bench_compare` does.

use std::io::Write as _;
use std::time::{Duration, Instant};

use super::*;

/// A grid size, in cells, and the output scale it is shown at, in 1/120ths
/// (`Layout::scale_120`).
#[derive(Clone, Copy)]
struct Grid {
    cols: i32,
    rows: i32,
    scale_120: i32,
}

/// splitmix64. The workloads have to be the same bytes on every run and on both
/// sides of a comparison, and a seeded generator this small gives that without
/// a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `0..n`.
    fn below(&mut self, n: i32) -> i32 {
        debug_assert!(n > 0);
        (((self.next() >> 32) * n as u64) >> 32) as i32
    }

    /// True one time in `n`.
    fn one_in(&mut self, n: i32) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as i32) as usize]
    }
}

/// Append formatted bytes.
fn put(out: &mut Vec<u8>, args: std::fmt::Arguments<'_>) {
    out.write_fmt(args).expect("a `Vec` never refuses a write");
}

fn push_char(out: &mut Vec<u8>, c: char) {
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
}

/// A printable ASCII character, space included.
fn ascii(rng: &mut Rng) -> u8 {
    b' ' + rng.below(95) as u8
}

/// Ink's `eraseLines`: the cursor's line and `lines` above it, from the bottom
/// up, leaving the cursor at the top of them.
fn erase_lines(out: &mut Vec<u8>, lines: i32) {
    for _ in 0..lines {
        out.extend_from_slice(b"\x1b[2K\x1b[1A");
    }
    out.extend_from_slice(b"\x1b[2K\x1b[G");
}

/// An Ink UI's status line: frame `index` of `spinner`, then the seconds gone
/// at ten frames a second.
fn put_spinner(out: &mut Vec<u8>, spinner: &[char], index: usize) {
    put(
        out,
        format_args!(
            "\x1b[38;5;208m{}\x1b[m Thinking... ({}s)\r\n",
            spinner[index % spinner.len()],
            index / 10
        ),
    );
}

/// A line of log-like output, at most `max` cells: lowercase words, the odd one
/// coloured.
fn push_line(out: &mut Vec<u8>, rng: &mut Rng, max: i32) {
    let len = 1 + rng.below(max);
    let mut col = 0;
    while col < len {
        let word = (1 + rng.below(10)).min(len - col);
        let colour = rng.one_in(8);
        if colour {
            put(out, format_args!("\x1b[{}m", 31 + rng.below(6)));
        }
        for _ in 0..word {
            out.push(b'a' + rng.below(26) as u8);
        }
        if colour {
            out.extend_from_slice(b"\x1b[m");
        }
        col += word;
        if col < len {
            out.push(b' ');
            col += 1;
        }
    }
}

/// A workload: the bytes to feed ahead of each frame, generated from the frame's
/// index (so a workload can switch modes on its first frame).
struct Workload {
    name: &'static str,
    frame: fn(&mut Rng, Grid, usize, &mut Vec<u8>),
}

const WORKLOADS: &[Workload] = &[
    Workload {
        name: "sparse",
        frame: sparse,
    },
    Workload {
        name: "scroll-line",
        frame: scroll_line,
    },
    Workload {
        name: "scroll-page",
        frame: scroll_page,
    },
    Workload {
        name: "redraw",
        frame: redraw,
    },
    Workload {
        name: "random-writes",
        frame: random_writes,
    },
    Workload {
        name: "unicode",
        frame: unicode,
    },
    Workload {
        name: "rewrite",
        frame: rewrite,
    },
    Workload {
        name: "ink-overflow",
        frame: ink_overflow,
    },
    Workload {
        name: "ink-footer",
        frame: ink_footer,
    },
    Workload {
        name: "scroll-redraw",
        frame: scroll_redraw,
    },
];

/// A few short writes at random places: typing, a clock, a status line. What a
/// frame costs before it paints much at all.
fn sparse(rng: &mut Rng, g: Grid, _: usize, out: &mut Vec<u8>) {
    let writes = 1 + rng.below(4);
    for _ in 0..writes {
        let (row, col) = (rng.below(g.rows), rng.below(g.cols));
        put(out, format_args!("\x1b[{};{}H", row + 1, col + 1));
        let len = (1 + rng.below(8)).min(g.cols - col);
        for _ in 0..len {
            out.push(ascii(rng));
        }
    }
}

/// One line of output a frame at the bottom of the screen: a log being followed,
/// a slow build. Every frame scrolls the whole screen by one row, the SHM window
/// move, and paints the row that scrolled in.
fn scroll_line(rng: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    if index == 0 {
        put(out, format_args!("\x1b[{};1H", g.rows));
    }
    push_line(out, rng, g.cols);
    out.extend_from_slice(b"\r\n");
}

/// A screen and a half of output a frame: `cat` of a large file, where every
/// frame shows rows the last one never did, so every row is repainted.
fn scroll_page(rng: &mut Rng, g: Grid, _: usize, out: &mut Vec<u8>) {
    for _ in 0..g.rows * 3 / 2 {
        push_line(out, rng, g.cols);
        out.extend_from_slice(b"\r\n");
    }
}

/// Every cell rewritten in runs of 256-colour text, some on a coloured
/// background: a full-screen application redrawing (an editor, `htop`).
fn redraw(rng: &mut Rng, g: Grid, _: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[H");
    for row in 0..g.rows {
        // No newline after the last row, which would scroll.
        if row > 0 {
            out.extend_from_slice(b"\r\n");
        }
        let mut col = 0;
        while col < g.cols {
            let run = (1 + rng.below(12)).min(g.cols - col);
            put(out, format_args!("\x1b[38;5;{}", rng.below(256)));
            if rng.one_in(4) {
                put(out, format_args!(";48;5;{}m", rng.below(256)));
            } else {
                out.extend_from_slice(b";49m");
            }
            for _ in 0..run {
                out.push(ascii(rng));
            }
            col += run;
        }
    }
    out.extend_from_slice(b"\x1b[m");
}

/// foot's `generate-alt-random-writes.py`, the workload foot's PGO build is
/// trained on, with the options `pgo/options` passes it (less sixel): runs of
/// one character at random places, in random colours and attributes, with the
/// odd scroll of a random region. Ported rather than read from a file the
/// script wrote, so the bytes are fixed by the seed here and need no Python.
fn random_writes(rng: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    /// The script's alphabet, character by character - the emoji sequence in it
    /// is picked from one code point at a time, as Python's `random.choice` over
    /// a string does.
    const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRTSTUVWXYZ0123456789 \
        \u{f6}\u{e4}\u{e5} \u{1f468}\u{1f469}\u{1f9d2}\u{1f469}\u{1f3fd}\u{200d}\u{1f52c}\
        \u{1f1f8}\u{1f1ea}";
    /// Writes per frame: about the cells of a screen, so the frame paints most
    /// of it, as a frame does while the script floods the terminal.
    const WRITES: usize = 256;

    if index == 0 {
        out.extend_from_slice(b"\x1b[?1049h");
    }
    let alphabet: Vec<char> = ALPHABET.chars().collect();
    for _ in 0..WRITES {
        if rng.one_in(256) {
            out.extend_from_slice(b"\x1b[m");
            if rng.one_in(256) {
                let (top, bottom) = (rng.below(3), rng.below(3));
                put(out, format_args!("\x1b[{top};{}r", g.rows - bottom));
            }
            let lines = rng.below(g.rows - 1);
            let reverse = rng.one_in(2);
            if !reverse && rng.one_in(2) {
                put(out, format_args!("\x1b[{};{}H", g.rows, g.cols));
                out.resize(out.len() + lines as usize, b'\n');
            } else {
                let dir = if reverse { 'T' } else { 'S' };
                put(out, format_args!("\x1b[{}{dir}", lines + 1));
            }
            continue;
        }

        let (row, col) = (rng.below(g.rows), rng.below(g.cols));
        let c = rng.pick(&alphabet);
        let repeat = rng.below(g.cols - col + 1);
        put(out, format_args!("\x1b[{};{}H", row + 1, col + 1));

        // None, regular, bright, 256-colour, RGB: every variant the options enable.
        match rng.below(5) {
            0 => {}
            v @ (1 | 2) => {
                let base = if rng.one_in(2) { 40 } else { 30 };
                let bright = if v == 2 { 60 } else { 0 };
                put(out, format_args!("\x1b[{}m", base + bright + rng.below(8)));
            }
            3 => {
                let base = if rng.one_in(2) { 48 } else { 38 };
                let idx = rng.below(256);
                if rng.one_in(2) {
                    put(out, format_args!("\x1b[{base};5;{idx}m"));
                } else {
                    put(out, format_args!("\x1b[{base}:5:{idx}m"));
                }
            }
            _ => {
                let base = if rng.one_in(2) { 48 } else { 38 };
                let (r, g, b) = (rng.below(256), rng.below(256), rng.below(256));
                if rng.one_in(2) {
                    put(out, format_args!("\x1b[{base};2;{r};{g};{b}m"));
                } else {
                    put(out, format_args!("\x1b[{base}:2::{r}:{g}:{b}m"));
                }
            }
        }
        for attr in [b"\x1b[1m", b"\x1b[3m", b"\x1b[4m"] {
            if rng.one_in(5) {
                out.extend_from_slice(attr);
            }
        }
        for _ in 0..repeat {
            push_char(out, c);
        }
        if rng.one_in(2) {
            out.extend_from_slice(rng.pick(&[&b"\x1b[m"[..], b"\x1b[39m", b"\x1b[49m"]));
        }
    }
}

/// A program built on Ink redrawing its UI, as Claude Code draws its prompt and
/// status: each frame erases the UI's lines and writes them again
/// (`log-update`), the same text but for a spinner and a timer. Nearly every
/// cell it writes already shows what it is written with.
fn rewrite(_: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    /// Ink's `dots` spinner.
    const SPINNER: [char; 10] = [
        '\u{280b}', '\u{2819}', '\u{2839}', '\u{2838}', '\u{283c}', '\u{2834}', '\u{2826}',
        '\u{2827}', '\u{2807}', '\u{280f}',
    ];
    // The bottom half of the screen, with the cursor left on the line below it,
    // where the newline ending the UI puts it.
    let lines = g.rows / 2;
    if index == 0 {
        put(out, format_args!("\x1b[{};1H", g.rows - lines));
    } else {
        // That line and the UI's, from the bottom up.
        erase_lines(out, lines);
    }
    // The same text every frame, from a generator of its own.
    let mut text = Rng(0x494e_4b00);
    for _ in 1..lines {
        push_line(out, &mut text, g.cols);
        out.extend_from_slice(b"\r\n");
    }
    put_spinner(out, &SPINNER, index);
}

/// `rewrite` with a UI taller than the screen: erasing its lines stops at the
/// top, and writing them all again scrolls by what does not fit, every frame,
/// to show the same rows as the last frame did. Every cell is dirty and the
/// frame scrolled, though what the screen shows stays where it was.
fn ink_overflow(_: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    let lines = g.rows + g.rows / 4;
    if index > 0 {
        erase_lines(out, lines);
    }
    let mut text = Rng(0x494e_4b00);
    for _ in 1..lines {
        push_line(out, &mut text, g.cols);
        out.extend_from_slice(b"\r\n");
    }
    put_spinner(out, &['|', '/', '-', '\\'], index);
}

/// `ink-overflow` with the changing line above static ones, as Claude Code
/// draws its spinner over its input box and footer: the rows below a line
/// written anew have to be found left alone too.
fn ink_footer(_: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    // Ink's `Box` with a round border, the width of the screen, and a line of
    // shortcuts under it.
    const FOOTER_LINES: i32 = 4;
    let lines = g.rows + g.rows / 4;
    if index > 0 {
        erase_lines(out, lines);
    }
    let mut text = Rng(0x494e_4b00);
    for _ in 1..lines - FOOTER_LINES {
        push_line(out, &mut text, g.cols);
        out.extend_from_slice(b"\r\n");
    }
    put_spinner(out, &['|', '/', '-', '\\'], index);
    for (left, prompt, fill, right) in [
        ('\u{256d}', "", '\u{2500}', '\u{256e}'),
        ('\u{2502}', " > ", ' ', '\u{2502}'),
        ('\u{2570}', "", '\u{2500}', '\u{256f}'),
    ] {
        push_char(out, left);
        out.extend_from_slice(prompt.as_bytes());
        for _ in 0..g.cols - 2 - prompt.len() as i32 {
            push_char(out, fill);
        }
        push_char(out, right);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"  ? for shortcuts\r\n");
}

/// A line scrolled in at the bottom, then every row written again from the top:
/// a pager or log view that redraws whole. What the screen shows moves up a
/// row with the scroll.
fn scroll_redraw(_: &mut Rng, g: Grid, index: usize, out: &mut Vec<u8>) {
    put(out, format_args!("\x1b[{};1H\r\n\x1b[H", g.rows));
    for row in 0..g.rows {
        if row > 0 {
            out.extend_from_slice(b"\r\n");
        }
        // Each line's text from its own number, so it reads the same each time.
        let mut text = Rng(0x5352_0000 + (index + row as usize) as u64);
        push_line(out, &mut text, g.cols);
        out.extend_from_slice(b"\x1b[K");
    }
}

/// Every cell rewritten with CJK ideographs from a working set of two thousand,
/// with the odd colour emoji and combining cluster among them: the glyph caches,
/// the fallback faces and the double-width blits.
fn unicode(rng: &mut Rng, g: Grid, _: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[H");
    for row in 0..g.rows {
        if row > 0 {
            out.extend_from_slice(b"\r\n");
        }
        let mut col = 0;
        while col < g.cols {
            if g.cols - col < 2 || rng.one_in(16) {
                // A one-cell cluster no precomposed character replaces.
                out.push(b'a' + rng.below(26) as u8);
                push_char(out, '\u{332}');
                col += 1;
            } else {
                let code = if rng.one_in(16) {
                    0x1_f600 + rng.below(80)
                } else {
                    0x4e00 + rng.below(2000)
                };
                push_char(out, char::from_u32(code as u32).unwrap());
                col += 2;
            }
        }
    }
}

/// Generate a workload's frames, the same bytes every time.
fn generate(workload: &Workload, grid: Grid, count: usize) -> Vec<Vec<u8>> {
    let mut rng = Rng(0x5354_5253);
    (0..count)
        .map(|index| {
            let mut out = Vec::new();
            (workload.frame)(&mut rng, grid, index, &mut out);
            out
        })
        .collect()
}

/// `perf_event_attr` up to `PERF_ATTR_SIZE_VER0`, the oldest layout, which every
/// kernel accepts.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    /// The bit-field word: `exclude_kernel` is bit 5 and `exclude_hv` bit 6 in
    /// little-endian bit order.
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

/// A counter of the user-space instructions the calling thread retires.
struct InstrCounter(OwnedFd);

impl InstrCounter {
    /// `None` where the kernel will not count: no PMU (a VM), or a
    /// `perf_event_paranoid` above 2.
    fn open() -> Option<Self> {
        const PERF_TYPE_HARDWARE: u32 = 0;
        const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
        const PERF_FLAG_FD_CLOEXEC: libc::c_long = 8;
        // The bit-field word is laid out as `flags` describes on little-endian
        // targets only.
        if cfg!(target_endian = "big") {
            return None;
        }
        let attr = PerfEventAttr {
            kind: PERF_TYPE_HARDWARE,
            size: size_of::<PerfEventAttr>() as u32,
            config: PERF_COUNT_HW_INSTRUCTIONS,
            flags: (1 << 5) | (1 << 6),
            ..PerfEventAttr::default()
        };
        // The calling thread (pid 0) on whatever CPU it runs on (-1), no group.
        let (pid, cpu, group): (libc::c_long, libc::c_long, libc::c_long) = (0, -1, -1);
        // SAFETY: `attr` is a `perf_event_attr` of the size it states, and lives
        // across the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &raw const attr,
                pid,
                cpu,
                group,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: a fresh descriptor, owned by nothing else.
        Some(Self(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    fn read(&self) -> u64 {
        let mut count = 0u64;
        // SAFETY: reads at most `size_of::<u64>()` bytes into `count`.
        let n = unsafe {
            libc::read(
                self.0.as_raw_fd(),
                (&raw mut count).cast(),
                size_of::<u64>(),
            )
        };
        debug_assert_eq!(n, size_of::<u64>() as isize);
        count
    }
}

/// The retained buffers frames are composed into, each reused when the frame
/// after the one it last held comes round: the pool's reuse as `present` sees
/// it, with the compositor's release timing fixed by how many there are.
struct Rotation {
    pixels: Vec<Pixels>,
    /// What each buffer's last frame painted (`PoolBuffer::dirty`).
    dirty: Vec<Vec<BoxI>>,
    /// Frames since each buffer held the last presented one; fresh ones are as
    /// old as can be (`PoolBuffer::age`).
    age: Vec<u32>,
    last: Option<usize>,
}

impl Rotation {
    fn new(count: usize, len: usize) -> Self {
        Self {
            pixels: (0..count)
                .map(|_| Pixels::map_scrollable(len).expect("map a buffer pool"))
                .collect(),
            dirty: vec![Vec::new(); count],
            age: vec![u32::MAX; count],
            last: None,
        }
    }

    /// Compose the terminal's state as `present` does, returning the pixels the
    /// frame damaged.
    #[allow(clippy::too_many_arguments)]
    fn compose(
        &mut self,
        term: &mut Terminal,
        font: &Font,
        geom: FrameGeom,
        render_scratch: &mut render::RenderScratch,
        painted: &mut render::PaintedCells,
        render_workers: &mut render::Workers,
        present_scratch: &mut PresentScratch,
    ) -> u64 {
        // Focused, both blink phases visible, no flash.
        let phase = FramePhase {
            focused: true,
            blink_on: true,
            cursor_blink_on: true,
            flash_on: false,
        };
        let cur = self.last.map_or(0, |last| (last + 1) % self.pixels.len());
        let (restore, out_dirty) = match self.last {
            None => (Restore::None, &mut self.dirty[cur]),
            Some(_) if self.age[cur] == 0 => (Restore::InPlace, &mut self.dirty[cur]),
            Some(last) => {
                let [out_dirty, dirty] = self.dirty.get_disjoint_mut([cur, last]).unwrap();
                let pixels = self.pixels[last].as_slice();
                let restore = if self.age[cur] == 1 {
                    Restore::Rects { pixels, dirty }
                } else {
                    Restore::Whole { pixels }
                };
                (restore, out_dirty)
            }
        };
        let buf = &self.pixels[cur];
        let mut target = Target {
            // SAFETY: nothing else reads or writes this pool while the frame is
            // composed: the restore source, if any, is another buffer's.
            pool: unsafe { buf.pool_as_mut_slice() },
            offset: buf.offset,
            len: buf.len,
        };
        compose_frame(
            term,
            font,
            geom,
            false,
            restore,
            &mut target,
            out_dirty,
            phase,
            render_scratch,
            painted,
            render_workers,
            present_scratch,
        );
        let damage = out_dirty
            .iter()
            .map(|b| ((b.x2 - b.x1) * (b.y2 - b.y1)) as u64)
            .sum();

        // What `Presenter::instantiate_offset` does with a window the frame
        // moved, less the protocol: release the pages it left behind.
        let offset = target.offset;
        if offset != buf.offset {
            let (start, len) = vacated_range(buf.offset, offset, buf.len);
            buf.pool.punch_hole(start, len);
            self.pixels[cur] = buf.at_offset(offset);
        }
        for (i, age) in self.age.iter_mut().enumerate() {
            *age = if i == cur { 0 } else { age.saturating_add(1) };
        }
        self.last = Some(cur);
        damage
    }

    /// A checksum of the last presented frame (FNV-1a over 8-byte words).
    fn checksum(&self) -> u64 {
        const PRIME: u64 = 0x100_0000_01b3;
        let Some(last) = self.last else {
            return 0;
        };
        let (words, rest) = self.pixels[last].as_slice().as_chunks::<8>();
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for word in words {
            hash = (hash ^ u64::from_le_bytes(*word)).wrapping_mul(PRIME);
        }
        for &byte in rest {
            hash = (hash ^ byte as u64).wrapping_mul(PRIME);
        }
        hash
    }
}

/// What a case is run against, besides its workload.
#[derive(Clone, Copy)]
struct Case {
    grid: Grid,
    /// Render threads, `None` for what the configuration gives.
    workers: Option<usize>,
    buffers: usize,
}

/// What a case measured: the first pass's mean frame time, and the rest per
/// frame of the second.
struct Measured {
    workers: usize,
    cold_us: f64,
    feed_us: Vec<f64>,
    frame_us: Vec<f64>,
    damage_px: u64,
    buffer_px: u64,
    /// A checksum of the frame the case ended on.
    pixels: u64,
    /// Instructions over every timed frame, single-threaded cases only.
    instr: Option<u64>,
}

/// Feed and compose `frames` twice over, the second pass with every glyph
/// already rasterized.
fn run_case(case: Case, font: &mut Font, frames: &[Vec<u8>], pace: Duration) -> Measured {
    let Grid { cols, rows, .. } = case.grid;
    font.set_grid_cells((rows * cols) as usize);
    let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
    let geom = FrameGeom {
        width: cols * cell_w,
        height: rows * cell_h,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x: 0,
        margin_y: 0,
    };
    let mut term = Terminal::new(rows, cols);
    let mut workers = case
        .workers
        .map_or_else(render::Workers::from_config, render::Workers::new);
    let mut render_scratch = render::RenderScratch::default();
    let mut painted = render::PaintedCells::default();
    let mut present_scratch = PresentScratch::default();
    render_scratch.resize(rows, cols);
    present_scratch.resize(rows, cols);
    let mut rotation = Rotation::new(case.buffers, (geom.width * geom.height * 4) as usize);
    let counter = (workers.count() == 0).then(InstrCounter::open).flatten();

    let mut m = Measured {
        workers: workers.count(),
        cold_us: 0.0,
        feed_us: Vec::with_capacity(frames.len()),
        frame_us: Vec::with_capacity(frames.len()),
        damage_px: 0,
        buffer_px: (geom.width * geom.height) as u64,
        pixels: 0,
        instr: counter.as_ref().map(|_| 0),
    };
    for (index, batch) in frames.iter().chain(frames).enumerate() {
        // The second pass starts on a cleared screen, untimed. Its bytes are the
        // first pass's, and left on what the first pass drew they would land on
        // cells already showing them, which a frame rightly leaves alone - a
        // workload writing a few cells a frame would then time next to nothing.
        if index == frames.len() {
            term.feed(b"\x1b[m\x1b[H\x1b[2J");
            rotation.compose(
                &mut term,
                font,
                geom,
                &mut render_scratch,
                &mut painted,
                &mut workers,
                &mut present_scratch,
            );
            term.reply.clear();
        }
        let t_feed = Instant::now();
        term.feed(batch);
        let instr = counter.as_ref().map(InstrCounter::read);
        let t_frame = Instant::now();
        let damage = rotation.compose(
            &mut term,
            font,
            geom,
            &mut render_scratch,
            &mut painted,
            &mut workers,
            &mut present_scratch,
        );
        let t_end = Instant::now();
        let instr = counter.as_ref().zip(instr).map(|(c, i)| c.read() - i);
        // The replies `present`'s loop would write to the PTY.
        term.reply.clear();
        if index < frames.len() {
            m.cold_us += (t_end - t_frame).as_secs_f64() * 1e6 / frames.len() as f64;
        } else {
            m.feed_us.push((t_frame - t_feed).as_secs_f64() * 1e6);
            m.frame_us.push((t_end - t_frame).as_secs_f64() * 1e6);
            m.damage_px += damage;
            m.instr = m.instr.zip(instr).map(|(sum, i)| sum + i);
        }
        if !pace.is_zero() {
            std::thread::sleep(pace);
        }
    }
    m.pixels = rotation.checksum();
    m
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

/// The value `p` of the way up `values` once sorted.
fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// Parse a comma separated list from the environment.
fn env_list<T>(name: &str, default: &str, parse: impl Fn(&str) -> T) -> Vec<T> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_owned())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse)
        .collect()
}

fn env_num<T: std::str::FromStr>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok()?;
    Some(
        value
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{name}: not a number: {value}")),
    )
}

/// The environment's settings (see the module documentation).
struct Settings {
    grids: Vec<Grid>,
    workers: Vec<Option<usize>>,
    buffers: Vec<usize>,
    workloads: Vec<&'static Workload>,
    frames: usize,
    pace: Duration,
    /// The bytes of `HYPOTHESIS_BENCH_FILE`, already cut into frames.
    file: Option<Vec<Vec<u8>>>,
    font_px: Option<f32>,
}

impl Settings {
    fn from_env() -> Self {
        let names = env_list("HYPOTHESIS_BENCH_WORKLOADS", "", str::to_owned);
        let chunk = env_num("HYPOTHESIS_BENCH_CHUNK")
            .unwrap_or(65536_usize)
            .max(1);
        Self {
            grids: env_list("HYPOTHESIS_BENCH_GRIDS", "80x24,200x50,202x48@2", |s| {
                let (dims, scale) = s.split_once('@').unwrap_or((s, "1"));
                let (cols, rows, scale) = dims
                    .split_once('x')
                    .and_then(|(c, r)| {
                        Some((c.parse().ok()?, r.parse().ok()?, scale.parse().ok()?))
                    })
                    .filter(|&(c, r, k): &(i32, i32, i32)| c > 0 && r > 1 && k > 0)
                    .unwrap_or_else(|| {
                        panic!("HYPOTHESIS_BENCH_GRIDS: not COLSxROWS[@SCALE]: {s}")
                    });
                Grid {
                    cols,
                    rows,
                    scale_120: scale * SCALE_UNIT,
                }
            }),
            workers: env_list("HYPOTHESIS_BENCH_WORKERS", "0,default", |s| {
                (s != "default").then(|| s.parse().expect("HYPOTHESIS_BENCH_WORKERS: not a count"))
            }),
            buffers: env_list("HYPOTHESIS_BENCH_BUFFERS", "1", |s| {
                s.parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .expect("HYPOTHESIS_BENCH_BUFFERS: not a count above zero")
            }),
            workloads: WORKLOADS
                .iter()
                .filter(|w| names.is_empty() || names.iter().any(|n| n == w.name))
                .collect(),
            frames: env_num("HYPOTHESIS_BENCH_FRAMES")
                .unwrap_or(200_usize)
                .max(1),
            pace: Duration::from_micros(env_num("HYPOTHESIS_BENCH_PACE_US").unwrap_or(0)),
            file: std::env::var("HYPOTHESIS_BENCH_FILE").ok().map(|path| {
                let bytes = std::fs::read(&path)
                    .unwrap_or_else(|e| panic!("HYPOTHESIS_BENCH_FILE: {path}: {e}"));
                assert!(!bytes.is_empty(), "HYPOTHESIS_BENCH_FILE: {path}: empty");
                bytes.chunks(chunk).map(<[u8]>::to_vec).collect()
            }),
            font_px: env_num("HYPOTHESIS_BENCH_FONT_PX"),
        }
    }
}

/// Print one case's line: its label, then the mean feed time, the first pass's
/// mean frame time, the mean frame time, its median and 99th percentile, the
/// instructions a frame, the share of the buffer a frame damaged and the
/// checksum of the last frame.
fn report(label: &str, m: &Measured) {
    let timed = m.frame_us.len() as f64;
    let kinstr = m.instr.map_or_else(
        || "-".to_owned(),
        |i| format!("{:.1}", i as f64 / timed / 1e3),
    );
    let damage = m.damage_px as f64 / timed / m.buffer_px as f64 * 100.0;
    println!(
        "{label:<34} {:>8.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {kinstr:>9} {damage:>6.1}% {:08x}",
        mean(&m.feed_us),
        m.cold_us,
        mean(&m.frame_us),
        percentile(&m.frame_us, 0.5),
        percentile(&m.frame_us, 0.99),
        m.pixels as u32,
    );
}

#[test]
#[ignore = "measurement: what a frame costs, printed rather than asserted"]
fn display_frames() {
    let settings = Settings::from_env();
    // The family the binary loads given no arguments.
    let spec = crate::args::Args::default().font;
    let font_px = settings.font_px.unwrap_or(16.0);
    // At the device size and scale `reload_font` gives a window at this scale.
    let load = |scale_120: i32| {
        let scale = scale_120 as f32 / SCALE_UNIT as f32;
        let device_px = font_px * scale;
        let mut font = Font::load(&spec, device_px).ok()?;
        font.set_pixel_size(device_px, scale);
        Some(font)
    };
    if load(SCALE_UNIT).is_none() {
        println!("skip: no usable font");
        return;
    }

    println!(
        "{font_px} px font; {} frames a case, run twice; times in microseconds a frame",
        settings.frames
    );
    println!(
        "{:<34} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7} {:>8}",
        "case", "feed", "cold", "frame", "p50", "p99", "kinstr", "damage", "pixels"
    );
    for &grid in &settings.grids {
        let Grid {
            cols,
            rows,
            scale_120,
        } = grid;
        let scale = scale_120 / SCALE_UNIT;
        let metrics = load(scale_120)
            .expect("the font loaded once already")
            .metrics;
        let (cell_w, cell_h) = (metrics.cell_width, metrics.cell_height);
        println!(
            "# {cols}x{rows} cells at {scale}x: {cell_w}x{cell_h} px cells, a {}x{} px buffer",
            cols * cell_w,
            rows * cell_h
        );
        // The scale is in the label only where it is not 1x.
        let size = if scale == 1 {
            format!("{cols}x{rows}")
        } else {
            format!("{cols}x{rows}@{scale}")
        };
        let mut sets: Vec<(&str, Vec<Vec<u8>>)> = settings
            .workloads
            .iter()
            .map(|w| (w.name, generate(w, grid, settings.frames)))
            .collect();
        if let Some(chunks) = &settings.file {
            sets.push(("file", chunks.clone()));
        }
        for (name, batches) in &sets {
            for &workers in &settings.workers {
                for &buffers in &settings.buffers {
                    let case = Case {
                        grid,
                        workers,
                        buffers,
                    };
                    // A fresh font a case, so the first pass starts with cold
                    // glyph caches.
                    let mut font = load(scale_120).expect("the font loaded once already");
                    let m = run_case(case, &mut font, batches, settings.pace);
                    report(&format!("{size}/w{}/b{buffers}/{name}", m.workers), &m);
                }
            }
        }
    }
}
