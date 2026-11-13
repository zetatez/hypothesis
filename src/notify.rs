// SPDX-License-Identifier: MIT

//! Desktop-notification plumbing: the supervised `notify-send` helper and the
//! pieces around it that need nothing from the window.
//!
//! foot spawns a `notify-send`-style helper per notification and reads its
//! stdout for the daemon id and any triggered action (`notify.c`). ST/RS does
//! the same, and this module holds the half of that with no `State` in it: the
//! helper record and its stdout protocol parser, the icon-cache record and the
//! temp file behind it, and the show path's two decisions about a notification
//! before it is handed to the helper - whether to raise it at all, and how to
//! fill a mandatory summary from a body-only one.
//!
//! Driving it - deciding when to spawn, routing an activation back to the
//! client, raising the window - stays in `window`, which is where the terminal,
//! the layout and the Wayland objects it needs all live.

use crate::terminal::{Notification, NotifyWhen};
use std::borrow::Cow;
use std::path::PathBuf;

/// Max entries in the OSC 99 icon cache (foot's `notification_icons[32]`). Oldest
/// evicted FIFO when full; each raw-data entry owns a temp file.
pub const NOTIFICATION_ICON_CACHE_MAX: usize = 32;

/// A notification helper process we're supervising (one of foot's
/// `active_notifications`). Spawned by `window`'s `show_notification`; its
/// stdout is polled for the daemon id + triggered action, and when the helper
/// exits (which it does when the notification closes) `finalize_notification`
/// there routes the result.
pub struct ActiveNotification {
    /// OSC 99 `i=` id (`None` for OSC 9/777) - matches `--replace-id`, `p=close`
    /// and the `p=alive` reply.
    pub id: Option<String>,
    /// The `notify-send --wait` child, collected by the SIGCHLD pass.
    pub child: std::process::Child,
    /// Child stdout, read incrementally from the poll loop.
    pub stdout: std::process::ChildStdout,
    /// What `poll` last reported for `stdout`, handed over as soon as it
    /// returns and cleared by the drain that acts on it. It travels with the
    /// entry rather than being read back out of the `pollfd` array by position,
    /// because the array is built before a reset can free every record and a
    /// shown notification can append one.
    pub revents: libc::c_short,
    /// Set once `stdout` reached EOF (the helper closed the pipe / is exiting);
    /// further reads are skipped while we wait for `try_wait` to reap the child.
    pub eof: bool,
    /// Accumulated, not-yet-parsed stdout bytes (foot's `stdout_data`).
    pub stdout_buf: Vec<u8>,
    /// Daemon-assigned id from `--print-id` (foot's `external_id`); 0 = unknown.
    pub external_id: u32,
    /// Whether the user activated (clicked) the notification.
    pub activated: bool,
    /// Which custom button (1-indexed) was activated; 0 = the default/body click.
    pub activated_button: u32,
    /// XDG activation token from the daemon, used to raise the window on click.
    pub xdg_token: Option<String>,
    /// Number of custom buttons, to range-check a bare-integer action line.
    pub button_count: u32,
    /// Raise our window when activated (`a=focus`).
    pub focus: bool,
    /// Report activation back to the client on click (`a=report`).
    pub report_activated: bool,
    /// Report close back to the client when dismissed (`c=1`).
    pub report_closed: bool,
    /// The icon it was shown with, held only so a one-off temp file (raw
    /// `p=icon` data, no cache id) unlinks when the notification closes - hence
    /// `allow(dead_code)`.
    #[allow(dead_code)]
    pub icon: Option<IconArg>,
}

impl ActiveNotification {
    /// Parse newly-buffered helper stdout line-by-line (foot's `consume_stdout`).
    /// With `eof`, a trailing line without a newline is also parsed.
    pub fn consume_stdout(&mut self, eof: bool) {
        // Parse slices of the buffer with it taken out of `self`, so each line
        // can update the protocol fields in place (foot terminates the line
        // with a NUL and parses it where it sits) without copying it first.
        let mut buf = std::mem::take(&mut self.stdout_buf);
        let mut consumed = 0;
        while consumed < buf.len() {
            let rest = &buf[consumed..];
            let (len, has_nl) = match rest.iter().position(|&b| b == b'\n') {
                Some(nl) => (nl, true),
                None if eof => (rest.len(), false),
                None => break, // wait for the rest of the line
            };
            self.parse_line(&rest[..len]);
            consumed += len + has_nl as usize;
        }
        buf.drain(..consumed);
        self.stdout_buf = buf;
    }

    /// Interpret one line of helper stdout (foot's per-line `consume_stdout`
    /// logic): the daemon id (`123` / `id=123`), a triggered action (`default` /
    /// `action=default` / `action=N` / a bare button number) or `xdgtoken=...`.
    fn parse_line(&mut self, line: &[u8]) {
        let digits = |b: &[u8]| !b.is_empty() && b.iter().all(u8::is_ascii_digit);
        let to_u32 = |b: &[u8]| {
            std::str::from_utf8(b)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
        };

        // Daemon-assigned id: bare digits (only before we have one), or "id=N".
        if self.external_id == 0
            && digits(line)
            && let Some(n) = to_u32(line)
        {
            self.external_id = n;
            return;
        }
        if let Some(rest) = line.strip_prefix(b"id=")
            && digits(rest)
            && let Some(n) = to_u32(rest)
        {
            self.external_id = n;
            return;
        }
        // The default action (body click).
        if line == b"default" || line == b"action=default" {
            self.activated = true;
            return;
        }
        // "action=<n>" custom action.
        if let Some(rest) = line.strip_prefix(b"action=") {
            self.activated = true;
            if let Some(n) = to_u32(rest) {
                self.activated_button = n;
            }
            return;
        }
        // A bare button number printed after the id, within the action range.
        if self.external_id > 0
            && digits(line)
            && let Some(n) = to_u32(line)
            && n > 0
            && n <= self.button_count
        {
            self.activated = true;
            self.activated_button = n;
            return;
        }
        // XDG activation token, used to raise the window on activation.
        if let Some(rest) = line.strip_prefix(b"xdgtoken=") {
            self.xdg_token = Some(String::from_utf8_lossy(rest).into_owned());
        }
    }
}

/// An OSC 99 icon-cache entry (one of foot's `notification_icons`): a `g=` id
/// and the icon it resolves to.
pub struct NotifIcon {
    pub id: String,
    pub icon: IconArg,
}

/// A notification icon as `notify-send` is handed it (`--hint image-path:`),
/// split by whether its holder has anything to clean up.
pub enum IconArg {
    /// A value the daemon resolves on its own: a symbolic/themed name (`n=`),
    /// or the `file://` URI of a cache entry's file (`g=`), which the cache
    /// keeps owning.
    Named(String),
    /// Raw `p=icon` bytes written to a temp file the holder owns; the daemon
    /// opens it by `file://` path.
    Owned(TempIconFile),
}

impl IconArg {
    /// An owned icon from raw `p=icon` bytes: `None` when `data` is empty or the
    /// write failed.
    pub fn from_data(data: &[u8]) -> Option<Self> {
        if data.is_empty() {
            return None;
        }
        TempIconFile::write(data).map(Self::Owned)
    }

    /// The `image-path` value: the name as given, or the owned file's URI.
    pub fn arg(&self) -> Cow<'_, str> {
        match self {
            Self::Named(name) => Cow::Borrowed(name),
            Self::Owned(tmp) => Cow::Owned(tmp.uri()),
        }
    }
}

/// A temp file holding raw notification icon bytes, unlinked when its owner
/// drops it: the `ActiveNotification` on close, the `NotifIcon` on eviction or
/// replacement, or `State` at exit (foot unlinks in `notify_free` and
/// `notify_icon_free`). The daemon opens the icon by path, so no descriptor is
/// kept for it once written (foot holds its `mkostemp` fd for the file's life
/// and never reads it).
pub struct TempIconFile {
    path: PathBuf,
}

impl TempIconFile {
    /// Write opaque notification icon bytes to a fresh temp file (foot's
    /// `write_icon_file`). The bytes are never decoded - the notification
    /// daemon renders them. `None` on any I/O error.
    pub fn write(data: &[u8]) -> Option<Self> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};

        // A per-process counter keeps names unique without a temp-file crate or
        // RNG; `create_new` (O_EXCL) guards against collision/symlink races
        // regardless.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/st-rs-notification-icon-{pid}-{seq}"));
            // 0600: keep the image private, as foot's `mkostemp` does; the
            // default 0666-before-umask (commonly 0644) leaks the icon to other
            // users.
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            };
            // Own the file from here so a failed write unlinks it on the way out.
            let icon = Self { path };
            return file.write_all(data).is_ok().then_some(icon);
        }
        None
    }

    /// The `file://` URI `notify-send` is handed for the icon.
    pub fn uri(&self) -> String {
        format!("file://{}", self.path.display())
    }
}

impl Drop for TempIconFile {
    fn drop(&mut self) {
        // The daemon or a tmp cleaner may have removed it already; nothing to do
        // about a failure here either way.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The `(summary, body)` to hand `notify-send` for a notification. notify-send's
/// summary is mandatory, so a body-only notification (an OSC 99 `p=body` with no
/// `p=title`) promotes its body to the summary and shows no body; a titled
/// notification passes through unchanged. Mirrors foot's `notify_notify`
/// (notify.c). OSC 9/777 always carry a title, so the promotion only
/// affects OSC 99.
pub fn promote_title_body(note: &Notification) -> (&str, Option<&str>) {
    if note.title.is_empty() {
        (note.body.as_deref().unwrap_or(""), None)
    } else {
        (note.title.as_str(), note.body.as_deref())
    }
}

/// Whether a notification passes OSC 99 `o=` gating. `visible` is true while the
/// Wayland surface overlaps at least one output, matching foot's distinct
/// invisible condition instead of folding it into keyboard focus.
pub fn notification_should_show(when: NotifyWhen, focused: bool, visible: bool) -> bool {
    match when {
        // foot's notify_notify gate with the default inhibit_when_focused=true
        // suppresses while focused regardless of `o=`, so `always` raises a
        // notification only when unfocused -- the same as `unfocused`.
        NotifyWhen::Always | NotifyWhen::Unfocused => !focused,
        // ST/RS honours `o=invisible` literally via surface visibility; foot's
        // gate is focus-only, so this is more precise than foot.
        NotifyWhen::Invisible => !visible,
    }
}

#[cfg(test)]
#[path = "notify_tests.rs"]
mod tests;
