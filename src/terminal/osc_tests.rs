use super::*;
use crate::terminal::Terminal;
use crate::terminal::dcs::DCS_MAX;
use crate::terminal::vt::OSC_MAX;

/// Whether the build's OSC 52 policy lets a program write the clipboard (foot's
/// `security.osc52`). A denied copy records no clipboard op, by design, so the
/// tests that feed a set sequence and read the op back out have nothing to
/// inspect and skip.
fn osc52_copy_allowed() -> bool {
    matches!(OSC52, Osc52::Enabled | Osc52::CopyEnabled)
}

/// [`osc52_copy_allowed`] for the query direction, which the policy gates
/// separately.
fn osc52_query_allowed() -> bool {
    matches!(OSC52, Osc52::Enabled | Osc52::PasteEnabled)
}

#[test]
fn sdbm_hash_matches_foot() {
    // foot's sdbm: hash = c + (hash<<6) + (hash<<16) - hash, wrapping u64.
    // Hand-computed reference for "id": 'i'=105, 'd'=100.
    let h_i = 105u64;
    let h_id = 100u64
        .wrapping_add(h_i << 6)
        .wrapping_add(h_i << 16)
        .wrapping_sub(h_i);
    assert_eq!(sdbm_hash(b"id"), h_id);
    // Empty input hashes to 0; the function is deterministic.
    assert_eq!(sdbm_hash(b""), 0);
    assert_eq!(sdbm_hash(b"abc"), sdbm_hash(b"abc"));
    // A byte >= 0x80 is sign-extended (foot's signed `char`): a lone 0xFF reads
    // as int -1, so it hashes to (u64)(-1), not 255.
    assert_eq!(sdbm_hash(&[0xff]), 0xffff_ffff_ffff_ffff);
}

#[test]
fn osc8_open_sets_and_close_clears_the_pen() {
    let mut term = Terminal::new(4, 20);
    // Two explicit-id opens with the same id hash to the same pen id.
    term.feed(b"\x1b]8;id=x;http://a\x1b\\");
    assert_eq!(term.vt.osc8.uri.as_deref(), Some(b"http://a".as_slice()));
    assert_eq!(term.vt.osc8.id, sdbm_hash(b"x"));
    // Empty URI closes the link.
    term.feed(b"\x1b]8;;\x1b\\");
    assert_eq!(term.vt.osc8.uri, None);
    assert_eq!(term.vt.osc8.id, 0);
    // A malformed payload (no ';' separating params from URI) is ignored.
    term.feed(b"\x1b]8;noseparator\x1b\\");
    assert_eq!(term.vt.osc8.uri, None);
}

#[test]
fn osc8_non_utf8_uri_is_stored_not_dropped() {
    // foot stores the OSC-8 URI as raw bytes and opens whatever bytes the field
    // holds; a non-UTF-8 URI must therefore be kept, not silently dropped.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]8;;http://\xff\xfe/x\x1b\\");
    assert_eq!(
        term.vt.osc8.uri.as_deref(),
        Some(b"http://\xff\xfe/x".as_slice())
    );
}

#[test]
fn osc52_set_decodes_base64() {
    if !osc52_copy_allowed() {
        return;
    }
    let mut term = Terminal::new(4, 20);
    // ESC ] 52 ; c ; <base64 "hi"> BEL  -> copy "hi" to the clipboard.
    term.feed(b"\x1b]52;c;aGk=\x07");
    match term.clipboard.as_slice() {
        [
            ClipboardOp::Set {
                clipboard: true,
                primary: false,
                text,
            },
        ] => {
            assert_eq!(text.as_deref(), Some("hi"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn osc52_empty_target_is_clipboard_and_empty_data_clears() {
    if !osc52_copy_allowed() {
        return;
    }
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]52;;\x07"); // empty targets, empty data
    match term.clipboard.as_slice() {
        [
            ClipboardOp::Set {
                clipboard: true,
                primary: false,
                text: None,
            },
        ] => {}
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn osc52_primary_target() {
    if !osc52_copy_allowed() {
        return;
    }
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]52;p;aGk=\x07");
    match term.clipboard.as_slice() {
        [
            ClipboardOp::Set {
                clipboard: false,
                primary: true,
                text,
            },
        ] => {
            assert_eq!(text.as_deref(), Some("hi"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn osc52_query_records_source_and_terminator() {
    if !osc52_query_allowed() {
        return;
    }
    let mut term = Terminal::new(4, 20);
    // BEL-terminated clipboard query.
    term.feed(b"\x1b]52;c;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, default_clipboard: false, bel: true }]
            if sources.as_slice() == [(false, b'c')]
    ));
    // ST-terminated primary query.
    term.clipboard.clear();
    term.feed(b"\x1b]52;p;?\x1b\\");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, default_clipboard: false, bel: false }]
            if sources.as_slice() == [(true, b'p')]
    ));
}

#[test]
fn osc52_empty_target_query_defaults_clipboard() {
    if !osc52_query_allowed() {
        return;
    }
    let mut term = Terminal::new(4, 20);
    // `OSC 52 ; ; ?` (empty target): foot always replies with `c`, even on an
    // empty clipboard (from_clipboard=true with no has-data check), so the parser
    // flags `default_clipboard` to make window.rs reply unconditionally.
    term.feed(b"\x1b]52;;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, default_clipboard: true, bel: true }]
            if sources.as_slice() == [(false, b'c')]
    ));
}

#[test]
fn osc52_repeated_targets_list_each_selection_once() {
    if !osc52_query_allowed() {
        return;
    }
    // `window.rs` replies from the first source that holds data, and "holds
    // data" is a property of the selection, not of the letter naming it - so a
    // repeat can never be reached. Listing it would only let a program on the
    // PTY size this vec, and the OSC payload has no cap.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]52;cccc;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, .. }] if sources.as_slice() == [(false, b'c')]
    ));

    // `p` and `s` are both the primary: listed once, echoing whichever came
    // first, and the order of the two selections is still the listed one.
    term.clipboard.clear();
    term.feed(b"\x1b]52;spcp;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, .. }] if sources.as_slice() == [(true, b's'), (false, b'c')]
    ));

    // The result does not grow with the payload: the same two entries come back
    // whatever precedes them, which is the property that bounds the vec. The
    // OSC payload itself has no cap, so a program picks this length.
    for junk in [0usize, 7, 5000] {
        term.clipboard.clear();
        let mut payload = b"\x1b]52;".to_vec();
        payload.extend(std::iter::repeat_n(b'x', junk));
        payload.extend(b"pcpcpc;?\x07");
        term.feed(&payload);
        assert!(
            matches!(
                term.clipboard.as_slice(),
                [ClipboardOp::Query { sources, .. }]
                    if sources.as_slice() == [(true, b'p'), (false, b'c')]
            ),
            "junk run of {junk} changed the source list"
        );
    }
}

#[test]
fn osc52_multi_target_query_keeps_listed_order() {
    if !osc52_query_allowed() {
        return;
    }
    // foot tries the listed selectors in order and replies with the first
    // that has data; `window.rs` resolves "has data", so the parser must
    // preserve the order (clipboard before primary for `cp`, primary first
    // for `pc`) rather than hard-coding clipboard-preferred.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]52;cp;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, .. }] if sources.as_slice() == [(false, b'c'), (true, b'p')]
    ));

    term.clipboard.clear();
    term.feed(b"\x1b]52;pc;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, .. }] if sources.as_slice() == [(true, b'p'), (false, b'c')]
    ));

    // Empty target list defaults to clipboard.
    term.clipboard.clear();
    term.feed(b"\x1b]52;;?\x07");
    assert!(matches!(
        term.clipboard.as_slice(),
        [ClipboardOp::Query { sources, .. }] if sources.as_slice() == [(false, b'c')]
    ));
}

#[test]
fn parses_rgb_and_legacy_forms() {
    // `rgb:` with two and one hex digits per channel.
    assert_eq!(parse_color("rgb:ff/00/80"), Some(0xff_00_80));
    assert_eq!(parse_color("rgb:f/0/8"), Some(0xf0_00_80));
    // `rgba:` requires its 4th channel (foot's parse_rgb); the alpha is dropped.
    assert_eq!(parse_color("rgba:ff/00/80/cc"), Some(0xff_00_80));
    assert_eq!(parse_color("rgba:ff/00/80"), None); // 3-channel rgba is rejected
    // An empty `rgb:`/`rgba:` channel is rejected (foot accepts it as 0; port.rst:
    // rgb-empty-channel-reject).
    assert_eq!(parse_color("rgb:/ff/ff"), None);
    assert_eq!(parse_color("rgb:ff//ff"), None);
    assert_eq!(parse_color("rgb:ff/ff/"), None);
    assert_eq!(parse_color("rgba:11/22/33/"), None);
    // Legacy `#` forms scale the most-significant bits the same way.
    assert_eq!(parse_color("#ff0080"), Some(0xff_00_80));
    assert_eq!(parse_color("#f08"), Some(0xf0_00_80));
    // A `[percent]` alpha prefix is parsed and ignored.
    assert_eq!(parse_color("[50]#00ff00"), Some(0x00_ff_00));
    // Garbage is rejected.
    assert_eq!(parse_color("not-a-color"), None);
    assert_eq!(parse_color("#12"), None); // length not a multiple of 3
    // An empty hex body is rejected (foot accepts `#` as black; port.rst:
    // legacy-empty-hex-reject).
    assert_eq!(parse_color("#"), None);
    assert_eq!(parse_color("[50]#"), None);
}

#[test]
fn malformed_hex_digit_rejects_whole_color() {
    // A bad hex digit rejects the colour (palette unchanged). foot instead
    // treats a bad digit as 0 and accepts the spec; Hypothesis matches the real
    // X11 XParseColor (fails on a bad spec) and VTE (vte 0.81.0-84-gf2f37d86,
    // the gtk+/pango parser). (port.rst: xparsecolor-bad-digit)
    assert_eq!(parse_color("rgb:gg/00/00"), None); // foot -> 0x00_00_00
    assert_eq!(parse_color("rgb:ff/0z/00"), None);
    assert_eq!(parse_color("#ff0g80"), None); // legacy `#` form, bad digit
    // A well-formed spec still parses (sanity).
    assert_eq!(parse_color("rgb:ff/00/80"), Some(0xff_00_80));
}

#[test]
fn legacy_bracket_alpha_strtoul_leniency() {
    // foot parses the `[pct]` alpha with strtoul, so leading whitespace, a +/-
    // sign, an empty body (`[]` -> 0), and values beyond u32 are all accepted; the
    // alpha is dropped. The old parse::<u32> rejected every one of these.
    assert_eq!(parse_color("[ 50]#00ff00"), Some(0x00_ff_00)); // leading whitespace
    assert_eq!(parse_color("[+50]#00ff00"), Some(0x00_ff_00)); // leading + sign
    assert_eq!(parse_color("[-50]#00ff00"), Some(0x00_ff_00)); // leading - sign
    assert_eq!(parse_color("[]#00ff00"), Some(0x00_ff_00)); // empty -> percent 0
    assert_eq!(parse_color("[5000000000]#00ff00"), Some(0x00_ff_00)); // > u32, fits u64
    // strtoul must still consume the whole bracket body: a whitespace-only body
    // (no digit) and a trailing non-digit leave `end` short of `]`, so the whole
    // spec is rejected.
    assert_eq!(parse_color("[ ]#00ff00"), None);
    assert_eq!(parse_color("[50x]#00ff00"), None);
    // A magnitude past u64 overflows (foot's ERANGE) and is rejected.
    assert_eq!(parse_color("[99999999999999999999999]#00ff00"), None);
}

// Desktop-notification tests (OSC 9 / 777 / 99), grouped as a unit: they share
// the `shows` / `show_simple` helpers below and the types those speak in.
mod notify {
    use crate::terminal::{Notification, NotificationOp, NotifyWhen, Terminal, Urgency};

    /// The `Show` notifications among the queued ops (the common assertion here);
    /// other op kinds are checked explicitly where relevant.
    fn shows(term: &Terminal) -> Vec<&Notification> {
        term.notification_ops
            .iter()
            .filter_map(|op| match op {
                NotificationOp::Show(n) => Some(n.as_ref()),
                _ => None,
            })
            .collect()
    }

    /// A single queued `Show` op for `title`/`body` (the OSC 9/777 shape).
    fn show_simple(title: &str, body: Option<&str>) -> NotificationOp {
        NotificationOp::Show(Box::new(Notification::simple(
            title.to_string(),
            body.map(str::to_string),
        )))
    }

    #[test]
    fn osc99_repeated_type_joins_comma_separated() {
        // `t=` may repeat within one escape and foot joins the values rather than
        // taking the last (osc.c). Appended in place here: foot rebuilds the whole
        // string per repeat, which is quadratic in a payload nothing bounds.
        let mut term = Terminal::new(4, 20);
        // t=QQ== -> "A", t=Qg== -> "B", t=Qw== -> "C".
        term.feed(b"\x1b]99;i=1:d=1:t=QQ==:t=Qg==:t=Qw==;body\x1b\\");
        let s = shows(&term);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].category.as_deref(), Some("A,B,C"));

        // A single `t=` is the value itself, with no separator.
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=1:d=1:t=QQ==;body\x1b\\");
        assert_eq!(shows(&term)[0].category.as_deref(), Some("A"));
    }

    #[test]
    fn osc99_type_joins_across_escapes() {
        // The join continues across the escapes assembling one notification, not
        // just within an escape: the category is merged into the pending
        // notification as each chunk arrives. Same comma-separated result, and
        // appended in place on this path too. (port.rst: osc99-category-join-quadratic)
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=1:d=0:t=QQ==;\x1b\\");
        term.feed(b"\x1b]99;i=1:d=0:t=Qg==:t=Qw==;\x1b\\");
        term.feed(b"\x1b]99;i=1:d=1:t=RA==;body\x1b\\");
        assert_eq!(shows(&term)[0].category.as_deref(), Some("A,B,C,D"));
    }

    #[test]
    fn osc9_notification_title_and_body() {
        let mut term = Terminal::new(4, 20);
        // OSC 9: iTerm2 growl. foot routes it through osc_notify, splitting the
        // first ';' into title/body (the body may itself contain ';').
        term.feed(b"\x1b]9;Build done;see log;line 2\x07");
        assert_eq!(
            term.notification_ops.as_slice(),
            [show_simple("Build done", Some("see log;line 2"))]
        );
    }

    #[test]
    fn osc9_body_only_has_no_separate_body() {
        let mut term = Terminal::new(4, 20);
        // No ';' -> the whole payload is the title, body is None.
        term.feed(b"\x1b]9;Hello\x07");
        assert_eq!(
            term.notification_ops.as_slice(),
            [show_simple("Hello", None)]
        );
    }

    #[test]
    fn osc9_conemu_progress_escape_is_ignored() {
        let mut term = Terminal::new(4, 20);
        // `OSC 9 ; <n> ; ...` is ConEmu/Windows-Terminal progress, not a
        // notification: a numeric leading field makes foot drop it.
        term.feed(b"\x1b]9;4;50\x07");
        assert!(term.notification_ops.is_empty());
        // An empty leading field (`9;;text`) is likewise dropped (foot's end==sep).
        term.feed(b"\x1b]9;;text\x07");
        assert!(term.notification_ops.is_empty());
        // strtoul skips leading whitespace and accepts a `+`/`-` sign, so these
        // numeric fields are also progress, not notifications (foot's end==sep).
        term.feed(b"\x1b]9; 4;50\x07");
        term.feed(b"\x1b]9;+4;50\x07");
        term.feed(b"\x1b]9;-4;50\x07");
        assert!(term.notification_ops.is_empty());
        // A magnitude past `unsigned long` overflows (foot's errno != 0), so it is
        // a real notification rather than progress.
        term.feed(b"\x1b]9;99999999999999999999999;body\x07");
        assert_eq!(shows(&term).len(), 1);
        assert_eq!(shows(&term)[0].title, "99999999999999999999999");
        // A non-numeric leading field is a real notification too.
        term.notification_ops.clear();
        term.feed(b"\x1b]9;4 files;done\x07");
        assert_eq!(shows(&term).len(), 1);
        assert_eq!(shows(&term)[0].title, "4 files");
    }

    #[test]
    fn osc777_notify_command_only() {
        let mut term = Terminal::new(4, 20);
        // OSC 777 carries a "<command>;<string>" body; only `notify` is handled.
        term.feed(b"\x1b]777;notify;Title;Body\x1b\\");
        assert_eq!(
            term.notification_ops.as_slice(),
            [show_simple("Title", Some("Body"))]
        );
        // A different command (or no ';') is ignored.
        term.notification_ops.clear();
        term.feed(b"\x1b]777;matcher;foo\x1b\\");
        assert!(term.notification_ops.is_empty());
        term.feed(b"\x1b]777;notify\x1b\\");
        assert!(term.notification_ops.is_empty());
        // foot prefix-matches via strncmp(.., param_brk - string), so `not;..`
        // and an empty command field would fire there; hypothesis requires the exact
        // word, so both are ignored. port.rst: osc777-notify-prefix-match.
        term.feed(b"\x1b]777;not;Title;Body\x1b\\");
        term.feed(b"\x1b]777;;Title;Body\x1b\\");
        assert!(term.notification_ops.is_empty());
    }

    #[test]
    fn osc_notify_drops_empty_title_and_invalid_utf8() {
        let mut term = Terminal::new(4, 20);
        // Empty/all-';' payload carries no title -> nothing queued.
        term.feed(b"\x1b]9;\x07");
        term.feed(b"\x1b]9;;;\x07");
        assert!(term.notification_ops.is_empty());
        // Leading ';' are skipped, so ";Title" yields title "Title", body None.
        term.feed(b"\x1b]777;notify;;Only\x1b\\");
        assert_eq!(shows(&term).len(), 1);
        assert_eq!(shows(&term)[0].title, "Only");
        assert_eq!(shows(&term)[0].body, None);
        // Invalid UTF-8 in the title drops the whole notification.
        term.notification_ops.clear();
        term.feed(b"\x1b]9;ab\xff;body\x07");
        assert!(term.notification_ops.is_empty());
    }

    /// Base64-encode `data` for an OSC 99 string parameter (`f`/`t`/`s`/`n`).
    fn b64(data: impl AsRef<[u8]>) -> String {
        String::from_utf8(base64::encode(data.as_ref())).unwrap()
    }

    #[test]
    fn osc99_single_escape_title_only() {
        let mut term = Terminal::new(4, 20);
        // Empty metadata, default p=title, default d=1 -> a complete title-only note.
        term.feed(b"\x1b]99;;Hi\x1b\\");
        assert_eq!(term.notification_ops.as_slice(), [show_simple("Hi", None)]);
        // foot defaults: Unfocused gating + a click raises the window (focus on).
        assert_eq!(shows(&term)[0].when, NotifyWhen::Unfocused);
        assert!(shows(&term)[0].focus);
        assert!(!shows(&term)[0].report_activated);
        assert!(!shows(&term)[0].report_closed);
    }

    #[test]
    fn osc99_repeated_activation_accumulates() {
        let mut term = Terminal::new(4, 20);
        // Two `a=` in one escape: foot keeps focus/report in function-scoped
        // locals, so the second `a=` must not reset the focus the first turned
        // off. `a=-focus` then `a=report` -> focus off, report on.
        term.feed(b"\x1b]99;a=-focus:a=report;Hi\x1b\\");
        assert!(!shows(&term)[0].focus);
        assert!(shows(&term)[0].report_activated);
    }

    #[test]
    fn osc99_chunked_title_then_body() {
        let mut term = Terminal::new(4, 20);
        // d=0 keeps the notification open: nothing delivered yet, but buffered.
        term.feed(b"\x1b]99;i=1:d=0:p=title;Build\x1b\\");
        assert!(term.notification_ops.is_empty());
        assert!(term.pending_notification.is_some());
        // Same id, p=body, d=1 -> append body and finalise.
        term.feed(b"\x1b]99;i=1:d=1:p=body;done\x1b\\");
        assert_eq!(shows(&term)[0].title, "Build");
        assert_eq!(shows(&term)[0].body.as_deref(), Some("done"));
        assert_eq!(shows(&term)[0].id.as_deref(), Some("1"));
        // The in-progress slot is cleared once finalised.
        assert!(term.pending_notification.is_none());
    }

    #[test]
    fn osc99_metadata_maps_to_fields() {
        let mut term = Terminal::new(4, 20);
        let seq = format!(
            "\x1b]99;u=2:w=5000:f={}:t={};Hello\x1b\\",
            b64("myapp"),
            b64("im.received")
        );
        term.feed(seq.as_bytes());
        let note = shows(&term)[0];
        assert_eq!(note.title, "Hello");
        assert_eq!(note.urgency, Some(Urgency::Critical));
        assert_eq!(note.expire_ms, Some(5000));
        assert_eq!(note.app_id.as_deref(), Some("myapp"));
        assert_eq!(note.category.as_deref(), Some("im.received"));
    }

    #[test]
    fn osc99_expire_ms_strtol_semantics() {
        // foot parses w= with strtol then accepts when fully consumed and
        // <= INT32_MAX, casting into int32 (kitty_notification): an empty value
        // is 0, a too-large positive is rejected (no override, so the default
        // None stands), and an out-of-i32 negative wraps as the int32 cast.
        let mut term = Terminal::new(4, 20);
        let cases: [(&[u8], Option<i32>); 4] = [
            (b"\x1b]99;w=;Hi\x1b\\", Some(0)),
            (b"\x1b]99;w=-1;Hi\x1b\\", Some(-1)),
            (b"\x1b]99;w=99999999999;Hi\x1b\\", None),
            (b"\x1b]99;w=-4294967295;Hi\x1b\\", Some(1)),
        ];
        for (seq, want) in cases {
            term.notification_ops.clear();
            term.feed(seq);
            assert_eq!(shows(&term)[0].expire_ms, want, "seq: {seq:?}");
        }
    }

    #[test]
    fn osc99_repeated_field_keeps_prior_on_failure() {
        // foot overwrites f= (app-id) only on a successful base64 decode, keeping
        // the prior value when a later f= in the same escape fails to decode.
        let mut term = Terminal::new(4, 20);
        let seq = format!("\x1b]99;f={}:f=@@@@;Hi\x1b\\", b64("good"));
        term.feed(seq.as_bytes());
        assert_eq!(shows(&term)[0].app_id.as_deref(), Some("good"));
    }

    #[test]
    fn osc99_invalid_metadata_applies_the_default() {
        // foot raises `have_c`/`have_o`/`have_u` on seeing the key, before the
        // value is inspected (`kitty_notification`), so an unrecognised value
        // writes the default rather than leaving the previous chunk's field.
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=x:d=0:u=2:o=invisible:c=1:w=5000;Hi\x1b\\");
        term.feed(b"\x1b]99;i=x:d=1:u=9:o=bogus:c=z:w=nope;\x1b\\");
        let note = shows(&term)[0];
        // The id matches, so this is the same notification being assembled: what
        // follows is the second chunk resetting fields, not a fresh builder.
        assert_eq!(note.title, "Hi");
        assert_eq!(note.urgency, Some(Urgency::Normal));
        assert_eq!(note.when, NotifyWhen::Always);
        assert!(!note.report_closed);
        // `w=` is the exception: foot raises `have_w` only once the parse
        // succeeds, so the malformed timeout keeps the first chunk's value.
        assert_eq!(note.expire_ms, Some(5000));
    }

    #[test]
    fn osc99_invalid_repeat_keeps_running_value() {
        // Within one escape foot's locals carry across parameters, so an
        // unrecognised repeat never resets what an earlier one set.
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;u=2:u=9:o=invisible:o=bogus:c=1:c=z;Hi\x1b\\");
        let note = shows(&term)[0];
        assert_eq!(note.urgency, Some(Urgency::Critical));
        assert_eq!(note.when, NotifyWhen::Invisible);
        assert!(note.report_closed);
    }

    #[test]
    fn osc99_repeated_done_flag_exact_match() {
        // foot changes d= only on an exact 0/1: d=0 then an invalid d=2 leaves
        // done=false, so the escape does NOT deliver (the prior `!= "0"` test
        // would flip it true and finalise early).
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=x:d=0:d=2:p=title;Hi\x1b\\");
        assert!(term.notification_ops.is_empty());
        // A later d=1 with the same id finalises and delivers.
        term.feed(b"\x1b]99;i=x:d=1;\x1b\\");
        assert_eq!(shows(&term)[0].title, "Hi");
    }

    #[test]
    fn osc99_empty_id_query_echoes_empty() {
        // foot stores an empty i= as a non-NULL "" and echoes it verbatim in the
        // p=? reply (id != NULL ? id : "0"); only a wholly absent id becomes "0".
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=:p=?;\x1b\\");
        let reply = std::str::from_utf8(&term.reply).unwrap();
        assert!(reply.starts_with("\x1b]99;i=:p=?;"), "reply was: {reply:?}");
    }

    #[test]
    fn osc99_invalid_id_is_dropped() {
        // foot validates the i= charset [a-zA-Z0-9_-+.] (verify_kitty_id_is_valid)
        // and keeps NULL on an invalid id; Hypothesis used to accept it as-is (D).
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=abc-1;Hi\x1b\\");
        assert_eq!(shows(&term)[0].id.as_deref(), Some("abc-1"));

        // A space is out of charset -> the id is dropped (None); the note still shows.
        term.notification_ops.clear();
        term.feed(b"\x1b]99;i=a b;There\x1b\\");
        let note = shows(&term)[0];
        assert_eq!(note.id, None, "an out-of-charset id must be dropped");
        assert_eq!(note.title, "There");
    }

    #[test]
    fn osc99_base64_payload_decoded_and_validated() {
        let mut term = Terminal::new(4, 20);
        // e=1: the payload is base64(UTF-8).
        let seq = format!("\x1b]99;e=1;{}\x1b\\", b64("caf\u{e9}"));
        term.feed(seq.as_bytes());
        assert_eq!(shows(&term)[0].title, "caf\u{e9}");
        // Invalid base64 drops the chunk (nothing queued, no in-progress slot left).
        term.notification_ops.clear();
        term.feed(b"\x1b]99;e=1;@@@\x1b\\");
        assert!(term.notification_ops.is_empty());
    }

    #[test]
    fn osc99_when_always_overrides_focus_gate() {
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;o=always;Hi\x1b\\");
        assert_eq!(shows(&term)[0].when, NotifyWhen::Always);
    }

    #[test]
    fn osc99_id_mismatch_discards_in_progress() {
        let mut term = Terminal::new(4, 20);
        // Open a notification under id 1...
        term.feed(b"\x1b]99;i=1:d=0:p=title;part\x1b\\");
        // ...then a different id arrives complete: the half-built id-1 is discarded.
        term.feed(b"\x1b]99;i=2:d=1;X\x1b\\");
        assert_eq!(shows(&term).len(), 1);
        assert_eq!(shows(&term)[0].title, "X");
    }

    #[test]
    fn osc99_sound_dispositions() {
        let mut term = Terminal::new(4, 20);
        // A named message-type sound maps to its freedesktop name.
        term.feed(format!("\x1b]99;s={};Hi\x1b\\", b64("error")).as_bytes());
        assert_eq!(shows(&term)[0].sound.as_deref(), Some("dialog-error"));
        assert!(!shows(&term)[0].mute);
        // `silent` mutes; no explicit sound name.
        term.notification_ops.clear();
        term.feed(format!("\x1b]99;s={};Hi\x1b\\", b64("silent")).as_bytes());
        assert!(shows(&term)[0].mute);
        assert_eq!(shows(&term)[0].sound, None);
        // `system` uses the daemon default: neither muted nor a named sound.
        term.notification_ops.clear();
        term.feed(format!("\x1b]99;s={};Hi\x1b\\", b64("system")).as_bytes());
        assert!(!shows(&term)[0].mute);
        assert_eq!(shows(&term)[0].sound, None);
    }

    #[test]
    fn osc99_icon_name_mapping() {
        let mut term = Terminal::new(4, 20);
        // A special name is translated; an arbitrary name passes through.
        term.feed(format!("\x1b]99;n={};Hi\x1b\\", b64("file-manager")).as_bytes());
        assert_eq!(shows(&term)[0].icon.as_deref(), Some("system-file-manager"));
        term.notification_ops.clear();
        term.feed(format!("\x1b]99;n={};Hi\x1b\\", b64("firefox")).as_bytes());
        assert_eq!(shows(&term)[0].icon.as_deref(), Some("firefox"));
    }

    #[test]
    fn osc99_buttons_attach_to_notification() {
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=1:d=0:p=title;Choose\x1b\\");
        // Buttons are U+2028-separated labels, carried on the same notification.
        term.feed("\x1b]99;i=1:d=1:p=buttons;Yes\u{2028}No\x1b\\".as_bytes());
        assert_eq!(shows(&term)[0].title, "Choose");
        assert_eq!(shows(&term)[0].actions, vec!["Yes", "No"]);
    }

    #[test]
    fn osc99_buttons_keep_u20xx_punctuation() {
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;i=1:d=0:p=title;Pick\x1b\\");
        // A label with an em dash (U+2014 = E2 80 94) or a curly apostrophe
        // (U+2019 = E2 80 99) must survive intact: foot splits on the bytes of
        // U+2028 individually and would fragment these at their E2/80 bytes, then
        // drop the invalid-UTF-8 tail. Hypothesis splits on the real U+2028 character.
        term.feed("\x1b]99;i=1:d=1:p=buttons;A\u{2014}B\u{2028}Don\u{2019}t\x1b\\".as_bytes());
        assert_eq!(shows(&term)[0].actions, vec!["A\u{2014}B", "Don\u{2019}t"]);
    }

    #[test]
    fn osc99_category_chunks_comma_join() {
        let mut term = Terminal::new(4, 20);
        // Repeated `t=` within one escape, and a `t=` on a later chunk, join
        // comma-separated (foot's `kitty_notification`, osc.c) rather than
        // overwriting.
        term.feed(
            format!(
                "\x1b]99;i=1:d=0:t={}:t={};Hi\x1b\\",
                b64("email"),
                b64("im")
            )
            .as_bytes(),
        );
        term.feed(format!("\x1b]99;i=1:d=1:t={};x\x1b\\", b64("urgent")).as_bytes());
        assert_eq!(shows(&term)[0].category.as_deref(), Some("email,im,urgent"));
    }

    #[test]
    fn osc99_icon_shortest_decoded_name_wins() {
        let mut term = Terminal::new(4, 20);
        // Among one escape's `n=` names foot keeps the shortest *decoded* one and
        // maps it afterwards: `error` (5) beats a longer raw name even though it
        // expands to the 12-char `dialog-error`. Comparing the mapped forms (as a
        // naive port would) flips this.
        term.feed(format!("\x1b]99;n={}:n={};Hi\x1b\\", b64("abcdefgh"), b64("error")).as_bytes());
        assert_eq!(shows(&term)[0].icon.as_deref(), Some("dialog-error"));

        // Across chunks the icon is last-writer-wins (foot osc.c), not
        // shortest: a later `n=` replaces an earlier, shorter one.
        let mut term = Terminal::new(4, 20);
        term.feed(format!("\x1b]99;i=2:d=0:n={};Hi\x1b\\", b64("ab")).as_bytes());
        term.feed(format!("\x1b]99;i=2:d=1:n={};x\x1b\\", b64("firefox")).as_bytes());
        assert_eq!(shows(&term)[0].icon.as_deref(), Some("firefox"));
    }

    #[test]
    fn osc99_body_only_keeps_title_empty() {
        let mut term = Terminal::new(4, 20);
        // A `p=body`-only notification finishes with an empty title and the body
        // set; `window.rs` promotes the body to the (mandatory) summary at delivery
        // (foot notify.c). The terminal layer keeps them distinct.
        term.feed(b"\x1b]99;p=body;Hello world\x1b\\");
        let note = shows(&term)[0];
        assert_eq!(note.title, "");
        assert_eq!(note.body.as_deref(), Some("Hello world"));
    }

    #[test]
    fn osc99_empty_title_chunk_still_shows() {
        let mut term = Terminal::new(4, 20);
        // An empty `p=title` chunk (d=1 default): foot sets a non-NULL "" title, so
        // the show gate (`title != NULL`) fires an empty notification. Hypothesis used
        // to drop it as "no title/body text".
        term.feed(b"\x1b]99;p=title;\x1b\\");
        assert_eq!(shows(&term).len(), 1);
        assert_eq!(shows(&term)[0].title, "");
        assert_eq!(shows(&term)[0].body, None);

        // But an assembly that receives NO title/body chunk at all (here an
        // icon-only chunk) still produces nothing - foot's title==NULL &&
        // body==NULL gate.
        let mut term = Terminal::new(4, 20);
        term.feed(b"\x1b]99;p=icon;data\x1b\\");
        assert!(shows(&term).is_empty());
    }

    #[test]
    fn osc99_activation_and_close_flags() {
        let mut term = Terminal::new(4, 20);
        // a=report -> report activation but keep focus; c=1 -> report close.
        term.feed(b"\x1b]99;a=report:c=1;Hi\x1b\\");
        let note = shows(&term)[0];
        assert!(note.focus);
        assert!(note.report_activated);
        assert!(note.report_closed);
        // a=-focus turns off click-to-focus.
        term.notification_ops.clear();
        term.feed(b"\x1b]99;a=-focus;Hi\x1b\\");
        assert!(!shows(&term)[0].focus);
    }

    #[test]
    fn osc99_close_and_alive_emit_ops() {
        let mut term = Terminal::new(4, 20);
        // p=close with an id closes that notification.
        term.feed(b"\x1b]99;i=5:p=close;\x1b\\");
        assert_eq!(
            term.notification_ops.as_slice(),
            [NotificationOp::Close { id: "5".into() }]
        );
        // p=alive queries liveness; no id -> "0".
        term.notification_ops.clear();
        term.feed(b"\x1b]99;p=alive;\x1b\\");
        assert_eq!(
            term.notification_ops.as_slice(),
            [NotificationOp::QueryAlive { id: "0".into() }]
        );
    }

    #[test]
    fn osc99_icon_data_caches_then_referenced() {
        let mut term = Terminal::new(4, 20);
        // g= + p=icon raw bytes populate the cache and show nothing on their own.
        let png = [0x89u8, 0x50, 0x4e, 0x47];
        term.feed(format!("\x1b]99;g=ic1:p=icon:e=1;{}\x1b\\", b64(png)).as_bytes());
        assert_eq!(
            term.notification_ops.as_slice(),
            [NotificationOp::CacheIcon {
                id: "ic1".into(),
                symbolic: None,
                data: png.to_vec(),
            }]
        );
        // A later notification references the cached icon by id.
        term.notification_ops.clear();
        term.feed(b"\x1b]99;g=ic1;Hi\x1b\\");
        assert_eq!(shows(&term)[0].icon_cache_id.as_deref(), Some("ic1"));
    }

    #[test]
    fn osc99_buttons_split_on_real_u2028() {
        let mut term = Terminal::new(4, 20);
        // Buttons are U+2028-separated; a label holds an em dash (U+2014 = E2 80
        // 94). foot's strtok_r splits on the bytes E2/80/A8, fragmenting the dash;
        // hypothesis splits on the real U+2028, keeping the label whole.
        // (port.rst: osc99-buttons-real-u2028)
        term.feed(b"\x1b]99;i=b:d=0:p=title;Hi\x1b\\");
        term.feed("\x1b]99;i=b:d=1:p=buttons;Yes\u{2028}No\u{2014}Maybe\x1b\\".as_bytes());
        assert_eq!(
            shows(&term)[0].actions,
            vec!["Yes".to_string(), "No\u{2014}Maybe".to_string()]
        );
    }

    #[test]
    fn osc99_query_id_order_independent() {
        let mut term = Terminal::new(4, 20);
        // `i=` AFTER `p=?`: hypothesis parses all metadata before replying, so it still
        // echoes the id; foot's inline p=? would reply i=0 (it stops at p=?).
        // port.rst: osc99-query-id-order.
        term.feed(b"\x1b]99;p=?:i=foo;\x1b\\");
        let reply = std::str::from_utf8(&term.reply).unwrap();
        assert!(
            reply.starts_with("\x1b]99;i=foo:p=?;"),
            "reply was: {reply:?}"
        );
    }

    #[test]
    fn osc99_capability_query_reply() {
        let mut term = Terminal::new(4, 20);
        // p=? -> reply advertising the full feature set, echoing the request id and
        // ST terminator (the query was ST-framed).
        term.feed(b"\x1b]99;i=7:p=?;\x1b\\");
        assert!(term.notification_ops.is_empty());
        let reply = std::str::from_utf8(&term.reply).unwrap();
        assert_eq!(
            reply,
            "\x1b]99;i=7:p=?;p=title,body,?,close,alive,icon,buttons:a=focus,report:\
         o=unfocused:u=0,1,2:c=1:w=1:\
         s=system,silent,error,warn,warning,info,question\x1b\\"
        );
    }
}

#[test]
fn osc99_never_ending_notification_is_cut_off() {
    // The protocol accumulates chunks until an escape carries `d=1`, which a
    // program need never send: unbounded, a title-at-a-time stream pins the
    // heap. Past `NOTIFY_MAX` the notification is abandoned instead, and a
    // `d=1` that follows finalises nothing rather than panicking.
    let mut term = Terminal::new(4, 20);
    let mut chunk = b"\x1b]99;i=1:d=0:p=title;".to_vec();
    chunk.extend(std::iter::repeat_n(b'A', NOTIFY_MAX / 4));
    chunk.extend_from_slice(b"\x1b\\");
    for _ in 0..5 {
        term.feed(&chunk);
    }
    assert!(
        term.pending_notification.is_none(),
        "an over-cap notification is dropped, not grown"
    );
    assert!(term.notification_ops.is_empty(), "nothing delivered");
    // A lone `d=1` starts a fresh, empty notification: foot shows one for an
    // empty `p=title` chunk, so this must neither panic nor resurrect the
    // abandoned one.
    term.feed(b"\x1b]99;i=1:d=1;\x1b\\");
    assert_eq!(term.notification_ops.len(), 1);
    assert!(term.pending_notification.is_none());
}

#[test]
fn osc_and_dcs_payloads_are_capped() {
    // Neither control string may grow without limit when never terminated:
    // that is remote-triggerable heap growth. The lengths are read with the
    // strings still open: terminating them would dispatch megabytes through
    // `set_window_title`/`xtgettcap_reply`, which is not what this pins.
    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1b]0;");
    term.feed(&vec![b'A'; OSC_MAX + 1024]);
    assert_eq!(term.vt.osc.len(), OSC_MAX);

    let mut term = Terminal::new(4, 20);
    term.feed(b"\x1bP+q");
    term.feed(&vec![b'4'; 2 * 1024 * 1024]);
    assert_eq!(term.vt.dcs.len(), DCS_MAX);
}
