use super::*;
use crate::terminal::Terminal;

/// A terminal with a 10x6 cell box, so a cell is 10 device pixels wide and 6
/// tall: placement geometry then reads in round numbers.
fn term() -> Terminal {
    let mut term = Terminal::new(6, 10);
    term.set_cell_size(10, 6);
    term
}

/// Feed one APC string: `ESC _ <payload> ESC \`.
fn apc(term: &mut Terminal, payload: &[u8]) {
    let mut bytes = vec![0x1b, b'_'];
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(b"\x1b\\");
    term.feed(&bytes);
}

/// A raw RGBA image of `w` x `h` in one colour, as an `f=32` upload.
fn raw_upload(id: u32, w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    raw_upload_with(id, w, h, rgba, 't')
}

/// The same upload with `a=t` (transmit only) or `a=T` (transmit and display).
fn raw_upload_with(id: u32, w: u32, h: u32, rgba: [u8; 4], action: char) -> Vec<u8> {
    let mut payload = format!("Gf=32,s={w},v={h},i={id},a={action};").into_bytes();
    let pixels: Vec<u8> = std::iter::repeat_n(rgba, (w * h) as usize)
        .flatten()
        .collect();
    payload.extend_from_slice(&base64::encode(&pixels));
    payload
}

/// Encode a solid-colour PNG with the `png` crate, so the `f=100` path is
/// exercised against a real encoder rather than a fixture file.
fn png_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        let pixels: Vec<u8> = std::iter::repeat_n(rgba, (w * h) as usize)
            .flatten()
            .collect();
        writer.write_image_data(&pixels).expect("png data");
    }
    out
}

// --- parsing -------------------------------------------------------------

#[test]
fn control_string_parses_every_key() {
    let control =
        parse_control(b"a=t,f=32,s=4,v=3,i=7,p=2,c=3,r=4,x=1,y=2,w=5,h=6,X=7,Y=8,z=9,C=1,q=2,m=1");
    assert_eq!(control.action, Some(b't'));
    assert_eq!(control.format, Some(32));
    assert_eq!((control.width, control.height), (Some(4), Some(3)));
    assert_eq!(control.id, Some(7));
    assert_eq!(control.placement_id, Some(2));
    assert_eq!((control.cols, control.rows), (Some(3), Some(4)));
    assert_eq!((control.sx, control.sy), (Some(1), Some(2)));
    assert_eq!((control.sw, control.sh), (Some(5), Some(6)));
    assert_eq!((control.x_off, control.y_off), (Some(7), Some(8)));
    assert_eq!(control.z, Some(9));
    assert_eq!(control.cursor, Some(1));
    assert_eq!(control.quiet, Some(2));
    assert_eq!(control.more, Some(1));
}

#[test]
fn control_string_ignores_junk_fields() {
    // A field without `=`, an empty value, an unknown key and a non-numeric
    // value are each skipped rather than aborting the whole command.
    let control = parse_control(b"junk,a=,zz=3,i=x,f=t,a=p");
    assert_eq!(control.action, Some(b'p'));
    assert_eq!(control.id, None);
    assert_eq!(control.format, None);
}

#[test]
fn payload_split_at_first_semicolon() {
    // Only the first `;` separates control from data: a payload may contain
    // more (Base64 never does, a file path may).
    let (control, data) = parse_apc(b"Ga=t;data;more").expect("an APC");
    assert_eq!(control.action, Some(b't'));
    assert_eq!(data, b"data;more");
    // A payload that is not `G`-introduced is not a graphics command.
    assert!(parse_apc(b"Xa=t;data").is_none());
    // No payload at all parses to an empty slice.
    let (control, data) = parse_apc(b"Ga=q,i=31").expect("an APC");
    assert_eq!(control.id, Some(31));
    assert!(data.is_empty());
}

// --- transmission --------------------------------------------------------

#[test]
fn raw_rgba_transmit_stores_an_image() {
    let mut term = term();
    apc(&mut term, &raw_upload(1, 2, 2, [10, 20, 30, 255]));
    assert_eq!(term.gfx.images.len(), 1, "the image is stored");
    assert!(
        term.gfx.placements.is_empty(),
        "a=t transmits but does not place"
    );
    assert_eq!(term.reply, b"\x1b_Gi=1;OK\x1b\\", "a=t is answered OK");
}

#[test]
fn raw_rgb_transmit_expands_to_rgba() {
    let mut term = term();
    let pixels = [1u8, 2, 3, 4, 5, 6];
    let mut payload = b"Gf=24,s=2,v=1,i=4,a=t;".to_vec();
    payload.extend_from_slice(&base64::encode(&pixels));
    apc(&mut term, &payload);
    let image = &term.gfx.images[0];
    assert_eq!(image.pixels, vec![1, 2, 3, 255, 4, 5, 6, 255]);
}

#[test]
fn png_transmit_decodes_by_header_size() {
    let mut term = term();
    let png = png_bytes(3, 2, [200, 100, 50, 255]);
    let mut payload = b"Gf=100,i=9,a=t;".to_vec();
    payload.extend_from_slice(&base64::encode(&png));
    apc(&mut term, &payload);
    let image = &term.gfx.images[0];
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(image.pixels.len(), 3 * 2 * 4);
    assert_eq!(&image.pixels[..4], &[200, 100, 50, 255]);
    assert_eq!(term.reply, b"\x1b_Gi=9;OK\x1b\\");
}

#[test]
fn file_transfer_accepts_an_unpadded_base64_path() {
    // `kitten icat` sends a `t=f` path as base64 *without* `=` padding; a strict
    // quartet-aligned decoder rejects it and the image never loads.
    let mut term = term();
    let path = std::env::temp_dir().join(format!("hypothesis-gfx-{}.png", std::process::id()));
    let png = png_bytes(2, 1, [10, 20, 30, 255]);
    std::fs::write(&path, &png).expect("write image");
    let encoded = base64::encode(path.to_str().expect("utf-8 path").as_bytes());
    let unpadded: Vec<u8> = encoded.iter().copied().take_while(|&b| b != b'=').collect();
    assert!(unpadded.len() < encoded.len(), "the path needed padding");
    let mut payload = b"Gt=f,f=100,a=T;".to_vec();
    payload.extend_from_slice(&unpadded);
    apc(&mut term, &payload);
    let _ = std::fs::remove_file(&path);
    assert_eq!(term.gfx.images.len(), 1, "the file was decoded");
    assert_eq!(term.gfx.placements.len(), 1, "and placed");
    assert_eq!(
        term.gfx.images[0].pixels,
        vec![10, 20, 30, 255, 10, 20, 30, 255]
    );
}

#[test]
fn chunked_upload_assembles_before_decoding() {
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 4], 4).flatten().collect();
    let encoded = base64::encode(&pixels);
    // Split mid-quartet, which only reassembly can decode.
    let (first, rest) = encoded.split_at(7);
    let (second, third) = rest.split_at(5);
    let mut p1 = b"Gf=32,s=2,v=2,i=5,a=t,m=1;".to_vec();
    p1.extend_from_slice(first);
    apc(&mut term, &p1);
    assert!(term.gfx.images.is_empty(), "no image until the last chunk");
    let mut p2 = b"Gm=1;".to_vec();
    p2.extend_from_slice(second);
    apc(&mut term, &p2);
    /* nothing yet either */
    assert!(term.gfx.images.is_empty());
    let mut p3 = b"G;".to_vec();
    p3.extend_from_slice(third);
    apc(&mut term, &p3);
    assert_eq!(term.gfx.images.len(), 1, "the chunks joined up");
    assert_eq!(term.gfx.images[0].pixels, pixels);
}

#[test]
fn bad_payload_is_answered_not_stored() {
    let mut term = term();
    apc(&mut term, b"Gf=32,s=4,v=4,i=6,a=t;AAAA");
    assert!(term.gfx.images.is_empty(), "too few bytes for 4x4 RGBA");
    assert_eq!(term.reply, b"\x1b_Gi=6;EDECODE\x1b\\");
}

#[test]
fn oversized_image_is_rejected() {
    let mut term = term();
    // The dimensions alone exceed the pixel cap; no payload is needed to know.
    let mut payload = b"Gf=32,s=16385,v=1,i=8,a=t;".to_vec();
    payload.extend_from_slice(&base64::encode(&[0u8; 16]));
    apc(&mut term, &payload);
    assert!(term.gfx.images.is_empty());
}

// --- capability queries --------------------------------------------------

#[test]
fn queries_answer_honestly() {
    let mut term = term();
    apc(&mut term, b"Ga=q,i=31");
    assert_eq!(term.reply, b"\x1b_Gi=31;OK\x1b\\");
    // Compression and shared memory are not implemented, so they must not
    // answer OK: a client would then send something no decoder takes.
    term.reply.clear();
    apc(&mut term, b"Ga=q,i=32");
    assert_eq!(term.reply, b"\x1b_Gi=32;ENOTSUP\x1b\\");
    term.reply.clear();
    apc(&mut term, b"Ga=q,i=33");
    assert_eq!(term.reply, b"\x1b_Gi=33;ENOTSUP\x1b\\");
}

#[test]
fn quiet_suppresses_replies() {
    let mut term = term();
    apc(&mut term, b"Ga=q,i=31,q=1");
    assert!(term.reply.is_empty(), "q=1 suppresses an OK reply");
    apc(&mut term, b"Ga=q,i=31,q=2");
    assert!(term.reply.is_empty(), "q=2 suppresses every reply");
    apc(&mut term, b"Ga=q,i=31,q=1,i=32");
    assert!(!term.reply.is_empty(), "q=1 still reports a failure");
}

// --- placement -----------------------------------------------------------

#[test]
fn transmit_and_display_places_and_moves_the_cursor() {
    let mut term = term();
    term.cursor_to(1, 2);
    let payload = raw_upload_with(3, 20, 12, [0, 0, 255, 255], 'T');
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 1);
    let p = &term.gfx.placements[0];
    assert_eq!((p.col, p.row), (2, 1), "anchored at the cursor cell");
    assert_eq!((p.span_cols, p.span_rows), (2, 2), "20x12px at a 10x6 cell");
    // The cursor steps past the placement, as the unmodified kitty protocol
    // specifies: col 2 + span 2 = 4, row 1 + span 2 = 3.
    assert_eq!(term.grid.cursor.point, Coord { col: 4, row: 3 });
}

#[test]
fn cursor_move_can_be_suppressed() {
    let mut term = term();
    term.cursor_to(0, 0);
    let payload = raw_upload_with(3, 10, 6, [0, 255, 0, 255], 'T');
    // Append `C=1` to the control string.
    let semi = payload.iter().position(|&b| b == b';').expect("control");
    let mut with_c = payload[..semi].to_vec();
    with_c.extend_from_slice(b",C=1");
    with_c.extend_from_slice(&payload[semi..]);
    apc(&mut term, &with_c);
    assert_eq!(term.gfx.placements.len(), 1);
    assert_eq!(term.grid.cursor.point, Coord { col: 0, row: 0 });
}

#[test]
fn placement_without_an_image_is_refused() {
    let mut term = term();
    apc(&mut term, b"Ga=p,i=99,p=1");
    assert!(term.gfx.placements.is_empty());
    assert_eq!(term.reply, b"\x1b_Gi=99,p=1;ENOENT\x1b\\");
}

#[test]
fn delete_removes_a_placement_but_keeps_the_image() {
    let mut term = term();
    let payload = raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T');
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 1);
    // `d=a` drops every placement on this screen, keeping the image data.
    apc(&mut term, b"Ga=d,d=a");
    assert!(term.gfx.placements.is_empty());
    assert_eq!(
        term.gfx.images.len(),
        1,
        "the image survives for a re-place"
    );
}

#[test]
fn delete_uppercase_also_drops_the_image() {
    let mut term = term();
    let payload = raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T');
    apc(&mut term, &payload);
    // `d=A` is `d=a` plus dropping the images left unused.
    apc(&mut term, b"Ga=d,d=A");
    assert!(term.gfx.placements.is_empty());
    assert!(term.gfx.images.is_empty(), "d=A frees the unused image too");
}

#[test]
fn delete_by_id_removes_the_image_and_its_placements() {
    let mut term = term();
    let payload = raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T');
    apc(&mut term, &payload);
    apc(&mut term, b"Ga=d,d=I,i=2");
    assert!(term.gfx.placements.is_empty());
    assert!(term.gfx.images.is_empty());
}

// --- scrolling and screen state -----------------------------------------

#[test]
fn scrolling_moves_and_drops_placements() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [255, 0, 0, 255], 'T');
    term.cursor_to(3, 0);
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements[0].row, 3);
    // Three lines up: the placement follows. `scroll` guards its argument to
    // the region height, so drive it directly rather than through a full screen.
    term.gfx.scroll(Screen::Normal, 0, term.rows - 1, 3);
    assert_eq!(term.gfx.placements[0].row, 0);
    // Off the top: dropped.
    term.gfx.scroll(Screen::Normal, 0, term.rows - 1, 1);
    assert!(term.gfx.placements.is_empty());
}

#[test]
fn erase_screen_drops_placements() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [255, 0, 0, 255], 'T');
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 1);
    // ED 2 clears the screen and its placements.
    term.feed(b"\x1b[2J");
    assert!(term.gfx.placements.is_empty());
    assert_eq!(term.gfx.images.len(), 1, "ED 2 keeps the image data");
}

#[test]
fn alt_screen_switches_the_placement_set() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [255, 0, 0, 255], 'T');
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements[0].screen, Screen::Normal);
    // Entering the alternate screen clears *its* placements and shows them
    // unshown; the normal screen's survive the switch (the fork's `tswapscreen`
    // clears screen 1 either way).
    term.feed(b"\x1b[?1049h");
    assert_eq!(term.gfx.placements.len(), 1);
    assert_eq!(term.gfx.placements[0].screen, Screen::Normal);
    // A placement made on the alt screen belongs to it. A distinct image id
    // keeps the two apart: a placement's identity is (image id, placement id)
    // on *any* screen, so re-placing a shown image replaces that placement
    // wherever it sits - which is the fork's `add_placement` loop too.
    let payload = raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T');
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 2);
    assert_eq!(term.gfx.placements[1].screen, Screen::Alt);
    // Leaving the alt screen discards its placements and keeps the normal one.
    term.feed(b"\x1b[?1049l");
    assert_eq!(term.gfx.placements.len(), 1);
    assert_eq!(term.gfx.placements[0].screen, Screen::Normal);
}

#[test]
fn reset_drops_every_image_and_placement() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [255, 0, 0, 255], 'T');
    apc(&mut term, &payload);
    term.feed(b"\x1bc"); // RIS
    assert!(term.gfx.placements.is_empty());
    assert!(term.gfx.images.is_empty());
}

// --- cells are untouched ------------------------------------------------

#[test]
fn graphics_never_write_cells() {
    // A placement is a layer above the grid, not a cell: printing continues
    // where it was, and the grid holds no image marker.
    let mut term = term();
    let payload = raw_upload_with(1, 20, 12, [255, 0, 0, 255], 'T');
    term.cursor_to(0, 0);
    apc(&mut term, &payload);
    // The placement advanced the cursor past its 2x2 cells; printing from the
    // origin still writes cells, untouched by the image above them.
    term.cursor_to(0, 0);
    term.feed(b"AB");
    let row = term.grid.row(0);
    let text: String = row
        .cells
        .iter()
        .map(|c| char::from_u32(c.wc).unwrap_or(' '))
        .collect();
    assert!(text.starts_with("AB"), "text is unaffected: {text:?}");
}

// --- compositing ---------------------------------------------------------

#[test]
fn compositing_blits_the_image_over_the_frame() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [0, 0, 255, 255], 'T');
    term.cursor_to(0, 0);
    apc(&mut term, &payload);
    // A 20x12 frame: two cells wide, two tall, exactly the placement.
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    let px = &frame[..4];
    assert_eq!(px[..3], [255, 0, 0], "ARGB8888 is [B, G, R, A]");
    assert_eq!(px[3], 0xff);
}

#[test]
fn compositing_is_clipped_to_the_frame() {
    // A placement hanging off the right edge must not write past the frame.
    let mut term = term();
    let payload = raw_upload_with(1, 30, 6, [0, 255, 0, 255], 'T');
    term.cursor_to(0, 1);
    apc(&mut term, &payload);
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    // The anchor cell's first pixel is painted; everything past the frame's
    // 20 columns is skipped rather than written out of bounds.
    let first = 10 * 4;
    assert_eq!(frame[first..first + 4], [0, 255, 0, 0xff]);
    assert_eq!(
        frame[..4],
        [0, 0, 0, 0],
        "the anchor cell's left neighbour is untouched"
    );
}

#[test]
fn alpha_composites_rather_than_replaces() {
    let mut term = term();
    let payload = raw_upload_with(1, 10, 6, [0, 0, 0, 0], 'T');
    term.cursor_to(0, 0);
    apc(&mut term, &payload);
    let mut frame = vec![7u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    assert_eq!(
        frame[..4],
        [7, 7, 7, 7],
        "a fully transparent pixel is left"
    );
}

// --- hostile control values ---------------------------------------------

#[test]
fn extreme_cell_span_is_clamped_and_never_drawn() {
    // `c=`/`r=`/`X=`/`Y=` are remote-chosen and feed `col * cell_width + x_off`
    // and a `dest_w * dest_h * 4` scale buffer. Unclamped, the multiplication
    // overflows `i32` (a debug-build panic) and the buffer is unbounded. The
    // clamp must keep both out of reach: the placement is recorded, but a span
    // whose scale buffer exceeds the pixel cap is skipped when drawing.
    let mut term = term();
    let mut payload =
        b"Ga=T,f=32,s=1,v=1,i=1,c=2147483647,r=2147483647,X=2147483647,Y=-2147483648;".to_vec();
    payload.extend_from_slice(&base64::encode(&[9u8, 9, 9, 9]));
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 1);
    assert_eq!(term.gfx.placements[0].cols, MAX_SPAN_CELLS);
    assert_eq!(term.gfx.placements[0].rows, MAX_SPAN_CELLS);
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    assert_eq!(frame, vec![0u8; 20 * 12 * 4], "nothing fits the pixel cap");
}

#[test]
fn generated_image_id_wraps_instead_of_panicking() {
    // A long-lived session hands out ids until the `u32` counter wraps; the
    // increment must not overflow (debug panic), and 0 stays reserved ("no id").
    let mut term = term();
    term.gfx.next_id = u32::MAX;
    let mut payload = b"Gf=32,s=1,v=1,a=t;".to_vec();
    payload.extend_from_slice(&base64::encode(&[1u8, 2, 3, 4]));
    apc(&mut term, &payload);
    assert_eq!(term.gfx.images.len(), 1);
    assert_eq!(term.gfx.images[0].id, u32::MAX);
    assert_eq!(term.gfx.next_id, 1, "wrapped past 0, which means no id");
}

#[test]
fn transfer_file_refuses_non_regular_files() {
    // `t=f` names a path the program on the PTY chose. Reading a character
    // device allocates without end, and a FIFO blocks the terminal; neither may
    // be read, so both answer ENOFILE like a missing file.
    for path in ["/dev/zero", "/dev/urandom", "/proc/self/mem", "/"] {
        let mut term = term();
        let mut payload = b"Gt=f,f=32,s=1,v=1,i=4,a=t;".to_vec();
        payload.extend_from_slice(&base64::encode(path.as_bytes()));
        term.reply.clear();
        apc(&mut term, &payload);
        assert_eq!(term.reply, b"\x1b_Gi=4;EBADF\x1b\\", "path {path}");
        assert!(term.gfx.images.is_empty());
    }
}

#[test]
fn short_pixel_buffer_is_refused_not_indexed_out_of_bounds() {
    // `scale_rgba` indexes `pixels[(sy + y) * width + sx + x]` with no bound
    // check, so an image stored with fewer than `width * height * 4` bytes - a
    // PNG whose frame data is short - would panic on the next draw. The
    // invariant is enforced where the image enters the cache.
    let mut gfx = Gfx::default();
    assert!(
        !gfx.store_image(1, None, vec![0u8; 4], 2, 2),
        "4 bytes cannot fill a 2x2 RGBA image"
    );
    assert!(gfx.images.is_empty());
}

#[test]
fn scaled_cache_budget_skips_oversized_resample() {
    // `c=` picks the destination size, so one placement can ask for a resample
    // larger than the whole scaled-cache budget. It is skipped (nothing scaled,
    // frame untouched) rather than allocated.
    let mut term = Terminal::new(4, 4);
    term.set_cell_size(2048, 2048);
    // A 1x1 image in 4x3 cells of 2048px resamples to 6144x6144: 151MB, over
    // twice `MAX_SCALED_BYTES`, and 37.7M pixels, deliberately under
    // `MAX_IMAGE_PIXELS` so the byte budget is what this exercises.
    let mut payload = b"Ga=T,f=32,s=1,v=1,i=1,c=4,r=3;".to_vec();
    payload.extend_from_slice(&base64::encode(&[9u8, 9, 9, 255]));
    apc(&mut term, &payload);
    assert_eq!(term.gfx.placements.len(), 1);
    let mut frame = vec![0u8; 40 * 12 * 4];
    term.draw_graphics(&mut frame, 40, 12, 0, 0);
    assert_eq!(
        term.gfx.placements[0].scaled.width, 0,
        "over-budget resample is not built"
    );
    assert_eq!(frame, vec![0u8; 40 * 12 * 4]);
}

// --- Unicode placeholders (U=1) -----------------------------------------

/// A raw RGBA upload that also creates a virtual (`U=1`) placement.
fn virtual_upload(id: u32, pixels: &[u8], w: u32, h: u32, cols: u32, rows: u32) -> Vec<u8> {
    let mut payload = format!("Ga=T,f=32,s={w},v={h},i={id},U=1,c={cols},r={rows};").into_bytes();
    payload.extend_from_slice(&base64::encode(pixels));
    payload
}

/// One placeholder cell naming `row`/`col` (0-based) and the image id's lower
/// 24 bits through the foreground colour.
fn placeholder(row: u32, col: u32, high: u32) -> String {
    let d = |n: u32| char::from_u32(ROWCOLUMN_DIACRITICS[n as usize]).unwrap();
    format!(
        "{}{}{}{}",
        char::from_u32(IMAGE_PLACEHOLDER_CHAR).unwrap(),
        d(row),
        d(col),
        d(high)
    )
}

#[test]
fn unicode_placeholder_query_answers_ok() {
    // `U=1` is now implemented, so the capability query must not claim
    // `ENOTSUP`; a client that reads that would fall back to tofu cells.
    let mut term = term();
    apc(&mut term, b"Ga=q,i=1,U=1");
    assert_eq!(term.reply, b"\x1b_Gi=1;OK\x1b\\");
}

#[test]
fn unicode_placeholder_transmit_creates_only_a_virtual_placement() {
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 255], 10 * 6)
        .flatten()
        .collect();
    term.cursor_to(1, 2);
    apc(&mut term, &virtual_upload(5, &pixels, 10, 6, 1, 1));
    assert!(term.gfx.placements.is_empty(), "it is not a real placement");
    assert_eq!(term.gfx.virtuals.len(), 1);
    assert_eq!(term.grid.cursor.point, Coord { col: 2, row: 1 });
    assert_eq!(term.reply, b"\x1b_Gi=5;OK\x1b\\");
}

#[test]
fn placeholder_cell_draws_its_image() {
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([0u8, 0, 255, 255], 10 * 6)
        .flatten()
        .collect();
    apc(&mut term, &virtual_upload(1, &pixels, 10, 6, 1, 1));
    term.cursor_to(0, 0);
    // Image id 1 is foreground colour (0, 0, 1) in 24-bit mode.
    let text = format!("\x1b[38:2:0:0:1m{}", placeholder(0, 0, 0));
    term.feed(text.as_bytes());
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    assert_eq!(&frame[..4], &[255, 0, 0, 255], "ARGB8888 is [B, G, R, A]");
}

#[test]
fn placeholder_row_column_diacritics_select_image_cells() {
    let mut term = term();
    // A 20x12 image in four 10x6 quadrants: red, green / blue, yellow.
    let mut pixels = Vec::with_capacity(20 * 12 * 4);
    for y in 0..12 {
        for x in 0..20 {
            let px = match (x < 10, y < 6) {
                (true, true) => [255, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 0, 255],
            };
            pixels.extend_from_slice(&px);
        }
    }
    apc(&mut term, &virtual_upload(7, &pixels, 20, 12, 2, 2));
    term.cursor_to(0, 0);
    let text = format!(
        "\x1b[38:2:0:0:7m{}{}\r\n{}{}",
        placeholder(0, 0, 0),
        placeholder(0, 1, 0),
        placeholder(1, 0, 0),
        placeholder(1, 1, 0),
    );
    term.feed(text.as_bytes());
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    let at = |x: usize, y: usize| {
        let i = (y * 20 + x) * 4;
        &frame[i..i + 4]
    };
    assert_eq!(at(0, 0), &[0, 0, 255, 255], "top-left is red");
    assert_eq!(at(10, 0), &[0, 255, 0, 255], "top-right is green");
    assert_eq!(at(0, 6), &[255, 0, 0, 255], "bottom-left is blue");
    assert_eq!(at(10, 6), &[0, 255, 255, 255], "bottom-right is yellow");
}

#[test]
fn placeholder_run_infers_missing_column_diacritics() {
    let mut term = term();
    let mut pixels = Vec::with_capacity(20 * 12 * 4);
    for _y in 0..12 {
        for x in 0..20 {
            let px = if x < 10 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            pixels.extend_from_slice(&px);
        }
    }
    apc(&mut term, &virtual_upload(8, &pixels, 20, 12, 2, 2));
    term.cursor_to(0, 0);
    let first = format!("\x1b[38:2:0:0:8m{}", placeholder(0, 0, 0));
    let bare = char::from_u32(IMAGE_PLACEHOLDER_CHAR).unwrap();
    let text = format!("{first}{bare}");
    term.feed(text.as_bytes());
    let mut frame = vec![0u8; 20 * 12 * 4];
    term.draw_graphics(&mut frame, 20, 12, 0, 0);
    assert_eq!(&frame[..4], &[0, 0, 255, 255], "first cell is red");
    assert_eq!(&frame[40..44], &[0, 255, 0, 255], "second cell is green");
}

#[test]
fn placeholder_high_byte_diacritic_completes_the_image_id() {
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([0u8, 0, 255, 255], 10 * 6)
        .flatten()
        .collect();
    // id = 0x02_000001: low 24 bits in the foreground, 2 in the high-byte
    // diacritic (value 3, index 2, U+030E).
    let id = 0x0200_0001;
    apc(&mut term, &virtual_upload(id, &pixels, 10, 6, 1, 1));
    term.cursor_to(0, 0);
    let text = format!("\x1b[38:2:0:0:1m{}", placeholder(0, 0, 2));
    term.feed(text.as_bytes());
    let mut frame = vec![0u8; 10 * 6 * 4];
    term.draw_graphics(&mut frame, 10, 6, 0, 0);
    assert_eq!(&frame[..4], &[255, 0, 0, 255]);
}

#[test]
fn deleting_by_id_removes_the_virtual_placement() {
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 255], 10 * 6)
        .flatten()
        .collect();
    apc(&mut term, &virtual_upload(9, &pixels, 10, 6, 1, 1));
    apc(&mut term, b"Ga=d,d=i,i=9");
    assert!(term.gfx.virtuals.is_empty(), "d=i reaches virtuals");
    apc(&mut term, b"Ga=d,d=I,i=9");
    assert!(term.gfx.images.is_empty(), "uppercase frees the data too");
}

#[test]
fn deleting_visible_placements_leaves_virtuals_alone() {
    // `d=a` deletes placements by screen location; a virtual placement has
    // none, and the protocol says only `i`/`I`/`r`/`R`/`n`/`N` reach them.
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 255], 10 * 6)
        .flatten()
        .collect();
    apc(&mut term, &virtual_upload(9, &pixels, 10, 6, 1, 1));
    apc(&mut term, b"Ga=d,d=a");
    assert_eq!(term.gfx.virtuals.len(), 1);
}

#[test]
fn placeholder_cell_is_not_drawn_as_text() {
    let term = term();
    let mut composed_term = term;
    composed_term.feed("\u{10EEEE}\u{0305}\u{0305}".as_bytes());
    let wc = composed_term.grid.row(0).cells[0].wc;
    assert!(
        is_placeholder(wc, &composed_term.composed),
        "the U+10EEEE cell must be recognised as an image placeholder"
    );
    assert!(is_placeholder(
        IMAGE_PLACEHOLDER_CHAR,
        &composed_term.composed
    ));
}

// --- protocol compliance regressions ------------------------------------

#[test]
fn chunked_upload_reply_uses_the_first_chunks_id_and_quiet() {
    // Only the first chunk carries the id; a reply built from the bare final
    // chunk would lose it (and any `q` from the first chunk).
    let mut term = term();
    let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 4], 4).flatten().collect();
    let encoded = base64::encode(&pixels);
    let (first, rest) = encoded.split_at(8);
    let mut p1 = b"Gf=32,s=2,v=2,i=7,a=t,m=1;".to_vec();
    p1.extend_from_slice(first);
    apc(&mut term, &p1);
    let mut p2 = b"Gm=1;".to_vec();
    p2.extend_from_slice(&rest[..4]);
    apc(&mut term, &p2);
    let mut p3 = b"G;".to_vec();
    p3.extend_from_slice(&rest[4..]);
    apc(&mut term, &p3);
    assert_eq!(term.reply, b"\x1b_Gi=7;OK\x1b\\");
}

#[test]
fn retransmitting_an_id_drops_its_placements() {
    // The protocol says the new data replaces the image but is not displayed
    // until a placement is created, so the old placement must disappear.
    let mut term = term();
    apc(&mut term, &raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T'));
    assert_eq!(term.gfx.placements.len(), 1);
    apc(&mut term, &raw_upload_with(2, 10, 6, [255, 0, 0, 255], 't'));
    assert_eq!(term.gfx.images.len(), 1, "the image was replaced");
    assert!(
        term.gfx.placements.is_empty(),
        "the replacement is not displayed until placed again"
    );
}

#[test]
fn placement_id_zero_adds_another_placement() {
    // `p=0` is not an identity: putting the same image twice must leave two
    // placements, as kitty's protocol explicitly states.
    let mut term = term();
    apc(&mut term, &raw_upload_with(3, 10, 6, [1, 2, 3, 255], 't'));
    apc(&mut term, b"Ga=p,i=3");
    term.cursor_to(0, 2);
    apc(&mut term, b"Ga=p,i=3");
    assert_eq!(term.gfx.placements.len(), 2);
    // A non-zero placement id still replaces the old geometry.
    apc(&mut term, b"Ga=p,i=3,p=4");
    apc(&mut term, b"Ga=p,i=3,p=4");
    assert_eq!(term.gfx.placements.len(), 3);
}

#[test]
fn paletted_png_expands_to_rgb_before_conversion() {
    // `normalize_to_color8` changes an indexed PNG's output colour type to RGB;
    // using the header's one-sample type here turned every pixel into gray.
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, 2, 1);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(vec![255, 0, 0, 0, 255, 0]);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&[0, 1]).expect("png data");
    }
    let mut term = term();
    let mut payload = b"Gf=100,i=11,a=t;".to_vec();
    payload.extend_from_slice(&base64::encode(&out));
    apc(&mut term, &payload);
    let image = &term.gfx.images[0];
    assert_eq!(&image.pixels[..], &[255, 0, 0, 255, 0, 255, 0, 255]);
}

#[test]
fn delete_by_id_reaches_placements_on_the_other_screen() {
    let mut term = term();
    apc(&mut term, &raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T'));
    term.feed(b"\x1b[?1049h");
    apc(&mut term, &raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T'));
    assert_eq!(term.gfx.placements.len(), 1, "alt placement replaced none");
    term.cursor_to(0, 1);
    apc(&mut term, &raw_upload_with(5, 10, 6, [1, 2, 3, 255], 'T'));
    assert_eq!(term.gfx.placements.len(), 2);
    apc(&mut term, b"Ga=d,d=i,i=2");
    assert_eq!(term.gfx.placements.len(), 1, "normal screen lost its too");
    assert_eq!(term.gfx.placements[0].image_id, 5);
    assert_eq!(term.gfx.images.len(), 2, "lowercase keeps image data");
}

#[test]
fn delete_without_an_id_sends_no_unsolicited_reply() {
    let mut term = term();
    apc(&mut term, &raw_upload_with(2, 10, 6, [0, 0, 255, 255], 'T'));
    term.reply.clear();
    apc(&mut term, b"Ga=d,d=a");
    assert!(term.reply.is_empty(), "no i/p to correlate a response with");
    assert!(term.gfx.placements.is_empty());
}

#[test]
fn unsupported_options_answer_enotsup() {
    let mut term = term();
    for (payload, id) in [
        (&b"Ga=q,i=31,o=z"[..], 31),
        (b"Ga=q,i=31,t=s", 31),
        (b"Ga=q,i=31,f=8", 31),
        (b"Ga=T,f=32,s=1,v=1,i=1,o=z;AAAA", 1),
        (b"Ga=t,f=24,s=1,v=1,i=7,t=s;AAAA", 7),
    ] {
        term.reply.clear();
        apc(&mut term, payload);
        assert_eq!(
            term.reply,
            format!("\x1b_Gi={id};ENOTSUP\x1b\\").as_bytes(),
            "payload {:?}",
            String::from_utf8_lossy(payload)
        );
    }
    assert!(term.gfx.images.is_empty());
}

#[test]
fn image_numbers_resolve_to_the_newest_image() {
    let mut term = term();
    // `I` creates a fresh image even when the number repeats, and the reply
    // carries both the generated id and the number back.
    apc(&mut term, &raw_upload_numbered(21, 31, [9, 8, 7, 255]));
    let first = term.gfx.images[0].id;
    assert_eq!(
        term.reply,
        format!("\x1b_Gi={first},I=21;OK\x1b\\").as_bytes()
    );
    apc(&mut term, &raw_upload_numbered(21, 32, [1, 2, 3, 255]));
    let second = term.gfx.images[1].id;
    assert_ne!(first, second);
    // A placement by number picks the newest one.
    apc(&mut term, b"Ga=p,I=21");
    assert_eq!(term.gfx.placements.len(), 1);
    assert_eq!(term.gfx.placements[0].image_id, second);
}

/// A transmit-only `f=32` upload that names an image number (`I`) instead of id.
fn raw_upload_numbered(number: u32, w: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut payload = format!("Gf=32,s={w},v=1,I={number},a=t;").into_bytes();
    let pixels: Vec<u8> = std::iter::repeat_n(rgba, w as usize).flatten().collect();
    payload.extend_from_slice(&base64::encode(&pixels));
    payload
}

#[test]
fn both_i_and_i_number_are_rejected() {
    let mut term = term();
    apc(&mut term, b"Ga=t,f=32,s=1,v=1,i=1,I=2;AAAA");
    assert_eq!(term.reply, b"\x1b_Gi=1,I=2;EINVAL\x1b\\");
    assert!(term.gfx.images.is_empty());
}

#[test]
fn cursor_advance_uses_the_requested_cell_rectangle() {
    let mut term = term();
    term.cursor_to(1, 1);
    // c=2 with an X offset of 5px at a 10px cell paints into a third cell, but
    // the protocol advances the cursor by the requested two columns.
    let mut payload = b"Ga=T,f=32,s=10,v=6,i=4,c=2,r=1,X=5;".to_vec();
    payload.extend_from_slice(&base64::encode(&[1u8, 2, 3, 255].repeat(60)));
    apc(&mut term, &payload);
    assert_eq!(term.grid.cursor.point, Coord { col: 3, row: 2 });
}
