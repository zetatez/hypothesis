// SPDX-License-Identifier: MIT

use super::*;

#[test]
fn icon_temp_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    // OSC 99 icon bytes must not be world/group readable (foot's mkostemp is 0600).
    let icon = TempIconFile::write(b"icon-bytes").expect("temp file created");
    let path = PathBuf::from(icon.uri().strip_prefix("file://").expect("file:// URI"));
    let mode = std::fs::metadata(&path)
        .expect("stat icon temp file")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "icon temp file leaks to other local users");
    // The owner is the only thing that unlinks it.
    drop(icon);
    assert!(!path.exists(), "icon temp file outlived its owner");
}

#[test]
fn body_only_notification_promotes_body_to_summary() {
    use crate::terminal::Notification;
    // notify-send's summary is mandatory: a body-only notification (OSC 99
    // `p=body` with no `p=title`) promotes its body to the summary and shows no
    // body (foot notify.c) - otherwise the summary is blank.
    let n = Notification::simple(String::new(), Some("just a body".into()));
    assert_eq!(promote_title_body(&n), ("just a body", None));
    // A titled notification passes through unchanged, body and all.
    let n = Notification::simple("Title".into(), Some("Body".into()));
    assert_eq!(promote_title_body(&n), ("Title", Some("Body")));
    // Title only: just the summary, no body.
    let n = Notification::simple("Title".into(), None);
    assert_eq!(promote_title_body(&n), ("Title", None));
}

#[test]
fn notification_visibility_gating_matches_foot() {
    use crate::terminal::NotifyWhen;

    // o=always: foot's default inhibit_when_focused=true suppresses while focused,
    // so it behaves like o=unfocused (shown iff unfocused), regardless of visible.
    for visible in [false, true] {
        assert!(notification_should_show(NotifyWhen::Always, false, visible));
        assert!(!notification_should_show(NotifyWhen::Always, true, visible));
    }

    assert!(notification_should_show(NotifyWhen::Unfocused, false, true));
    assert!(notification_should_show(
        NotifyWhen::Unfocused,
        false,
        false
    ));
    assert!(!notification_should_show(NotifyWhen::Unfocused, true, true));
    assert!(!notification_should_show(
        NotifyWhen::Unfocused,
        true,
        false
    ));

    assert!(notification_should_show(
        NotifyWhen::Invisible,
        false,
        false
    ));
    assert!(notification_should_show(NotifyWhen::Invisible, true, false));
    assert!(!notification_should_show(
        NotifyWhen::Invisible,
        false,
        true
    ));
    assert!(!notification_should_show(NotifyWhen::Invisible, true, true));
}

/// Build an `ActiveNotification` around a trivial (immediately-finished) child,
/// so the stdout parser can be exercised without a real `notify-send`.
fn test_notification(button_count: u32) -> ActiveNotification {
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn cat");
    let stdout = child.stdout.take().unwrap();
    ActiveNotification {
        id: None,
        child,
        stdout,
        revents: 0,
        eof: false,
        stdout_buf: Vec::new(),
        external_id: 0,
        activated: false,
        activated_button: 0,
        xdg_token: None,
        button_count,
        focus: true,
        report_activated: false,
        report_closed: false,
        icon: None,
    }
}

#[test]
fn notification_stdout_parsing_matches_foot() {
    // --print-id then a default-action (body) click (foot's consume_stdout).
    let mut an = test_notification(0);
    an.stdout_buf.extend_from_slice(b"42\ndefault\n");
    an.consume_stdout(false);
    assert_eq!(an.external_id, 42);
    assert!(an.activated);
    assert_eq!(an.activated_button, 0);
    let _ = an.child.wait();

    // A custom button: a bare integer printed after the id, within range.
    let mut an = test_notification(3);
    an.stdout_buf.extend_from_slice(b"7\n2\n");
    an.consume_stdout(false);
    assert_eq!(an.external_id, 7);
    assert!(an.activated);
    assert_eq!(an.activated_button, 2);
    let _ = an.child.wait();

    // `id=` form, `action=1`, and an xdgtoken line only flushed on EOF.
    let mut an = test_notification(2);
    an.stdout_buf
        .extend_from_slice(b"id=9\naction=1\nxdgtoken=tok-xyz");
    an.consume_stdout(false); // trailing line (no newline) is held back
    assert_eq!(an.external_id, 9);
    assert_eq!(an.activated_button, 1);
    assert_eq!(an.xdg_token, None);
    an.consume_stdout(true); // EOF flushes the final line
    assert_eq!(an.xdg_token.as_deref(), Some("tok-xyz"));
    let _ = an.child.wait();

    // A bare integer beyond the button range is not an activation.
    let mut an = test_notification(1);
    an.stdout_buf.extend_from_slice(b"5\n9\n");
    an.consume_stdout(false);
    assert_eq!(an.external_id, 5);
    assert!(!an.activated);
    let _ = an.child.wait();
}
