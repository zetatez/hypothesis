//! X11 backend: a second windowing layer for the same terminal core.
//!
//! The Wayland backend (`window.rs`) and this one share everything below the
//! windowing boundary: [`crate::terminal::Terminal`] does the VT work,
//! [`crate::render`] paints the frame, [`crate::input::Keyboard`] turns the
//! server's xkb keymap into bytes, and [`crate::pty::Pty`] runs the child. What
//! differs is the transport:
//!
//! * an XCB connection and a core X11 window instead of a `wl_surface`;
//! * MIT-SHM `shm_put_image` (falling back to `put_image`) instead of
//!   `wl_shm` buffers;
//! * ICCCM/EWMH properties (`WM_NAME`, `WM_CLASS`, `_NET_WM_NAME`,
//!   `WM_PROTOCOLS`, size hints) instead of xdg-shell;
//! * `SelectionRequest`/`SelectionNotify` instead of `wl_data_device`;
//! * the X server's own keymap through `libxkbcommon-x11`.
//!
//! `main.rs` picks the backend at runtime: `HYPOTHESIS_BACKEND=wayland|x11` wins,
//! otherwise `WAYLAND_DISPLAY` selects Wayland and `DISPLAY` selects X11.
//!
//! Deliberate first-pass limitations versus the Wayland backend, all cosmetic or
//! protocol-optional: no frame-perfect incremental buffer reuse (the frame is a
//! persistent buffer with damage-rect uploads), no pointer-shape protocol (the
//! cursor stays the text I-beam), no DnD, and notifications are best-effort
//! `notify-send` calls without the interactive report/close tracking.

use std::ffi::OsString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ButtonPressEvent, ButtonReleaseEvent, ClientMessageEvent, ConfigureNotifyEvent,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ExposeEvent, FocusInEvent,
    FocusOutEvent, Gcontext, ImageFormat, KeyPressEvent, KeyReleaseEvent, MotionNotifyEvent,
    NotifyMode, PropMode, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;
use xkbcommon::xkb;

use crate::args::{Args, InitialSize, WindowMode};
use crate::defaults::SelectionTarget;
use crate::font::{Font, GlyphView};
use crate::input::{KeyAction, Keyboard};
use crate::keybind::{BINDINGS, Mods};
use crate::notify::{notification_should_show, promote_title_body};
use crate::pty::Pty;
use crate::region::{BoxI, CoalesceScratch, coalesce_rects};
use crate::render;
use crate::terminal::{
    ClipboardOp, Coord, FlashOp, MouseEvent, NotificationOp, ScrollDamage, SelectionKind, Terminal,
    Urgency,
};
use crate::window::{
    BLINK_INTERVAL_MS, CURSOR_BLINK_RATE_MS, FONT_PX_MAX, FONT_PX_MIN, MULTI_CLICK_MS,
    ZOOM_STEP_PX, client_mouse_mods, open_url, sanitize_paste, scroll_multiplier_for,
    scroll_pixels,
};

type BoxError = Box<dyn std::error::Error>;

/// X11 `CurrentTime`: server-side "now" for requests that want no timestamp.
const CURRENT_TIME: Timestamp = 0;

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_PING,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_FULLSCREEN,
        UTF8_STRING,
        TEXT,
        CLIPBOARD,
        PRIMARY,
        TARGETS,
        XSEL_DATA,
        COMPOUND_TEXT,
        INCR,
    }
}

/// `WM_HINTS` flags: the input-focus and initial-state fields below are valid,
/// and the window starts in ICCCM `NormalState`.
const WM_HINT_INPUT: u32 = 1;
const WM_HINT_STATE: u32 = 1 << 1;
const WM_STATE_NORMAL: u32 = 1;

/// How long to wait for a selection owner to answer a transfer before giving
/// up, milliseconds (foot's 2 s clipboard-receive timeout).
const SELECTION_TIMEOUT_MS: i64 = 2000;

/// Max bytes fetched for one clipboard transfer. A selection is human-sized;
/// this only stops a hostile owner from making us allocate without bound.
const CLIPBOARD_MAX: u32 = 16 * 1024 * 1024;

/// X11 button numbers for the wheel.
const WHEEL_UP: u8 = 4;
const WHEEL_DOWN: u8 = 5;
const WHEEL_LEFT: u8 = 6;
const WHEEL_RIGHT: u8 = 7;

fn monotonic_ms() -> i64 {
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

fn argb(color: u32) -> [u8; 4] {
    render::argb_pixel(color)
}

/// Run the terminal on X11. Mirrors [`crate::window::run`]: resolve geometry,
/// load the font, build the terminal and PTY, then hand them to the event loop.
pub fn run(args: &Args) -> Result<u8, BoxError> {
    // Same ordering as the Wayland backend: take SIGCHLD before the child
    // exists, so nothing here races the reaper.
    let sigmask = crate::pty::block_sigchld()?;

    // st resolves point sizes through Xft, which uses the `Xft.dpi` resource;
    // honouring the same DPI is what makes `:size=14` render at the same
    // physical size here. An explicit `:pixelsize=` is never scaled.
    let (conn, screen_num) = XCBConnection::connect(None)?;
    let (font, px) = Font::load_at_dpi(
        &args.font,
        [
            args.font_bold.as_ref(),
            args.font_italic.as_ref(),
            args.font_bold_italic.as_ref(),
        ],
        xft_dpi(&conn, screen_num),
    )?;
    let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
    let (cols, rows) = match args.size {
        InitialSize::Pixels(w, h) => ((w as i32 / cell_w).max(1), (h as i32 / cell_h).max(1)),
        InitialSize::Cells(c, r) => (c as i32, r as i32),
    };

    let mut term = Terminal::new(rows, cols);
    term.set_default_colors(args.foreground, args.background);
    term.set_default_title(args.title.clone());
    term.set_cell_size(cell_w, cell_h);
    term.set_scale(1.0);
    term.set_window_size(cols * cell_w, rows * cell_h);
    term.set_screen_size(cols * cell_w, rows * cell_h);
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

    let mut backend = Backend::new(conn, screen_num, args, font, px, term, pty, cols, rows)?;
    backend.main_loop(&sigmask)
}

/// The DPI Xft resolves point sizes at: the root window's `Xft.dpi` resource,
/// else Xft's own fallback from the screen width in millimetres, else 96. st
/// opens its font through Xft without a DPI override, so this is the value its
/// `:size=` entries see.
fn xft_dpi(conn: &impl Connection, screen_num: usize) -> f32 {
    let root = conn.setup().roots[screen_num].root;
    let resource = conn
        .get_property(
            false,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            65536,
        )
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    if let Some(reply) = resource
        && let Ok(text) = std::str::from_utf8(&reply.value)
        && let Some(dpi) = parse_xft_dpi(text)
    {
        return dpi;
    }
    let screen = &conn.setup().roots[screen_num];
    let (px, mm) = (
        f64::from(screen.width_in_pixels),
        f64::from(screen.width_in_millimeters),
    );
    if mm > 0.0 {
        (px * 25.4 / mm) as f32
    } else {
        96.0
    }
}

/// The `Xft.dpi` entry of a `RESOURCE_MANAGER` string, if it carries a usable
/// one. X resources are line-oriented, whitespace after the colon is optional
/// (`Xft.dpi: 148` and `Xft.dpi:\t148` both occur).
fn parse_xft_dpi(resources: &str) -> Option<f32> {
    resources
        .lines()
        .find_map(|line| line.strip_prefix("Xft.dpi:"))
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|dpi| dpi.is_finite() && *dpi > 0.0)
}

/// Whether to try the GPU renderer. On by default; `HYPOTHESIS_GPU=0`, `off`,
/// `false` or `cpu` keeps the CPU path, and any failure to create a context
/// falls back to it too.
fn gpu_enabled() -> bool {
    !matches!(
        std::env::var("HYPOTHESIS_GPU").ok().as_deref(),
        Some("0" | "off" | "false" | "cpu")
    )
}

/// Pointer state. Mirrors the subset of `window.rs`'s `Pointer` the X11 event
/// model needs: X core motion is absolute, so there is no axis accumulation.
struct Pointer {
    px_x: i32,
    px_y: i32,
    col: i32,
    row: i32,
    /// Left button began a local selection drag.
    selecting: bool,
    press_cell: (i32, i32),
    click_count: u32,
    last_click_ms: i64,
    last_released: u8,
    /// Buttons currently held, in press order, each with whether its press was
    /// forwarded to the client (`send`) and whether the terminal had grabbed the
    /// mouse at the time (`grabbed`). X core motion reports the pointer's total
    /// state, so the first entry - [`Self::primary_button`] - is what a drag
    /// report carries. Mirrors `window.rs`'s `MouseButtonTracker` list.
    buttons: Vec<(u8, bool, bool)>,
}

impl Pointer {
    fn new() -> Self {
        Self {
            px_x: 0,
            px_y: 0,
            col: 0,
            row: 0,
            selecting: false,
            press_cell: (0, 0),
            click_count: 0,
            last_click_ms: 0,
            last_released: 0,
            buttons: Vec::with_capacity(3),
        }
    }

    /// Track a press; a duplicate press for a button already held replaces the
    /// stale entry (the same compositor-bug workaround as the Wayland backend).
    fn press_button(&mut self, button: u8, send: bool, grabbed: bool) {
        if let Some(pos) = self.buttons.iter().position(|b| b.0 == button) {
            self.buttons.remove(pos);
        }
        self.buttons.push((button, send, grabbed));
    }

    /// Remove a released button, returning `(send, grabbed)` for its press.
    fn release_button(&mut self, button: u8) -> Option<(bool, bool)> {
        let pos = self.buttons.iter().position(|b| b.0 == button)?;
        let (_, send, grabbed) = self.buttons.remove(pos);
        Some((send, grabbed))
    }

    fn primary_button(&self) -> u8 {
        self.buttons.first().map_or(0, |b| b.0)
    }

    fn primary_button_send_to_client(&self) -> bool {
        self.buttons.first().is_some_and(|b| b.1)
    }

    fn clear_buttons(&mut self) {
        self.buttons.clear();
    }
}

/// What the in-flight foreign-selection read is for.
enum ReadAction {
    /// Ctrl+Shift+V / Shift+Insert: paste into the terminal.
    Paste,
    /// OSC 52 query: reply with `ESC ] 52 ; src ; <base64>`.
    Osc52 {
        /// Sources still untried after the current one.
        rest: Vec<(bool, u8)>,
        bel: bool,
        default_clipboard: bool,
        /// The `src` character this read answers for.
        src: u8,
    },
}

struct PendingRead {
    primary: bool,
    action: ReadAction,
}

struct ShmState {
    seg: u32,
    addr: *mut u8,
    len: usize,
}

impl Drop for ShmState {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.addr.cast(), self.len) };
    }
}

struct Clock {
    blink_at: Option<i64>,
    cursor_at: Option<i64>,
    flash_at: Option<i64>,
    blink_on: bool,
    cursor_on: bool,
    flash_on: bool,
}

impl Clock {
    fn new() -> Self {
        Self {
            blink_at: None,
            cursor_at: None,
            flash_at: None,
            blink_on: true,
            cursor_on: true,
            flash_on: false,
        }
    }
}

struct Backend {
    /// The EGL/GLES renderer, when one could be created. `None` keeps the CPU
    /// path; the field is declared first so it is dropped before the XCB
    /// connection it draws through.
    gpu: Option<render::GpuRenderer>,
    conn: XCBConnection,
    win: Window,
    gc: Gcontext,
    atoms: Atoms,
    screen_depth: u8,
    root: Window,
    default_app_id: String,
    hold: bool,

    width: i32,
    height: i32,
    cols: i32,
    rows: i32,
    cell_w: i32,
    cell_h: i32,
    margin_x: i32,
    margin_y: i32,

    font: Font,
    base_px: f32,
    default_px: f32,

    term: Terminal,
    pty: Pty,
    framebuffer: Vec<u8>,
    shm: Option<ShmState>,
    shm_checked: bool,
    /// A `shm_put_image` is out whose data the server has not necessarily read
    /// yet. The segment must not be overwritten until it has.
    shm_in_use: bool,

    scratch: render::RenderScratch,
    painted: render::PaintedCells,
    /// The GPU path's persistent glyph lookup cache; the CPU path keeps one per
    /// worker instead.
    view: GlyphView,
    workers: render::Workers,
    scrolls: Vec<ScrollDamage>,
    coalesce: CoalesceScratch,
    damage: Vec<BoxI>,

    out: Vec<u8>,
    out_pos: usize,

    focused: bool,
    running: bool,
    dirty: bool,
    force_full: bool,
    clock: Clock,

    keyboard: Keyboard,
    last_time: Timestamp,
    pointer: Pointer,

    clipboard_text: Option<String>,
    primary_text: Option<String>,
    pending_read: Option<PendingRead>,
    /// Monotonic-ms deadline for the in-flight selection read, so an owner that
    /// never answers cannot wedge every later paste (foot's 2 s receive timer).
    pending_read_deadline: Option<i64>,

    notification_children: Vec<Child>,
}

impl Backend {
    #[allow(clippy::too_many_arguments)]
    fn new(
        conn: XCBConnection,
        screen_num: usize,
        args: &Args,
        font: Font,
        base_px: f32,
        term: Terminal,
        pty: Pty,
        cols: i32,
        rows: i32,
    ) -> Result<Self, BoxError> {
        let atoms = Atoms::new(&conn)?.reply()?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let screen_depth = screen.root_depth;
        let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
        let width = cols * cell_w;
        let height = rows * cell_h;
        let bg = term.colors.bg;

        let win = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let cursor = make_text_cursor(&conn)?;
        let aux = CreateWindowAux::new()
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::PROPERTY_CHANGE,
            )
            .background_pixel(bg)
            .border_pixel(bg)
            .cursor(cursor);
        conn.create_window(
            screen_depth,
            win,
            root,
            0,
            0,
            width as u16,
            height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;

        let default_app_id = args
            .app_id
            .clone()
            .unwrap_or_else(|| crate::window::WINDOW_APP_ID.to_string());
        set_properties(
            &conn,
            win,
            &atoms,
            &args.title,
            &default_app_id,
            args.window_mode,
        )?;
        set_size_hints(&conn, win, cell_w, cell_h)?;

        // The server's keymap, not a guessed evdev map.
        let mut keyboard = Keyboard::new();
        load_xkb_keymap(&conn, &mut keyboard);

        conn.map_window(win)?;
        conn.flush()?;

        let framebuffer = vec![0u8; (width as usize) * (height as usize) * 4];
        let gpu = if gpu_enabled() {
            let xcb = conn.get_raw_xcb_connection();
            match render::GpuRenderer::new_x11(xcb, win, width, height) {
                Ok(gpu) => Some(gpu),
                Err(e) => {
                    eprintln!("hypothesis: GPU renderer unavailable ({e}); using the CPU renderer");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            gpu,
            conn,
            win,
            gc,
            atoms,
            screen_depth,
            root,
            default_app_id,
            hold: args.hold,
            width,
            height,
            cols,
            rows,
            cell_w,
            cell_h,
            margin_x: 0,
            margin_y: 0,
            font,
            base_px,
            // Ctrl+0 restores the size resolved at startup.
            default_px: base_px,
            term,
            pty,
            framebuffer,
            shm: None,
            shm_checked: false,
            shm_in_use: false,
            scratch: render::RenderScratch::default(),
            painted: render::PaintedCells::default(),
            view: GlyphView::new(),
            workers: render::Workers::from_config(),
            scrolls: Vec::new(),
            coalesce: CoalesceScratch::default(),
            damage: Vec::new(),
            out: Vec::new(),
            out_pos: 0,
            focused: false,
            running: true,
            dirty: true,
            force_full: true,
            clock: Clock::new(),
            keyboard,
            last_time: CURRENT_TIME,
            pointer: Pointer::new(),
            clipboard_text: None,
            primary_text: None,
            pending_read: None,
            pending_read_deadline: None,
            notification_children: Vec::new(),
        })
    }

    fn main_loop(&mut self, sigmask: &libc::sigset_t) -> Result<u8, BoxError> {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3);
        while self.running {
            while let Some(event) = self.conn.poll_for_event()? {
                self.handle_event(&event);
            }
            self.drain_terminal();
            self.tick_timers();
            self.reap_notifications();
            if self.dirty {
                self.present();
            }
            if !self.running {
                break;
            }

            fds.clear();
            fds.push(libc::pollfd {
                fd: self.conn.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            if self.pty.live_master().is_some() {
                let fd = self.pty.as_fd().as_raw_fd();
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                if self.out_pos < self.out.len() {
                    fds.push(libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    });
                }
            }
            let timeout = self.poll_timeout();
            let ts = libc::timespec {
                tv_sec: libc::time_t::from(timeout.max(0) / 1000),
                tv_nsec: libc::c_long::from(timeout.max(0) % 1000) * 1_000_000,
            };
            // Wait with SIGCHLD unblocked (the only place it can land; see
            // `pty::block_sigchld`), so a child exiting wakes the loop even when
            // nothing is reading the PTY.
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
            if crate::pty::take_sigchld() && self.pty.try_reap() && !self.hold {
                self.running = false;
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            if rc == 0 {
                continue;
            }
            for pfd in &fds {
                if pfd.revents == 0 {
                    continue;
                }
                if pfd.fd == self.conn.as_raw_fd() {
                    continue; // drained at the top of the next turn
                }
                if pfd.revents & libc::POLLOUT != 0 {
                    self.flush_out();
                }
                if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    self.drain_pty();
                }
            }
        }
        self.destroy_shm();
        let code = self.pty.reap();
        let _ = self.conn.flush();
        Ok(code)
    }

    // --- terminal side effects -------------------------------------------

    fn drain_terminal(&mut self) {
        for _ in 0..std::mem::take(&mut self.term.bells_pending) {
            let _ = self.conn.bell(0);
        }
        if std::mem::take(&mut self.term.blink_reset_pending) {
            self.clock.blink_on = true;
            self.clock.blink_at = None;
        }
        if std::mem::take(&mut self.term.cursor_blink_update_pending) {
            self.cursor_blink_update();
        }
        match self.term.flash_pending.take() {
            Some(FlashOp::Start(ms)) => {
                self.clock.flash_on = true;
                self.clock.flash_at = Some(monotonic_ms() + i64::from(ms));
                self.force_full = true;
                self.dirty = true;
            }
            Some(FlashOp::Cancel) if self.clock.flash_on => {
                self.clock.flash_on = false;
                self.clock.flash_at = None;
                self.force_full = true;
                self.dirty = true;
            }
            Some(FlashOp::Cancel) | None => {}
        }
        if !self.term.reply.is_empty() {
            let mut reply = std::mem::take(&mut self.term.reply);
            self.queue(&reply);
            reply.clear();
            self.term.reply = reply;
        }
        if self.term.title_dirty {
            self.term.title_dirty = false;
            let _ = set_title(&self.conn, self.win, &self.atoms, &self.term.title);
        }
        if !self.term.clipboard.is_empty() {
            self.run_clipboard_ops();
        }
        if !self.term.notification_ops.is_empty() {
            self.run_notification_ops();
        }
    }

    fn tick_timers(&mut self) {
        let now = monotonic_ms();
        if let Some(at) = self.clock.blink_at
            && now >= at
        {
            self.clock.blink_on = !self.clock.blink_on;
            if self.term.dirty_blink_cells() {
                self.dirty = true;
                self.clock.blink_at = Some(now + i64::from(BLINK_INTERVAL_MS));
            } else {
                self.clock.blink_at = None;
            }
        }
        if let Some(at) = self.clock.cursor_at
            && now >= at
        {
            self.clock.cursor_on = !self.clock.cursor_on;
            self.term.dirty_cursor();
            self.dirty = true;
            self.clock.cursor_at = Some(now + i64::from(CURSOR_BLINK_RATE_MS));
        }
        if let Some(at) = self.clock.flash_at
            && now >= at
        {
            self.clock.flash_on = false;
            self.clock.flash_at = None;
            self.force_full = true;
            self.dirty = true;
        }
        if let Some(at) = self.pending_read_deadline
            && now >= at
        {
            // The selection owner never answered: give up so a later paste can
            // try again.
            self.pending_read = None;
            self.pending_read_deadline = None;
        }
    }

    fn poll_timeout(&self) -> i32 {
        let now = monotonic_ms();
        let mut next = i64::MAX;
        for at in [
            self.clock.blink_at,
            self.clock.cursor_at,
            self.clock.flash_at,
            self.pending_read_deadline,
        ]
        .into_iter()
        .flatten()
        {
            next = next.min(at);
        }
        if next == i64::MAX {
            -1
        } else {
            i32::try_from((next - now).max(0)).unwrap_or(0).min(1000)
        }
    }

    fn cursor_blink_update(&mut self) {
        let enable = self.term.cursor_blinks() && self.focused;
        if enable {
            if self.clock.cursor_at.is_none() {
                self.clock.cursor_on = true;
                self.clock.cursor_at = Some(monotonic_ms() + i64::from(CURSOR_BLINK_RATE_MS));
            }
        } else if self.clock.cursor_at.take().is_some() && !self.clock.cursor_on {
            self.clock.cursor_on = true;
            self.dirty = true;
        }
    }

    // --- PTY --------------------------------------------------------------

    fn drain_pty(&mut self) {
        #[allow(clippy::large_stack_arrays)]
        let mut buf = [0u8; 24 * 1024];
        loop {
            match self.pty.read(&mut buf) {
                Ok(0) => {
                    self.pty.close_master();
                    if !self.hold {
                        self.running = false;
                    }
                    return;
                }
                Ok(n) => {
                    self.term.feed(&buf[..n]);
                    self.dirty = true;
                }
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        return;
                    }
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.pty.close_master();
                    if !self.hold {
                        self.running = false;
                    }
                    return;
                }
            }
        }
    }

    fn queue(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.out.extend_from_slice(data);
        self.flush_out();
    }

    fn flush_out(&mut self) {
        let Some(master) = self.pty.live_master() else {
            self.out.clear();
            self.out_pos = 0;
            return;
        };
        while self.out_pos < self.out.len() {
            match crate::pty::write_some(master, &self.out[self.out_pos..]) {
                Ok(0) => break,
                Ok(n) => self.out_pos += n,
                Err(err) => {
                    eprintln!(
                        "hypothesis: PTY write failed, dropping {} byte(s): {err}",
                        self.out.len() - self.out_pos
                    );
                    self.out.clear();
                    self.out_pos = 0;
                    return;
                }
            }
        }
        if self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        } else if self.out_pos > 64 * 1024 {
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
    }

    // --- events -----------------------------------------------------------

    fn handle_event(&mut self, event: &Event) {
        match event {
            Event::Expose(ev) => self.on_expose(ev),
            Event::ConfigureNotify(ev) => self.on_configure(ev),
            Event::KeyPress(ev) => self.on_key_press(ev),
            Event::KeyRelease(ev) => self.on_key_release(ev),
            Event::ButtonPress(ev) => self.on_button_press(ev),
            Event::ButtonRelease(ev) => self.on_button_release(ev),
            Event::MotionNotify(ev) => self.on_motion(ev),
            Event::FocusIn(ev) => self.on_focus_in(ev),
            Event::FocusOut(ev) => self.on_focus_out(ev),
            Event::LeaveNotify(_) => self.on_leave(),
            Event::ClientMessage(ev) => self.on_client_message(ev),
            Event::SelectionRequest(ev) => self.on_selection_request(ev),
            Event::SelectionNotify(ev) => self.on_selection_notify(ev),
            Event::Error(err) => eprintln!("hypothesis: X11 protocol error: {err:?}"),
            _ => {}
        }
    }

    fn on_expose(&mut self, ev: &ExposeEvent) {
        if ev.window == self.win && ev.count == 0 {
            self.force_full = true;
            self.dirty = true;
        }
    }

    fn on_configure(&mut self, ev: &ConfigureNotifyEvent) {
        if ev.window != self.win {
            return;
        }
        let (w, h) = (i32::from(ev.width).max(1), i32::from(ev.height).max(1));
        if (w, h) == (self.width, self.height) {
            return;
        }
        self.resize(w, h);
    }

    fn on_client_message(&mut self, ev: &ClientMessageEvent) {
        if ev.window != self.win || ev.format != 32 {
            return;
        }
        let data = ev.data.as_data32();
        if ev.type_ == self.atoms.WM_PROTOCOLS && data[0] == self.atoms.WM_DELETE_WINDOW {
            self.running = false;
        } else if ev.type_ == self.atoms.WM_PROTOCOLS && data[0] == self.atoms._NET_WM_PING {
            // Answer the WM's liveness check by echoing it to the root window.
            let reply = ClientMessageEvent::new(32, self.root, ev.type_, ev.data);
            let _ = self
                .conn
                .send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT, reply);
        }
    }

    fn on_focus_in(&mut self, ev: &FocusInEvent) {
        // A grab/ungrab focus change (menu popup, WM grab) is not the window
        // gaining the user's keyboard focus.
        if ev.mode != NotifyMode::NORMAL || self.focused {
            return;
        }
        self.focused = true;
        self.term.focus_changed(true);
        self.cursor_blink_update();
        self.dirty = true;
    }

    fn on_focus_out(&mut self, ev: &FocusOutEvent) {
        if ev.mode != NotifyMode::NORMAL || !self.focused {
            return;
        }
        self.focused = false;
        self.keyboard.reset_compose();
        self.term.focus_changed(false);
        self.cursor_blink_update();
        self.dirty = true;
    }

    fn on_leave(&mut self) {
        // X11's implicit pointer grab on a button press keeps delivering motion
        // and the release to this window after the pointer crosses its edge, so
        // a leave with a button still down is not the end of a drag the way a
        // Wayland pointer-leave is. Finish a local selection only when nothing
        // is held; otherwise keep it live so dragging outside the window (the
        // cells clamp to the edge) keeps working.
        if !self.pointer.buttons.is_empty() {
            return;
        }
        if self.pointer.selecting {
            self.pointer.selecting = false;
            self.term.selection_finalize();
            self.commit_selection();
            self.dirty = true;
        }
        self.pointer.clear_buttons();
    }

    fn sync_modifiers(&mut self, state: u16) {
        // X core modifier masks line up with xkb's modifier indices for the
        // canonical Shift/Lock/Control/Mod1..Mod5 slots, so the event state can
        // be handed straight to the xkb state machine. Group lives in bits 13-14.
        const DEPRESSED: u16 = 1 | 4 | 8 | 64 | 128; // Shift, Control, Mod1, Mod4, Mod5
        const LOCKED: u16 = 2 | 16; // CapsLock, NumLock
        let group = u32::from((state >> 13) & 0x3);
        self.keyboard.update_modifiers(
            u32::from(state & DEPRESSED),
            0,
            u32::from(state & LOCKED),
            group,
        );
    }

    fn on_key_press(&mut self, ev: &KeyPressEvent) {
        self.last_time = ev.time;
        self.sync_modifiers(u16::from(ev.state));
        let code = u32::from(ev.detail).saturating_sub(8);
        let modes = self.term.key_modes();
        let action = self.keyboard.key_action(code, modes);
        if let Some(action) = action {
            self.handle_key_action(action);
        }
    }

    fn on_key_release(&mut self, ev: &KeyReleaseEvent) {
        self.last_time = ev.time;
        self.sync_modifiers(u16::from(ev.state));
    }

    fn handle_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::Bytes(seq) => {
                self.queue(seq.as_bytes());
                if self.term.has_selection() {
                    self.term.selection_clear();
                    self.dirty = true;
                }
            }
            KeyAction::Copy => {
                if let Some(text) = self.term.selection_to_text() {
                    self.set_selection(false, Some(text));
                }
            }
            KeyAction::Paste => self.read_for_paste(false),
            KeyAction::PastePrimary => self.read_for_paste(true),
            KeyAction::FontIncrease => self.zoom(ZOOM_STEP_PX),
            KeyAction::FontDecrease => self.zoom(-ZOOM_STEP_PX),
            KeyAction::FontReset => self.font_reset(),
        }
    }

    fn update_pointer(&mut self, x: i32, y: i32) {
        self.pointer.px_x = (x - self.margin_x).max(0);
        self.pointer.px_y = (y - self.margin_y).max(0);
        self.pointer.col = (self.pointer.px_x / self.cell_w).clamp(0, self.cols - 1);
        self.pointer.row = (self.pointer.px_y / self.cell_h).clamp(0, self.rows - 1);
    }

    fn mouse_grabbed(&self) -> bool {
        let override_held = {
            let mods = self.keyboard.mods();
            mods != Mods::NONE && mods.contains(BINDINGS.mouse_override_mod)
        };
        !self.term.mouse_active() || (self.focused && override_held)
    }

    fn mouse_event(&self) -> MouseEvent {
        MouseEvent {
            pos: Coord {
                col: self.pointer.col,
                row: self.pointer.row,
            },
            pos_px: Coord {
                col: self.pointer.px_x,
                row: self.pointer.px_y,
            },
            mods: client_mouse_mods(self.focused, self.keyboard.mods()),
        }
    }

    fn on_button_press(&mut self, ev: &ButtonPressEvent) {
        self.last_time = ev.time;
        let x_button = ev.detail;
        if x_button == 0 || x_button >= 8 {
            return;
        }
        self.sync_modifiers(u16::from(ev.state));
        self.update_pointer(i32::from(ev.event_x), i32::from(ev.event_y));
        if matches!(x_button, WHEEL_UP | WHEEL_DOWN | WHEEL_LEFT | WHEEL_RIGHT) {
            let vertical = matches!(x_button, WHEEL_UP | WHEEL_DOWN);
            let forward = matches!(x_button, WHEEL_UP | WHEEL_LEFT);
            self.handle_scroll(vertical, forward);
            return;
        }

        let mods = self.keyboard.mods();
        let grabbed = self.mouse_grabbed();
        let mouse_mods = mods.without(BINDINGS.mouse_override_mod);
        let mut consumed = false;

        if x_button == 1 {
            let now = monotonic_ms();
            let quick = now.saturating_sub(self.pointer.last_click_ms) <= MULTI_CLICK_MS;
            self.pointer.click_count = if quick && self.pointer.last_released == 1 {
                self.pointer.click_count + 1
            } else {
                1
            };
            self.pointer.last_click_ms = now;
            self.pointer.press_cell = (self.pointer.row, self.pointer.col);

            if grabbed {
                // A grabbed left press is always local - even when the
                // modifier combination names no selection kind - so it never
                // reaches the client.
                consumed = true;
                let kind = if mouse_mods == BINDINGS.block_select_mod
                    && self.pointer.click_count == 1
                {
                    Some((SelectionKind::Block, false))
                } else if mouse_mods == Mods::NONE {
                    Some((self.click_selection_kind(), false))
                } else if mouse_mods == BINDINGS.block_select_mod && self.pointer.click_count >= 2 {
                    Some((SelectionKind::Word, true))
                } else {
                    None
                };
                if let Some((kind, spaces_only)) = kind {
                    self.term.selection_start(
                        self.pointer.row,
                        self.pointer.col,
                        kind,
                        spaces_only,
                    );
                    self.pointer.selecting = true;
                    self.dirty = true;
                }
            }
        } else if grabbed && x_button == 2 && mouse_mods == Mods::NONE {
            consumed = true;
            self.read_for_paste(true);
        } else if grabbed && x_button == 3 {
            if mouse_mods == Mods::NONE {
                consumed = true;
                if self.term.has_selection() {
                    self.term
                        .selection_extend(self.pointer.row, self.pointer.col);
                    self.pointer.selecting = true;
                    self.dirty = true;
                }
            } else if mouse_mods == BINDINGS.block_select_mod && !self.term.has_block_selection() {
                consumed = true;
                if self.term.has_selection() {
                    self.term
                        .selection_extend_char_wise(self.pointer.row, self.pointer.col);
                    self.pointer.selecting = true;
                    self.dirty = true;
                }
            }
        }

        let send = !consumed;
        self.pointer.press_button(x_button, send, grabbed);
        if send && !grabbed {
            let ev = self.mouse_event();
            self.term.mouse_down(i32::from(x_button), ev);
            self.dirty = true;
        }
    }

    fn on_button_release(&mut self, ev: &ButtonReleaseEvent) {
        self.last_time = ev.time;
        let x_button = ev.detail;
        if x_button == 0 || x_button >= 8 {
            return;
        }
        self.sync_modifiers(u16::from(ev.state));
        self.update_pointer(i32::from(ev.event_x), i32::from(ev.event_y));
        if matches!(x_button, WHEEL_UP | WHEEL_DOWN | WHEEL_LEFT | WHEEL_RIGHT) {
            return;
        }
        let Some((send, grabbed)) = self.pointer.release_button(x_button) else {
            return;
        };
        self.pointer.last_released = x_button;
        let link_click = x_button == 1
            && self.keyboard.mods().without(BINDINGS.mouse_override_mod) == BINDINGS.open_url_mod
            && self.pointer.click_count > 0
            && (self.pointer.row, self.pointer.col) == self.pointer.press_cell;
        let uri = if link_click {
            self.term.osc8_uri_at(self.pointer.row, self.pointer.col)
        } else {
            None
        };
        if let Some(uri) = uri {
            open_url(&uri);
            self.term.selection_clear();
            self.pointer.selecting = false;
            self.dirty = true;
        } else if self.pointer.selecting {
            self.pointer.selecting = false;
            self.term.selection_finalize();
            self.commit_selection();
            self.dirty = true;
        } else if send && !grabbed {
            let ev = self.mouse_event();
            self.term.mouse_up(i32::from(x_button), ev);
            self.dirty = true;
        }
    }

    fn on_motion(&mut self, ev: &MotionNotifyEvent) {
        self.last_time = ev.time;
        self.sync_modifiers(u16::from(ev.state));
        let old = (self.pointer.row, self.pointer.col);
        self.update_pointer(i32::from(ev.event_x), i32::from(ev.event_y));
        let changed = old != (self.pointer.row, self.pointer.col);
        if changed {
            self.pointer.click_count = 0;
        }
        if self.pointer.selecting {
            if changed || self.term.selection_end_unset() {
                self.term
                    .selection_update(self.pointer.row, self.pointer.col);
                self.dirty = true;
            }
            return;
        }
        if !changed && !self.term.mouse_pixel_motion() {
            return;
        }
        if self.mouse_grabbed() {
            return;
        }
        let held = self.pointer.primary_button();
        if held != 0 && !self.pointer.primary_button_send_to_client() {
            return;
        }
        let ev = self.mouse_event();
        self.term.mouse_motion(i32::from(held), ev);
    }

    fn handle_scroll(&mut self, vertical: bool, forward: bool) {
        let grabbed = self.mouse_grabbed();
        let mult = scroll_multiplier_for(self.term.alt_screen, grabbed, self.term.alt_scrolling);
        let amount = if vertical {
            mult.round().max(1.0) as i32
        } else {
            1
        };
        let x_button = match (vertical, forward) {
            (true, true) => WHEEL_UP,
            (true, false) => WHEEL_DOWN,
            (false, true) => WHEEL_LEFT,
            (false, false) => WHEEL_RIGHT,
        };
        let mouse_mods = self.keyboard.mods().without(BINDINGS.mouse_override_mod);

        if grabbed {
            self.pointer.click_count = 1;
            if vertical && mouse_mods == Mods::CTRL {
                if forward {
                    self.zoom(ZOOM_STEP_PX);
                } else {
                    self.zoom(-ZOOM_STEP_PX);
                }
            } else if vertical && let Some(seq) = self.term.alt_scroll_keys(forward) {
                for _ in 0..amount {
                    self.queue(seq);
                }
            }
            self.pointer.last_released = x_button;
        } else {
            let ev = self.mouse_event();
            for _ in 0..amount {
                self.term.mouse_down(i32::from(x_button), ev);
            }
            self.term.mouse_up(i32::from(x_button), ev);
            self.dirty = true;
        }
    }

    fn click_selection_kind(&self) -> SelectionKind {
        match self.pointer.click_count {
            1 => SelectionKind::Char,
            2 => SelectionKind::Word,
            3 => SelectionKind::Quote,
            _ => SelectionKind::Line,
        }
    }

    // --- geometry / font --------------------------------------------------

    fn resize(&mut self, width: i32, height: i32) {
        self.width = width.max(1);
        self.height = height.max(1);
        let len = (self.width as usize) * (self.height as usize) * 4;
        self.framebuffer.resize(len, 0);
        self.relayout();
        self.force_full = true;
        self.dirty = true;
    }

    fn relayout(&mut self) {
        self.cell_w = self.font.metrics.cell_width.max(1);
        self.cell_h = self.font.metrics.cell_height.max(1);
        let cols = (self.width / self.cell_w).max(1);
        let rows = (self.height / self.cell_h).max(1);
        self.margin_x = (self.width - cols * self.cell_w) / 2;
        self.margin_y = (self.height - rows * self.cell_h) / 2;
        let grid_changed = cols != self.cols || rows != self.rows;
        self.cols = cols;
        self.rows = rows;
        self.term.set_cell_size(self.cell_w, self.cell_h);
        self.term.set_scale(1.0);
        self.term.set_window_size(self.width, self.height);
        self.term.set_screen_size(self.width, self.height);
        if grid_changed {
            self.term.resize(rows, cols);
            self.pty.set_winsize(
                rows as u16,
                cols as u16,
                self.cell_w as u16,
                self.cell_h as u16,
            );
            self.painted.fit(rows, cols);
        }
        let _ = set_size_hints(&self.conn, self.win, self.cell_w, self.cell_h);
        self.force_full = true;
        self.dirty = true;
    }

    fn zoom(&mut self, delta: f32) {
        let size = (self.base_px + delta).clamp(FONT_PX_MIN, FONT_PX_MAX);
        if size == self.base_px {
            return;
        }
        self.base_px = size;
        self.reload_font();
    }

    fn font_reset(&mut self) {
        if (self.base_px - self.default_px).abs() < f32::EPSILON {
            return;
        }
        self.base_px = self.default_px;
        self.reload_font();
    }

    fn reload_font(&mut self) {
        self.font.set_pixel_size(self.base_px, 1.0);
        self.workers.reclaim();
        self.relayout();
    }

    // --- frame ------------------------------------------------------------

    fn present(&mut self) {
        self.dirty = false;
        if self.width <= 0 || self.height <= 0 {
            return;
        }
        // Kitty images are composited by the CPU path only, so a frame that shows
        // one is painted there in full: the GPU frame never reaches the pixel
        // buffer the CPU compositor writes into, and an incremental CPU frame
        // would start from stale pixels.
        let graphics = self.gpu.is_some() && self.term.gfx_visible();
        if graphics {
            self.force_full = true;
        }
        let full = std::mem::take(&mut self.force_full) | self.term.take_render_full();
        let flash_on = self.clock.flash_on;
        if self.gpu.is_some() && !graphics {
            self.present_gpu(flash_on);
            return;
        }

        self.term.dirty_cursor();
        self.term.selection_dirty_cells();
        self.term.dirty_overflow_neighbors();
        self.painted.fit(self.rows, self.cols);

        self.scrolls.clear();
        self.term.take_scroll_damage_into(&mut self.scrolls);
        if full {
            self.term.mark_all_dirty();
            self.painted.forget();
            let px = argb(if self.term.reverse_video {
                self.term.colors.fg
            } else {
                self.term.colors.bg
            });
            render::fill_rect(
                self.framebuffer.as_chunks_mut::<4>().0,
                self.width,
                BoxI {
                    x1: 0,
                    y1: 0,
                    x2: self.width,
                    y2: self.height,
                },
                px,
            );
        } else {
            for sd in &self.scrolls {
                scroll_pixels(
                    &mut self.framebuffer,
                    self.width,
                    self.height,
                    self.cell_h,
                    self.margin_y,
                    sd,
                );
                self.painted.scroll(sd);
            }
        }

        let painted_blink = render::render(
            &mut self.term,
            &self.font,
            &mut self.framebuffer,
            self.width,
            self.height,
            self.margin_x,
            self.margin_y,
            self.focused,
            self.clock.blink_on,
            self.clock.cursor_on,
            &mut self.scratch,
            &mut self.painted,
            &mut self.workers,
        );
        if flash_on {
            render::flash_overlay(&mut self.framebuffer);
            self.painted.forget();
        }

        if !full {
            for sd in &self.scrolls {
                let region_rows = sd.region.end - sd.region.start;
                if sd.lines >= region_rows {
                    continue;
                }
                let dst_row = if sd.reverse {
                    sd.region.start + sd.lines
                } else {
                    sd.region.start
                };
                let y = self.margin_y + dst_row * self.cell_h;
                let h = (region_rows - sd.lines) * self.cell_h;
                self.scratch.damage.push(BoxI {
                    x1: self.margin_x,
                    y1: y,
                    x2: self.margin_x + self.cols * self.cell_w,
                    y2: y + h,
                });
            }
        }

        if full {
            self.damage.clear();
            self.damage.push(BoxI {
                x1: 0,
                y1: 0,
                x2: self.width,
                y2: self.height,
            });
        } else {
            coalesce_rects(&self.scratch.damage, &mut self.coalesce, &mut self.damage);
        }

        self.upload();
        if painted_blink && self.clock.blink_at.is_none() {
            self.clock.blink_on = true;
            self.clock.blink_at = Some(monotonic_ms() + i64::from(BLINK_INTERVAL_MS));
        }
    }

    /// The GPU frame: clear, emit every cell as instances, then present with a
    /// buffer swap. There is no damage reuse - the swap needs a whole frame
    /// anyway, and `render_full_to` keeps the paint rules identical to the CPU
    /// path.
    fn present_gpu(&mut self, flash_on: bool) {
        self.painted.fit(self.rows, self.cols);
        let bg = if self.term.reverse_video {
            self.term.colors.fg
        } else {
            self.term.colors.bg
        };
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        gpu.begin_frame(self.width, self.height, bg);
        let painted_blink = render::render_full_to(
            &mut self.term,
            &self.font,
            gpu,
            self.margin_x,
            self.margin_y,
            self.focused,
            self.clock.blink_on,
            self.clock.cursor_on,
            &mut self.scratch,
            &mut self.painted,
            &mut self.view,
        );
        if flash_on {
            let (color, alpha) = render::flash_color_alpha();
            gpu.flash(color, alpha);
        }
        gpu.end_frame();
        // Nothing here is drawn on the CPU, so scroll damage must still be
        // drained (the next image frame or fallback must not see it again) and
        // the frame's damage is the whole window.
        self.scrolls.clear();
        self.term.take_scroll_damage_into(&mut self.scrolls);
        self.scrolls.clear();
        self.damage.clear();
        self.damage.push(BoxI {
            x1: 0,
            y1: 0,
            x2: self.width,
            y2: self.height,
        });
        if painted_blink && self.clock.blink_at.is_none() {
            self.clock.blink_on = true;
            self.clock.blink_at = Some(monotonic_ms() + i64::from(BLINK_INTERVAL_MS));
        }
    }

    fn ensure_shm(&mut self) {
        // Escape hatch: `HYPOTHESIS_X11_NO_SHM=1` forces the plain PutImage path, for
        // servers where the shared-memory path misbehaves.
        if std::env::var_os("HYPOTHESIS_X11_NO_SHM").is_some() {
            return;
        }
        if !self.shm_checked {
            self.shm_checked = true;
            let ok = self
                .conn
                .extension_information(shm::X11_EXTENSION_NAME)
                .ok()
                .flatten()
                .is_some()
                && self
                    .conn
                    .shm_query_version()
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.major_version >= 1);
            if !ok {
                return;
            }
        }
        let len = self.framebuffer.len();
        if self.shm.as_ref().is_some_and(|s| s.len >= len) {
            return;
        }
        self.destroy_shm();
        self.shm = make_shm(&self.conn, len);
    }

    fn upload(&mut self) {
        self.ensure_shm();
        let Some((seg, addr)) = self.shm.as_ref().map(|s| (s.seg, s.addr)) else {
            // No MIT-SHM: one PutImage of the whole buffer. Correct, just a
            // socket copy instead of a shared mapping. A frame with no damage
            // has nothing to upload.
            if !self.damage.is_empty() {
                let _ = self.conn.put_image(
                    ImageFormat::Z_PIXMAP,
                    self.win,
                    self.gc,
                    self.width as u16,
                    self.height as u16,
                    0,
                    0,
                    0,
                    self.screen_depth,
                    &self.framebuffer,
                );
                let _ = self.conn.flush();
            }
            return;
        };
        if self.damage.is_empty() {
            return;
        }
        // The server reads PutImage data out of the segment asynchronously. A
        // round trip (the reply request forces everything before it to be
        // processed) guarantees the previous frame has been consumed before this
        // one overwrites it. The segment mirrors the whole framebuffer, so the
        // sub-rectangle is selected with `src_x`/`src_y` and `offset` stays 0 -
        // adding the rectangle's own offset as well would double-count it.
        if self.shm_in_use {
            if let Ok(cookie) = self.conn.get_input_focus() {
                let _ = cookie.reply();
            }
            self.shm_in_use = false;
        }
        let stride = self.width as usize * 4;
        for r in &self.damage {
            let (x, y) = (r.x1.max(0), r.y1.max(0));
            let (w, h) = (r.x2.min(self.width) - x, r.y2.min(self.height) - y);
            if w <= 0 || h <= 0 {
                continue;
            }
            let offset = y as usize * stride + x as usize * 4;
            let row_bytes = w as usize * 4;
            unsafe {
                let src = self.framebuffer.as_ptr();
                for row in 0..h as usize {
                    std::ptr::copy_nonoverlapping(
                        src.add(offset + row * stride),
                        addr.add(offset + row * stride),
                        row_bytes,
                    );
                }
            }
            let _ = self.conn.shm_put_image(
                self.win,
                self.gc,
                self.width as u16,
                self.height as u16,
                x as u16,
                y as u16,
                w as u16,
                h as u16,
                x as i16,
                y as i16,
                self.screen_depth,
                u8::from(ImageFormat::Z_PIXMAP),
                false,
                seg,
                0,
            );
        }
        self.shm_in_use = true;
        let _ = self.conn.flush();
    }

    fn destroy_shm(&mut self) {
        if let Some(shm) = self.shm.take() {
            let _ = self.conn.shm_detach(shm.seg);
            drop(shm);
        }
        self.shm_in_use = false;
    }

    // --- clipboard --------------------------------------------------------

    fn selection_atom(&self, primary: bool) -> Atom {
        if primary {
            self.atoms.PRIMARY
        } else {
            self.atoms.CLIPBOARD
        }
    }

    fn owned_text(&self, primary: bool) -> Option<&str> {
        if primary {
            self.primary_text.as_deref()
        } else {
            self.clipboard_text.as_deref()
        }
    }

    fn set_selection(&mut self, primary: bool, text: Option<String>) {
        let owner = if text.is_some() {
            self.win
        } else {
            x11rb::NONE
        };
        let selection = self.selection_atom(primary);
        let _ = self
            .conn
            .set_selection_owner(owner, selection, CURRENT_TIME);
        if primary {
            self.primary_text = text;
        } else {
            self.clipboard_text = text;
        }
        let _ = self.conn.flush();
    }

    fn run_clipboard_ops(&mut self) {
        for op in std::mem::take(&mut self.term.clipboard) {
            if !self.focused {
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
                    text,
                } => {
                    if clipboard {
                        self.set_selection(false, text.clone());
                    }
                    if primary {
                        self.set_selection(true, text);
                    }
                }
                ClipboardOp::Query {
                    sources,
                    default_clipboard,
                    bel,
                } => self.osc52_step(sources, bel, default_clipboard),
            }
        }
    }

    fn commit_selection(&mut self) {
        let Some(text) = self.term.selection_to_text() else {
            return;
        };
        match crate::defaults::resolve()
            .selection_target
            .unwrap_or(SelectionTarget::Primary)
        {
            SelectionTarget::None => {}
            SelectionTarget::Primary => self.set_selection(true, Some(text)),
            SelectionTarget::Clipboard => self.set_selection(false, Some(text)),
            SelectionTarget::Both => {
                self.set_selection(false, Some(text.clone()));
                self.set_selection(true, Some(text));
            }
        }
    }

    fn osc52_step(&mut self, mut rest: Vec<(bool, u8)>, bel: bool, default_clipboard: bool) {
        while !rest.is_empty() {
            let (primary, src) = rest.remove(0);
            if let Some(text) = self.owned_text(primary) {
                if text.is_empty() {
                    continue;
                }
                let data = text.as_bytes().to_vec();
                self.osc52_reply(src, bel, &data);
                return;
            }
            self.pending_read_deadline = Some(monotonic_ms() + SELECTION_TIMEOUT_MS);
            self.pending_read = Some(PendingRead {
                primary,
                action: ReadAction::Osc52 {
                    rest,
                    bel,
                    default_clipboard,
                    src,
                },
            });
            self.request_selection(primary);
            return;
        }
        if default_clipboard {
            self.osc52_reply(b'c', bel, b"");
        }
    }

    fn osc52_reply(&mut self, src: u8, bel: bool, data: &[u8]) {
        let encoded = base64::encode(data);
        let mut reply = Vec::with_capacity(encoded.len() + 10);
        reply.extend_from_slice(b"\x1b]52;");
        reply.push(src);
        reply.push(b';');
        reply.extend_from_slice(&encoded);
        if bel {
            reply.push(0x07);
        } else {
            reply.extend_from_slice(b"\x1b\\");
        }
        self.queue(&reply);
    }

    fn request_selection(&self, primary: bool) {
        let selection = self.selection_atom(primary);
        let _ = self.conn.convert_selection(
            self.win,
            selection,
            self.atoms.UTF8_STRING,
            self.atoms.XSEL_DATA,
            self.last_time,
        );
        let _ = self.conn.flush();
    }

    fn read_for_paste(&mut self, primary: bool) {
        if self.pending_read.is_some() {
            return;
        }
        if let Some(text) = self.owned_text(primary) {
            if !text.is_empty() {
                let data = text.as_bytes().to_vec();
                self.paste_bytes(&data);
            }
            return;
        }
        self.pending_read_deadline = Some(monotonic_ms() + SELECTION_TIMEOUT_MS);
        self.pending_read = Some(PendingRead {
            primary,
            action: ReadAction::Paste,
        });
        self.request_selection(primary);
    }

    fn paste_bytes(&mut self, data: &[u8]) {
        let bracketed = self.term.bracketed_paste;
        let sanitized = sanitize_paste(data, bracketed);
        if bracketed {
            self.queue(b"\x1b[200~");
        }
        self.queue(&sanitized);
        if bracketed {
            self.queue(b"\x1b[201~");
        }
    }

    fn on_selection_request(&self, ev: &SelectionRequestEvent) {
        let text = if ev.selection == self.atoms.CLIPBOARD {
            self.clipboard_text.clone()
        } else if ev.selection == self.atoms.PRIMARY {
            self.primary_text.clone()
        } else {
            None
        };
        let property = if ev.property == AtomEnum::NONE.into() {
            ev.target
        } else {
            ev.property
        };
        let mut ok = true;
        if ev.target == self.atoms.TARGETS {
            let targets = [
                self.atoms.TARGETS,
                self.atoms.UTF8_STRING,
                AtomEnum::STRING.into(),
                self.atoms.TEXT,
                self.atoms.COMPOUND_TEXT,
            ];
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                ev.requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            );
        } else if ev.target == self.atoms.UTF8_STRING
            || ev.target == AtomEnum::STRING.into()
            || ev.target == self.atoms.TEXT
        {
            match text {
                Some(text) if !text.is_empty() => {
                    // `STRING`/`TEXT` are Latin-1 on the wire; UTF-8 characters
                    // outside it become `?` rather than producing a property
                    // whose declared type lies about its encoding.
                    let (kind, data) = if ev.target == self.atoms.UTF8_STRING {
                        (self.atoms.UTF8_STRING, text.as_bytes().to_vec())
                    } else {
                        (AtomEnum::STRING.into(), to_latin1(&text))
                    };
                    let _ = self.conn.change_property8(
                        PropMode::REPLACE,
                        ev.requestor,
                        property,
                        kind,
                        &data,
                    );
                }
                _ => ok = false,
            }
        } else {
            ok = false;
        }
        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: ev.time,
            requestor: ev.requestor,
            selection: ev.selection,
            target: ev.target,
            property: if ok { property } else { AtomEnum::NONE.into() },
        };
        let _ = self
            .conn
            .send_event(false, ev.requestor, EventMask::NO_EVENT, notify);
        let _ = self.conn.flush();
    }

    fn on_selection_notify(&mut self, ev: &SelectionNotifyEvent) {
        let Some(pending) = self.pending_read.take() else {
            return;
        };
        self.pending_read_deadline = None;
        if ev.selection != self.selection_atom(pending.primary) {
            self.pending_read = Some(pending);
            return;
        }
        let data = if ev.property == AtomEnum::NONE.into() {
            None
        } else {
            self.conn
                .get_property(
                    true,
                    self.win,
                    ev.property,
                    AtomEnum::ANY,
                    0,
                    CLIPBOARD_MAX / 4,
                )
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| {
                    // An `INCR` (incremental) reply is a transfer protocol this
                    // backend does not implement; treat it as no data rather than
                    // pasting the marker itself. Only text types are accepted.
                    let latin1 =
                        r.type_ == u32::from(AtomEnum::STRING) || r.type_ == self.atoms.TEXT;
                    let text_like = latin1
                        || r.type_ == self.atoms.UTF8_STRING
                        || r.type_ == self.atoms.COMPOUND_TEXT;
                    if !text_like || r.value.is_empty() {
                        return None;
                    }
                    Some(if latin1 {
                        latin1_to_utf8(&r.value)
                    } else {
                        r.value
                    })
                })
        };
        match pending.action {
            ReadAction::Paste => {
                if let Some(data) = data {
                    self.paste_bytes(&data);
                }
            }
            ReadAction::Osc52 {
                rest,
                bel,
                default_clipboard,
                src,
            } => {
                if let Some(data) = data {
                    self.osc52_reply(src, bel, &data);
                } else {
                    self.osc52_step(rest, bel, default_clipboard);
                }
            }
        }
    }

    // --- notifications ----------------------------------------------------

    fn run_notification_ops(&mut self) {
        for op in std::mem::take(&mut self.term.notification_ops) {
            match op {
                NotificationOp::Show(note) => {
                    if !notification_should_show(note.when, self.focused, true) {
                        continue;
                    }
                    let (title, body) = promote_title_body(&note);
                    let mut cmd = Command::new("notify-send");
                    cmd.arg("--app-name")
                        .arg(note.app_id.as_deref().unwrap_or(&self.default_app_id));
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
                    if note.mute {
                        cmd.arg("--hint").arg("BOOLEAN:suppress-sound:true");
                    } else if let Some(sound) = &note.sound {
                        cmd.arg("--hint").arg(format!("STRING:sound-name:{sound}"));
                    }
                    cmd.arg(title);
                    if let Some(body) = body {
                        cmd.arg(body);
                    }
                    cmd.stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    match cmd.spawn() {
                        Ok(child) => self.notification_children.push(child),
                        Err(err) => eprintln!("hypothesis: notify-send failed: {err}"),
                    }
                }
                NotificationOp::QueryAlive { id } => {
                    // This backend does not track interactive helpers, so it
                    // answers with the empty live list rather than lying.
                    let reply = format!("\x1b]99;i={id}:p=alive;\x1b\\");
                    self.queue(reply.as_bytes());
                }
                NotificationOp::Close { .. }
                | NotificationOp::CacheIcon { .. }
                | NotificationOp::Reset => {}
            }
        }
    }

    fn reap_notifications(&mut self) {
        self.notification_children
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
    }
}

/// Open the cursor font and build the text I-beam cursor.
fn make_text_cursor(conn: &XCBConnection) -> Result<x11rb::protocol::xproto::Cursor, BoxError> {
    let font = conn.generate_id()?;
    conn.open_font(font, b"cursor")?;
    let cursor = conn.generate_id()?;
    // XC_xterm (152), with the mask at 153.
    conn.create_glyph_cursor(
        cursor, font, font, 152, 153, 0, 0, 0, 0xffff, 0xffff, 0xffff,
    )?;
    conn.close_font(font)?;
    Ok(cursor)
}

/// Compile the X server's keymap through libxkbcommon-x11. Falls back to an
/// empty state (no bytes for ordinary keys) when the server lacks XKB, rather
/// than inventing a US map.
fn load_xkb_keymap(conn: &XCBConnection, keyboard: &mut Keyboard) {
    let mut major = 0u16;
    let mut minor = 0u16;
    let mut base_event = 0u8;
    let mut base_error = 0u8;
    let ok = xkb::x11::setup_xkb_extension(
        conn,
        xkb::x11::MIN_MAJOR_XKB_VERSION,
        xkb::x11::MIN_MINOR_XKB_VERSION,
        xkb::x11::SetupXkbExtensionFlags::NoFlags,
        &mut major,
        &mut minor,
        &mut base_event,
        &mut base_error,
    );
    if !ok {
        return;
    }
    let device = xkb::x11::get_core_keyboard_device_id(conn);
    if device < 0 {
        return;
    }
    let keymap = xkb::x11::keymap_new_from_device(
        keyboard.context(),
        conn,
        device,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    );
    if keymap.get_raw_ptr().is_null() {
        return;
    }
    keyboard.set_keymap(&keymap);
}

fn set_title(
    conn: &XCBConnection,
    win: Window,
    atoms: &Atoms,
    title: &str,
) -> Result<(), BoxError> {
    let bytes = title.as_bytes();
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        bytes,
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        bytes,
    )?;
    Ok(())
}

fn set_properties(
    conn: &XCBConnection,
    win: Window,
    atoms: &Atoms,
    title: &str,
    app_id: &str,
    mode: WindowMode,
) -> Result<(), BoxError> {
    set_title(conn, win, atoms, title)?;
    let class = format!("{app_id}\0{app_id}\0");
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        class.as_bytes(),
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.WM_PROTOCOLS,
        AtomEnum::ATOM,
        &[atoms.WM_DELETE_WINDOW, atoms._NET_WM_PING],
    )?;
    // `WM_HINTS`: the window accepts input focus (ICCCM 4.1.7), and starts in
    // NormalState. Without `input`, a WM following the "globally active" rules
    // would never focus the terminal.
    conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_HINTS,
        AtomEnum::WM_HINTS,
        &[
            WM_HINT_INPUT | WM_HINT_STATE,
            1,
            WM_STATE_NORMAL,
            0,
            0,
            0,
            0,
            0,
            0,
        ],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_PID,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_WINDOW_TYPE,
        AtomEnum::ATOM,
        &[atoms._NET_WM_WINDOW_TYPE_NORMAL],
    )?;
    let state: &[Atom] = match mode {
        WindowMode::Normal => &[],
        WindowMode::Maximized => &[
            atoms._NET_WM_STATE_MAXIMIZED_VERT,
            atoms._NET_WM_STATE_MAXIMIZED_HORZ,
        ],
        WindowMode::Fullscreen => &[atoms._NET_WM_STATE_FULLSCREEN],
    };
    if !state.is_empty() {
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            state,
        )?;
    }
    let name = std::env::var_os("HOSTNAME")
        .or_else(|| std::env::var_os("HOST"))
        .unwrap_or_else(|| OsString::from("localhost"));
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLIENT_MACHINE,
        AtomEnum::STRING,
        name.to_string_lossy().as_bytes(),
    )?;
    Ok(())
}

/// Tell the WM the window grows in whole cells, so a resize lands on a cell
/// boundary instead of leaving a sliver the renderer would have to centre.
fn set_size_hints(
    conn: &XCBConnection,
    win: Window,
    cell_w: i32,
    cell_h: i32,
) -> Result<(), BoxError> {
    let hints = x11rb::properties::WmSizeHints {
        min_size: Some((cell_w, cell_h)),
        size_increment: Some((cell_w, cell_h)),
        base_size: Some((0, 0)),
        ..Default::default()
    };
    hints.set_normal_hints(conn, win)?;
    Ok(())
}

fn make_shm(conn: &XCBConnection, len: usize) -> Option<ShmState> {
    if len == 0 {
        return None;
    }
    let fd = unsafe { libc::memfd_create(c"hypothesis-x11-shm".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        return None;
    }
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if addr == libc::MAP_FAILED {
        return None;
    }
    let seg = conn.generate_id().ok()?;
    conn.shm_attach_fd(seg, owned, false).ok()?;
    Some(ShmState {
        seg,
        addr: addr.cast(),
        len,
    })
}

/// Convert text to Latin-1 bytes (ICCCM `STRING`), replacing every character
/// outside 0..=0xFF with `?`.
fn to_latin1(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

/// Decode Latin-1 (ICCCM `STRING`/`TEXT`) into UTF-8 for the terminal.
fn latin1_to_utf8(data: &[u8]) -> Vec<u8> {
    data.iter()
        .flat_map(|&b| char::from(b).to_string().into_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_xft_dpi;

    #[test]
    fn xft_dpi_resource_parsing() {
        // The spaced form xrdb writes, tabs, and a value among other resources.
        assert_eq!(parse_xft_dpi("Xft.dpi:\t148"), Some(148.0));
        assert_eq!(parse_xft_dpi("Xft.dpi: 148"), Some(148.0));
        assert_eq!(
            parse_xft_dpi("Xft.antialias:\t1\nXft.dpi:\t96\nXft.hinting:\t1"),
            Some(96.0)
        );
        // Missing, malformed, non-finite and non-positive values are ignored, so
        // the screen's physical fallback applies.
        assert_eq!(parse_xft_dpi("Xft.antialias:\t1\n"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: abc"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: inf"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: -148"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: 0"), None);
    }
}
