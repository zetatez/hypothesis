// SPDX-License-Identifier: MIT

use super::*;
use crate::region::{as_rects, boxes};

#[test]
fn sanitize_stream_matches_whole_buffer_at_every_boundary() {
    // The streaming paste sanitiser must produce output byte-identical to sanitising
    // the whole selection at once, regardless of where read() chunk boundaries fall -
    // that equivalence is what lets the streaming refactor preserve paste content.
    let inputs: &[&[u8]] = &[
        b"hello world",
        b"a\r\nb\r\nc",
        b"a\rb\nc",
        b"trailing\r",
        b"\r\n\r\n",
        b"x\x01\x02\x1by\x7f\x08z",
        b"\r\n",
        b"\r\r\r\r\r",
        b"",
    ];
    for &input in inputs {
        for bracketed in [false, true] {
            let whole = sanitize_paste(input, bracketed);

            // Every two-way split point (exercises the trailing-CR carry across a
            // boundary in every position).
            for split in 0..=input.len() {
                let (head, tail) = input.split_at(split);
                let mut pending = false;
                let mut streamed = Vec::new();
                sanitize_stream(&mut pending, bracketed, head, &mut streamed);
                sanitize_stream(&mut pending, bracketed, tail, &mut streamed);
                if pending {
                    streamed.push(b'\r'); // EOF flush, as `OfferSink::finish` does
                }
                assert_eq!(
                    streamed, whole,
                    "input={input:?} bracketed={bracketed} split={split}"
                );
            }

            // Maximal chunking: one byte per read.
            let mut pending = false;
            let mut streamed = Vec::new();
            for &byte in input {
                sanitize_stream(&mut pending, bracketed, &[byte], &mut streamed);
            }
            if pending {
                streamed.push(b'\r');
            }
            assert_eq!(
                streamed, whole,
                "byte-split input={input:?} bracketed={bracketed}"
            );
        }
    }
}

#[test]
fn streamed_paste_bytes_match_buffered_write_paste() {
    // The full streamed sequence - ESC[200~ at start, sanitised chunks, a flushed
    // deferred \r, ESC[201~ at finish - must equal exactly what the buffered
    // `write_paste` queues for the same selection, so streaming a foreign paste is
    // byte-for-byte what own-text/uri pastes still produce.
    let input = b"line1\r\nline2\r\n\x1bmiddle\x07end\r";
    for bracketed in [false, true] {
        // Buffered reference: opener at start, `write_paste` -> `sanitize_paste`,
        // closer at completion.
        let sanitized = sanitize_paste(input, bracketed);
        let mut buffered = Vec::new();
        if bracketed {
            buffered.extend_from_slice(b"\x1b[200~");
            buffered.extend_from_slice(&sanitized);
            buffered.extend_from_slice(b"\x1b[201~");
        } else {
            buffered.extend_from_slice(&sanitized);
        }

        // Streamed: markers at start/finish, sanitiser fed in small chunks.
        let mut streamed = Vec::new();
        if bracketed {
            streamed.extend_from_slice(b"\x1b[200~");
        }
        let mut pending = false;
        for chunk in input.chunks(3) {
            sanitize_stream(&mut pending, bracketed, chunk, &mut streamed);
        }
        if pending {
            streamed.push(b'\r');
        }
        if bracketed {
            streamed.extend_from_slice(b"\x1b[201~");
        }
        assert_eq!(streamed, buffered, "bracketed={bracketed}");
    }
}

#[test]
fn display_fd_hup_without_pollin_is_fatal() {
    use DisplayFdAction::{Disconnected, Idle, Read};
    // POLLIN wins even with HUP set, so buffered events drain first.
    assert_eq!(display_fd_action(libc::POLLIN), Read);
    assert_eq!(display_fd_action(libc::POLLIN | libc::POLLHUP), Read);
    // A bare hangup/error is the fatal-disconnect case that must not spin.
    assert_eq!(display_fd_action(libc::POLLHUP), Disconnected);
    assert_eq!(display_fd_action(libc::POLLERR), Disconnected);
    assert_eq!(display_fd_action(libc::POLLNVAL), Disconnected);
    // No flags: nothing to do.
    assert_eq!(display_fd_action(0), Idle);
}

#[test]
fn a_paused_ptmx_stays_in_the_poll_set_until_it_hangs_up() {
    // Running normally: readable, and writable only with output buffered.
    assert_eq!(pty_pollfd(Some(7), false, false, false).fd, 7);
    assert_eq!(
        pty_pollfd(Some(7), false, false, false).events,
        libc::POLLIN
    );
    assert_eq!(
        pty_pollfd(Some(7), false, true, false).events,
        libc::POLLIN | libc::POLLOUT
    );
    // Paused by a drag-resize: POLLIN drops, POLLOUT stays with the child's own
    // input, and the fd stays watched - a live client's output has to keep
    // arriving somewhere, and the hangup of one that dies is wanted once.
    assert_eq!(pty_pollfd(Some(7), true, false, false).fd, 7);
    assert_eq!(pty_pollfd(Some(7), true, false, false).events, 0);
    assert_eq!(pty_pollfd(Some(7), true, true, false).fd, 7);
    assert_eq!(pty_pollfd(Some(7), true, true, false).events, libc::POLLOUT);
    // Paused, and the hangup has been seen. Watched for nothing and hung up for
    // good, it leaves the set until the drag ends - which is where foot spins
    // instead (port.rst: `hold-drag-hup-spin`).
    assert_eq!(pty_pollfd(Some(7), true, false, true).fd, -1);
    // Output still queued keeps it, for the POLLOUT alone: the write fails and
    // drops the backlog, and the set after that has nothing to watch it for.
    assert_eq!(pty_pollfd(Some(7), true, true, true).fd, 7);
    assert_eq!(pty_pollfd(Some(7), true, true, true).events, libc::POLLOUT);
    // Given up: out of the set whatever the rest says.
    assert_eq!(pty_pollfd(None, false, false, false).fd, -1);
    assert_eq!(pty_pollfd(None, false, true, false).fd, -1);
}

#[test]
fn a_hung_up_ptmx_stops_waking_the_loop_while_paused() {
    // The bug foot has: the client exits mid-drag, so the read that would collect
    // the hangup is paused, and the hangup wakes every wait until the drag ends.
    // Two poll-loop iterations of that, against a real PTY: the wake that sees
    // the hangup, and the set built after it.
    let Ok(pty) = crate::pty::Pty::spawn(
        24,
        80,
        8,
        16,
        Some(&["true".into()]),
        false,
        None,
        "st-rs".as_ref(),
    ) else {
        return; // no PTY available in this environment
    };

    // The mask is empty, yet poll(2) reports the hangup - this is the wake foot
    // takes for the length of the drag and does nothing with.
    let mut pfd = pty_pollfd(
        pty.live_master().map(|fd| fd.as_raw_fd()),
        true,
        false,
        false,
    );
    assert_eq!(pfd.events, 0);
    // The child's own SIGCHLD can land on this thread - the sigchld test in
    // `pty` installs the handler process-wide, and nothing blocks it here - so a
    // wait interrupted by it is simply taken again.
    let poll = |pfd: &mut libc::pollfd, timeout_ms: i32| loop {
        let rc = unsafe { libc::poll(&raw mut *pfd, 1, timeout_ms) };
        if rc >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break rc;
        }
    };
    assert_eq!(poll(&mut pfd, 1000), 1);
    assert!(pfd.revents & libc::POLLHUP != 0, "revents={}", pfd.revents);
    let hung_up = pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;

    // Remembered, the master leaves the set, so the hangup stops waking us until
    // the drag ends and POLLIN comes back. The client is deliberately *not*
    // collected first: its SIGCHLD is what a sleeping wait is needed for, so
    // nothing here may depend on it.
    assert!(
        pty.live_master().is_some(),
        "the hangup alone must not give up the master: there is still output \
         behind it to read once the drag settles"
    );
    let mut pfd = pty_pollfd(
        pty.live_master().map(|fd| fd.as_raw_fd()),
        true,
        false,
        hung_up,
    );
    assert_eq!(
        poll(&mut pfd, 50),
        0,
        "a hung-up master must not keep waking the loop"
    );
}

#[test]
fn pty_out_compaction_preserves_unwritten_tail() {
    // Fully drained -> cleared, offset back to 0.
    let mut b = vec![1, 2, 3];
    assert_eq!(compact_pty_out(&mut b, 3), 0);
    assert!(b.is_empty());
    // Consumed >= half -> drop the prefix, keep the tail in order, reset the offset.
    let mut b = vec![1, 2, 3, 4];
    assert_eq!(compact_pty_out(&mut b, 3), 0);
    assert_eq!(b, [4]);
    // Consumed < half -> no move, offset retained so the tail is not re-copied.
    let mut b = vec![1, 2, 3, 4, 5, 6];
    assert_eq!(compact_pty_out(&mut b, 2), 2);
    assert_eq!(b, [1, 2, 3, 4, 5, 6]);
}

#[test]
fn scroll_multiplier_gate_matches_foot() {
    // foot's mouse_scroll_multiplier: 3x on the normal screen, or on the alt
    // screen only while the terminal owns the mouse (grabbed) AND alt-scroll
    // (mode 1007) is on; else 1x.
    let m = SCROLL_MULTIPLIER;
    // Normal screen: always the multiplier, regardless of grab / alt-scroll.
    assert_eq!(scroll_multiplier_for(false, false, false), m);
    assert_eq!(scroll_multiplier_for(false, true, true), m);
    // Alt screen + grabbed + alt-scroll (the less/man pager case): multiplier.
    assert_eq!(scroll_multiplier_for(true, true, true), m);
    // Alt screen, but not both grabbed and alt-scrolling: 1x.
    assert_eq!(scroll_multiplier_for(true, true, false), 1.0);
    assert_eq!(scroll_multiplier_for(true, false, true), 1.0); // tracking app
}

#[test]
fn grid_pointer_shape_is_ibeam_by_default() {
    use PointerShape::*;
    // Every shape here is a v1 one, so the bound version never gates it (that is
    // `pointer_shape_version_gate_matches_foot`'s job).
    //
    // No OSC-22 user cursor (None) and no app mouse tracking: the grid shows the
    // I-beam (foot's default).
    assert_eq!(grid_pointer_shape(None, 1, false, true, false), Text);
    assert_eq!(grid_pointer_shape(None, 1, false, false, false), Text);

    // App enabled mouse tracking: fall back to the arrow...
    assert_eq!(grid_pointer_shape(None, 1, true, true, false), Default);
    // ...unless the override modifier is held while focused (mouse "grabbed").
    assert_eq!(grid_pointer_shape(None, 1, true, true, true), Text);
    // Override held but unfocused doesn't grab.
    assert_eq!(grid_pointer_shape(None, 1, true, false, true), Default);

    // An OSC-22 request always wins, regardless of grab state.
    assert_eq!(
        grid_pointer_shape(Some(Pointer), 1, false, true, false),
        Pointer
    );
    assert_eq!(grid_pointer_shape(Some(Wait), 1, true, true, true), Wait);

    // M-WIN-1: an explicit `default`/`arrow` OSC-22 cursor (Some(Default)) is a
    // resolvable user cursor, so foot shows the arrow BEFORE the grabbed I-beam
    // branch - even while grabbed. (Previously st-rs folded it into "no request"
    // and the grab I-beam won, the opposite of foot.)
    assert_eq!(
        grid_pointer_shape(Some(Default), 1, false, true, false),
        Default
    );
    assert_eq!(
        grid_pointer_shape(Some(Default), 1, true, true, true),
        Default
    );
}

#[test]
fn override_mods_held_needs_a_modifier_down() {
    // Shift: held alone or with more it overrides; nothing down (also what a
    // seat with no keymap reports) does not.
    assert!(override_mods_held(Mods::SHIFT, Mods::SHIFT));
    assert!(override_mods_held(Mods::SHIFT.or(Mods::CTRL), Mods::SHIFT));
    assert!(!override_mods_held(Mods::CTRL, Mods::SHIFT));
    assert!(!override_mods_held(Mods::NONE, Mods::SHIFT));
    // An empty override set is a subset of everything: without the gate it
    // overrode with nothing down, so a client never saw the mouse.
    assert!(!override_mods_held(Mods::NONE, Mods::NONE));
    assert!(override_mods_held(Mods::CTRL, Mods::NONE));
}

#[test]
fn pointer_shape_version_gate_matches_foot() {
    use PointerShape::*;
    // A v2-only request on a v1 compositor counts as "no user cursor", so the
    // grid I-beam wins - foot's `cursor_string_to_server_shape` returning 0 for
    // a name above `shape_manager_version`.
    assert_eq!(
        grid_pointer_shape(Some(DndAsk), 1, false, true, false),
        Text
    );
    assert_eq!(
        grid_pointer_shape(Some(AllResize), 1, false, true, false),
        Text
    );
    // ...and is honoured once the compositor offers v2.
    assert_eq!(
        grid_pointer_shape(Some(DndAsk), 2, false, true, false),
        DndAsk
    );
    assert_eq!(
        grid_pointer_shape(Some(AllResize), 2, false, true, false),
        AllResize
    );

    // A v1 shape is unaffected, and with no manager at all (version 0) even that
    // falls to grid logic - ST-RS has no XCURSOR fall-back to set it with.
    assert_eq!(grid_pointer_shape(Some(Wait), 1, false, true, false), Wait);
    assert_eq!(grid_pointer_shape(Some(Wait), 0, false, true, false), Text);

    // The gate applies to the OSC-22 branch only: it never turns the grabbed
    // I-beam into the arrow.
    assert_eq!(grid_pointer_shape(None, 0, true, true, false), Default);
}

#[test]
fn read_nonblocking_drains_until_eof() {
    // The selection-offer drain primitive: a non-blocking read end is read until
    // it would block; only EOF (or a hard error) finishes it.
    //
    // Use a socketpair half-closed with `shutdown(SHUT_WR)`, NOT a pipe closed with
    // `close()`. The suite runs multi-threaded, and a concurrent spawn/pty test's
    // `fork()` transiently inherits a copy of our write end (O_CLOEXEC closes it at
    // the child's `exec`, not at `fork`). `close(wr)` only drops *our* reference, so
    // the read end would not see EOF until that child execs - the race that made
    // this test flaky. `shutdown` acts on the socket itself (not ref-counted), so
    // the peer reads EOF regardless of any inherited dup. `read` behaves the same on
    // a socket as on the production pipe, so the primitive under test is unchanged.
    let mut fds = [0i32; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        },
        0
    );
    let [rd, wr] = fds;
    let rd = unsafe { OwnedFd::from_raw_fd(rd) };
    set_nonblocking(rd.as_fd());

    // Nothing written yet: would-block, not finished, nothing accumulated.
    let mut buf = Vec::new();
    assert!(!read_nonblocking_with(rd.as_fd(), |c| buf.extend_from_slice(c)));
    assert!(buf.is_empty());

    // Data while the write end stays open: drained, still not finished.
    let payload = b"offer data";
    let n = unsafe { libc::write(wr, payload.as_ptr().cast::<libc::c_void>(), payload.len()) };
    assert_eq!(n, payload.len() as isize);
    assert!(!read_nonblocking_with(rd.as_fd(), |c| buf.extend_from_slice(c)));
    assert_eq!(buf, payload);

    // Half-close the write direction: EOF finishes the read, accumulated data
    // intact. Unlike close(), shutdown() is not defeated by a fork-inherited dup.
    assert_eq!(unsafe { libc::shutdown(wr, libc::SHUT_WR) }, 0);
    assert!(read_nonblocking_with(rd.as_fd(), |c| buf.extend_from_slice(c)));
    assert_eq!(buf, payload);
    unsafe { libc::close(wr) };
}

#[test]
fn round_up_to_multiple() {
    assert_eq!(round_up(10, 1), 10);
    assert_eq!(round_up(10, 2), 10);
    assert_eq!(round_up(11, 2), 12);
    assert_eq!(round_up(7, 3), 9);
}

#[test]
fn centered_only_for_maximized_or_fullscreen() {
    use wayland_protocols::xdg::shell::client::xdg_toplevel::State;
    let states =
        |s: &[State]| -> Vec<u8> { s.iter().flat_map(|st| (*st as u32).to_ne_bytes()).collect() };
    // foot pins the size for maximized / fullscreen / tiled, but centres the grid
    // (default center_when) only for maximized / fullscreen - not tiled.
    assert!(configure_fixes_size(&states(&[State::Maximized])));
    assert!(configure_is_centered(&states(&[State::Maximized])));
    assert!(configure_is_centered(&states(&[
        State::Fullscreen,
        State::Activated
    ])));
    // Tiled: size is pinned, but the grid is NOT centred (slack stays bottom-right).
    let tiled = states(&[State::TiledLeft, State::TiledTop, State::Activated]);
    assert!(configure_fixes_size(&tiled));
    assert!(!configure_is_centered(&tiled));
    // A plain floating (activated) window is neither pinned nor centred.
    assert!(!configure_fixes_size(&states(&[State::Activated])));
    assert!(!configure_is_centered(&states(&[State::Activated])));
}

#[test]
fn suspended_state_detected() {
    use wayland_protocols::xdg::shell::client::xdg_toplevel::State;
    let states =
        |s: &[State]| -> Vec<u8> { s.iter().flat_map(|st| (*st as u32).to_ne_bytes()).collect() };
    assert!(configure_is_suspended(&states(&[State::Suspended])));
    // Suspended alongside other states (the usual shape of a real configure).
    assert!(configure_is_suspended(&states(&[
        State::Activated,
        State::Suspended
    ])));
    assert!(!configure_is_suspended(&states(&[State::Activated])));
    assert!(!configure_is_suspended(&states(&[State::Maximized])));
    assert!(!configure_is_suspended(&states(&[])));
}

#[test]
fn a_resize_is_any_of_buffer_scale_or_cell() {
    // Each term stands alone: foot's `render_resize` does nothing when none of the
    // three moved, so missing one leaves a real resize looking like a no-op.
    let base = WindowMetrics {
        buffer: (800, 600),
        scale: 1.0,
        cell: (8, 16),
    };
    assert!(base == base);
    assert!(
        base != WindowMetrics {
            buffer: (800, 601),
            ..base
        }
    );
    assert!(base != WindowMetrics { scale: 2.0, ..base });
    assert!(
        base != WindowMetrics {
            cell: (8, 17),
            ..base
        }
    );
}

#[test]
fn a_zoom_in_a_fixed_size_window_keeps_the_buffer() {
    // Why the cell term is not redundant: a maximized or fullscreen window's
    // buffer fills the output whatever the cells inside it measure, so a font-size
    // change there moves the grid without moving the buffer or the scale. foot
    // forces its resize past the same early-out after every font reload.
    let small = compute_layout(800, 600, SCALE_UNIT, 8, 16, true, false);
    let large = compute_layout(800, 600, SCALE_UNIT, 16, 32, true, false);
    assert_ne!((small.0, small.1), (large.0, large.1), "the grid changed");
    assert_eq!((small.2, small.3), (large.2, large.3), "the buffer did not");
}

#[test]
fn a_drag_is_not_centered() {
    // A maximized or fullscreen grid is centred in its sub-cell slack, but not
    // while the compositor reports a drag - foot gates the same expression on
    // `!is_resizing`, so the content does not wander as the slack changes.
    const CENTERED: bool = true;
    const DRAGGING: bool = true;
    let margins = |centered, resizing| grid_margins(centered, resizing, 9, 5);
    assert_eq!(margins(CENTERED, !DRAGGING), (4, 2));
    assert_eq!(margins(CENTERED, DRAGGING), (0, 0));
    // Tiled or floating: the slack stays bottom-right either way.
    assert_eq!(margins(!CENTERED, !DRAGGING), (0, 0));
    assert_eq!(margins(!CENTERED, DRAGGING), (0, 0));
}

#[test]
fn resizing_state_detected() {
    use wayland_protocols::xdg::shell::client::xdg_toplevel::State;
    let states =
        |s: &[State]| -> Vec<u8> { s.iter().flat_map(|st| (*st as u32).to_ne_bytes()).collect() };
    assert!(configure_is_resizing(&states(&[State::Resizing])));
    // Resizing alongside the states a drag actually arrives with.
    assert!(configure_is_resizing(&states(&[
        State::Activated,
        State::Resizing
    ])));
    // Dragging a *tiled* edge: pinned size and a drag at once.
    assert!(configure_is_resizing(&states(&[
        State::TiledLeft,
        State::Resizing,
        State::Activated
    ])));
    assert!(!configure_is_resizing(&states(&[State::Activated])));
    assert!(!configure_is_resizing(&states(&[State::Maximized])));
    assert!(!configure_is_resizing(&states(&[])));
}

#[test]
fn layout_at_scale_1() {
    // 800x600 logical, 8x16 cells -> 100x37 cells, buffer flush to the grid.
    // Scale is in 1/120ths, so 1x == 120; integer path (use_viewport = false).
    let (cols, rows, w, h, _, _) = compute_layout(800, 600, 120, 8, 16, false, false);
    assert_eq!((cols, rows), (100, 37));
    assert_eq!((w, h), (800, 592));
}

#[test]
fn layout_at_scale_2_doubles_buffer_keeps_grid() {
    // Same logical window at 2x and 2x-sized cells: identical cols/rows, a
    // buffer exactly twice as large in each axis.
    let (c1, r1, w1, h1, _, _) = compute_layout(800, 600, 120, 8, 16, false, false);
    let (c2, r2, w2, h2, _, _) = compute_layout(800, 600, 240, 16, 32, false, false);
    assert_eq!((c1, r1), (c2, r2));
    assert_eq!((w2, h2), (w1 * 2, h1 * 2));
}

#[test]
fn layout_fixed_size_fills_exactly_not_snapped() {
    // Maximized/fullscreen/tiled: the buffer must equal the configured size
    // (so the xdg-shell geometry matches), even when it is not a whole number
    // of cells -- the grid still floors, the remainder is background margin.
    // 600 is not a multiple of cell_h=16, so a floating window would snap to
    // 592, but a fixed-size one must stay 600.
    let (cols, rows, w, h, _, _) = compute_layout(800, 600, 120, 8, 16, true, false);
    assert_eq!((cols, rows), (100, 37)); // grid unchanged (floored)
    assert_eq!((w, h), (800, 600)); // buffer fills the configured size
    // At scale 2 it fills the configured *device* size exactly too.
    let (_, _, w2, h2, _, _) = compute_layout(800, 600, 240, 16, 32, true, false);
    assert_eq!((w2, h2), (1600, 1200));
}

#[test]
fn layout_viewport_fractional_is_pixel_perfect() {
    // Floating window at 1.5x (scale_120 = 180) on the viewport path. The
    // destination (logical) is primary, the buffer is round(dest x scale), so
    // buf == round(dest x scale) holds exactly: the compositor resamples nothing.
    let (cols, rows, buf_w, buf_h, dest_w, dest_h) =
        compute_layout(800, 600, 180, 12, 24, false, true);
    // dev = round(800x1.5) x round(600x1.5) = 1200 x 900
    // cols = 1200/12 = 100, rows = 900/24 = 37 (37x24 = 888)
    assert_eq!((cols, rows), (100, 37));
    // dest = round(1200/1.5) x round(888/1.5) = 800 x 592
    assert_eq!((dest_w, dest_h), (800, 592));
    // buf = round(800x1.5) x round(592x1.5) = 1200 x 888 == round(dest x scale)
    assert_eq!((buf_w, buf_h), (1200, 888));
    assert_eq!(buf_w, div_round(dest_w * 180, 120));
    assert_eq!(buf_h, div_round(dest_h * 180, 120));
}

/// The buffer must always contain the grid it holds: `present` copies and
/// memmoves whole cell rows within it, and `scroll_pixels` moves a band ending
/// at `rows * cell_h`. Rounding the destination down from the grid and the
/// buffer back up from the destination used to lose a pixel, leaving the grid
/// one row taller than the buffer (scale 1.75, 30px cells: 510 -> 291 -> 509),
/// which silently dropped every scroll.
#[test]
fn layout_viewport_buffer_contains_grid() {
    for scale_120 in 121..=480 {
        for cell in [8, 15, 17, 20, 30, 31] {
            for logical in [300, 301, 457, 600, 743, 900, 1080, 1399] {
                let (cols, rows, buf_w, buf_h, dest_w, dest_h) =
                    compute_layout(logical, logical, scale_120, cell, cell, false, true);
                assert!(
                    cols * cell <= buf_w && rows * cell <= buf_h,
                    "scale_120={scale_120} cell={cell} logical={logical}: \
                     grid {}x{} does not fit buffer {buf_w}x{buf_h}",
                    cols * cell,
                    rows * cell,
                );
                // Still exactly `round(dest x scale)`, so the compositor
                // resamples nothing.
                assert_eq!(buf_w, div_round(dest_w * scale_120, 120));
                assert_eq!(buf_h, div_round(dest_h * scale_120, 120));
            }
        }
    }
}

/// Feeding a configure back the logical size we asked for must land on the same
/// grid, or the window walks a row/column smaller on every configure. The
/// short-buffer rounding above did exactly that: a 17-row grid re-configured to
/// 16 rows.
#[test]
fn layout_viewport_is_a_fixed_point() {
    for scale_120 in 121..=480 {
        for cell in [15, 17, 30] {
            let (c0, r0, _, _, dest_w, dest_h) =
                compute_layout(900, 700, scale_120, cell, cell, false, true);
            let (c1, r1, ..) = compute_layout(dest_w, dest_h, scale_120, cell, cell, false, true);
            assert_eq!(
                (c0, r0),
                (c1, r1),
                "scale_120={scale_120} cell={cell}: grid moved on re-configure"
            );
        }
    }
}

#[test]
fn layout_viewport_fixed_size_fills_logical_exactly() {
    // Maximized at 1.5x: the destination must be the configured logical size
    // exactly (the xdg geometry must match), buffer = round(logical x scale).
    let (_, _, buf_w, buf_h, dest_w, dest_h) = compute_layout(800, 600, 180, 12, 24, true, true);
    assert_eq!((dest_w, dest_h), (800, 600));
    assert_eq!((buf_w, buf_h), (1200, 900));
}

/// The minimum `relayout` advertises must be the geometry a one-cell window
/// reports, or the compositor is told a floor in units the geometry beside it
/// is not in. Both come from `min_logical`, one through `compute_axis` and one
/// straight, so nothing but this keeps the two ways round agreeing.
#[test]
fn min_size_hint_is_the_one_cell_geometry() {
    for scale_120 in 120..=480 {
        let use_viewport = scale_120 % SCALE_UNIT != 0;
        for cell in [6, 8, 11, 13, 17, 20, 23, 30] {
            let hint = min_logical(cell, scale_120);
            let (.., geo_w, geo_h) =
                compute_layout(hint, hint, scale_120, cell, cell, false, use_viewport);
            assert_eq!(
                (hint, hint),
                (geo_w, geo_h),
                "scale_120={scale_120} cell={cell}: min size {hint} is not the \
                 geometry {geo_w}x{geo_h} of the window it bounds"
            );
        }
    }
}

/// A compositor may configure under the advertised minimum - the hint is
/// advisory, and a tiling one dividing a short output between enough windows
/// does. A fixed-size configure is otherwise taken verbatim, so without the
/// floor in `compute_axis` the grid came out wider than the buffer drawn into:
/// `render_margin`'s right band took a negative width and panicked (an 8x8
/// buffer with a 20x20 cell reached index 72 of 64). Every configure below the
/// minimum must land on the minimum - one whole cell, and not a cell more.
#[test]
fn layout_floors_at_one_cell() {
    for scale_120 in 120..=480 {
        let use_viewport = scale_120 % SCALE_UNIT != 0;
        for cell in [3, 6, 8, 11, 13, 17, 20, 23, 30, 61] {
            let floor = min_logical(cell, scale_120);
            for logical in 1..=floor {
                for fixed_size in [false, true] {
                    let (cols, rows, buf_w, buf_h, geo_w, geo_h) = compute_layout(
                        logical,
                        logical,
                        scale_120,
                        cell,
                        cell,
                        fixed_size,
                        use_viewport,
                    );
                    let case = format!(
                        "scale_120={scale_120} cell={cell} fixed={fixed_size} \
                         logical={logical} floor={floor}"
                    );
                    assert_eq!((cols, rows), (1, 1), "{case}: grid is not one cell");
                    assert_eq!(
                        (geo_w, geo_h),
                        (floor, floor),
                        "{case}: geometry {geo_w}x{geo_h} is not the minimum"
                    );
                    // The crash the floor exists for, and still checked in a
                    // release build, where the `compute_axis` assert is gone.
                    assert!(
                        cell <= buf_w && cell <= buf_h,
                        "{case}: cell does not fit buffer {buf_w}x{buf_h}"
                    );
                }
            }
        }
    }
}

/// `scroll_pixels` must move the scrolled rows' pixels within the buffer
/// (foot's `grid_render_scroll`), leaving the scrolled-out rows for the cell
/// renderer to repaint. Use a 1px-wide buffer so each "row" is one cell tall.
#[test]
fn scroll_pixels_moves_rows() {
    use crate::terminal::{ScrollDamage, ScrollRegion};
    let (width, cell_h, rows) = (1, 1, 5);
    let height = rows * cell_h;
    // One distinct byte value per row (in the blue channel).
    let mk = || -> Vec<u8> {
        let mut b = vec![0u8; (width * height * 4) as usize];
        for (r, px) in b.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (r as u8 + 1) * 10; // rows: 10,20,30,40,50
        }
        b
    };
    let blues = |b: &[u8]| {
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect::<Vec<_>>()
    };

    // Scroll the whole region up by 2: rows [2,3,4] move to [0,1,2]; rows
    // 3,4 are erased (left as-is here for the renderer).
    let mut b = mk();
    scroll_pixels(
        &mut b,
        width,
        height,
        cell_h,
        0,
        &ScrollDamage {
            region: ScrollRegion { start: 0, end: 5 },
            lines: 2,
            reverse: false,
        },
    );
    assert_eq!(blues(&b)[..3], [30, 40, 50]); // moved up by two

    // Scroll down by 1: rows [0..3] move to [1..4].
    let mut b = mk();
    scroll_pixels(
        &mut b,
        width,
        height,
        cell_h,
        0,
        &ScrollDamage {
            region: ScrollRegion { start: 0, end: 5 },
            lines: 1,
            reverse: true,
        },
    );
    assert_eq!(blues(&b)[1..5], [10, 20, 30, 40]); // moved down by one

    // lines >= region: nothing to move (whole region replaced).
    let mut b = mk();
    let orig = b.clone();
    scroll_pixels(
        &mut b,
        width,
        height,
        cell_h,
        0,
        &ScrollDamage {
            region: ScrollRegion { start: 0, end: 5 },
            lines: 5,
            reverse: false,
        },
    );
    assert_eq!(b, orig);
}

#[test]
fn subtract_buffer_reuse_matches_fresh_buffers() {
    // One frame: the rows it repaints in full, and the last frame's damage.
    type Case<'a> = (&'a [(i32, i32)], &'a [(i32, i32, i32, i32)]);
    // The age-1 reconcile writes its hole bands and its remainder into buffers
    // `present` holds across frames, so both owe the same contract the coalescer
    // does (`coalesce_scratch_reuse_matches_a_fresh_scratch`): clear on entry, so
    // what a frame reads back never depends on what the last one left. Wide
    // before narrow, so a leftover would show.
    let cases: [Case; 4] = [
        (&[(0, 2), (4, 6), (8, 40)], &[(0, 0, 800, 640)]),
        (&[(1, 2)], &[(0, 0, 800, 640), (0, 700, 40, 16)]),
        (&[], &[(0, 0, 800, 640)]),
        (&[(0, 40)], &[]),
    ];
    let (cell_h, content_w, margin_x, margin_y) = (16, 640, 8, 4);
    let (mut holes, mut reused) = (Vec::new(), Vec::new());
    for (rows, damage) in cases {
        full_row_holes(rows, cell_h, content_w, margin_x, margin_y, &mut holes);
        region::subtract_two(&boxes(damage), &holes, &mut reused);
        // Untouched on the reference side, so it cannot share a stale-buffer bug
        // with the side under test.
        let (mut fresh_holes, mut fresh) = (Vec::new(), Vec::new());
        full_row_holes(
            rows,
            cell_h,
            content_w,
            margin_x,
            margin_y,
            &mut fresh_holes,
        );
        region::subtract_two(&boxes(damage), &fresh_holes, &mut fresh);
        assert_eq!(holes, fresh_holes, "hole bands differ on a reused buffer");
        assert_eq!(
            reused, fresh,
            "subtract differs on a reused buffer: {rows:?}"
        );
    }
}

#[test]
fn present_scratch_resize_reclaims_to_the_grid() {
    // `resize` releases a larger window's capacity and re-reserves a
    // grid-derived baseline, rather than keeping a high-water mark for the
    // process's life (`RenderScratch::resize` does the same).
    let (rows, cols) = (11, 20);
    let mut scratch = PresentScratch::default();
    scratch.resize(80, 200);
    scratch.resize(rows, cols);

    // Bounded either side rather than pinned to a figure: what `resize` promises
    // is that a buffer follows the current grid, not which of the two baselines
    // it takes. Under `rows` it has stopped reserving; over `rows + cols`, the
    // larger baseline, it is still carrying the 80x200 window. Retuning a
    // baseline within that is free - they are baselines, which a frame may grow
    // past anyway (see [`PresentScratch`]), so an exact figure here would make
    // the test the specification and the sizing follow it.
    for (name, cap) in [
        ("full_rows", scratch.full_rows.capacity()),
        ("left_out", scratch.left_out.capacity()),
        ("copied", scratch.copied.capacity()),
        ("holes", scratch.holes.capacity()),
        ("reduced", scratch.reduced.capacity()),
        ("coalesce.boxes", scratch.coalesce.capacities().0),
    ] {
        assert!(
            (rows as usize..=(rows + cols) as usize).contains(&cap),
            "{name} holds {cap}, outside what a {rows}x{cols} grid reserves"
        );
    }

    // The scatter regions and the scroll spans have no grid-derived size and are
    // dropped outright - a promise about the value, not a baseline to tune.
    assert_eq!(scratch.coalesce.capacities().1, 0);
    assert_eq!(scratch.scrolls.capacity(), 0);
}

#[test]
fn render_margin_fills_only_the_bands() {
    // foot's `render_margin`: a full repaint clears the four bands around the
    // grid and nothing inside it, which the cell paint covers. A 3x2 grid of
    // 4x5 cells at (2, 1) in a 17x13 buffer leaves bands of 2 and 3 px beside
    // it and 1 and 2 px above and below.
    let geom = FrameGeom {
        width: 17,
        height: 13,
        cols: 3,
        rows: 2,
        cell_w: 4,
        cell_h: 5,
        margin_x: 2,
        margin_y: 1,
    };
    let sentinel = [1u8, 2, 3, 4];
    let mut b = sentinel.repeat(17 * 13);
    render_margin(&mut b, geom, 0x12_34_56);
    for y in 0..13 {
        for x in 0..17 {
            let px = &b[(y * 17 + x) * 4..][..4];
            if (2..14).contains(&x) && (1..11).contains(&y) {
                assert_eq!(px, &sentinel, "({x}, {y}) inside the grid is left alone");
            } else {
                assert_eq!(px, &[0x56, 0x34, 0x12, 0xff], "({x}, {y}) is in a band"); // B, G, R, A
            }
        }
    }

    // No margins: nothing to fill.
    let geom = FrameGeom {
        width: 12,
        height: 10,
        margin_x: 0,
        margin_y: 0,
        ..geom
    };
    let mut b = sentinel.repeat(12 * 10);
    render_margin(&mut b, geom, 0x12_34_56);
    assert_eq!(b, sentinel.repeat(12 * 10));
}

/// End-to-end correctness of foot's incremental model across many frames:
/// drive a retained-buffer loop through the production `compose_frame`
/// (reconcile the target against the last presented buffer, replay scroll
/// moves, paint only the dirty cells, clear the flags) and assert every frame
/// is byte-identical to a full from-scratch render of the same grid state.
/// Catches stale-pixel bugs in the reconcile / scroll / clean-bit interplay.
/// Self-skips without a font.
///
/// Run flush at the origin (margins 0), with a non-zero grid origin - the
/// centred maximized/fullscreen path (`margin_x`/`margin_y`) through every
/// damage rect, scroll move and reconcile copy - with a buffer wider and taller
/// than the grid it holds, and with a third buffer in the rotation, so every
/// reuse is age 2 and the restore is the whole-frame copy rather than the
/// rect-wise one.
#[test]
fn incremental_frames_match_full_render() {
    run_incremental_frames(Frames::BASE);
}

#[test]
fn incremental_frames_match_full_render_centered() {
    // Sub-cell-style offsets (foot centres < one cell of slack), but any offset
    // must keep the incremental path byte-identical to a full render.
    run_incremental_frames(Frames {
        margin_x: 3,
        margin_y: 5,
        ..Frames::BASE
    });
}

#[test]
fn incremental_frames_match_full_render_slack() {
    // The un-centred default: no margins, but the buffer keeps the sub-cell
    // remainder `compute_layout` floors off the column and row counts. No cell
    // covers those pixels and the frame is no longer cleared before painting,
    // so `render_margin`'s right and bottom bands are the only thing that
    // writes them - which is what a band sized from the margin rather than
    // from the remainder would get wrong.
    run_incremental_frames(Frames {
        slack_x: 3,
        slack_y: 2,
        ..Frames::BASE
    });
}

#[test]
fn incremental_frames_match_full_render_stale_buffer() {
    run_incremental_frames(Frames {
        buffers: 3,
        ..Frames::BASE
    });
}

/// The same reconcile, with the rows painted on worker threads. Everything the
/// frame is built from - the age-1 rect copy, the scroll replay, the overflow
/// pre-pass - runs on this thread either way; what moves is the cell paint, so
/// this is the check that a threaded frame reconciles like a single-threaded one.
#[test]
fn incremental_frames_match_full_render_threaded() {
    run_incremental_frames(Frames {
        render_threads: 4,
        ..Frames::BASE
    });
}

/// The same reconcile again, with the age-1 copy done ahead of the frame the way
/// `Preapply` does it: on the buffer the compositor has just handed back, over
/// the last frame's own damage. The claim being checked is that this leaves the
/// buffer holding the last presented frame outright, so the frame that reuses it
/// has nothing to bring over (`Restore::InPlace`) and still matches a full
/// render.
#[test]
fn incremental_frames_match_full_render_preapplied() {
    run_incremental_frames(Frames {
        preapply: true,
        ..Frames::BASE
    });
}

/// The same frames again with the buffers in oversized pools, so every scroll
/// that clears foot's condition is replayed by moving the window rather than the
/// pixels. Same oracle: a frame that SHM-scrolled must still match a full render
/// pixel for pixel, which is what proves the window move, the margin repaint it
/// forces and the damage it emits all land where the memmove would have.
#[test]
fn incremental_frames_match_full_render_shm_scrolled() {
    run_incremental_frames(Frames {
        scrollable: true,
        ..Frames::BASE
    });
}

/// With margins, where an SHM scroll has non-empty keep-regions to put back and
/// margin bands to repaint - the geometry the plain case cannot reach.
#[test]
fn incremental_frames_match_full_render_shm_scrolled_with_margins() {
    run_incremental_frames(Frames {
        margin_x: 3,
        margin_y: 5,
        scrollable: true,
        ..Frames::BASE
    });
}

/// SHM-scrolled onto an age-2 target, so the whole-frame restore runs against a
/// window that has moved.
#[test]
fn incremental_frames_match_full_render_shm_scrolled_older_buffer() {
    run_incremental_frames(Frames {
        buffers: 3,
        scrollable: true,
        ..Frames::BASE
    });
}

/// SHM-scrolled with the rows painted by render threads.
#[test]
fn incremental_frames_match_full_render_shm_scrolled_threaded() {
    run_incremental_frames(Frames {
        render_threads: 4,
        scrollable: true,
        ..Frames::BASE
    });
}

/// SHM-scrolled onto a pre-applied buffer: the copy that brought it up to date
/// ran over the window where it was, and the frame then moves that window.
#[test]
fn incremental_frames_match_full_render_shm_scrolled_preapplied() {
    run_incremental_frames(Frames {
        preapply: true,
        scrollable: true,
        ..Frames::BASE
    });
}

/// The focus and both blink phases of frame `i`, each on a cycle of its own so
/// that a run of frames takes their combinations; no flash.
fn frame_phase(i: usize) -> FramePhase {
    FramePhase {
        focused: i % 5 != 3,
        blink_on: i % 3 != 2,
        cursor_blink_on: i % 4 != 1,
        flash_on: false,
    }
}

/// What an incremental-frame run varies. Named rather than positional because
/// the interesting ones are adjacent booleans: two of these transposed still
/// compiles, still passes, and quietly stops testing what it says it does.
#[derive(Clone, Copy)]
struct Frames {
    margin_x: i32,
    margin_y: i32,
    /// Sub-cell remainder an un-centred layout leaves at the right and bottom.
    slack_x: i32,
    slack_y: i32,
    /// How many buffers rotate, and so how stale the target comes back: two
    /// alternate at age 1, three reach age 2.
    buffers: usize,
    render_threads: usize,
    /// Whether the target arrives already brought up to the last frame.
    preapply: bool,
    /// Whether its pool leaves the window room to be SHM-scrolled.
    scrollable: bool,
}

impl Frames {
    /// What each test varies from: two buffers, no margins, painted on the
    /// calling thread, nothing pre-applied, and a pool with no room to scroll.
    const BASE: Self = Self {
        margin_x: 0,
        margin_y: 0,
        slack_x: 0,
        slack_y: 0,
        buffers: 2,
        render_threads: 0,
        preapply: false,
        scrollable: false,
    };
}

fn run_incremental_frames(opts: Frames) {
    use crate::font::Font;
    use crate::terminal::Terminal;
    let Frames {
        margin_x,
        margin_y,
        slack_x,
        slack_y,
        buffers,
        render_threads,
        preapply,
        scrollable,
    } = opts;
    // WARNING: this is the only test of the reconcile against a full render, and
    // it needs a real font to have anything to compare. On a machine with no
    // usable font it returns having checked nothing, and passes - libtest offers
    // no way to report a skip, and failing instead would make the suite depend on
    // what fonts the machine happens to have. `font_gated_tests_are_not_silently_skipped`
    // turns that skip into a failure under STRS_REQUIRE_FONT, so a suite told to
    // expect a font says whether this ran rather than leaving it to be checked.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    // The rows are painted by these, on their threads or on this one
    // (`render_threads` 0). Both must produce the same frame - which is what the
    // reference below compares against, from the same pool.
    let mut workers = render::Workers::new(render_threads);
    // Taller when the window can move: foot takes the SHM branch only while the
    // lines it must touch come to less than half the screen, so a six-row grid
    // cannot reach it at all (a one-line scroll of a full-height region needs
    // `1 < rows / 2`). Tall enough here that the scrolls appended below qualify.
    let (cols, rows) = (10, if scrollable { 16 } else { 6 });
    let mut term = Terminal::new(rows, cols);
    let (cw, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
    // `w`/`h` are the grid content extent; the buffer adds the split margins on
    // each side (left == right, top == bottom: how `relayout` centres the slack)
    // and then `slack_x`/`slack_y`, the sub-cell remainder an un-centred layout
    // leaves over at the right and bottom.
    let (w, h) = (cols * cw, rows * cell_h);
    let (bw, bh) = (w + 2 * margin_x + slack_x, h + 2 * margin_y + slack_y);
    let size = (bw * bh * 4) as usize;
    let geom = FrameGeom {
        width: bw,
        height: bh,
        cols,
        rows,
        cell_w: cw,
        cell_h,
        margin_x,
        margin_y,
    };
    // A full from-scratch render of the current grid state (the reference).
    let reference = |term: &mut Terminal,
                     font: &Font,
                     workers: &mut render::Workers,
                     phase: FramePhase|
     -> Vec<u8> {
        let mut b = vec![0u8; size];
        // The margins take the default background, DECSCNM-swapped like the
        // cells (foot's `render_margin`). The whole buffer is cleared here,
        // where `compose_frame` clears only the margins, so the comparison also
        // checks that the cell paint covers every pixel of the grid.
        let clear_bg = if term.reverse_video {
            term.colors.fg
        } else {
            term.colors.bg
        };
        render::fill_rect(
            b.as_chunks_mut::<4>().0,
            bw,
            BoxI::from_xywh(0, 0, bw, bh),
            render::argb_pixel(clear_bg),
        );
        term.mark_all_dirty();
        let mut painted = render::PaintedCells::default();
        painted.fit(term.rows, term.cols);
        render::render(
            term,
            font,
            &mut b,
            bw,
            bh,
            margin_x,
            margin_y,
            phase.focused,
            phase.blink_on,
            phase.cursor_blink_on,
            &mut render::RenderScratch::default(),
            &mut painted,
            workers,
        );
        term.clear_render_dirty();
        b
    };

    // Retained buffers, rotated in order so each reuse is `age` frames stale:
    // two alternate at age 1 - `compose_frame`'s rect-wise restore (copy only
    // the last frame's painted rects, minus the rows it repaints in full), plus
    // the overflow pre-pass and scroll replay - and three reach age 2, the
    // whole-frame copy.
    let age = buffers - 1;
    // A scrollable buffer is a window inside a much larger pool, so an SHM
    // scroll has somewhere to walk in both directions; `pool_len`/`base` stand in
    // for `MAX_POOL_SIZE` and `scroll_pool_offset` at a size a test can hold.
    // Everything below indexes a buffer through its own offset, which a scroll
    // moves - as `present` moves the real one and re-creates the `wl_buffer`
    // over it (`Presenter::instantiate_offset`, which is protocol and page
    // release only, so the pixels are wholly the pool and the offset).
    let (pool_len, base) = if scrollable {
        (size * 9, size * 4)
    } else {
        (size, 0)
    };
    let mut bufs = vec![vec![0u8; pool_len]; buffers];
    let mut offs = vec![base; buffers];
    let mut bdirty = vec![Vec::<BoxI>::new(); buffers];
    let mut last: Option<usize> = None;
    // Reused across frames, exactly as `present` reuses `state.render_scratch`
    // and `state.present_scratch`: each frame has to leave them holding its own
    // spans and rows and nothing else. The record is kept as `state.painted` is.
    let mut render_scratch = render::RenderScratch::default();
    let mut painted = render::PaintedCells::default();
    let mut present_scratch = PresentScratch::default();

    let literals: &[&[u8]] = &[
        b"hello",                          // plain text
        b"\r\nworld",                      // newline + text
        b"\x1b[1;1Hpos",                   // cursor jump + overwrite
        b"\x1b[3;3Hwide\x1b[7mREV",        // jump, reverse video
        b"\r\na\r\nb\r\nc\r\nd\r\ne\r\nf", // force a scroll-up
        b"\x1b[2Kcleared",                 // erase line + write
        b"\x1b[Htop",                      // home + overwrite (cursor move)
        // Consecutive full-row repaints (10 cols filled, no scroll) so the next
        // frame's fully-dirty row is subtracted from the age-1 copy - exercising
        // reapply_old_damage's row subtraction against the full-render reference.
        b"\x1b[H0123456789",
        b"\x1b[Habcdefghij",
        b"\x1b[HABCDEFGHIJ",
        // DECSCNM on and off: each edge is a terminal-forced full repaint whose
        // clear colour swaps with it, then an incremental frame on top of it.
        b"\x1b[?5h",
        b"\x1b[2;1Hreversed",
        b"\x1b[?5l",
        b"\x1b[3;1Hnormal",
        // The same text again: written in place, erased and rewritten (as a
        // program redrawing its output does), and the whole screen cleared and
        // rewritten. A cell left showing what it would paint is not repainted, so
        // these check that what is left alone is what a full render draws.
        b"\x1b[2;1Hsame\x1b[31mred\x1b[m",
        b"\x1b[2;1Hsame\x1b[31mred\x1b[m",
        b"\x1b[2;1H\x1b[2Ksame\x1b[31mred\x1b[m",
        // A palette entry changed under text using it, then the text rewritten.
        b"\x1b]4;1;rgb:00/80/ff\x07",
        b"\x1b[2;1H\x1b[2Ksame\x1b[31mred\x1b[m",
        // Italic, which bleeds into the next cell in some fonts, rewritten, then
        // a neighbour of it changed.
        b"\x1b[5;1H\x1b[3mWfWfW\x1b[m",
        b"\x1b[5;1H\x1b[3mWfWfW\x1b[m",
        b"\x1b[5;3H\x1b[3mx\x1b[m",
        // The first of them recoloured: its overhang changes over a neighbour
        // that does not, and was dirtied for it. The cursor is sent elsewhere,
        // as at the neighbour it would have that repainted regardless.
        b"\x1b[5;1H\x1b[3;32mW\x1b[m\x1b[1;10H",
        // A curly underline in its own colour, recorded on the row rather than
        // the cell, rewritten; then plain over the same cells, which leaves the
        // cells as they were and changes only the row's record.
        b"\x1b[6;1H\x1b[4:3;58:5:2munder\x1b[m",
        b"\x1b[6;1H\x1b[4:3;58:5:2munder\x1b[m",
        b"\x1b[6;1H\x1b[4munder\x1b[m",
        b"\x1b[6;1H\x1b[4:3;58:5:2munder\x1b[m",
        // Blinking text, rewritten across the phase flips the loop makes.
        b"\x1b[3;1H\x1b[5mblink\x1b[m",
        b"\x1b[3;1H\x1b[5mblink\x1b[m",
        b"\x1b[3;1H\x1b[5mblink\x1b[m",
    ];

    // Scrolls small enough for foot's condition, in both directions: a newline on
    // the bottom row scrolls up, `ESC M` on the top row scrolls down. These are
    // what the SHM branch exists for; the literals above never produce one.
    let mut inputs: Vec<Vec<u8>> = literals.iter().map(|b| b.to_vec()).collect();
    // Wide glyphs and a combining cluster, rewritten, then the first wide glyph
    // overwritten by two narrow ones.
    let wide = "\x1b[4;1H\u{65e5}\u{672c}e\u{301}x";
    inputs.push(wide.as_bytes().to_vec());
    inputs.push(wide.as_bytes().to_vec());
    inputs.push(b"\x1b[4;1Hab".to_vec());
    // A symbol wider than its cell in the regular face, rewritten, then its
    // neighbour changed.
    let bleed = "\x1b[4;7H\u{25b6}abc";
    inputs.push(bleed.as_bytes().to_vec());
    inputs.push(bleed.as_bytes().to_vec());
    inputs.push(b"\x1b[4;8Hz".to_vec());
    inputs.push(
        "\x1b[4;7H\x1b[32m\u{25b6}\x1b[m\x1b[1;10H"
            .as_bytes()
            .to_vec(),
    );
    // The whole screen cleared and written again as it was, twice over: every
    // cell is dirty and nearly all of them unchanged.
    let mut screen = b"\x1b[H\x1b[2J".to_vec();
    for r in 1..=6 {
        screen.extend_from_slice(format!("\x1b[{r};1Hrow {r} text").as_bytes());
    }
    for _ in 0..2 {
        inputs.push(screen.clone());
    }
    let bottom = format!("\x1b[{rows};1H");
    for text in ["one", "two"] {
        inputs.push(format!("{bottom}{text}\r\n").into_bytes());
    }
    inputs.push(format!("{bottom}three\r\nfour\r\n").into_bytes());
    inputs.push(b"\x1b[H\x1bMup".to_vec());
    inputs.push(b"\x1b[H\x1bM\x1bMtwice".to_vec());
    // Two spans in one frame, which take different branches: a full-height
    // scroll clears foot's condition, a small region high up cannot (the rows
    // below it count against it). So the frame moves the window for the first
    // and moves pixels for the second - through a window the first has already
    // moved, which is the ordering the two paths have to survive together.
    inputs.push(format!("\x1b[r{bottom}wide\r\n\x1b[2;6r\x1b[6;1Hnarrow\r\n\x1b[r").into_bytes());

    let mut last_phase = frame_phase(0);
    for (i, inp) in inputs.iter().enumerate() {
        // A text-blink flip dirties every blinking cell, as its tick does
        // (`on_blink_tick`). The cursor phase and the focus reach the cursor cell
        // alone, which every frame dirties.
        let phase = frame_phase(i);
        if phase.blink_on != last_phase.blink_on {
            term.dirty_blink_cells();
        }
        last_phase = phase;
        term.feed(inp);
        let cur = last.map_or(0, |l| (l + 1) % buffers);
        // The emitted rects land in the target's own list, as `present` writes
        // them into `buffers[idx].dirty`; `get_disjoint_mut` as `present` does,
        // so the two buffers are borrowed the same way here (`cur` never
        // equals `l`).
        let (dst_off, src_off) = (offs[cur], last.map_or(0, |l| offs[l]));
        let (restore, dst, out_dirty) = match last {
            None => (Restore::None, bufs[cur].as_mut_slice(), &mut bdirty[cur]),
            Some(l) => {
                let [dst, src] = bufs.get_disjoint_mut([cur, l]).unwrap();
                let [out_dirty, src_dirty] = bdirty.get_disjoint_mut([cur, l]).unwrap();
                let src = &src[src_off..src_off + size];
                if preapply {
                    // What `Preapply::run` does when the compositor hands the
                    // buffer back: copy the last frame's own damage onto it,
                    // which is the whole of what an age-1 buffer is missing.
                    assert_eq!(age, 1, "only an age-1 buffer is pre-applied");
                    let dst_win = &mut dst[dst_off..dst_off + size];
                    copy_rects(dst_win, src, bw, src_dirty);
                    assert_eq!(
                        dst_win, src,
                        "the pre-apply left the buffer short of the last frame"
                    );
                    // So the frame reuses it in place, as `frame_target` reports
                    // it once `collect_preapply` has moved the age to 0.
                    (Restore::InPlace, dst.as_mut_slice(), out_dirty)
                } else {
                    let restore = if age == 1 {
                        Restore::Rects {
                            pixels: src,
                            dirty: src_dirty,
                        }
                    } else {
                        Restore::Whole { pixels: src }
                    };
                    (restore, dst.as_mut_slice(), out_dirty)
                }
            }
        };
        let mut dst = Target {
            pool: dst,
            offset: dst_off,
            len: size,
        };
        compose_frame(
            &mut term,
            &font,
            geom,
            false,
            restore,
            &mut dst,
            out_dirty,
            phase,
            &mut render_scratch,
            &mut painted,
            &mut workers,
            &mut present_scratch,
        );
        // Where a scroll left the window, which is what `present` re-creates the
        // `wl_buffer` over and what every later frame reads this buffer through.
        offs[cur] = dst.offset;
        last = Some(cur);

        let reference = reference(&mut term, &font, &mut workers, phase);
        assert_eq!(
            bufs[cur][offs[cur]..offs[cur] + size],
            reference[..],
            "incremental frame diverged from a full render after {:?}",
            String::from_utf8_lossy(inp)
        );
    }
}

/// Frames composed with the painted-cell record kept from one frame to the next
/// paint what frames composed with a fresh one each time paint: the record may
/// leave cells alone, never change a pixel. Composed side by side, one terminal
/// keeping its `PaintedCells` and the other given a new one every frame, which
/// paints every dirty cell as foot does. The fresh side gets a new
/// `RenderScratch` too, which is to carry nothing from frame to frame.
///
/// This is the check `incremental_frames_match_full_render` cannot make where an
/// incremental frame and a full render part ways by design: a wide character
/// whose spacer was overwritten keeps its box over the cell that overwrote it,
/// and which of the two shows depends on which was painted last.
///
/// One buffer reuses the target in place, two alternate and bring it up to the
/// last frame by its damage, and three are picked among irregularly, so a target
/// is also brought over whole, older than the last frame. A margin moves the
/// grid off the buffer's origin, which the copy's count of the cells it brings
/// into each row has to allow for.
#[test]
fn kept_painted_record_paints_as_a_fresh_one() {
    for buffers in [1, 2, 3] {
        for render_threads in [0, 2] {
            for margin in [(0, 0), (3, 2)] {
                run_kept_against_fresh_record(buffers, render_threads, margin);
            }
        }
    }
}

fn run_kept_against_fresh_record(buffers: usize, render_threads: usize, margin: (i32, i32)) {
    use crate::font::Font;
    use crate::terminal::Terminal;
    use std::fmt::Write as _;
    // See `run_incremental_frames` for the skip a missing font takes.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let mut workers = render::Workers::new(render_threads);
    let (cols, rows) = (12, 6);
    let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
    let (margin_x, margin_y) = margin;
    let geom = FrameGeom {
        width: cols * cell_w + 2 * margin_x,
        height: rows * cell_h + 2 * margin_y,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x,
        margin_y,
    };
    let size = (geom.width * geom.height * 4) as usize;

    // Overwriting a spacer leaves its wide character over the cell that did it,
    // and the two are then rewritten, recoloured and moved under - a character
    // two columns wide, then clusters forced wider (OSC 66), whose boxes reach
    // past the cell beside them, up to the widest a cell can be. The rest is
    // pseudo-random writes from a small alphabet onto a small grid, so cells are
    // often written again with what they hold: wide characters, a cluster,
    // glyphs that bleed in italic or always (U+25B6), in the attributes a cell's
    // entry has to account for (blink - in black too, which the off-phase cannot
    // dim, so only its hiding a colour glyph tells the phases apart - dim,
    // strikethrough, conceal, underlines held on the row), with the odd erase,
    // scroll, colour change, cursor hidden or shown, and frame written twice.
    let mut inputs: Vec<Vec<u8>> = [
        "\x1b[1;1H\u{65e5}\u{672c}xy",
        "\x1b[1;2Hz",
        "\x1b[1;2Hz",
        "\x1b[1;1H\u{65e5}",
        "\x1b[1;2H\x1b[31mz\x1b[m",
        "\x1b[1;3H\u{672c}",
        "\x1b[1;4Hq\x1b[1;1H\u{65e5}",
        "\x1b[3;1H\x1b]66;w=3;ab\x1b\\xyz",
        "\x1b[3;2Hq",
        "\x1b[3;3Hr",
        "\x1b[3;1H\x1b]66;w=3;ab\x1b\\",
        "\x1b[3;3Hr",
        "\x1b[3;1H\x1b[32m\x1b]66;w=3;ab\x1b\\\x1b[m",
        "\x1b[3;3Hr",
        "\x1b[5;1H\x1b]66;w=7;ab\x1b\\xyz",
        "\x1b[5;7Hq",
        "\x1b[5;1H\x1b]66;w=7;ab\x1b\\",
        "\x1b[5;7Hq",
        // A wide character rewritten as it was, then its spacer painted alone -
        // the cursor put on it and taken off - which wipes half of it, so the
        // next rewrite has to paint it.
        "\x1b[2;1H\u{65e5}",
        "\x1b[2;1H\u{65e5}",
        "\x1b[2;2H",
        "\x1b[2;5H",
        "\x1b[2;1H\u{65e5}\x1b[2;5H",
        // A row ending in a wide character written again as it was, the last
        // frame having damaged nothing of it: the scan has to spare one cell,
        // which the spacer makes up alone, and settles the row there.
        "\x1b[4;1Habcdefghij\u{65e5}\x1b[1;1H",
        "\x1b[1;1Hz",
        "\x1b[4;1Habcdefghij\u{65e5}\x1b[1;1H",
        // More lines than the screen holds written from the top, twice: the
        // second time every cell is dirty and the frame scrolls to show what it
        // showed, so its scroll is dropped and its cells left alone.
        "\x1b[Hab\u{65e5}cdefgh\x1b[K\r\njk\x1b[K\r\n\x1b[3mlmnopq\x1b[m\x1b[K\r\nr\x1b[K\r\n\x1b[K\r\nt\x1b[K\r\nuv\x1b[K",
        "\x1b[Hab\u{65e5}cdefgh\x1b[K\r\njk\x1b[K\r\n\x1b[3mlmnopq\x1b[m\x1b[K\r\nr\x1b[K\r\n\x1b[K\r\nt\x1b[K\r\nuv\x1b[K",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();
    // The whole screen written, then written again as it is: every cell dirty
    // both times, so the age-1 reconcile has the choice of repainting the
    // viewport whole, which it takes the first time and not the second.
    let whole_screen: Vec<u8> = (1..=rows)
        .flat_map(|r| format!("\x1b[{r};1Habcdefghijkl").into_bytes())
        .collect();
    inputs.push(whole_screen.clone());
    inputs.push(whole_screen);
    // The whole screen written again in a colour, then that colour changed:
    // every cell dirty with an entry whose cell matches and whose colours do
    // not.
    let whole_screen_red: Vec<u8> = (1..=rows)
        .flat_map(|r| format!("\x1b[{r};1H\x1b[31mabcdefghijkl\x1b[m").into_bytes())
        .collect();
    inputs.push(whole_screen_red.clone());
    inputs.push(whole_screen_red);
    inputs.push(b"\x1b]4;1;rgb:00/80/ff\x07".to_vec());
    let alphabet = [
        "a",
        "W",
        "f",
        " ",
        "\u{65e5}",
        "\u{1f600}",
        "e\u{301}",
        "\u{25b6}",
        "\x1b]66;w=3;ab\x1b\\",
    ];
    let attrs = [
        "\x1b[m",
        "\x1b[3m",
        "\x1b[1m",
        "\x1b[31m",
        "\x1b[7m",
        "\x1b[4:3m",
        "\x1b[5m",
        "\x1b[2m",
        "\x1b[9m",
        "\x1b[8m",
        "\x1b[5;31;4m",
        "\x1b[4:3;58:5:2m",
        "\x1b[4;58:2::200:10:10m",
        "\x1b[5;38;2;0;0;0m",
    ];
    let mut seed = 0x5354_5253_u64;
    let mut below = |n: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % n
    };
    for _ in 0..150 {
        let mut frame = String::new();
        for _ in 0..=below(6) {
            let (row, col) = (1 + below(rows as usize), 1 + below(cols as usize));
            write!(frame, "\x1b[{row};{col}H").unwrap();
            frame += attrs[below(attrs.len())];
            for _ in 0..=below(3) {
                frame += alphabet[below(alphabet.len())];
            }
        }
        // The default foreground changed apart from the background: a new
        // background repaints every cell, which would hide what a kept record
        // does with the cells a new foreground recolours.
        match below(22) {
            0 => frame += "\x1b[2K",
            1 => writeln!(frame, "\x1b[{rows};1H").unwrap(),
            2 => frame += "\x1b[H\x1bM",
            3 => frame += "\x1b]4;1;rgb:00/80/ff\x07",
            4 => frame += "\x1b]104;1\x07",
            5 => frame += "\x1b]10;rgb:12/34/56\x07",
            6 => frame += "\x1b]110\x07",
            7 => frame += "\x1b]11;rgb:20/20/20\x07",
            8 => frame += "\x1b]111\x07",
            9 => frame += "\x1b]12;rgb:ff/00/00\x07",
            10 => frame += "\x1b[?25l",
            11 => frame += "\x1b[?25h",
            _ => {}
        }
        // The cursor out of the way half the time: a cell under it is repainted
        // whatever it holds, which hides what the frame does with the cell itself.
        if below(2) == 0 {
            write!(frame, "\x1b[{rows};{cols}H").unwrap();
        }
        let bytes = frame.into_bytes();
        if below(3) == 0 {
            inputs.push(bytes.clone());
        }
        inputs.push(bytes);
    }

    let mut terms = [Terminal::new(rows, cols), Terminal::new(rows, cols)];
    let mut render_scratch = [
        render::RenderScratch::default(),
        render::RenderScratch::default(),
    ];
    let mut painted = [
        render::PaintedCells::default(),
        render::PaintedCells::default(),
    ];
    let mut present_scratch = [PresentScratch::default(), PresentScratch::default()];
    let mut bufs = vec![vec![vec![0u8; size]; buffers]; 2];
    let mut dirty = vec![vec![Vec::<BoxI>::new(); buffers]; 2];
    let mut last: Option<usize> = None;
    // The frame each buffer was last presented at, for its age.
    let mut presented_at: Vec<Option<usize>> = vec![None; buffers];
    // The visual-bell flash, on for a frame now and then.
    let phase_at = |i: usize| FramePhase {
        flash_on: i % 29 == 17,
        ..frame_phase(i)
    };
    let mut last_phase = phase_at(0);
    for (i, inp) in inputs.iter().enumerate() {
        let phase = phase_at(i);
        let cur = match (last, buffers) {
            (None, _) => 0,
            (Some(l), 1 | 2) => (l + 1) % buffers,
            (Some(_), _) => below(buffers),
        };
        // As `present` forces it: on a flash frame, which tints every pixel, and
        // on the frame it turns off - but only every other time for the latter, so
        // a frame also follows the flash without a full repaint and leans on the
        // flash frame having dropped the record it tinted over.
        let force_full = phase.flash_on || (last_phase.flash_on && i % 2 == 0);
        // The target's age: the presents since it was last presented itself.
        let age = presented_at[cur].map(|at| i - at - 1);
        for side in 0..2 {
            let term = &mut terms[side];
            if phase.blink_on != last_phase.blink_on {
                term.dirty_blink_cells();
            }
            term.feed(inp);
            if side == 1 {
                render_scratch[side] = render::RenderScratch::default();
                painted[side] = render::PaintedCells::default();
            }
            let (bufs, dirty) = (&mut bufs[side], &mut dirty[side]);
            let (restore, dst, out_dirty) = match last {
                None => (Restore::None, bufs[cur].as_mut_slice(), &mut dirty[cur]),
                Some(l) if l == cur => {
                    (Restore::InPlace, bufs[cur].as_mut_slice(), &mut dirty[cur])
                }
                Some(l) => {
                    let [dst, src] = bufs.get_disjoint_mut([cur, l]).unwrap();
                    let [out_dirty, src_dirty] = dirty.get_disjoint_mut([cur, l]).unwrap();
                    // A buffer never presented is as stale as any older one.
                    let restore = if age == Some(1) {
                        Restore::Rects {
                            pixels: src.as_slice(),
                            dirty: src_dirty,
                        }
                    } else {
                        Restore::Whole {
                            pixels: src.as_slice(),
                        }
                    };
                    (restore, dst.as_mut_slice(), out_dirty)
                }
            };
            let mut target = Target {
                pool: dst,
                offset: 0,
                len: size,
            };
            compose_frame(
                term,
                &font,
                geom,
                force_full,
                restore,
                &mut target,
                out_dirty,
                phase,
                &mut render_scratch[side],
                &mut painted[side],
                &mut workers,
                &mut present_scratch[side],
            );
        }
        last_phase = phase;
        last = Some(cur);
        presented_at[cur] = Some(i);
        assert!(
            bufs[0][cur] == bufs[1][cur],
            "{buffers} buffer(s), {render_threads} render threads, margin {margin:?}: a \
             kept record and scratch painted differently from fresh ones after {:?}",
            String::from_utf8_lossy(inp)
        );
    }
}

/// The age-1 reconcile keeps in its copy a fully dirty row holding a cell the
/// paint leaves alone, and promotes a frame to a full repaint only when it keeps
/// none (port.rst: render-skip-unchanged-cells), dropping the scroll of a frame
/// that dirties every cell. The pixels come out the same whichever it chooses, a
/// row left out of the copy being painted whole, so the choice is checked here
/// by the rows it leaves out and the damage it reports.
#[test]
fn reconcile_copies_the_rows_the_paint_leaves_alone() {
    use crate::font::Font;
    use crate::terminal::Terminal;
    // See `run_incremental_frames` for the skip a missing font takes.
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let mut workers = render::Workers::new(0);
    let (cols, rows) = (6, 3);
    let (cell_w, cell_h) = (font.metrics.cell_width, font.metrics.cell_height);
    // A margin, so the surface a full repaint damages is more than the grid the
    // cells' own damage covers.
    let margin = 2;
    let geom = FrameGeom {
        width: cols * cell_w + 2 * margin,
        height: rows * cell_h + 2 * margin,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x: margin,
        margin_y: margin,
    };
    let size = (geom.width * geom.height * 4) as usize;
    let phase = FramePhase {
        focused: true,
        blink_on: true,
        cursor_blink_on: true,
        flash_on: false,
    };

    let mut term = Terminal::new(rows, cols);
    let mut render_scratch = render::RenderScratch::default();
    let mut painted = render::PaintedCells::default();
    let mut present_scratch = PresentScratch::default();
    let mut bufs = [vec![0u8; size], vec![0u8; size]];
    let mut dirty = [Vec::<BoxI>::new(), Vec::new()];
    let mut frame = 0;
    // Compose into the buffer holding the last frame, as a compositor that
    // releases it at once has it, rather than the other one. Only for the last
    // frames: the other buffer misses what they paint.
    let in_place = std::cell::Cell::new(false);
    // Write `text[r]` over each row `r`.
    let rows_of = |text: [&str; 3]| -> Vec<u8> {
        (1..)
            .zip(text)
            .flat_map(|(r, t)| format!("\x1b[{r};1H{t}").into_bytes())
            .collect()
    };
    // Feed `bytes` and compose the frame into one buffer, restored from the
    // other: the rows left out of its copy, and its damage. The cursor is
    // hidden, as a cell under it is repainted whatever it holds.
    let mut compose = |term: &mut Terminal, bytes: Vec<u8>| {
        term.feed(b"\x1b[?25l");
        term.feed(&bytes);
        // In place: into the buffer last composed into, `frame` not moving on.
        if in_place.get() {
            frame -= 1;
        }
        let cur = frame % 2;
        let [dst, src] = bufs.get_disjoint_mut([cur, 1 - cur]).unwrap();
        let [out_dirty, src_dirty] = dirty.get_disjoint_mut([cur, 1 - cur]).unwrap();
        // The first frame has nothing to restore and is painted whole.
        let restore = if frame == 0 {
            Restore::None
        } else if in_place.get() {
            Restore::InPlace
        } else {
            Restore::Rects {
                pixels: src.as_slice(),
                dirty: src_dirty.as_slice(),
            }
        };
        let mut target = Target {
            pool: dst.as_mut_slice(),
            offset: 0,
            len: size,
        };
        compose_frame(
            term,
            &font,
            geom,
            false,
            restore,
            &mut target,
            out_dirty,
            phase,
            &mut render_scratch,
            &mut painted,
            &mut workers,
            &mut present_scratch,
        );
        frame += 1;
        (present_scratch.left_out.clone(), out_dirty.clone())
    };

    compose(&mut term, rows_of(["abcdeg"; 3]));
    assert!(
        (0..rows).all(|r| term.grid.row(r).cells.iter().all(|c| c.attrs.confined())),
        "a glyph bleeds into its neighbour, which is then repainted (test setup)"
    );

    // The screen written again as it is: every cell dirty and each left as it
    // is, so every row stays in the copy and nothing is damaged, where foot
    // repaints the whole viewport.
    let (left_out, damage) = compose(&mut term, rows_of(["abcdeg"; 3]));
    assert!(
        left_out.is_empty(),
        "rows the paint leaves alone were left out of the copy: {left_out:?}"
    );
    assert!(
        damage.is_empty(),
        "cells showing what they would paint were damaged: {damage:?}"
    );

    // The middle row written as it is and the others anew: those alone are left
    // out, and the middle row is not damaged.
    let (left_out, damage) = compose(&mut term, rows_of(["hikmno", "abcdeg", "hikmno"]));
    assert_eq!(left_out, [(0, 1), (2, 3)]);
    let (y1, y2) = (margin + cell_h, margin + 2 * cell_h);
    assert!(
        damage.iter().all(|b| b.y2 <= y1 || b.y1 >= y2),
        "the row left as it is was damaged: {damage:?}"
    );

    // Every cell written anew: every row is left out, and the frame is promoted
    // to a full repaint, which damages the whole surface, margins and all.
    let (left_out, damage) = compose(&mut term, rows_of(["pqrsuv"; 3]));
    assert_eq!(left_out, [(0, rows)]);
    assert_eq!(
        damage,
        [BoxI {
            x1: 0,
            y1: 0,
            x2: geom.width,
            y2: geom.height,
        }],
        "a frame repainting every cell was not promoted to a full repaint"
    );

    // After that full repaint, whose damage the copy would bring back into every
    // row, a rewrite repeating only each row's last cell: one cell left alone is
    // not worth a whole row copied, so every row is left out again.
    let (left_out, _) = compose(&mut term, rows_of(["hikmnv"; 3]));
    assert_eq!(
        left_out,
        [(0, rows)],
        "rows were kept in the copy for one cell each"
    );

    // A line more than the screen holds, written from the top: it scrolls by the
    // line that does not fit. Written again as it was, every cell is dirty and
    // the frame scrolls to show what it showed (Ink, once its output passes the
    // screen height). The scroll is dropped, as foot drops it for its full
    // repaint, and the cells left alone as in a frame that did not scroll, where
    // replaying it would have moved the record off the cells it matches.
    let overflow = b"\x1b[Habcdeg\r\nhikmno\r\npqrsuv\r\nwxyzab".to_vec();
    compose(&mut term, overflow.clone());
    let (left_out, damage) = compose(&mut term, overflow);
    assert!(
        left_out.is_empty() && damage.is_empty(),
        "a scrolled frame leaving every cell showing what it shows was repainted: \
         {left_out:?}, {damage:?}"
    );

    // Reconciled strictly. The top row written anew: left out alone, the rows
    // after it showing what they would paint. Then written again with a cell
    // changed: the paint leaves alone all but one of the cells the copy brings
    // into it, which would keep it under the rule for a frame that did not
    // scroll.
    let overflow = |top: &str| format!("\x1b[Habcdeg\r\n{top}\r\npqrsuv\r\nwxyzab").into_bytes();
    let (left_out, _) = compose(&mut term, overflow("zzzzzz"));
    assert_eq!(left_out, [(0, 1)]);
    let (left_out, _) = compose(&mut term, overflow("zzzzzy"));
    assert_eq!(
        left_out,
        [(0, 1)],
        "a scrolled frame not written again as it was kept a row in the copy"
    );

    // A line written anew between lines written as they were, as Claude Code's
    // spinner sits over its input box: the rows below it are kept once the
    // frame that painted them whole has gone by, and stay kept, the scan not
    // giving up at the row left out.
    let overflow_mid =
        |mid: &str| format!("\x1b[Habcdeg\r\nhikmno\r\n{mid}\r\nwxyzab").into_bytes();
    compose(&mut term, overflow_mid("qqqqqq"));
    for mid in ["rrrrrr", "ssssss"] {
        let (left_out, damage) = compose(&mut term, overflow_mid(mid));
        assert_eq!(
            left_out,
            [(1, 2)],
            "the rows below a row left out were left out with it"
        );
        assert!(
            damage.iter().all(|b| b.y1 >= y1 && b.y2 <= y2),
            "a row written as it was, under one written anew, was damaged: {damage:?}"
        );
    }

    // Composed in place, there is no copy to leave a row out of, and the scroll
    // is dropped all the same: replaying it would move the pixels, and the
    // record with them, off the cells they match.
    in_place.set(true);
    let overflow = overflow("hikmno");
    compose(&mut term, overflow.clone());
    let (_, damage) = compose(&mut term, overflow);
    assert!(
        damage.is_empty(),
        "a scrolled frame composed in place leaving every cell showing what it \
         shows was repainted: {damage:?}"
    );
}

/// The pre-apply latches on only after a run of frames whose target came back
/// stale, and stays on: `Presenter::note_target_age`, foot's
/// `frames_since_last_immediate_release` and what it arms (`grid_render`).
#[test]
fn the_preapply_latches_after_a_run_of_stale_frames() {
    // Nothing here touches the buffers, so an empty pool is the whole of it.
    let presenter = || Presenter {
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
    };

    // A compositor that releases immediately never arms it, however long it runs.
    let mut p = presenter();
    for _ in 0..IMMEDIATE_RELEASE_FRAMES * 4 {
        p.note_target_age(TargetAge::Fresh, true);
    }
    assert!(
        !p.preapply,
        "a compositor releasing buffers armed the pre-apply"
    );

    // Nor does a frame with no last frame to be stale against - foot's
    // force-full branch counts neither way, so a window that only ever full
    // repaints (a resize being held, say) does not drift into it.
    let mut p = presenter();
    for _ in 0..IMMEDIATE_RELEASE_FRAMES * 4 {
        p.note_target_age(TargetAge::NoLastFrame, true);
    }
    assert!(!p.preapply, "full repaints armed the pre-apply");
    // Nor do they count toward a later run: one stale frame after them is one
    // stale frame, not a run.
    p.note_target_age(TargetAge::Stale, true);
    assert!(!p.preapply, "full repaints counted toward the run");

    // A run one short of the threshold does not arm it, and one fresh frame in
    // the middle of a long run starts the count over.
    let mut p = presenter();
    for _ in 0..IMMEDIATE_RELEASE_FRAMES {
        p.note_target_age(TargetAge::Stale, true);
    }
    assert!(!p.preapply, "the pre-apply armed one frame early");
    p.note_target_age(TargetAge::Fresh, true);
    for _ in 0..IMMEDIATE_RELEASE_FRAMES {
        p.note_target_age(TargetAge::Stale, true);
    }
    assert!(!p.preapply, "a fresh frame did not break the run");

    // One more stale frame arms it, and it stays armed: from then on every frame
    // comes back fresh (that being the point), which must not turn it off.
    p.note_target_age(TargetAge::Stale, true);
    assert!(p.preapply, "the pre-apply never armed");
    for _ in 0..IMMEDIATE_RELEASE_FRAMES * 4 {
        p.note_target_age(TargetAge::Fresh, true);
    }
    assert!(p.preapply, "the pre-apply it armed turned itself off");

    // With no render threads there is nowhere to put the copy: the warning
    // stands in for the latch, once.
    let mut p = presenter();
    for _ in 0..IMMEDIATE_RELEASE_FRAMES * 2 {
        p.note_target_age(TargetAge::Stale, false);
    }
    assert!(!p.preapply, "armed with no thread to run the job");
    assert!(
        p.warned_slow_release,
        "the slow-release warning never printed"
    );
}

#[test]
fn layout_buffer_is_a_multiple_of_scale() {
    // Odd cell metrics that aren't multiples of the scale: on the integer path
    // the buffer must still come out divisible by the scale (Wayland buffer-scale
    // requirement). Scale is in 1/120ths, so integer scales are 120/240/360.
    for scale in 1..=3 {
        let (_, _, w, h, _, _) = compute_layout(1000, 700, scale * 120, 9, 19, false, false);
        assert_eq!(w % scale, 0, "width {w} not a multiple of {scale}");
        assert_eq!(h % scale, 0, "height {h} not a multiple of {scale}");
    }
}

#[test]
fn paste_sanitize_strips_controls_and_normalises_newlines() {
    // Non-bracketed: \n -> \r, \r\n -> \r, lone \r kept.
    assert_eq!(sanitize_paste(b"a\nb", false), b"a\rb");
    assert_eq!(sanitize_paste(b"a\r\nb", false), b"a\rb");
    assert_eq!(sanitize_paste(b"a\rb", false), b"a\rb");
    // ESC and other C0 controls are stripped (paste-injection guard) - including
    // a bracketed-paste end marker, even in bracketed mode.
    assert_eq!(sanitize_paste(b"a\x1b]2;x\x07b", false), b"a]2;xb");
    assert_eq!(sanitize_paste(b"x\x1b[201~y", true), b"x[201~y");
    // Formatting controls survive; in bracketed mode newlines are left intact.
    assert_eq!(sanitize_paste(b"a\tb\nc", true), b"a\tb\nc");
    // BS, DEL and NUL: stripped in a non-bracketed paste (so a pasted backspace
    // can't eat prior input), kept in bracketed mode. foot's fdm_receive.
    assert_eq!(sanitize_paste(b"a\x08b\x7fc\x00d", false), b"abcd");
    assert_eq!(
        sanitize_paste(b"a\x08b\x7fc\x00d", true),
        b"a\x08b\x7fc\x00d"
    );
    // \t \v \f stay in both modes (foot strips none of these).
    assert_eq!(sanitize_paste(b"a\tb\x0bc\x0cd", false), b"a\tb\x0bc\x0cd");
}

#[test]
fn offer_mime_preference_order() {
    use OfferMime::*;
    // text/plain only fills an unset slot; utf8 upgrades over plain; uri-list wins.
    let mut m = Unset;
    m.prefer(TextPlain);
    assert_eq!(m, TextPlain);
    m.prefer(String); // a lower-tier type does not displace text/plain
    assert_eq!(m, TextPlain);
    m.prefer(Utf8String); // utf8 form beats the plain/legacy forms
    assert_eq!(m, Utf8String);
    m.prefer(Utf8); // already a utf8 form: keep the first seen
    assert_eq!(m, Utf8String);
    m.prefer(UriList); // uri-list always wins
    assert_eq!(m, UriList);
}

/// One-shot form of the streaming URI decoder, for the tests below: every line
/// through [`decode_one_uri`], exactly as [`OfferDecoder::Uri`] does per chunk.
fn decode_uri_list(data: &[u8], quote: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut add_space = false;
    for line in data.split(|&b| b == b'\r' || b == b'\n') {
        decode_one_uri(line, quote, &mut add_space, &mut out);
    }
    out
}

#[test]
fn uri_decoder_streams_identically_at_every_boundary() {
    // The streaming URI decoder must produce output byte-identical to decoding
    // the whole list at once, wherever the read() chunk boundaries fall - lines
    // and multi-byte percent escapes split across chunks included.
    let inputs: &[&[u8]] = &[
        b"file:///tmp/a%20b.txt\r\nfile://localhost/x/y\r\n",
        b"# comment\r\nfile:///p\r\n",
        b"mailto:a@b\r\nfile:///tmp/a%27b\nhttps://example.com/x",
        b"file:///unterminated-final-line",
        b"\r\n\r\n",
        b"",
    ];
    for &input in inputs {
        for quote in [false, true] {
            let whole = decode_uri_list(input, quote);
            for split in 0..=input.len() {
                let (head, tail) = input.split_at(split);
                let mut dec = OfferDecoder::Uri {
                    line: Vec::new(),
                    add_space: false,
                    quote,
                };
                // A raw sink would bypass sanitisation; bracketed keeps every
                // byte these inputs produce, so the comparison is exact.
                let mut sink = OfferSink::Paste {
                    pending_cr: false,
                    bracketed: true,
                };
                let mut streamed = Vec::new();
                dec.feed(head, &mut sink, &mut streamed);
                dec.feed(tail, &mut sink, &mut streamed);
                dec.finish(&mut sink, &mut streamed);
                assert_eq!(
                    streamed, whole,
                    "input={input:?} quote={quote} split={split}"
                );
            }
        }
    }
}

#[test]
fn empty_sink_write_does_not_flush_the_deferred_cr() {
    // A zero-byte write must be a complete no-op: the Paste sink flushes its
    // deferred trailing `\r` at the head of every write, so an empty call in
    // between two chunks of a split `\r\n` would emit the `\r` early and the
    // pair would double instead of collapsing.
    let mut sink = OfferSink::Paste {
        pending_cr: false,
        bracketed: false,
    };
    let mut out = Vec::new();
    sink.write(b"a\r", &mut out);
    sink.write(b"", &mut out);
    sink.write(b"\nb", &mut out);
    sink.finish(&mut out);
    assert_eq!(out, b"a\rb");
}

#[test]
fn osc52_sink_base64_matches_whole_encode_at_every_boundary() {
    // The OSC 52 sink's 3-byte carry must make chunked base64 output identical
    // to encoding the whole reply at once, including the padded final quartet.
    let inputs: &[&[u8]] = &[
        b"",
        b"a",
        b"ab",
        b"abc",
        b"abcd",
        b"hello world!",
        b"\x00\xff\x7f\x01",
    ];
    for &input in inputs {
        let whole = base64::encode(input);
        for split in 0..=input.len() {
            let (head, tail) = input.split_at(split);
            let mut sink = OfferSink::Osc52 {
                carry: [0; 3],
                len: 0,
            };
            let mut streamed = Vec::new();
            sink.write(head, &mut streamed);
            sink.write(tail, &mut streamed);
            sink.finish(&mut streamed);
            assert_eq!(streamed, whole, "input={input:?} split={split}");
        }
    }
}

#[test]
fn uri_list_decodes_file_paths() {
    // localhost file URIs -> percent-decoded, quoted, space-separated paths.
    let data = b"file:///tmp/a%20b.txt\r\nfile://localhost/x/y\r\n";
    assert_eq!(
        decode_uri_list(data, true),
        b"'/tmp/a b.txt' '/x/y'".to_vec()
    );
    // Unquoted (alt screen) and a comment line that is skipped.
    let data = b"# comment\r\nfile:///p\r\n";
    assert_eq!(decode_uri_list(data, false), b"/p".to_vec());
    // A non-file URI is pasted verbatim.
    assert_eq!(
        decode_uri_list(b"https://example.com/x\r\n", true),
        b"https://example.com/x".to_vec()
    );
    // A path with an embedded single quote is POSIX-escaped as '\'' (deliberate
    // divergence from foot, which does not escape; port.rst:
    // uri-single-quote-escape).
    assert_eq!(
        decode_uri_list(b"file:///tmp/a%27b\r\n", true),
        b"'/tmp/a'\\''b'".to_vec()
    );
    // Unquoted, the same path passes verbatim (no wrapping, no escaping).
    assert_eq!(
        decode_uri_list(b"file:///tmp/a%27b\r\n", false),
        b"/tmp/a'b".to_vec()
    );
}

#[test]
fn uri_list_accepts_authority_less_uris() {
    // foot's uri_parse treats the `//` authority as optional, so an authority-less
    // URI is a valid URI and decode_one_uri pastes any non-file scheme verbatim.
    // (The old `://`-substring filter wrongly dropped these.)
    assert_eq!(
        decode_uri_list(b"mailto:user@example.com\r\n", true),
        b"mailto:user@example.com".to_vec()
    );
    assert_eq!(
        decode_uri_list(b"tel:+15551234\r\n", false),
        b"tel:+15551234".to_vec()
    );
    // A line with no scheme (no ':') is not a URI - skipped, like a comment line.
    assert_eq!(decode_uri_list(b"plain text\r\n", true), Vec::<u8>::new());
    // A scheme with an empty path is rejected (foot's path_len == 0 -> err).
    assert_eq!(decode_uri_list(b"mailto:\r\n", true), Vec::<u8>::new());
    // An authority-less URI mixed with a file URI: both kept, space-separated.
    assert_eq!(
        decode_uri_list(b"mailto:a@b\r\nfile:///p\r\n", false),
        b"mailto:a@b /p".to_vec()
    );
}

#[test]
fn window_icon_grey_border_and_prompt() {
    // A 64px icon: 75%-grey border one sixteenth thick (4px) around a black
    // field, with a grey `>_` prompt scaled to ~3/4 of the icon, centred
    // horizontally and sat low (bottom margin = side gap). Geometry: border = 4,
    // unit = size*3/20 = 9, glyph 5x3 units (45x27), x0 = (64-45)/2 = 9,
    // y0 = 64 - x0 - 27 = 28 (so the glyph spans y 28..55, bottom gap = 9 = x0).
    const BLACK: u32 = 0xff_00_00_00;
    const GREY: u32 = 0xff_bf_bf_bf; // 75% grey (prompt)
    const BORDER: u32 = 0xff_80_80_80; // 50% grey (border)
    let size = 64;
    let mut buf = vec![0u8; (size * size * 4) as usize];
    paint_icon(&mut buf, size);
    let at = |x: i32, y: i32| {
        let i = ((y * size + x) * 4) as usize;
        u32::from_le_bytes(buf[i..i + 4].try_into().unwrap())
    };
    // Border ring (4px) is 50% grey; the field inside is black.
    assert_eq!(at(0, 0), BORDER);
    assert_eq!(at(63, 63), BORDER);
    assert_eq!(at(2, 30), BORDER); // left border
    assert_eq!(at(30, 2), BORDER); // top border
    // The glyph sits low, so the field above it (top margin ~24px) is open.
    assert_eq!(at(32, 12), BLACK); // open field above the prompt
    assert_eq!(at(45, 32), BLACK); // open field right of the chevron's top row
    // `>` chevron: three stepped 9px squares (x0 = 9, y0 = 28).
    assert_eq!(at(13, 32), GREY); // top square (9..18, 28..37)
    assert_eq!(at(22, 41), GREY); // middle square, stepped right (18..27, 37..46)
    assert_eq!(at(13, 50), GREY); // bottom square, stepped back (9..18, 46..55)
    assert_eq!(at(13, 41), BLACK); // gap between the stepped squares
    // `_` bar: one square tall (46..55) and two wide (36..54), a unit-wide gap
    // after the chevron.
    assert_eq!(at(45, 50), GREY); // middle of the bar
    assert_eq!(at(37, 50), GREY); // left end of the bar
    assert_eq!(at(30, 50), BLACK); // gap between the chevron and the bar
    assert_eq!(at(56, 50), BLACK); // just past the right end of the bar
    // Every pixel is fully opaque (alpha = 0xff).
    assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 0xff));
}

#[test]
fn icon_sizes_accumulate_distinct() {
    use super::icon_size_insert;
    // Sizes accumulate across requests so the compositor's several concurrent
    // sizes (titlebar small, task switcher large) all stay available at once.
    let mut sizes: Vec<i32> = Vec::new();

    assert!(icon_size_insert(&mut sizes, 20)); // newly added
    assert!(icon_size_insert(&mut sizes, 64)); // kept alongside 20, not replacing it
    assert_eq!(sizes, [20, 64], "both requested sizes stay cached at once");

    // A size already present is a no-op (no rebuild needed).
    assert!(!icon_size_insert(&mut sizes, 20));
    assert!(!icon_size_insert(&mut sizes, 64));
    // Non-positive sizes are ignored.
    assert!(!icon_size_insert(&mut sizes, 0));
    assert!(!icon_size_insert(&mut sizes, -8));
    assert_eq!(sizes, [20, 64]);

    // A further distinct size is added without dropping the earlier ones.
    assert!(icon_size_insert(&mut sizes, 128));
    assert_eq!(sizes, [20, 64, 128]);
}

#[test]
fn nonblocking_send_resumes_after_partial_write() {
    use std::os::fd::FromRawFd;
    // A clipboard send to a slow reader must not block: write_nonblocking fills
    // the pipe and returns a partial offset (EAGAIN), then resumes from that
    // offset once the reader drains, until the whole payload is delivered. This
    // is the core of the poll loop's pending-write step (foot's fdm_send).
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe() failed");
    let [read_fd, write_raw] = fds;
    let write_fd = unsafe { OwnedFd::from_raw_fd(write_raw) };
    set_nonblocking(write_fd.as_fd());

    // A payload larger than the pipe capacity (64 KiB default) guarantees a
    // partial write, so the resume path is actually exercised.
    let data: Vec<u8> = (0..(1usize << 20)).map(|i| i as u8).collect();
    let off = write_nonblocking(write_fd.as_fd(), &data, 0).expect("first write errored");
    assert!(
        off > 0 && off < data.len(),
        "expected a partial write, got {off}"
    );

    // Drain the reader and resume until the whole payload is delivered, checking
    // each resumed write makes forward progress.
    let mut received = Vec::new();
    let mut off = off;
    let mut buf = [0u8; 4096];
    while off < data.len() {
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        assert!(n > 0, "read drained nothing (n={n})");
        received.extend_from_slice(&buf[..n as usize]);
        let prev = off;
        off = write_nonblocking(write_fd.as_fd(), &data, off).expect("resume write errored");
        assert!(off >= prev, "offset went backwards");
    }
    // Drain whatever is still buffered in the pipe after the final write.
    drop(write_fd); // close the writer so the reader sees EOF
    loop {
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
        received.extend_from_slice(&buf[..n as usize]);
    }
    unsafe { libc::close(read_fd) };

    assert_eq!(received.len(), data.len(), "payload truncated");
    assert_eq!(received, data, "payload corrupted across resumes");
}

#[test]
fn full_row_holes_maps_row_runs_to_pixel_bands() {
    // Each `[start_row, end_row)` interval becomes one content-width band at the
    // grid's origin. The height is the interval's row count - an off-by-one here
    // widens the hole, and a wider hole subtracts more from the age-1 copy than
    // the frame is about to repaint, leaving stale pixels behind.
    let mut out = Vec::new();
    full_row_holes(&[(0, 1), (3, 6)], 16, 80, 5, 7, &mut out);
    assert_eq!(
        as_rects(&out),
        vec![(5, 7, 80, 16), (5, 7 + 3 * 16, 80, 3 * 16)]
    );

    // Cleared, not appended to, so a previous frame's bands cannot leak in.
    full_row_holes(&[(2, 3)], 16, 80, 0, 0, &mut out);
    assert_eq!(as_rects(&out), vec![(0, 32, 80, 16)]);

    full_row_holes(&[], 16, 80, 0, 0, &mut out);
    assert!(out.is_empty());
}

/// A non-blocking pipe standing in for the PTY master: `(read end, write end)`.
fn pty_out_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    assert_eq!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0,
        "pipe2() failed"
    );
    let [rd, wr] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    set_nonblocking(rd.as_fd());
    set_nonblocking(wr.as_fd());
    (rd, wr)
}

/// Everything currently readable from `rd` without blocking.
fn drain_pipe(rd: BorrowedFd) -> Vec<u8> {
    let mut out = Vec::new();
    read_nonblocking_with(rd, |chunk| out.extend_from_slice(chunk));
    out
}

#[test]
fn pty_out_holds_non_paste_bytes_back_until_the_receive_ends() {
    // The paste hold-back (foot's `ptmx_buffers` vs `ptmx_paste_buffers`):
    // while a receive is in flight, non-paste bytes queue behind it and are
    // released only when the last receive completes, so a reply or keystroke
    // can never land inside the paste.
    let (rd, wr) = pty_out_pipe();
    let master = Some(wr.as_fd());
    let mut out = PtyOut::default();

    out.queue(master, b"typed;");
    out.begin_paste();
    out.queue(master, b"reply;"); // held back
    out.queue_paste(master, b"\x1b[200~pasted\x1b[201~");
    assert!(out.is_empty(), "paste data should have gone straight out");
    assert_eq!(out.held, b"reply;");
    assert_eq!(drain_pipe(rd.as_fd()), b"typed;\x1b[200~pasted\x1b[201~");

    out.end_paste(master);
    assert!(out.held.is_empty());
    assert!(!out.is_sending_paste_data);
    assert_eq!(drain_pipe(rd.as_fd()), b"reply;");

    // Once the child is reaped nothing can drain the buffer: bytes are
    // refused at the source on both channels, and a release goes nowhere.
    out.queue(None, b"late");
    out.queue_paste(None, b"late");
    out.begin_paste();
    out.queue(None, b"late");
    out.end_paste(None);
    assert!(out.is_empty() && out.held.is_empty());
    assert!(drain_pipe(rd.as_fd()).is_empty());
}

#[test]
fn pty_out_backlog_keeps_arrival_order_across_flushes() {
    // A write the master will not take in one go (EAGAIN) leaves a backlog;
    // later bytes append behind it without a doomed write attempt, and each
    // `POLLOUT` flush resumes from the unwritten offset until it drains, then
    // the buffer is fully reset.
    let (rd, wr) = pty_out_pipe();
    let master = Some(wr.as_fd());
    let mut out = PtyOut::default();

    // Well past the default pipe capacity (64 KiB) to force a partial write.
    let big: Vec<u8> = (0..(1usize << 20)).map(|i| i as u8).collect();
    out.queue_paste(master, &big);
    assert!(!out.is_empty(), "expected a backlog");
    let backlog = out.buf.len() - out.pos;
    out.queue(master, b"tail");
    assert_eq!(
        out.buf.len() - out.pos,
        backlog + 4,
        "appended, not written"
    );

    let mut got = drain_pipe(rd.as_fd());
    while !out.is_empty() {
        out.flush(wr.as_fd());
        got.extend(drain_pipe(rd.as_fd()));
    }
    let mut expected = big;
    expected.extend_from_slice(b"tail");
    assert_eq!(got, expected);
    assert_eq!(out.pos, 0);
    assert!(
        out.buf.capacity() <= PTY_OUT_KEEP,
        "backlog capacity reclaimed"
    );
}

/// A blink stopped mid-phase is left visible, not hidden.
///
/// `render_cursor` reads the cursor's phase without asking whether its timer
/// is armed, so a blink that stops has to leave the phase where a cursor that
/// does not blink is drawn: foot's `fdm_blink` self-disarm for the text, and
/// the `CURSOR_BLINK_ON` its `cursor_blink_disarm_timer` writes back for the
/// cursor.
#[test]
fn a_stopped_blink_is_left_in_its_visible_phase() {
    let mut blink = Blink::new(TimerFd::new().expect("timerfd"));
    blink.arm_if_idle(10);
    wait_readable(blink.timer.as_raw_fd());
    assert!(blink.tick(), "an armed blink flips on a tick");
    assert!(!blink.on, "the flip put it on the hidden half");

    blink.stop();

    assert!(blink.on, "stopping brings the phase back");
    assert!(!blink.timer.armed, "and takes the timer down with it");
}

/// A tick behind a re-arm from the same poll snapshot flips nothing.
///
/// `timerfd_settime` discards the expirations pending on the fd, so when the
/// timer's fire and the pty wake that restarts it land in one poll, the tick
/// handler runs after the restart and finds nothing to read. foot's
/// `fdm_cursor_blink` returns on that `EAGAIN` without inverting the phase;
/// acting on it would hide a cursor the restart just forced visible, for the
/// whole period the restart began.
#[test]
fn a_tick_behind_a_re_arm_is_not_acted_on() {
    let mut blink = Blink::new(TimerFd::new().expect("timerfd"));
    blink.start(10);
    wait_readable(blink.timer.as_raw_fd());

    blink.start(10); // the typing reset, dispatched ahead of the tick

    assert!(!blink.tick(), "the fire the restart discarded is stale");
    assert!(blink.on, "and the phase the restart forced stays");
    wait_readable(blink.timer.as_raw_fd());
    assert!(blink.tick(), "the restarted interval's own fire counts");
}

/// Block until `fd` is readable, within a bound a stuck timer would overrun.
fn wait_readable(fd: RawFd) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let n = unsafe { libc::poll(&raw mut pfd, 1, 1000) };
    assert_eq!(n, 1, "timer fired within a second");
}

/// A blink started, or started over, begins on its visible half.
///
/// foot's `term_cursor_blink_update` arms with `state = CURSOR_BLINK_ON`, and
/// the "prevent blinking while typing" of `fdm_ptmx` writes the same before
/// its rearm: whichever half the last tick left, the next period opens with
/// the cursor drawn.
#[test]
fn a_started_blink_begins_visible() {
    let mut blink = Blink::new(TimerFd::new().expect("timerfd"));
    blink.start(10);
    assert!(
        blink.on && blink.timer.armed,
        "a fresh start is visible and armed"
    );
    wait_readable(blink.timer.as_raw_fd());
    assert!(blink.tick(), "an armed blink flips on a tick");
    assert!(!blink.on, "the flip put it on the hidden half");

    blink.start(10);

    assert!(blink.on, "starting over brings the phase back");
    assert!(blink.timer.armed, "with the timer still up");
}

/// An SHM scroll must leave the same pixels as the memmove it replaces.
///
/// The two work in opposite directions - `scroll_pixels` moves the content
/// through a fixed window, `Target::shm_scroll` moves the window through a fixed
/// pool - so the only way they agree is if the geometry of both is right. What
/// is compared is everything the scroll is meant to *preserve*: the rows outside
/// the scroll region, and the region's own surviving rows. Not compared: the
/// rows scrolled in (the renderer paints those either way, over stale content in
/// one case and fresh pool pages in the other) and the top/bottom margin bands,
/// which the window move carries off and `compose_frame` repaints after.
#[test]
fn an_shm_scroll_lands_the_same_pixels_as_the_memmove() {
    use crate::terminal::{ScrollDamage, ScrollRegion};

    let (cols, rows) = (8i32, 10i32);
    let (cell_w, cell_h) = (6i32, 3i32);
    let (margin_x, margin_y) = (2i32, 4i32);
    let width = margin_x * 2 + cols * cell_w;
    let height = margin_y * 2 + rows * cell_h;
    let stride = (width * 4) as usize;
    let len = stride * height as usize;
    let geom = FrameGeom {
        width,
        height,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x,
        margin_y,
    };

    // Every pixel row a distinct byte pattern, so a band landing one row out is
    // a mismatch rather than a coincidence.
    let seed = |buf: &mut [u8]| {
        for y in 0..height as usize {
            let b = (y as u8).wrapping_mul(7).wrapping_add(11);
            buf[y * stride..(y + 1) * stride].fill(b);
        }
    };

    for region in [
        ScrollRegion {
            start: 0,
            end: rows,
        }, // full height: moves no pixels at all
        ScrollRegion {
            start: 2,
            end: rows,
        }, // a top keep-region
        ScrollRegion {
            start: 0,
            end: rows - 3,
        }, // a bottom keep-region
        ScrollRegion {
            start: 2,
            end: rows - 3,
        }, // both
    ] {
        for reverse in [false, true] {
            for lines in 1..(region.end - region.start) {
                let sd = ScrollDamage {
                    region,
                    lines,
                    reverse,
                };

                // The memmove, in place.
                let mut want = vec![0u8; len];
                seed(&mut want);
                scroll_pixels(&mut want, width, height, cell_h, margin_y, &sd);

                // The window move, in a pool with room either side of it.
                let base = len * 4;
                let mut pool = vec![0u8; len * 9];
                seed(&mut pool[base..base + len]);
                let mut target = Target {
                    pool: &mut pool,
                    offset: base,
                    len,
                };
                assert!(
                    target.shm_scroll(geom, &sd),
                    "{region:?} lines={lines} reverse={reverse}: declined to scroll"
                );
                let got = target.pixels();

                // The rows the scroll had to keep: outside the region, plus the
                // part of the region that survived it.
                let kept = |r: i32| {
                    r < region.start
                        || r >= region.end
                        || if reverse {
                            r >= region.start + lines
                        } else {
                            r < region.end - lines
                        }
                };
                for r in 0..rows {
                    if !kept(r) {
                        continue;
                    }
                    let y0 = (margin_y + r * cell_h) as usize;
                    for y in y0..y0 + cell_h as usize {
                        assert_eq!(
                            got[y * stride..(y + 1) * stride],
                            want[y * stride..(y + 1) * stride],
                            "{region:?} lines={lines} reverse={reverse}: pixel row {y} (grid row {r})"
                        );
                    }
                }
            }
        }
    }
}

/// Scrolling far enough to run the window off the pool wraps it to the far end
/// and carries on, without the pixels drifting.
///
/// Nothing else reaches this: the pools elsewhere are sized so a test never
/// walks off them, and in production it takes on the order of a thousand
/// one-line scrolls at 4K. So the pool here is a few windows wide, and the
/// scrolled-in rows are painted after each step - as `render` paints them - so
/// the two sides stay comparable over a long run rather than only one step.
#[test]
fn an_shm_scroll_wraps_at_either_end_of_its_pool() {
    use crate::terminal::{ScrollDamage, ScrollRegion};

    // Big enough that the pool spans several pages: the reverse wrap targets
    // `(pool - window) & ~(page - 1)`, which on a pool of less than a page or two
    // aligns down to zero, leaving nowhere to wrap to (`shm_scroll` then declines
    // and the frame memmoves, which is right but is not what this is covering).
    let (cols, rows) = (32i32, 24i32);
    let (cell_w, cell_h) = (8i32, 4i32);
    let width = cols * cell_w;
    let height = rows * cell_h;
    let stride = (width * 4) as usize;
    let len = stride * height as usize;
    // No margins: the window is all grid, so every byte of it is comparable
    // (an SHM scroll carries the margins off, and `compose_frame` repaints
    // them - that is checked by the full-render oracles, not here).
    let geom = FrameGeom {
        width,
        height,
        cols,
        rows,
        cell_w,
        cell_h,
        margin_x: 0,
        margin_y: 0,
    };

    for reverse in [false, true] {
        // A region with rows either side of it, so the keep-bands are copied
        // across the wrap as well as the plain steps.
        let region = ScrollRegion {
            start: 1,
            end: rows - 2,
        };
        let sd = ScrollDamage {
            region,
            lines: 2,
            reverse,
        };

        let mut want = vec![0u8; len];
        let mut pool = vec![0u8; len * 3];
        let mut offset = len;
        for (y, row) in want.chunks_exact_mut(stride).enumerate() {
            row.fill(y as u8);
        }
        pool[offset..offset + len].copy_from_slice(&want);

        let mut wrapped = false;
        for step in 0..24u8 {
            let before = offset;
            let mut target = Target {
                pool: &mut pool,
                offset,
                len,
            };
            assert!(target.shm_scroll(geom, &sd), "declined at step {step}");
            offset = target.offset;
            // Moving against the direction of travel is the wrap.
            wrapped |= if reverse {
                offset > before
            } else {
                offset < before
            };

            scroll_pixels(&mut want, width, height, cell_h, 0, &sd);

            // Paint the rows that scrolled in, the same on both sides, so the
            // run can continue with the two still comparable.
            let first = if reverse {
                region.start
            } else {
                region.end - sd.lines
            };
            for r in first..first + sd.lines {
                for y in (r * cell_h) as usize..((r + 1) * cell_h) as usize {
                    let fill = 0x80 | step;
                    want[y * stride..(y + 1) * stride].fill(fill);
                    let at = offset + y * stride;
                    pool[at..at + stride].fill(fill);
                }
            }
            assert_eq!(
                pool[offset..offset + len],
                want[..],
                "step {step} (reverse={reverse}) diverged from the memmove"
            );
        }
        assert!(wrapped, "the pool was never walked off (reverse={reverse})");
    }
}

/// The range a window move releases must be exactly what it stopped using: every
/// byte the old window held and the new one does not, and nothing else.
///
/// The "nothing else" half is the one that matters. `punch_hole` zeroes what it
/// covers, so a range reaching into the *new* window would blank live pixels -
/// and nothing else here could catch it, since the pixel tests never reach
/// `Presenter::instantiate_offset` (it needs a compositor to re-create the
/// `wl_buffer`). So the range is checked on its own.
#[test]
fn a_moved_window_releases_what_it_stopped_using_and_no_more() {
    use std::collections::BTreeSet;

    let win = 10usize;
    for was in 0..40usize {
        for offset in 0..40usize {
            if was == offset {
                continue;
            }
            let (start, len) = vacated_range(was, offset, win);
            let punched: BTreeSet<usize> = (start..start + len).collect();
            let old: BTreeSet<usize> = (was..was + win).collect();
            let new: BTreeSet<usize> = (offset..offset + win).collect();

            assert!(
                punched.is_disjoint(&new),
                "was={was} offset={offset}: released {start}..{} inside the live window",
                start + len
            );
            assert_eq!(
                punched,
                old.difference(&new).copied().collect(),
                "was={was} offset={offset}: released the wrong range"
            );
        }
    }
}
