//! OSC (Operating System Command) dispatch.
//!
//! Ported from foot's `osc.c`, trimmed to the commands in Hypothesis's scope:
//! window title (0/2), dynamic colours (4, 10/11/12, 104/110/111/112, including
//! the `?` queries), clipboard (OSC 52, set/query), **OSC-8 hyperlinks**
//! (8, set/clear the link pen) and **desktop notifications** (9 / 777 `notify`
//! plus the full 99 (kitty) protocol - buttons, activation/close reporting,
//! `p=close`/`p=alive`, `--replace-id` and icon caching, all driven from
//! `window.rs`). PWD and a few others stay out of scope.

use super::{
    AsciiPrinterBits, ClipboardOp, ColorSource, FlashOp, KittyBuilder, MAX_CELL_COLS, Notification,
    NotificationOp, NotifyWhen, PointerShape, Prefix, StackBuf, Terminal, Urgency,
};
use crate::defaults::Osc52;
use crate::render::Palette;
use std::fmt::Write as _;

/// OSC 52 clipboard-access policy (foot's `security.osc52`). `config/user.rs`
/// `osc52: Some(..)` restricts it; the default allows both copy and query like
/// foot. See [`Terminal::osc_selection`].
const OSC52: Osc52 = match crate::defaults::resolve().osc52 {
    Some(v) => v,
    None => Osc52::Enabled,
};

/// Most bytes one in-progress OSC 99 notification may hold. The protocol
/// accumulates chunks until an escape carries `d=1`, which a program need never
/// send, so without this any program on the PTY could pin the heap a title at a
/// time. A real title/body/icon is far smaller.
const NOTIFY_MAX: usize = 1024 * 1024;

impl Terminal {
    /// Dispatch the OSC currently buffered in `vt.osc`. Mirrors `osc_dispatch`.
    pub(super) fn osc_dispatch(&mut self) {
        // Move the OSC buffer out so the dispatch arms can borrow `self` mutably
        // while we still hold the payload (slices below borrow the local `osc`,
        // not `self`). This replaces copying the payload with a Vec for every
        // OSC. The buffer is restored at the end to reuse its allocation - the
        // parser clears it at the next OSC start (`action_osc_start`).
        let osc = std::mem::take(&mut self.vt.osc);

        // Split "<code>;<payload>" - the code is the leading decimal run.
        let (code_bytes, payload) = osc
            .iter()
            .position(|&b| b == b';')
            .map_or((&osc[..], &[][..]), |i| (&osc[..i], &osc[i + 1..]));

        // Parse the code exactly like foot's osc_dispatch digit loop: an empty
        // code (the OSC begins with ';', or is empty) leaves `param == 0`, i.e.
        // OSC 0 (set title); any NON-digit byte (including a leading '+') is
        // UNHANDLED. foot accumulates into an `unsigned int`, wrapping mod 2^32 on
        // overflow, so a code too large for `u32::parse` still dispatches as its
        // low 32 bits - match that with a wrapping fold rather than dropping it.
        let code: u32 = if code_bytes.iter().all(u8::is_ascii_digit) {
            code_bytes.iter().fold(0u32, |acc, &b| {
                acc.wrapping_mul(10).wrapping_add((b - b'0') as u32)
            })
        } else {
            self.vt.osc = osc;
            return;
        };

        match code {
            // 0 = icon name + window title, 2 = window title.
            0 | 2 => {
                if let Ok(title) = std::str::from_utf8(payload) {
                    self.set_window_title(title.to_string());
                }
            }
            // 1 = icon name only - no window title change. Kept as its own arm
            // rather than left to the catch-all: that one is "an OSC we do not
            // implement", where this one is implemented and the implementation
            // is to do nothing. `match_same_arms` sees only the empty bodies -
            // it was masked until the `#[cfg]`s came off the arms around it.
            #[allow(clippy::match_same_arms)]
            1 => {}

            // 4 = set/query one or more palette entries: "<idx>;<spec>[;...]".
            // `osc_color_table` surgically damages each set index (term_damage_color).
            4 => self.osc_color_table(payload),

            // 8 = hyperlink: "<params>;<URI>" opens a link (empty URI closes).
            8 => self.osc_uri(payload),

            // 9 = iTerm2 Growl notification (body in `payload`). Guard against
            // the ConEmu/Windows-Terminal progress escape `OSC 9 ; 4 ; ...`,
            // whose first `;`-field is a bare number: foot ignores those.
            9 => {
                if !is_conemu_progress(payload) {
                    self.osc_notify(payload);
                }
            }

            // 99 = kitty desktop-notification protocol (one-shot subset).
            99 => self.osc_99(payload),

            // 22 = set the mouse-pointer shape (an xcursor name).
            22 => {
                let name = std::str::from_utf8(payload).unwrap_or("");
                self.set_pointer_shape(PointerShape::from_name(name));
            }

            // 52 = set/query clipboard or primary selection (base64).
            52 => self.osc_selection(payload),

            // 66 = kitty text-sizing protocol: render a run at a forced width.
            66 => self.osc_text_size(payload),

            // 176 = set the window app-id (foot-specific). foot disables the `?`
            // query (#1894), so a bare "?" is ignored; any other payload is handed
            // to `set_app_id`, which validates/caps it and reverts an empty one to
            // the default (foot's `term_set_app_id`).
            176 => {
                if payload != b"?"
                    && let Ok(s) = std::str::from_utf8(payload)
                {
                    self.set_app_id(Some(s.to_string()));
                }
            }

            // 10/11/12 = default fg / bg / cursor; 17/19 = selection bg / fg.
            10..=12 | 17 | 19 => {
                self.osc_dynamic_color(code, payload);
                self.dirty_default_color(code);
            }

            // 104 = reset palette entries (or the whole table if no args).
            104 => self.osc_reset_table(payload),

            // 110/111/112 = reset default fg / bg / cursor colour. fg/bg restore
            // the configured default (foot's `conf->colors`), which the
            // `--foreground`/`--background` CLI override folds into - so a reset
            // keeps that override rather than reverting to `Palette::default`.
            110 => {
                self.colors.fg = self.default_fg;
                self.dirty_color(ColorSource::Default, 0);
            }
            111 => {
                self.colors.bg = self.default_bg;
                self.dirty_color(ColorSource::Default, 0);
                // Re-clear the margins too (foot's term_damage_margins, osc.c).
                self.render.render_full = true;
            }
            // 112 cursor reset: restore the configured default (foot resets to
            // `theme->cursor.cursor`), symmetric with 110/111 above. For the
            // built-in default that is `None` (reverse-video); a `config/user.rs`
            // cursor colour is honoured. The cursor cell is re-dirtied per frame.
            112 => self.colors.cursor = Palette::default().cursor,

            // 777 = urxvt generic perl-extension escape "<command>;<string>".
            // foot recognises only the `notify` command (a `notify;title;body`
            // body); anything else is ignored.
            //
            // foot matches with a length-bounded `strncmp(string, "notify",
            // param_brk - string)` (osc.c), the length taken from the chars before
            // the first `;`, so any prefix of "notify" - including an empty
            // command field (`;...`) - also fires. hypothesis requires the exact word.
            // port.rst: osc777-notify-prefix-match.
            777 => {
                if let Some(sep) = payload.iter().position(|&b| b == b';')
                    && &payload[..sep] == b"notify"
                {
                    self.osc_notify(&payload[sep + 1..]);
                }
            }

            // 117/119 = reset selection bg / fg -> Hypothesis's reverse-video default.
            117 => {
                self.colors.selection_bg = None;
                self.render.render_full = true;
            }
            119 => {
                self.colors.selection_fg = None;
                self.render.render_full = true;
            }

            // 555 = foot-private "flash the screen". foot's osc_flash calls
            // term_flash(50) unconditionally - not gated on the visual-bell config
            // or DEC mode 1042 like a BEL - so the window layer honours this
            // regardless. Duration 50 ms (BEL's visual bell is 100 ms).
            555 => self.flash_pending = Some(FlashOp::Start(50)),

            _ => {}
        }

        // Restore the (now-consumed) buffer to keep its capacity for reuse.
        self.vt.osc = osc;
    }

    /// OSC 8 - open or close the hyperlink pen. Ported from foot's `osc_uri`.
    /// The payload is `<params>;<URI>`: `params` is a `:`-separated list of
    /// `key=value` pairs (only `id` is defined; it groups split-up links), and
    /// `URI` is everything after the first `;` (so it may itself contain `;`). An
    /// empty URI closes the current link.
    fn osc_uri(&mut self, payload: &[u8]) {
        // Split params from the URI at the first ';' (foot: `strchr(params, ';')`).
        let Some(sep) = payload.iter().position(|&b| b == b';') else {
            return;
        };
        let params = &payload[..sep];
        let uri = &payload[sep + 1..];

        // Default id is random so two un-`id`'d links don't coalesce by sharing
        // id 0 (foot: `rand() << 32 | rand()`); an explicit `id=` overrides it.
        let mut id = osc8_default_id();
        for key_value in params.split(|&b| b == b':') {
            let Some(eq) = key_value.iter().position(|&b| b == b'=') else {
                continue;
            };
            let (key, value) = (&key_value[..eq], &key_value[eq + 1..]);
            if key == b"id" {
                id = sdbm_hash(value);
            }
        }

        if uri.is_empty() {
            self.term_osc8_close();
        } else {
            // Store the URI as raw bytes, like foot (`xstrdup` of the unvalidated
            // OSC payload). A non-UTF-8 URI must not be dropped: foot opens
            // whatever bytes the field holds, so gating on `from_utf8` here would
            // silently swallow a link foot would follow. The OSC-8 spec wants
            // percent-encoded ASCII, so this matters only for clients that emit
            // raw high bytes, but those still open byte-for-byte as foot's do.
            self.term_osc8_open(id, uri.to_vec());
        }
    }

    /// Open the hyperlink pen (foot's `term_osc8_open`): subsequent printed cells
    /// are stamped with this URI/id until the link is closed.
    fn term_osc8_open(&mut self, id: u64, uri: Vec<u8>) {
        self.vt.osc8.id = id;
        self.vt.osc8.uri = Some(uri);
        self.ascii_bits.set(AsciiPrinterBits::OSC8, true);
    }

    /// Close the hyperlink pen (foot's `term_osc8_close`).
    fn term_osc8_close(&mut self) {
        self.vt.osc8.uri = None;
        self.vt.osc8.id = 0;
        self.ascii_bits.set(AsciiPrinterBits::OSC8, false);
    }

    /// Queue a desktop notification from an OSC 9 / 777 `notify` payload. Ports
    /// foot's `osc_notify`: the title is the first `;`-delimited field and the
    /// body is the remainder (so the body may itself contain `;`, but the title
    /// may not). Leading `;` are skipped (foot's `strtok_r` semantics), an empty
    /// body collapses to `None`, and the whole notification is dropped if the
    /// title is absent or either field is not valid UTF-8 (foot's `mbsntoc32`
    /// validity check). Actual delivery (spawning `notify-send`) is `window.rs`'s
    /// job - here we only enqueue a [`Notification`].
    fn osc_notify(&mut self, payload: &[u8]) {
        // Skip leading ';' so the title is the first non-empty field; an all-';'
        // or empty payload carries no title and is ignored.
        let Some(start) = payload.iter().position(|&b| b != b';') else {
            return;
        };
        let rest = &payload[start..];

        let (title_bytes, body_bytes) = rest
            .iter()
            .position(|&b| b == b';')
            .map_or((rest, &[][..]), |i| (&rest[..i], &rest[i + 1..]));

        let Ok(title) = std::str::from_utf8(title_bytes) else {
            return;
        };
        let body = if body_bytes.is_empty() {
            None
        } else {
            match std::str::from_utf8(body_bytes) {
                Ok(s) => Some(s.to_string()),
                Err(_) => return,
            }
        };

        self.notification_ops
            .push(NotificationOp::Show(Box::new(Notification::simple(
                title.to_string(),
                body,
            ))));
    }

    /// Handle an OSC 99 (kitty) desktop-notification escape, ported from foot's
    /// `kitty_notification`. The payload is `<metadata>;<text>`, where
    /// `metadata` is a `:`-separated list of one-letter `key=value` parameters and
    /// `text` is the chunk's payload, interpreted per the `p=` type.
    ///
    /// A notification is assembled across one or more escapes keyed by `i=` and
    /// completed with `d=1`; `p=` selects which field each chunk's text feeds
    /// (`title`/`body`/`icon`/`buttons`) or a control action (`close`/`alive`/
    /// `?`). Metadata parameters: `u` urgency, `w` expire ms, `o` focus gating,
    /// `e` base64 payload, `f`/`t`/`s`/`n` (base64 app-name / category / sound /
    /// icon name), `g` icon cache id, `a` activation action (`focus`/`report`),
    /// `c` close reporting. Delivery, helper tracking and the activation/close
    /// reports happen in `window.rs`; here we only parse and enqueue ops.
    fn osc_99(&mut self, payload: &[u8]) {
        // Split "<metadata>;<text>" at the first ';' (foot: `strchr`).
        let Some(sep) = payload.iter().position(|&b| b == b';') else {
            return;
        };
        let (meta, text_raw) = (&payload[..sep], &payload[sep + 1..]);

        let mut id: Option<&[u8]> = None;
        let mut done = true; // `d=` default 1
        let mut base64_payload = false; // `e=`
        let mut ptype = PayloadType::Title; // `p=` default title
        let mut is_query = false; // `p=?`
        let mut urgency = None;
        let mut expire_ms = None;
        let mut when = None;
        let mut app_id = None;
        let mut category: Option<String> = None;
        let mut sound = None;
        let mut mute = None;
        let mut icon: Option<String> = None;
        let mut icon_cache_id = None;
        let mut focus = None;
        let mut report_activated = None;
        let mut report_closed = None;

        for tok in meta.split(|&b| b == b':') {
            // Every parameter is `X=value`: a one-byte key then '='.
            if tok.len() < 2 || tok[1] != b'=' {
                continue;
            }
            let (key, val) = (tok[0], &tok[2..]);
            match key {
                // foot validates the id charset [a-zA-Z0-9_-+.]
                // (verify_kitty_id_is_valid) and keeps the previous id (NULL by
                // default) on an out-of-charset id, so an invalid id is dropped
                // rather than accepted. (D)
                b'i' => {
                    if val.iter().all(|&b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'.')
                    }) {
                        id = Some(val);
                    }
                }
                // foot (kitty_notification) changes `d=`/`e=` only for an exact
                // `0`/`1`; any other value -- including a malformed repeat within
                // one escape, e.g. `d=0:d=2` -- leaves the running value as-is.
                b'd' => match val {
                    b"0" => done = false,
                    b"1" => done = true,
                    _ => {}
                },
                b'e' => match val {
                    b"0" => base64_payload = false,
                    b"1" => base64_payload = true,
                    _ => {}
                },
                b'p' => match val {
                    b"title" => ptype = PayloadType::Title,
                    b"body" => ptype = PayloadType::Body,
                    b"icon" => ptype = PayloadType::Icon,
                    b"buttons" => ptype = PayloadType::Buttons,
                    b"close" => ptype = PayloadType::Close,
                    b"alive" => ptype = PayloadType::Alive,
                    b"?" => is_query = true,
                    _ => {} // unknown: leave the default (title)
                },
                // foot (`kitty_notification`) raises `have_u` on *seeing* the
                // key, before it inspects the value, then applies its local at
                // merge time. The `Some` is that flag: an unrecognised `u=9` still
                // commits, writing the default rather than leaving the previous
                // chunk's urgency standing. What it commits is the *running*
                // value though, so an unrecognised repeat within one escape
                // (`u=2:u=9`) stays critical. `o=`, `c=` and `a=` follow the same
                // rule; `w=` below does not.
                b'u' => {
                    urgency = Some(match val {
                        b"0" => Urgency::Low,
                        b"1" => Urgency::Normal,
                        b"2" => Urgency::Critical,
                        _ => urgency.unwrap_or(Urgency::Normal),
                    });
                }
                // `w=` is the exception: foot raises `have_w` only once the parse
                // *succeeds*, so a malformed timeout overrides nothing.
                b'w' => expire_ms = parse_expire_ms(val).or(expire_ms),
                // `have_o`, same rule as `u=` above.
                b'o' => {
                    when = Some(match val {
                        b"always" => NotifyWhen::Always,
                        b"unfocused" => NotifyWhen::Unfocused,
                        b"invisible" => NotifyWhen::Invisible,
                        _ => when.unwrap_or(NotifyWhen::Always),
                    });
                }
                // foot overwrites the app-id only on a successful base64 decode
                // (`if (decoded != NULL)`), keeping the prior value when a later
                // `f=` in the same escape fails to decode.
                b'f' => {
                    if let Some(s) = b64_string(val) {
                        app_id = Some(s);
                    }
                }
                b't' => {
                    // `t=` may repeat within one escape; foot joins them
                    // comma-separated (osc.c), not last-writer-wins.
                    //
                    // Appended in place. foot rebuilds the whole string per
                    // repeat (`xstrjoin3(old, ",", decoded)`, then frees the
                    // old), which is quadratic in the number of `t=`s - and one
                    // escape is not bounded, since the payload accumulates across
                    // reads until its terminator. Measured before this: 1.8MB of
                    // `t=` tokens took 5.5s, growing four-fold per doubling. The
                    // joined string is identical either way.
                    if let Some(new) = b64_string(val) {
                        match &mut category {
                            Some(cur) => {
                                cur.push(',');
                                cur.push_str(&new);
                            }
                            None => category = Some(new),
                        }
                    }
                }
                b's' => {
                    if let Some(name) = b64_string(val) {
                        match parse_sound(&name) {
                            SoundSpec::Mute => (sound, mute) = (None, Some(true)),
                            SoundSpec::Default => (sound, mute) = (None, Some(false)),
                            SoundSpec::Named(n) => (sound, mute) = (Some(n), Some(false)),
                        }
                    }
                }
                b'n' => {
                    // `n=` may repeat within one escape; foot keeps the shortest
                    // name (its heuristic: icon names are shorter than .desktop
                    // names / bundle ids) and maps the winner (osc.c). The
                    // length comparison is on the *decoded* candidate against the
                    // current (already-mapped) name, exactly as foot: the original
                    // Hypothesis code mapped the candidate *first* and compared mapped
                    // lengths, so `error` (5) lost to a raw 8-char name once it
                    // expanded to the 12-char `dialog-error`.
                    if let Some(decoded) = b64_string(val)
                        && icon.as_ref().is_none_or(|cur| decoded.len() < cur.len())
                    {
                        icon = Some(map_icon_name(&decoded));
                    }
                }
                // foot stores the g= value as raw bytes (`xstrdup`); Hypothesis keys
                // the icon cache by `String`, so a non-UTF-8 id is rejected.
                // port.rst: osc99-icon-cache-id-utf8.
                b'g' => icon_cache_id = std::str::from_utf8(val).ok().map(str::to_string),
                b'a' => {
                    // Activation action: comma-separated focus|report|-focus|
                    // -report. foot (kitty_notification) keeps focus/report in
                    // function-scoped locals (default focus on, report off), so a
                    // repeated `a=` in one escape accumulates - each only touches the
                    // keys it names. Carry the running value (foot's default when
                    // unset) rather than resetting both fields on every `a=`;
                    // committing both regardless is foot's `have_a`.
                    let mut f = focus.unwrap_or(true);
                    let mut r = report_activated.unwrap_or(false);
                    for v in val.split(|&b| b == b',') {
                        let (reverse, name) = match v.split_first() {
                            Some((b'-', rest)) => (true, rest),
                            _ => (false, v),
                        };
                        match name {
                            b"focus" => f = !reverse,
                            b"report" => r = !reverse,
                            _ => {}
                        }
                    }
                    (focus, report_activated) = (Some(f), Some(r));
                }
                // `have_c`, same rule as `u=` above.
                b'c' => {
                    report_closed = Some(match val {
                        b"1" => true,
                        b"0" => false,
                        _ => report_closed.unwrap_or(false),
                    });
                }
                _ => {}
            }
        }

        // `p=?` is a capability query: reply and assemble nothing.
        if is_query {
            self.osc_99_reply_caps(id);
            return;
        }

        // Decode the payload chunk (base64 if `e=1`); a bad base64 chunk is
        // dropped (foot's `base64_decode` failure path).
        let chunk = if base64_payload {
            match base64::decode(text_raw) {
                Some(v) => v,
                None => return,
            }
        } else {
            text_raw.to_vec()
        };

        // Abandon a notification that this chunk would push past the cap rather
        // than grow it: the bytes buffered so far are already lost to the user,
        // and a half-received notification is worse than none.
        // One chunk larger than the cap is refused before a builder exists, so a
        // single oversized escape cannot start `pending_notification` either.
        if chunk.len() > NOTIFY_MAX
            || self
                .pending_notification
                .as_ref()
                .is_some_and(|b| b.matches(id) && b.accumulated_bytes() + chunk.len() > NOTIFY_MAX)
        {
            self.pending_notification = None;
            return;
        }

        // Keep the in-progress notification only if this escape's id matches the
        // one being assembled; otherwise start over on this id (foot discards the
        // prior on id mismatch).
        let builder = match &mut self.pending_notification {
            Some(b) if b.matches(id) => b,
            slot => slot.insert(KittyBuilder::new(id)),
        };

        // Merge metadata, last-writer-wins across chunks (foot's `have_*` gates).
        if urgency.is_some() {
            builder.note.urgency = urgency;
        }
        if expire_ms.is_some() {
            builder.note.expire_ms = expire_ms;
        }
        if let Some(w) = when {
            builder.note.when = w;
        }
        if app_id.is_some() {
            builder.note.app_id = app_id;
        }
        // Category also appends comma-separated across chunks (foot osc.c).
        //
        // Appended in place, for the same reason the `b't'` arm above is: foot
        // rebuilds the whole string here too (`osc_notify`'s tail merge does
        // `xstrjoin3(notif->category, ",", category)`, then frees the old), and
        // this is the path that has no bound at all. One escape's `t=`s are at
        // least limited to a payload the program has to write in full, but the
        // notification accumulates until an escape carries `d=1` - which it need
        // never do. Measured before this: repeated `t=` escapes carrying 7.8MB
        // between them took 1.2s and allocated 16.8GB, growing four-fold per
        // doubling. The joined string is identical either way.
        if let Some(new) = category {
            match &mut builder.note.category {
                Some(cur) => {
                    cur.push(',');
                    cur.push_str(&new);
                }
                None => builder.note.category = Some(new),
            }
        }
        // `mute` is `Some` exactly when this chunk carried an `s=`; update sound
        // and mute together (sound is `None` for the mute/system dispositions).
        if let Some(m) = mute {
            builder.note.sound = sound;
            builder.note.mute = m;
        }
        // The icon name is last-writer-wins across chunks (foot osc.c);
        // the shortest-name heuristic applies only among one escape's own `n=`s.
        if let Some(new) = icon {
            builder.note.icon = Some(new);
        }
        if icon_cache_id.is_some() {
            builder.note.icon_cache_id = icon_cache_id;
        }
        if let Some(f) = focus {
            builder.note.focus = f;
        }
        if let Some(r) = report_activated {
            builder.note.report_activated = r;
        }
        if let Some(c) = report_closed {
            builder.note.report_closed = c;
        }

        // Append this chunk's payload to the field its `p=` selects.
        match ptype {
            // Title/body are UTF-8; a non-UTF-8 chunk is skipped (we store
            // `String`), but a trailing `d=1` still finalises the rest.
            PayloadType::Title => {
                if let Ok(s) = std::str::from_utf8(&chunk) {
                    // `get_or_insert` marks the field received even for an empty
                    // chunk (foot's `*ptr = payload` sets a non-NULL ""), so an
                    // empty `p=title` still produces a notification.
                    builder.title.get_or_insert_with(String::new).push_str(s);
                }
            }
            PayloadType::Body => {
                if let Ok(s) = std::str::from_utf8(&chunk) {
                    builder.body.get_or_insert_with(String::new).push_str(s);
                }
            }
            // Icon payload is opaque image bytes - accumulate raw, never decode.
            PayloadType::Icon => builder.note.icon_data.extend_from_slice(&chunk),
            // Buttons are U+2028-separated labels. foot splits on the three bytes
            // of U+2028 individually (a `strtok_r` byte quirk), which fragments
            // any label containing other U+20xx punctuation - an em dash
            // (U+2014), bullet (U+2022) or curly apostrophe (U+2019) splits at
            // its `E2`/`80` byte. Hypothesis holds the payload as UTF-8, so it splits
            // on the real line-separator character: more correct than foot, and
            // the byte quirk disappears. A non-UTF-8 chunk yields no buttons.
            PayloadType::Buttons => {
                if let Ok(s) = std::str::from_utf8(&chunk) {
                    for label in s.split('\u{2028}') {
                        if !label.is_empty() {
                            builder.note.actions.push(label.to_string());
                        }
                    }
                }
            }
            // close/alive carry no field payload.
            PayloadType::Close | PayloadType::Alive => {}
        }

        if done {
            // A `d=1` that arrives before any chunk was buffered (a close/alive
            // for an unknown id) has nothing to finalise. Every path that does
            // buffer one sets it above, but `take` keeps this a remote-triggerable
            // no-op rather than a panic.
            let Some(mut builder) = self.pending_notification.take() else {
                return;
            };
            // Populate the icon cache before delivering (foot caches on `d=1`).
            if let Some(cache_op) = builder.take_icon_cache_update() {
                self.notification_ops.push(cache_op);
            }
            match ptype {
                // `p=close` closes the notification(s) with this id.
                PayloadType::Close => {
                    if let Some(id) = builder.note.id {
                        self.notification_ops.push(NotificationOp::Close { id });
                    }
                }
                // `p=alive` asks which of the client's notifications still live.
                PayloadType::Alive => {
                    let id = builder.note.id.unwrap_or_else(|| "0".to_string());
                    self.notification_ops
                        .push(NotificationOp::QueryAlive { id });
                }
                // Otherwise show, if any title/body accumulated.
                _ => {
                    if let Some(note) = builder.finish() {
                        self.notification_ops
                            .push(NotificationOp::Show(Box::new(note)));
                    }
                }
            }
        }
    }

    /// Reply to an OSC 99 `p=?` capability query advertising the features Hypothesis
    /// implements. Matches foot's default reply (`kitty_notification` `p=?`,
    /// osc.c): the payload types, activation actions, close reporting, urgencies,
    /// named sounds, `c=1`, `w=1`, the `o=unfocused` focus-gating list and the
    /// framing; the reply id echoes the request's `i=` (or `0`). foot advertises
    /// only `unfocused` for `o=` (it appends `,always` solely when
    /// `!inhibit_when_focused`, default false, and never lists `invisible`); like
    /// foot, Hypothesis still accepts an incoming `o=always`/`o=invisible`.
    fn osc_99_reply_caps(&mut self, id: Option<&[u8]>) {
        // foot echoes the request's `i=` verbatim, including an empty id (it
        // stores a non-NULL "" and replies `i=` empty); only a wholly absent id
        // becomes `0` (`id != NULL ? id : "0"`).
        let reply_id = id.and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("0");
        let term = self.osc_terminator();
        // Joined from its parts rather than `write!`-ed into an empty `String`,
        // which grows through three allocations and overshoots on the last,
        // holding 288 bytes for a 146-byte reply (measured). `concat` sums the
        // pieces and allocates once, exactly - where a hand-written
        // `with_capacity` would go stale the first time a capability is added to
        // the list below, silently and with nothing to catch it.
        let reply = [
            "\x1b]99;i=",
            reply_id,
            ":p=?;p=title,body,?,close,alive,icon,buttons:a=focus,report:o=unfocused:u=0,1,2:c=1:w=1:s=system,silent,error,warn,warning,info,question",
            term,
        ]
        .concat();
        self.to_slave(reply.as_bytes());
    }

    /// The terminator to echo in a query reply: BEL or ST, matching how the
    /// request was framed (foot's `vt.osc.bel`).
    fn osc_terminator(&self) -> &'static str {
        if self.vt.osc_bel { "\x07" } else { "\x1b\\" }
    }

    /// Reply to a colour query in `XParseColor` form, e.g.
    /// `ESC]10;rgb:dcdc/dcdc/cccc ST`. `prefix` is the OSC selector (`"10"`,
    /// `"4;1"`, ...), passed as `format_args!` so the caller need not allocate it.
    /// Each 8-bit channel is doubled to 16-bit, as foot does; the whole reply is
    /// formatted into a stack buffer (foot uses a stack `char[]` + `snprintf`).
    fn reply_color(&mut self, prefix: std::fmt::Arguments, color: u32) {
        let r = (color >> 16) & 0xff;
        let g = (color >> 8) & 0xff;
        let b = color & 0xff;
        let mut buf = StackBuf::new();
        let _ = write!(
            buf,
            "\x1b]{};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}{}",
            prefix,
            r,
            r,
            g,
            g,
            b,
            b,
            self.osc_terminator(),
        );
        self.to_slave(buf.as_bytes());
    }

    /// OSC 4: set or query indexed palette colours. Payload is `;`-separated
    /// `<idx>;<spec>` pairs, where `<spec>` is an `XParseColor` string or `?`.
    fn osc_color_table(&mut self, payload: &[u8]) {
        let Ok(s) = std::str::from_utf8(payload) else {
            return;
        };
        // foot parses OSC 4 fields with `strtok(string, ";")`, which collapses
        // consecutive ';' delimiters (empty tokens are skipped), so e.g.
        // `4;;1;rgb:...` still pairs (1, rgb:...). Filter empty tokens to match.
        let mut it = s.split(';').filter(|t| !t.is_empty());
        while let (Some(idx_s), Some(spec)) = (it.next(), it.next()) {
            // A malformed or out-of-range index abandons the rest of the batch
            // rather than re-pairing the remaining tokens. `continue` here would
            // consume the next two tokens as a fresh (idx, spec) pair and shift
            // every later pair by one. Parity with foot holds only for an
            // out-of-range index: foot breaks on `idx >= 256` (osc.c).
            // foot does NOT detect a non-numeric index at all - it parses with a
            // digit loop that never checks `isdigit` - whereas hypothesis additionally
            // bails (`return`) when `parse::<usize>()` fails on a non-numeric idx.
            // port.rst: osc4-104-nonnumeric-index.
            let Ok(idx) = idx_s.parse::<usize>() else {
                return;
            };
            if idx >= 256 {
                return;
            }
            if spec == "?" {
                let color = self.colors.table[idx];
                self.reply_color(format_args!("4;{idx}"), color);
            } else if let Some(color) = parse_color(spec) {
                self.colors.table[idx] = color;
                // Repaint only the cells using this palette index (foot's
                // term_damage_color(COLOR_BASE256, idx)).
                self.dirty_color(ColorSource::Base256, idx as u32);
            }
        }
    }

    /// Damage the cells affected by an OSC 10/11/12/17/19 default-colour change.
    /// The way foot does it for 10/11/12: fg/bg (10/11) repaint every
    /// default-coloured cell; cursor (12) is re-dirtied each frame anyway.
    /// Selection colours (17/19) force a full repaint so a visible selection
    /// updates at once; this is hypothesis-specific - foot does NO damage for 17/19,
    /// it just assigns `colors.selection_bg`/`selection_fg` and breaks (osc.c).
    /// Only cells with the `selected` bit set use these colours, so the damage
    /// could be limited to them. Since OSC 17/19 is rare, keep the simpler full
    /// repaint. port.rst: osc17-19-immediate-repaint.
    fn dirty_default_color(&mut self, code: u32) {
        match code {
            10 => self.dirty_color(ColorSource::Default, 0),
            // Background change (OSC 11): repaint every default-bg cell AND force
            // a full repaint so the margin slivers (cleared to the default bg) are
            // re-filled. foot does term_damage_color + term_damage_margins
            // (osc.c), and term_damage_margins makes grid_render take
            // the force_full_repaint path (render.c).
            11 => {
                self.dirty_color(ColorSource::Default, 0);
                self.render.render_full = true;
            }
            17 | 19 => self.render.render_full = true,
            _ => {} // 12 cursor: handled by dirty_cursor()
        }
    }

    /// OSC 52: set or query the clipboard / primary selection. The payload is
    /// `<targets>;<data>`, where `<targets>` is a string of `c` (clipboard) and
    /// `p`/`s` (primary) selectors (empty = clipboard), and `<data>` is base64
    /// to copy, or `?` to query. Ported from foot's `osc_selection`. The actual
    /// Wayland work happens in `window.rs`, which owns the clipboard - here we
    /// just enqueue a [`ClipboardOp`].
    ///
    /// foot's `security.osc52` gates each direction independently: a set is a
    /// "copy" (program -> clipboard), a query is a "paste" (clipboard ->
    /// program). The check matters for security: any program on the PTY, local or
    /// over SSH, can issue these, so a restricted policy stops an untrusted
    /// program clobbering or reading the clipboard (`config/user.rs` `osc52`).
    fn osc_selection(&mut self, payload: &[u8]) {
        let (targets, data) = payload
            .iter()
            .position(|&b| b == b';')
            .map_or((payload, &[][..]), |i| (&payload[..i], &payload[i + 1..]));

        if data == b"?" {
            // Paste (query): allowed only when the policy permits reads.
            if !matches!(OSC52, Osc52::Enabled | Osc52::PasteEnabled) {
                return;
            }
            // Query: build the requested selections in the order the client
            // listed them (empty -> clipboard), each as `(primary, src)`.
            // `window.rs` replies with the first that holds data, like foot's
            // `osc_from_clipboard` (which picks the first listed selector whose
            // selection_*_has_data is true). An EMPTY target is special: foot
            // sets `from_clipboard = true` without a has-data check, so it always
            // replies with `c` even on an empty clipboard - `default_clipboard`
            // carries that, vs an explicit target which stays silent if no data.
            let default_clipboard = targets.is_empty();
            // One entry per selection, in first-mention order: `p` and `s` both
            // name the primary, so `ps` lists it once and echoes the `p`. A
            // second mention of a selection already listed can never be reached,
            // and leaving once both are named keeps the scan off the tail of a
            // `targets` the program sizes at will. Why that holds, and what it
            // rests on, is on `ClipboardOp::Query`.
            let mut sources: Vec<(bool, u8)> = Vec::with_capacity(2);
            if default_clipboard {
                sources.push((false, b'c'));
            } else {
                for &t in targets {
                    let (primary, src) = match t {
                        b'c' => (false, b'c'),
                        b'p' | b's' => (true, t),
                        _ => continue,
                    };
                    if sources.iter().any(|&(p, _)| p == primary) {
                        continue;
                    }
                    sources.push((primary, src));
                    if sources.len() == 2 {
                        break;
                    }
                }
            }
            if sources.is_empty() {
                return;
            }
            self.clipboard.push(ClipboardOp::Query {
                sources,
                default_clipboard,
                bel: self.vt.osc_bel,
            });
            return;
        }

        // Copy (set): allowed only when the policy permits writes.
        if !matches!(OSC52, Osc52::Enabled | Osc52::CopyEnabled) {
            return;
        }

        // Resolve targets: empty -> clipboard; 'c' clipboard, 'p'/'s' primary.
        let mut clipboard = targets.is_empty();
        let mut primary = false;
        for &t in targets {
            match t {
                b'c' => clipboard = true,
                b'p' | b's' => primary = true,
                _ => {}
            }
        }

        // Set: decode base64; empty or invalid data clears the target(s). The
        // decode accepts wrapped payloads and rejects non-canonical padding,
        // unlike foot's (port.rst: base64-decode-strictness).
        let text = base64::decode(data)
            .filter(|d| !d.is_empty())
            .and_then(|d| String::from_utf8(d).ok());
        self.clipboard.push(ClipboardOp::Set {
            clipboard,
            primary,
            text,
        });
    }

    /// OSC 10/11/12 (default fg / bg / cursor) and 17/19 (selection bg / fg):
    /// set or query a colour. fg/bg always have a value; the reverse-video
    /// defaults (cursor, selection) have none, and a query for an unset one
    /// replies BLACK - matching foot, whose reply reads the stored value and keeps
    /// only its low 24 bits, so the default high-bit sentinels (`1<<31` `cursor_bg`,
    /// `0x80000000` `selection_bg/fg`) report as `rgb:0000/0000/0000`.
    fn osc_dynamic_color(&mut self, code: u32, payload: &[u8]) {
        let Ok(s) = std::str::from_utf8(payload) else {
            return;
        };
        if s == "?" {
            // A reverse-video default reports black (0), as foot's masked sentinel
            // does - NOT the effective paint colour (cell fg/bg).
            let color = match code {
                10 => self.colors.fg,
                11 => self.colors.bg,
                12 => self.colors.cursor.unwrap_or(0),
                17 => self.colors.selection_bg.unwrap_or(0),
                _ => self.colors.selection_fg.unwrap_or(0), // 19
            };
            self.reply_color(format_args!("{code}"), color);
            return;
        }
        if let Some(color) = parse_color(s) {
            match code {
                10 => self.colors.fg = color,
                11 => self.colors.bg = color,
                12 => self.colors.cursor = Some(color),
                17 => self.colors.selection_bg = Some(color),
                19 => self.colors.selection_fg = Some(color),
                _ => {}
            }
        }
    }

    /// OSC 104: reset palette entries to their defaults. With no payload the
    /// whole table is reset; otherwise `;`-separated indices.
    fn osc_reset_table(&mut self, payload: &[u8]) {
        let defaults = Palette::default();
        // No args: reset the whole table and repaint the view, like foot's
        // `term_damage_view` (osc.c).
        if payload.is_empty() {
            self.colors.table = defaults.table;
            self.render.render_full = true;
            return;
        }
        let Ok(s) = std::str::from_utf8(payload) else {
            return;
        };
        // Like OSC 4, foot's OSC 104 index parse is a digit loop with no isdigit
        // check, so a non-numeric token computes garbage and (if < 256) resets the
        // wrong slot; hypothesis skips a non-numeric token (`parse` fails), matching
        // foot only for the out-of-range case. port.rst: osc4-104-nonnumeric-index.
        for idx_s in s.split(';') {
            if let Ok(idx) = idx_s.parse::<usize>()
                && idx < 256
            {
                self.colors.table[idx] = defaults.table[idx];
                // Repaint only the cells using this index, like foot's
                // `term_damage_color(COLOR_BASE256, idx)` (osc.c).
                self.dirty_color(ColorSource::Base256, idx as u32);
            }
        }
    }

    /// OSC 66 (kitty text-sizing protocol), ported from foot's `kitty_text_size`.
    /// The payload is `<params>;<text>`, params a `:`-separated `key=value` list.
    /// Hypothesis supports the `w=` forced-width key (1-7); the scale/baseline keys
    /// (s/n/d/v) are accepted-and-ignored, as foot only partially implements them.
    /// `w=0` (or absent) prints the text exactly as if the OSC were not present;
    /// `w>0` renders the whole run as a single composed cluster occupying `w`
    /// cells (foot builds one `composed` entry carrying `forced_width`).
    fn osc_text_size(&mut self, payload: &[u8]) {
        // Split "<params>;<text>" at the first ';' (foot: `strchr(string, ';')`).
        let Some(sep) = payload.iter().position(|&b| b == b';') else {
            return;
        };
        let (params, text_raw) = (&payload[..sep], &payload[sep + 1..]);
        if text_raw.is_empty() {
            return;
        }
        // The text run must be valid UTF-8 (foot's `ambstoc32`; failure -> drop).
        let Ok(text) = std::str::from_utf8(text_raw) else {
            return;
        };
        let chars: Vec<char> = text.chars().collect();
        // The run less its last code point, and that code point: how the
        // registry takes a cluster. Empty text has nothing to print.
        let Some((&last, prefix)) = chars.split_last() else {
            return;
        };

        let mut forced_width = 0i32;
        for tok in params.split(|&b| b == b':') {
            // Every param is `X=value` (one-byte key + '='); skip malformed ones.
            if tok.len() < 2 || tok[1] != b'=' {
                continue;
            }
            // `w=` is the only key Hypothesis honours (1-7, foot's cap); s/n/d/v are
            // unsupported and ignored (foot logs a warning).
            // foot parses w= with strtoul, which skips leading whitespace.
            if tok[0] == b'w'
                && let Ok(s) = std::str::from_utf8(&tok[2..])
                && let Ok(w) = s.trim_ascii_start().parse::<u32>()
                && w <= MAX_CELL_COLS
            {
                forced_width = w as i32;
            }
        }

        if forced_width == 0 {
            // w=0: process the run as if printed without the OSC (foot's path).
            for &ch in &chars {
                self.process_and_print_non_ascii(ch as u32);
            }
            return;
        }

        // w>0: intern the whole run as one cluster whose effective AND forced width
        // are `forced_width`, and print it (foot's `kitty_text_size` makes a
        // `composed` entry with `width = forced_width` and `forced_width`, keyed so
        // the same run at a different `w=` is a distinct entry). A full registry
        // drops the run, like the grapheme-fold path.
        if let Some(key) =
            self.composed
                .intern(Prefix::Chars(prefix), last, forced_width, forced_width)
        {
            self.term_print(key, forced_width, false);
        }
    }
}

/// Parse an XParseColor-style colour spec into `0xRRGGBB`. Handles the `rgb:`/
/// `rgba:` form and the legacy `#rgb`/`[pct]#rgb` form. Ported from foot's
/// `parse_rgb` + `parse_legacy_color`; Hypothesis is opaque, so any alpha is parsed
/// but ignored.
fn parse_color(s: &str) -> Option<u32> {
    if s.starts_with('#') || s.starts_with('[') {
        parse_legacy_color(s)
    } else {
        parse_rgb(s)
    }
}

/// `rgb:R/G/B` or `rgba:R/G/B/A`. From `parse_rgb`. hypothesis caps each channel at
/// 1-4 hex digits (see `scale_channel`); foot has no such cap - its channel loop
/// (osc.c) consumes hex digits up to `/` or end of string, so the cap is
/// hypothesis hardening, not parity.
fn parse_rgb(s: &str) -> Option<u32> {
    // foot's `parse_rgb` (osc.c) reads 4 `/`-separated channels for the `rgba:`
    // prefix and 3 for `rgb:`, rejecting the spec when a required channel is
    // missing. Track which prefix matched so an `rgba:` spec demands its 4th
    // channel rather than silently accepting a 3-channel `rgba:11/22/33`.
    let (rest, have_alpha) = if let Some(rest) = s.strip_prefix("rgba:") {
        (rest, true)
    } else {
        (s.strip_prefix("rgb:")?, false)
    };
    let mut comps = rest.split('/');
    let r = scale_channel(comps.next()?)?;
    let g = scale_channel(comps.next()?)?;
    let b = scale_channel(comps.next()?)?;
    if have_alpha {
        // The alpha channel must be present and well-formed (validated like the
        // others, so a bad digit rejects the spec - the xparsecolor-bad-digit
        // divergence); its value is then dropped, Hypothesis being opaque.
        scale_channel(comps.next()?)?;
    }
    Some(r << 16 | g << 8 | b)
}

/// `#rgb`, `#rrggbb`, ... with an optional `[percent]` alpha prefix (ignored).
/// From `parse_legacy_color`.
fn parse_legacy_color(s: &str) -> Option<u32> {
    let s = if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        // The bracket holds an alpha percentage. foot parses it with strtoul
        // (osc.c parse_legacy_color), so it accepts leading whitespace, an optional
        // +/- sign, and an empty body (`[]` -> 0); strtoul's `end` must land on the
        // `]`, i.e. it must consume the whole body. The value is then dropped
        // (Hypothesis is opaque), so only accept/reject matters.
        if !strtoul_consumes_field(&rest.as_bytes()[..close]) {
            return None;
        }
        &rest[close + 1..]
    } else {
        s
    };

    let hex = s.strip_prefix('#')?;
    if hex.is_empty() || hex.len() % 3 != 0 {
        return None;
    }
    let digits = hex.len() / 3;
    // hypothesis hardening, not parity: foot's parse_legacy_color (osc.c) has
    // no `digits > 4` cap and is UB for >4 digits - the rescale
    // `rgb[i] <<= 16 - (4 * digits)` shifts an `int` by a negative amount.
    if digits > 4 {
        return None;
    }

    let mut channel = [0u32; 3];
    for (i, ch) in channel.iter_mut().enumerate() {
        let mut v: u32 = 0;
        for j in 0..digits {
            let c = hex.as_bytes()[i * digits + j] as char;
            // Reject a bad hex digit (foot treats it as 0); see scale_channel.
            v = v << 4 | c.to_digit(16)?;
        }
        // The value gives the most-significant bits of a 16-bit channel; left-
        // align it, then rescale to 8-bit (matching foot exactly). `256 * v /
        // 65536` is exactly `v / 256` (= `v >> 8`); `v` is 16-bit so the result
        // never exceeds 255.
        v <<= 16 - 4 * digits as u32;
        *ch = v >> 8;
    }
    Some(channel[0] << 16 | channel[1] << 8 | channel[2])
}

/// Convert a 1-4 hex-digit channel to 8-bit, rescaling as `parse_rgb` does.
///
/// A non-hex digit rejects the whole colour (`to_digit(16)?` -> `None`). foot
/// instead treats a bad digit as 0 and keeps parsing (`osc.c`: `if (!isxdigit(c))
/// rgb[i] |= 0`), accepting a malformed spec with a wrong colour. Hypothesis rejects,
/// matching the real X11 `XParseColor` (which fails on a bad spec) and VTE
/// (vte 0.81.0-84-gf2f37d86, the gtk+/pango parser, which returns nullopt).
/// Deliberate divergence from foot (port.rst: xparsecolor-bad-digit).
/// (Same rule in `parse_legacy_color` below.)
///
/// An empty channel is likewise rejected. foot's `parse_rgb` runs its per-channel
/// loop zero times for an empty field and accepts it as 0 (so `rgb:/ff/ff` ->
/// `0x00_ff_ff`); X11 `XParseColor` and VTE both require 1-4 hex digits per field
/// (port.rst: rgb-empty-channel-reject).
fn scale_channel(c: &str) -> Option<u32> {
    if c.is_empty() || c.len() > 4 {
        return None;
    }
    let digits = c.len() as u32;
    let mut v: u32 = 0;
    for ch in c.chars() {
        v = v << 4 | ch.to_digit(16)?;
    }
    // `256 * v / 2^(4*digits)`, all powers of two, so exact in integers. `digits`
    // is 1..=4 and `v < 2^(4*digits)`, so `v << 8` cannot overflow u32 and the
    // quotient is always < 256 - what foot's `parse_rgb` relies on when it
    // narrows the same expression to `uint8_t`.
    Some((v << 8) / (1u32 << (4 * digits)))
}

/// Whether an OSC-9 payload is the ConEmu / Windows-Terminal *progress* escape
/// (`OSC 9 ; <n> ; ...`) rather than an iTerm2 notification. foot's `osc_dispatch`
/// (case 9) ignores OSC 9 when the field up to the first `;` is consumed in full
/// by `strtoul(.., 10)` with no overflow (its `end == sep && errno == 0` test).
/// With no `;` at all it is a normal body-only notification.
fn is_conemu_progress(payload: &[u8]) -> bool {
    // The field before the ';' must parse exactly as foot's strtoul would.
    payload
        .iter()
        .position(|&b| b == b';')
        .is_some_and(|sep| strtoul_consumes_field(&payload[..sep]))
}

/// Whether C `strtoul(field, &end, 10)` would consume all of `field` with
/// `errno == 0` - i.e. `end` lands at the end of `field` and the whole thing is a
/// base-10 `unsigned long`. foot relies on this `end`-position test in two places:
/// the `[pct]` alpha of [`parse_legacy_color`] (the `]` must be where strtoul
/// stops) and the ConEmu-progress check in [`is_conemu_progress`] (`end == sep`).
///
/// Replicates `strtoul`: skip leading whitespace (C `isspace`), then an optional
/// single `+`/`-` sign, then base-10 digits. An empty field matches - strtoul
/// does no conversion and leaves `end` at the start (so `[]` is a valid 0-percent
/// alpha, and foot drops a `9;;...` escape). A non-empty field with no digit after
/// the optional sign does NOT match: strtoul rewinds `end` to the field start. The
/// magnitude must fit in `unsigned long`; overflow sets `ERANGE`, which foot
/// rejects (`unsigned long` is 64-bit on Hypothesis's LP64 targets).
fn strtoul_consumes_field(field: &[u8]) -> bool {
    if field.is_empty() {
        return true;
    }
    let mut i = 0;
    // C isspace (the "C" locale): space, tab, newline, vertical tab, form feed,
    // carriage return. Not Rust's `is_ascii_whitespace`, which omits 0x0b.
    while i < field.len() && matches!(field[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    if i < field.len() && matches!(field[i], b'+' | b'-') {
        i += 1;
    }
    // At least one digit, and every remaining byte must be one (strtoul stops at
    // the first non-digit, so any trailing byte would leave `end` short of `sep`).
    let digits = &field[i..];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    // Reject an overflowing magnitude, matching foot's `errno == 0`. The sign is
    // irrelevant here: strtoul flags `ERANGE` on the magnitude, then negates.
    let mut value: u64 = 0;
    for &d in digits {
        match value
            .checked_mul(10)
            .and_then(|v| v.checked_add((d - b'0') as u64))
        {
            Some(v) => value = v,
            None => return false,
        }
    }
    true
}

/// Which field/action an OSC 99 chunk's `p=` payload selects (foot's
/// `payload_type`). `Title`/`Body`/`Icon`/`Buttons` append to the assembled
/// notification; `Close`/`Alive` are control actions taken on `d=1`.
#[derive(PartialEq, Eq)]
enum PayloadType {
    Title,
    Body,
    Icon,
    Buttons,
    Close,
    Alive,
}

/// Decode a base64 OSC 99 string parameter (foot's `f`/`t`/`s`/`n` values are
/// base64-encoded UTF-8), returning `None` on invalid base64 or non-UTF-8.
fn b64_string(val: &[u8]) -> Option<String> {
    String::from_utf8(base64::decode(val)?).ok()
}

/// Parse an OSC 99 `w=` expire timeout the way foot's `kitty_notification`
/// does: `strtol` then accept when the value is fully consumed and
/// `<= INT32_MAX`, casting into `int32`. So an empty value is `0`, a too-large
/// positive is rejected, and an out-of-`i32` negative wraps as foot's cast.
/// `None` mirrors foot's `have_w` staying clear: the timeout overrides nothing,
/// so whatever the notification is already assembling stands.
fn parse_expire_ms(val: &[u8]) -> Option<i32> {
    let s = std::str::from_utf8(val).ok()?;
    // strtol("") returns 0 with the cursor left on the NUL, so foot accepts an
    // empty `w=` as 0. (A whitespace-only value leaves the cursor on the space
    // and foot rejects it -- `"".parse()` below rejects it likewise.)
    if s.is_empty() {
        return Some(0);
    }
    // strtol skips leading whitespace and stops at the first non-digit; foot
    // then requires the whole value consumed (`*end == '\0'`). Parse as `i64`
    // to span foot's `long`, reject `> INT32_MAX`, and truncate a sub-INT32_MIN
    // value the way foot's `int32_t expire_time = timeout` cast does.
    let n: i64 = s.trim_ascii_start().parse().ok()?;
    if n > i32::MAX as i64 {
        return None;
    }
    Some(n as i32)
}

/// The five message-type names OSC 99 shares between `s=` (sound) and `n=`
/// (icon), translated to their freedesktop `dialog-*` equivalents (foot's
/// table). Returns `None` for any other name, which is passed through unchanged.
fn map_message_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "error" => "dialog-error",
        "warn" | "warning" => "dialog-warning",
        "info" => "dialog-information",
        "question" => "dialog-question",
        _ => return None,
    })
}

/// Translate an OSC 99 `n=` symbolic icon name to a freedesktop icon name,
/// matching foot's table; an unlisted name is passed through (`notify-send -i`
/// resolves it as a themed icon name directly).
fn map_icon_name(name: &str) -> String {
    let mapped = map_message_type(name).unwrap_or(match name {
        "help" => "system-help",
        "file-manager" => "system-file-manager",
        "system-monitor" => "utilities-system-monitor",
        "text-editor" => "text-editor",
        other => other,
    });
    mapped.to_string()
}

/// The resolved disposition of an OSC 99 `s=` sound parameter. `silent` mutes,
/// `system` requests the daemon default (no explicit sound), any other name is a
/// freedesktop sound name (message types translated via [`map_message_type`]).
enum SoundSpec {
    Mute,
    Default,
    Named(String),
}

fn parse_sound(name: &str) -> SoundSpec {
    match name {
        "silent" => SoundSpec::Mute,
        "system" => SoundSpec::Default,
        other => SoundSpec::Named(map_message_type(other).unwrap_or(other).to_string()),
    }
}

/// The `sdbm` string hash foot uses to turn an OSC-8 `id=` value into a numeric
/// id (`util.h::sdbm_hash`): `hash = c + (hash << 6) + (hash << 16) - hash`,
/// in wrapping `u64` arithmetic.
fn sdbm_hash(s: &[u8]) -> u64 {
    let mut hash: u64 = 0;
    for &c in s {
        // foot's sdbm_hash (util.h) reads each byte through `int c = *s` with a
        // SIGNED `char`, so a byte >= 0x80 is sign-extended to a negative int (and
        // then wraps into the u64 mix). Replicate the sign extension so an `id=`
        // value with high bytes hashes identically.
        let c = c as i8 as i64 as u64;
        hash = c
            .wrapping_add(hash << 6)
            .wrapping_add(hash << 16)
            .wrapping_sub(hash);
    }
    hash
}

/// A random default OSC-8 id, for links that carry no explicit `id=`. Mirrors
/// foot's `(uint64_t)rand() << 32 | rand()` so distinct links don't merge by
/// both defaulting to id 0 (`rand()` is non-negative, so the casts are exact).
fn osc8_default_id() -> u64 {
    // SAFETY: `rand()` is a pure libc call with no preconditions.
    let hi = unsafe { libc::rand() } as u64;
    let lo = unsafe { libc::rand() } as u64;
    hi << 32 | lo
}

#[cfg(test)]
#[path = "osc_tests.rs"]
mod tests;
