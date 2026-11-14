//! Kitty graphics protocol: `ESC _ G <control> ; <payload> ESC \`.
//!
//! Ported from the user's `suckless-st` fork (`kittygfx.c`), which implements the
//! subset interactive programs use (`kitten icat`, OpenTUI): PNG and raw RGB/RGBA
//! images, direct and file transmission, chunked uploads, transmit-and-display,
//! placement and deletion. The C original composited through `XRender` pixmaps;
//! here the placements are blended straight into the frame's ARGB8888 buffer by
//! [`Gfx::draw`], the same software pipeline [`render`](crate::render) paints
//! cells with.
//!
//! Unicode placeholder placements (`U=1`) are also supported: a virtual
//! placement sizes an image to a cell box, and each `U+10EEEE` cell (with its
//! row/column/image-id diacritics) displays the matching slice of that box.
//! Rather than storing a per-cell image attribute, [`Gfx::draw`] scans the
//! visible grid for placeholders each frame, which keeps the image tied to the
//! text as it scrolls or is rewritten.
//!
//! Deliberately not implemented:
//!
//! - `o=z` compression (`i=32`): raw payloads are taken as sent.
//! - Shared-memory transmission (`t=s`, `i=33`).
//!
//! Those are what the `a=q` capability query asks about, so they answer
//! `ENOTSUP` rather than claiming support a client would then rely on.

use std::fmt::Write as _;

use super::grid::Grid;
use super::{Composed, Coord, IMAGE_PLACEHOLDER_CHAR};

/// Largest accepted image edge, in pixels (`MAX_IMAGE_DIM`).
pub const MAX_IMAGE_DIM: i32 = 16384;
/// Largest accepted image area, in pixels (`MAX_IMAGE_PIXELS`).
pub const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
/// Largest accepted upload payload, before decoding (`MAX_UPLOAD_BYTES`).
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Total decoded image bytes kept resident (`MAX_IMAGE_BYTES`).
pub const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;
/// Most placements kept at once (`MAX_PLACEMENTS`).
pub const MAX_PLACEMENTS: usize = 1024;
/// Most images kept at once (`MAX_IMAGES`).
pub const MAX_IMAGES: usize = 512;
/// Total bytes the scaled copies of all placements may hold. Each copy is
/// derived from an image the remote already paid the upload cap for, but a
/// placement's destination size is chosen independently, so without a budget a
/// program could pin `MAX_PLACEMENTS` full-screen resamples.
pub const MAX_SCALED_BYTES: usize = 64 * 1024 * 1024;
/// Most cells one placement may span on either axis. The protocol sets no
/// limit, so a value taken straight from the remote decides how large a scale
/// buffer is built; a placement wider than any plausible grid is a mistake or
/// an attack, and this keeps the intermediate math inside `i32`.
pub const MAX_SPAN_CELLS: i32 = 4096;

/// Which screen buffer a placement lives on (the fork's `tkittycurrent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Normal,
    Alt,
}

impl Screen {
    /// The screen a terminal is showing.
    #[must_use]
    pub const fn of(alt: bool) -> Self {
        if alt { Self::Alt } else { Self::Normal }
    }
}

/// One decoded image, RGBA with straight (non-premultiplied) alpha.
#[derive(Debug)]
struct Image {
    id: u32,
    /// The client's image number (`I`), if the image was created with one.
    number: Option<u32>,
    width: i32,
    height: i32,
    /// Insertion order, used to evict the least recently added undisplayed image.
    generation: u64,
    pixels: Vec<u8>,
}

/// A scaled copy of a placement's source rectangle, kept until the geometry, the
/// cell size or the image changes - the fork's `XRender` pixmap cache.
#[derive(Debug, Default, Clone)]
struct Scaled {
    width: i32,
    height: i32,
    /// The image generation it was built from, so a replaced image at the same
    /// destination size is rescaled rather than reused.
    generation: u64,
    pixels: Vec<u8>,
}

/// One image placement on one screen. Mirrors the fork's `GfxPlacement`.
#[derive(Debug, Clone)]
struct Placement {
    screen: Screen,
    image_id: u32,
    placement_id: u32,
    col: i32,
    row: i32,
    /// Pixel offset inside the anchor cell (`X`/`Y`).
    x_off: i32,
    y_off: i32,
    /// Source rectangle; `0` width/height means "to the image edge".
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    /// Requested size in cells; `0` means "not given".
    cols: i32,
    rows: i32,
    z: i32,
    span_cols: i32,
    span_rows: i32,
    /// The scaled copy of the source rectangle, kept across frames.
    scaled: Scaled,
}

/// A virtual placement (`U=1`): an invisible prototype that gives placeholder
/// cells an image and a cell box to fit it into. It has no screen position of
/// its own; every `U+10EEEE` cell that names it supplies one.
#[derive(Debug)]
struct VirtualPlacement {
    screen: Screen,
    image_id: u32,
    placement_id: u32,
    /// Requested box in cells; `0` means "as close to the image's natural size
    /// as whole cells allow" (the protocol's rule).
    cols: i32,
    rows: i32,
    /// The image fitted into the box, centre-padded when the aspect ratio
    /// leaves spare room (`pad_x`/`pad_y`).
    scaled: Scaled,
    pad_x: i32,
    pad_y: i32,
}

/// A maximal run of placeholder cells naming the same image, as kitty's
/// `screen_render_line_graphics` accumulates it. Values are 1-based like kitty's
/// (0 means "unknown" while a cell is being examined); the image id's high byte
/// is `high - 1`, and the row/column are decremented to reach the box origin.
#[derive(Debug, Default)]
struct PlaceholderRun {
    len: i32,
    lower24: u32,
    pid: u32,
    high: u32,
    row: u32,
    col: u32,
}

/// The row/column diacritics of the Unicode placeholder protocol, in index
/// order: `ROWCOLUMN_DIACRITICS[n]` encodes the number `n`. Generated from
/// kitty's `rowcolumn-diacritics.txt`, which is a fixed Unicode 6.0 list - the
/// index of a code point in it *is* its value, so it must not be re-sorted or
/// extended (U+2DFF is 244, for example, and clients rely on that).
const ROWCOLUMN_DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7,
    0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
    0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE,
    0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
    0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1,
    0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186,
    0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

/// The value a placeholder diacritic names, 0 when it is not one of the
/// protocol's diacritics (kitty's `diacritic_to_num`).
fn diacritic_value(c: char) -> u32 {
    ROWCOLUMN_DIACRITICS
        .binary_search(&(c as u32))
        .map_or(0, |index| index as u32 + 1)
}

/// The parsed `key=value` control string of one APC command.
#[derive(Debug, Clone, Default)]
struct Control {
    action: Option<u8>,
    id: Option<u32>,
    /// Image number (`I`): non-unique, resolved to the newest image carrying it.
    number: Option<u32>,
    placement_id: Option<u32>,
    format: Option<i32>,
    medium: Option<u8>,
    /// Compression type (`o`); only `z` (zlib) is defined, and unsupported here.
    compression: Option<u8>,
    width: Option<i32>,
    height: Option<i32>,
    /// Bytes to read from a `t=f`/`t=t` file (`S`), and the offset (`O`).
    file_size: Option<i64>,
    file_offset: Option<i64>,
    cols: Option<i32>,
    rows: Option<i32>,
    sx: Option<i32>,
    sy: Option<i32>,
    sw: Option<i32>,
    sh: Option<i32>,
    x_off: Option<i32>,
    y_off: Option<i32>,
    z: Option<i32>,
    cursor: Option<i32>,
    quiet: Option<i32>,
    more: Option<i32>,
    delete_what: Option<u8>,
    /// `U=1` requests a virtual Unicode-placeholder placement.
    unicode_placeholder: Option<i32>,
}

/// An in-progress (possibly chunked) upload. Mirrors `GfxUpload`.
#[derive(Debug, Default)]
struct Upload {
    control: Control,
    /// The payload's Base64 text, decoded once the final chunk lands: kitty
    /// allows a chunk to split a quartet, so decoding per chunk would reject
    /// valid streams.
    text: Vec<u8>,
}

/// What handling one APC command asks the terminal to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Cursor destination, when the protocol says the cursor advances.
    pub moved: Option<Coord>,
    /// Whether visible placements changed, so the frame must be repainted.
    pub dirty: bool,
}

/// The graphics state: images, placements, the pending upload and the cell size.
#[derive(Debug)]
pub struct Gfx {
    images: Vec<Image>,
    placements: Vec<Placement>,
    /// Invisible `U=1` placements that placeholder cells refer to.
    virtuals: Vec<VirtualPlacement>,
    /// Indices of this screen's placements, in z-order, rebuilt by [`Gfx::draw`].
    /// Kept on the state so a repaint reuses the allocation instead of
    /// collecting one per frame.
    draw_order: Vec<usize>,
    upload: Option<Upload>,
    next_id: u32,
    generation: u64,
    image_bytes: usize,
    cell_width: i32,
    cell_height: i32,
    /// Reply bytes owed to the application (`a=q`/`a=d` answers).
    pending_reply: Vec<u8>,
}

impl Default for Gfx {
    fn default() -> Self {
        Self {
            images: Vec::new(),
            placements: Vec::new(),
            virtuals: Vec::new(),
            draw_order: Vec::new(),
            upload: None,
            next_id: 1,
            generation: 0,
            image_bytes: 0,
            cell_width: 1,
            cell_height: 1,
            pending_reply: Vec::new(),
        }
    }
}

impl Gfx {
    /// The cell box the placements are laid out against (`gfx_set_cell`).
    pub fn set_cell(&mut self, width: i32, height: i32) -> bool {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.cell_width, self.cell_height) {
            return false;
        }
        self.cell_width = width;
        self.cell_height = height;
        // Spans are cell-relative, so every placement's is now stale.
        let had_placements = !self.placements.is_empty();
        for i in 0..self.placements.len() {
            self.placements[i].scaled = Scaled::default();
            self.update_span(i);
        }
        // A virtual placement's fitted box is measured in cells too.
        for v in &mut self.virtuals {
            v.scaled = Scaled::default();
        }
        had_placements || !self.virtuals.is_empty()
    }

    /// Drop every image and placement (RIS, the fork's `gfx_reset`).
    pub fn reset(&mut self) {
        self.placements.clear();
        self.virtuals.clear();
        self.images.clear();
        self.draw_order.clear();
        self.upload = None;
        self.image_bytes = 0;
        self.generation += 1;
    }

    /// Move the placements on `screen` with a scroll of `top..=bottom` by `lines`
    /// (positive is up), dropping those scrolled out (`gfx_scroll`).
    pub fn scroll(&mut self, screen: Screen, top: i32, bottom: i32, lines: i32) -> bool {
        if lines == 0 {
            return false;
        }
        let mut changed = false;
        let mut i = 0;
        while i < self.placements.len() {
            let p = &self.placements[i];
            if p.screen != screen || p.row < top || p.row > bottom {
                i += 1;
                continue;
            }
            let row = p.row - lines;
            let gone = if lines > 0 {
                row + p.span_rows <= top
            } else {
                row > bottom
            };
            if gone {
                self.placements.remove(i);
            } else {
                self.placements[i].row = row;
                i += 1;
            }
            changed = true;
        }
        changed
    }

    /// Drop the placements on `screen` (`gfx_clear_screen`, ED 2 and alt-screen
    /// entry). The image data stays: a program may place it again without
    /// retransmitting.
    pub fn clear_screen(&mut self, screen: Screen) -> bool {
        let before = self.placements.len() + self.virtuals.len();
        self.placements.retain(|p| p.screen != screen);
        self.virtuals.retain(|v| v.screen != screen);
        before != self.placements.len() + self.virtuals.len()
    }

    /// Handle one APC payload. `payload` starts with the `G` that introduces a
    /// kitty graphics command. Returns `None` when it is not one, so the caller
    /// can keep ignoring other APC strings.
    pub fn apc(&mut self, payload: &[u8], screen: Screen, cursor: Coord) -> Option<Outcome> {
        let (control, data) = parse_apc(payload)?;
        let mut outcome = Outcome::default();

        // The protocol forbids naming an image both ways.
        if control.id.is_some() && control.number.is_some() {
            self.reply(&control, "EINVAL");
            return Some(outcome);
        }

        // Immediate commands: queries, the no-op animation forms and deletes.
        if let Some(action) = control.action {
            match action {
                b'q' => {
                    // Answer honestly: what this terminal cannot decode must not
                    // claim `OK`, or the client will send data no decoder takes.
                    // The `i=32`/`i=33` ids are the conventional probes for
                    // compression and shared memory.
                    let unsupported = matches!(control.id, Some(32 | 33))
                        || control.compression.is_some()
                        || control.medium == Some(b's')
                        || matches!(control.format, Some(8 | 16));
                    self.reply(&control, if unsupported { "ENOTSUP" } else { "OK" });
                    return Some(outcome);
                }
                b'a' | b'f' | b'c' => {
                    // Animation is deliberately not ported: answer rather than
                    // pretend the frames were stored.
                    self.reply(&control, "ENOTSUP");
                    return Some(outcome);
                }
                b'd' => {
                    if self.delete(&control, screen, cursor) {
                        outcome.dirty = true;
                    }
                    self.reply(&control, "OK");
                    return Some(outcome);
                }
                _ => {}
            }
        }

        // Unsupported transports/options cannot become an image; reject before
        // collecting a possibly large upload.
        if matches!(control.action, Some(b't' | b'T' | b'p'))
            && (control.compression.is_some()
                || control.medium == Some(b's')
                || matches!(control.format, Some(8 | 16)))
        {
            self.upload = None;
            self.reply(&control, "ENOTSUP");
            return Some(outcome);
        }

        // A chunk continuation may carry no control keys at all.
        if control.action.is_none() && self.upload.is_none() {
            return Some(outcome);
        }

        // Merge the new keys into the pending upload, keeping earlier ones where
        // this chunk repeats none (the fork's field-by-field merge).
        let upload = self.upload.get_or_insert_with(Upload::default);
        merge_control(&mut upload.control, &control);
        if upload.text.len() + data.len() > MAX_UPLOAD_BYTES {
            // The reply carries the merged id/quiet from the first chunk, not
            // only whatever this (often bare) chunk repeated.
            let merged = upload.control.clone();
            self.upload = None;
            self.reply(&merged, "ETOOBIG");
            return Some(outcome);
        }
        upload.text.extend_from_slice(data);

        if control.more == Some(1) {
            return Some(outcome);
        }

        let Some(upload) = self.upload.take() else {
            return Some(outcome);
        };
        self.finish_upload(&upload, screen, cursor, &mut outcome);
        Some(outcome)
    }

    /// Composite every placement on `screen`, in z-order, over the frame.
    ///
    /// `buf` is the frame's ARGB8888 pixels (`[B, G, R, A]` per pixel), `width`
    /// and `height` its geometry, and `margin_x`/`margin_y` the grid origin, so a
    /// placement's cell coordinates land where the cells do.
    ///
    /// The grid and its `Composed` table are needed because Unicode
    /// placeholders are text: the image layer follows the cells, not a
    /// placement list.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        buf: &mut [u8],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
        screen: Screen,
        grid: &Grid,
        screen_rows: i32,
        composed: &Composed,
    ) {
        {
            // Split the borrows once: the order is rebuilt in place, the
            // placements are read for geometry and written for their scaled
            // copy, and the images stay shared through the whole walk.
            let Self {
                placements,
                images,
                draw_order,
                cell_width,
                cell_height,
                ..
            } = self;
            let (cell_width, cell_height) = (*cell_width, *cell_height);
            // Chunk the frame once: `blit` writes whole pixels, and its inner
            // loop indexes scanlines rather than byte offsets.
            let frame = buf.as_chunks_mut::<4>().0;
            // z-order, stable so equal z keep their placement order (the fork
            // sorts its array the same way with a comparator on z alone).
            draw_order.clear();
            draw_order.extend((0..placements.len()).filter(|&i| placements[i].screen == screen));
            // Equal z: the protocol gives the lower image id the lower layer.
            // The sort is stable, so identical ids keep their placement order.
            draw_order.sort_by_key(|&i| (placements[i].z, placements[i].image_id));
            let mut scaled_bytes = 0usize;
            for &index in draw_order.iter() {
                // Geometry from a shared borrow, so a repaint of an unchanged
                // placement copies nothing: cloning the placement here used to
                // duplicate its whole scaled pixel buffer every frame.
                let placement = &placements[index];
                let Some(image) = images.iter().find(|im| im.id == placement.image_id) else {
                    continue;
                };
                let (source, dest_w, dest_h, pad_x, pad_y) =
                    placement_geometry(placement, image, cell_width, cell_height);
                // The scale buffer is `dest_w * dest_h * 4` bytes: a placement
                // sized in cells makes `dest` remote-controlled, so bound what one
                // may allocate.
                if i64::from(dest_w) * i64::from(dest_h) > MAX_IMAGE_PIXELS as i64 {
                    continue;
                }
                let bytes = (dest_w as usize) * (dest_h as usize) * 4;
                if scaled_bytes + bytes > MAX_SCALED_BYTES {
                    continue;
                }
                scaled_bytes += bytes;
                let x0 = margin_x + placement.col * cell_width + placement.x_off + pad_x;
                let y0 = margin_y + placement.row * cell_height + placement.y_off + pad_y;
                // Rebuild the scaled copy only when what it was made from changed:
                // a repaint of the same screen must not rescale every frame.
                let scaled = &mut placements[index].scaled;
                let stale = scaled.width != dest_w
                    || scaled.height != dest_h
                    || scaled.generation != image.generation;
                if stale {
                    *scaled = scale_rgba(
                        &image.pixels,
                        image.width,
                        source,
                        dest_w,
                        dest_h,
                        image.generation,
                    );
                }
                blit(frame, width, height, x0, y0, scaled);
            }
        }
        // Placeholder images are a layer of their own: they follow ordinary
        // text, not the placement list, so they are found by scanning the grid.
        self.draw_placeholders(
            buf,
            width,
            height,
            margin_x,
            margin_y,
            screen,
            grid,
            screen_rows,
            composed,
        );
    }

    /// Draw the images named by `U+10EEEE` cells on `screen` (the Unicode
    /// placeholder protocol). Scans the visible rows in order and ports kitty's
    /// run inference: a cell that repeats the previous image id may omit some
    /// diacritics and inherit them from the cell to its left.
    #[allow(clippy::too_many_arguments)]
    fn draw_placeholders(
        &mut self,
        buf: &mut [u8],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
        screen: Screen,
        grid: &Grid,
        screen_rows: i32,
        composed: &Composed,
    ) {
        if self.virtuals.is_empty() {
            return;
        }
        let frame = buf.as_chunks_mut::<4>().0;
        let cols = grid.num_cols;
        for row in 0..screen_rows.min(grid.num_rows) {
            let cells = &grid.row(row).cells;
            let mut run = PlaceholderRun::default();
            for col in 0..cols {
                let cell = &cells[col as usize];
                let seq = placeholder_sequence(cell.wc, composed);
                let (lower24, pid, high, img_row, img_col) = seq.map_or((0, 0, 0, 0, 0), |seq| {
                    let mut it = seq.iter().copied();
                    let _placeholder = it.next();
                    let row = it.next().map_or(0, diacritic_value);
                    let col = it.next().map_or(0, diacritic_value);
                    let high = it.next().map_or(0, diacritic_value);
                    (
                        cell.attrs.fg(),
                        0, // underline colour (placement id) is not tracked
                        high,
                        row,
                        col,
                    )
                });
                let is_placeholder = seq.is_some();
                if run.len > 0
                    && is_placeholder
                    && lower24 == run.lower24
                    && pid == run.pid
                    && (img_row == 0 || img_row == run.row)
                    && (img_col == 0 || img_col == run.col + 1)
                    && (high == 0 || high == run.high)
                {
                    run.len += 1;
                    run.row = run.row.max(1);
                    run.col += 1;
                    run.high = run.high.max(1);
                    continue;
                }
                if run.len > 0 {
                    self.blit_placeholder_run(
                        frame, width, height, margin_x, margin_y, screen, row, col, &run,
                    );
                    run = PlaceholderRun::default();
                }
                if is_placeholder {
                    run = PlaceholderRun {
                        len: 1,
                        lower24,
                        pid,
                        high: high.max(1),
                        row: img_row.max(1),
                        col: img_col.max(1),
                    };
                }
            }
            if run.len > 0 {
                self.blit_placeholder_run(
                    frame, width, height, margin_x, margin_y, screen, row, cols, &run,
                );
            }
        }
    }

    /// Draw one run of consecutive placeholder cells: kitty turns a run into one
    /// real image reference covering `run.len` cells of image row `run.row`.
    #[allow(clippy::too_many_arguments)]
    fn blit_placeholder_run(
        &mut self,
        frame: &mut [[u8; 4]],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
        screen: Screen,
        screen_row: i32,
        end_col: i32,
        run: &PlaceholderRun,
    ) {
        let image_id = run.lower24 | ((run.high - 1) << 24);
        let Self {
            images,
            virtuals,
            cell_width,
            cell_height,
            ..
        } = self;
        let Some(v) = virtuals.iter_mut().find(|v| {
            v.screen == screen
                && v.image_id == image_id
                && (run.pid == 0 || v.placement_id == run.pid)
        }) else {
            return;
        };
        let Some(image) = images.iter().find(|im| im.id == v.image_id) else {
            return;
        };
        let (cw, ch) = (*cell_width, *cell_height);
        let (box_cols, box_rows) = virtual_box(v.cols, v.rows, image.width, image.height, cw, ch);
        // The fitted box is remote-controlled (`c`/`r` are clamped to
        // `MAX_SPAN_CELLS`), so bound the scale buffer like a placement's.
        let (dest_w, dest_h, pad_x, pad_y) =
            fit_into_box(image.width, image.height, box_cols, box_rows, cw, ch);
        if i64::from(dest_w) * i64::from(dest_h) > MAX_IMAGE_PIXELS as i64 {
            return;
        }
        let stale = v.scaled.width != dest_w
            || v.scaled.height != dest_h
            || v.scaled.generation != image.generation;
        if stale {
            v.scaled = scale_rgba(
                &image.pixels,
                image.width,
                (0, 0, image.width, image.height),
                dest_w,
                dest_h,
                image.generation,
            );
        }
        v.pad_x = pad_x;
        v.pad_y = pad_y;
        let start_screen = end_col - run.len;
        let start_img_col = run.col as i32 - run.len;
        let img_row = run.row as i32 - 1;
        for offset in 0..run.len {
            let img_col = start_img_col + offset;
            let x0 = margin_x + (start_screen + offset) * cw;
            let y0 = margin_y + screen_row * ch;
            let src_x = img_col * cw - pad_x;
            let src_y = img_row * ch - pad_y;
            blit_region(
                frame, width, height, x0, y0, &v.scaled, src_x, src_y, cw, ch,
            );
        }
    }

    // --- internals -------------------------------------------------------

    /// Recompute a placement's cell span from the current cell size.
    fn update_span(&mut self, index: usize) {
        let Some(image) = self
            .images
            .iter()
            .find(|im| im.id == self.placements[index].image_id)
        else {
            let p = &mut self.placements[index];
            p.span_cols = 1;
            p.span_rows = 1;
            return;
        };
        let (_, dest_w, dest_h, pad_x, pad_y) = placement_geometry(
            &self.placements[index],
            image,
            self.cell_width,
            self.cell_height,
        );
        let p = &mut self.placements[index];
        let cell_width = self.cell_width;
        let cell_height = self.cell_height;
        p.span_cols = ((p.x_off + pad_x + dest_w + cell_width - 1) / cell_width).max(1);
        p.span_rows = ((p.y_off + pad_y + dest_h + cell_height - 1) / cell_height).max(1);
    }

    fn reply(&mut self, control: &Control, message: &str) {
        // The protocol answers a command that names an image (or placement);
        // without one there is nothing to correlate the reply with, and an
        // unsolicited `ESC _ G ...` would leak into the program's input stream.
        if control.id.is_none() && control.number.is_none() && control.placement_id.is_none() {
            return;
        }
        let quiet = control.quiet.unwrap_or(0);
        if quiet >= 2 || (quiet == 1 && message == "OK") {
            return;
        }
        let mut out = String::from("\x1b_G");
        if let Some(id) = control.id {
            let _ = write!(out, "i={id}");
            if let Some(number) = control.number {
                let _ = write!(out, ",I={number}");
            }
            if let Some(pid) = control.placement_id {
                let _ = write!(out, ",p={pid}");
            }
        } else if let Some(number) = control.number {
            let _ = write!(out, "I={number}");
            if let Some(pid) = control.placement_id {
                let _ = write!(out, ",p={pid}");
            }
        } else if let Some(pid) = control.placement_id {
            let _ = write!(out, "p={pid}");
        }
        let _ = write!(out, ";{message}\x1b\\");
        self.pending_reply.extend_from_slice(out.as_bytes());
    }

    /// Resolve the image a command refers to: `i` directly, or the newest image
    /// carrying the `I` number, as the protocol defines image numbers.
    fn referred_image(&self, control: &Control) -> Option<u32> {
        if let Some(id) = control.id {
            return Some(id);
        }
        let number = control.number?;
        self.images
            .iter()
            .filter(|im| im.number == Some(number))
            .max_by_key(|im| im.generation)
            .map(|im| im.id)
    }

    fn store_image(
        &mut self,
        id: u32,
        number: Option<u32>,
        pixels: Vec<u8>,
        width: i32,
        height: i32,
    ) -> bool {
        if width <= 0 || height <= 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
            return false;
        }
        // Every later scale indexes `width * height * 4` bytes without a bound
        // check, so a decoder returning a short buffer would panic the terminal.
        if pixels.len() != (width as usize) * (height as usize) * 4 {
            return false;
        }
        let area = width as u64 * height as u64;
        if area > MAX_IMAGE_PIXELS {
            return false;
        }
        let bytes = pixels.len();
        // Re-transmitting an id replaces the image and, per the protocol, drops
        // every existing placement of it: the new data is not displayed until a
        // placement command asks for it.
        self.remove_image(id);
        // Evict the least recently added image no placement shows until this one
        // fits (`evict_images`).
        loop {
            let over_bytes = self.image_bytes + bytes > MAX_IMAGE_BYTES;
            let over_count = self.images.len() >= MAX_IMAGES;
            if !over_bytes && !over_count {
                break;
            }
            let Some(victim) = self
                .images
                .iter()
                .enumerate()
                .filter(|(_, im)| !self.image_used(im.id))
                .min_by_key(|(_, im)| im.generation)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.remove_image_at(victim);
        }
        if self.image_bytes + bytes > MAX_IMAGE_BYTES {
            return false;
        }
        self.generation += 1;
        self.image_bytes += bytes;
        self.images.push(Image {
            id,
            number,
            width,
            height,
            generation: self.generation,
            pixels,
        });
        true
    }

    fn remove_image_data(&mut self, id: u32) {
        if let Some(i) = self.images.iter().position(|im| im.id == id) {
            self.remove_image_at(i);
        }
    }

    fn remove_image_at(&mut self, index: usize) {
        let image = self.images.remove(index);
        self.image_bytes -= image.pixels.len();
    }

    fn remove_image(&mut self, id: u32) {
        self.placements.retain(|p| p.image_id != id);
        self.virtuals.retain(|v| v.image_id != id);
        self.remove_image_data(id);
    }

    fn image_used(&self, id: u32) -> bool {
        self.placements.iter().any(|p| p.image_id == id)
            || self.virtuals.iter().any(|v| v.image_id == id)
    }

    fn add_virtual(&mut self, control: &Control, screen: Screen) -> bool {
        let Some(image_id) = control.id else {
            return false;
        };
        if !self.images.iter().any(|im| im.id == image_id) {
            return false;
        }
        let placement_id = control.placement_id.unwrap_or(0);
        if placement_id != 0 {
            self.virtuals
                .retain(|v| !(v.image_id == image_id && v.placement_id == placement_id));
        }
        if self.virtuals.len() >= MAX_PLACEMENTS {
            return false;
        }
        self.virtuals.push(VirtualPlacement {
            screen,
            image_id,
            placement_id,
            cols: control.cols.unwrap_or(0).clamp(0, MAX_SPAN_CELLS),
            rows: control.rows.unwrap_or(0).clamp(0, MAX_SPAN_CELLS),
            scaled: Scaled::default(),
            pad_x: 0,
            pad_y: 0,
        });
        true
    }

    fn add_placement(&mut self, control: &Control, screen: Screen, cursor: Coord) -> bool {
        let Some(image_id) = control.id else {
            return false;
        };
        if !self.images.iter().any(|im| im.id == image_id) {
            return false;
        }
        let placement_id = control.placement_id.unwrap_or(0);
        // A non-zero placement id identifies a placement: re-placing it replaces
        // the old geometry. `p=0` is not an identity, so putting the same image
        // again adds another placement (the protocol says so explicitly).
        if placement_id != 0
            && let Some(i) = self
                .placements
                .iter()
                .position(|p| p.image_id == image_id && p.placement_id == placement_id)
        {
            self.placements.remove(i);
        }
        if self.placements.len() >= MAX_PLACEMENTS {
            return false;
        }
        let placement = Placement {
            screen,
            image_id,
            placement_id,
            col: cursor.col,
            row: cursor.row,
            // Offsets and cell spans come straight from the remote and feed
            // pixel arithmetic (`col * cell_width + x_off`), so they are clamped
            // to keep a hostile value from overflowing `i32`.
            x_off: control
                .x_off
                .unwrap_or(0)
                .clamp(-MAX_IMAGE_DIM, MAX_IMAGE_DIM),
            y_off: control
                .y_off
                .unwrap_or(0)
                .clamp(-MAX_IMAGE_DIM, MAX_IMAGE_DIM),
            sx: control.sx.unwrap_or(0).max(0),
            sy: control.sy.unwrap_or(0).max(0),
            // A source rectangle is only meaningful inside the image, so clamp
            // it there; an unclamped `sx + sw` would overflow in `placement_geometry`.
            sw: control.sw.unwrap_or(0).clamp(0, MAX_IMAGE_DIM),
            sh: control.sh.unwrap_or(0).clamp(0, MAX_IMAGE_DIM),
            cols: control.cols.unwrap_or(0).clamp(0, MAX_SPAN_CELLS),
            rows: control.rows.unwrap_or(0).clamp(0, MAX_SPAN_CELLS),
            z: control.z.unwrap_or(0),
            span_cols: 1,
            span_rows: 1,
            scaled: Scaled::default(),
        };
        self.placements.push(placement);
        let index = self.placements.len() - 1;
        self.update_span(index);
        true
    }

    fn delete(&mut self, control: &Control, screen: Screen, cursor: Coord) -> bool {
        // Any delete aborts an in-progress chunked upload.
        let mut changed = self.upload.take().is_some();
        let Some(raw) = control.delete_what else {
            // No `d` key: delete every placement visible on this screen, keeping
            // the image data for a re-place.
            let before = self.placements.len();
            self.placements.retain(|p| p.screen != screen);
            return changed || before != self.placements.len();
        };
        // Uppercase forms additionally drop the image data left unused.
        let upper = raw.is_ascii_uppercase();
        let op = raw.to_ascii_lowercase();
        let before = self.placements.len() + self.virtuals.len();
        match op {
            b'a' => self.placements.retain(|p| p.screen != screen),
            b'i' | b'n' => {
                // `i` names an id (or an `I` number, resolved to its newest
                // image); `n` names the number. Either way the placement match
                // covers every screen, as the protocol says: "delete all images
                // with the specified id", not just the visible one.
                let id = self.referred_image(control);
                if let Some(id) = id {
                    self.placements.retain(|p| {
                        let hit = p.image_id == id
                            && control.placement_id.is_none_or(|pid| p.placement_id == pid);
                        !hit
                    });
                    // `i`/`n` are among the two delete forms that also drop
                    // virtual placements (they name an image, not a location).
                    self.virtuals.retain(|v| {
                        let hit = v.image_id == id
                            && control.placement_id.is_none_or(|pid| v.placement_id == pid);
                        !hit
                    });
                }
            }
            b'r' => {
                let lo = control.sx.unwrap_or(0).max(0) as u32;
                let hi = control.sy.map_or(u32::MAX, |sy| sy.max(0) as u32);
                self.placements.retain(|p| !(lo..=hi).contains(&p.image_id));
                self.virtuals.retain(|v| !(lo..=hi).contains(&v.image_id));
            }
            b'p' | b'q' | b'c' | b'x' | b'y' | b'z' => {
                let px = control.sx.unwrap_or(cursor.col + 1) - 1;
                let py = control.sy.unwrap_or(cursor.row + 1) - 1;
                let here = control.z;
                self.placements.retain(|p| {
                    if p.screen != screen {
                        return true;
                    }
                    let in_x = px >= p.col && px < p.col + p.span_cols;
                    let in_y = py >= p.row && py < p.row + p.span_rows;
                    let hit = match op {
                        b'p' => in_x && in_y,
                        b'q' => here == Some(p.z) && in_x && in_y,
                        b'c' => {
                            let cx_in = cursor.col >= p.col && cursor.col < p.col + p.span_cols;
                            let cy_in = cursor.row >= p.row && cursor.row < p.row + p.span_rows;
                            cx_in && cy_in
                        }
                        b'x' => in_x,
                        b'y' => in_y,
                        _ => here == Some(p.z),
                    };
                    !hit
                });
            }
            // `f` deletes animation frames, which are not stored here.
            _ => {}
        }
        changed |= before != self.placements.len() + self.virtuals.len();
        if upper {
            let ids: Vec<u32> = match op {
                b'i' | b'n' => self.referred_image(control).into_iter().collect::<Vec<_>>(),
                b'r' => {
                    let lo = control.sx.unwrap_or(0).max(0) as u32;
                    let hi = control.sy.map_or(u32::MAX, |sy| sy.max(0) as u32);
                    self.images
                        .iter()
                        .map(|im| im.id)
                        .filter(|id| (lo..=hi).contains(id))
                        .collect()
                }
                _ => Vec::new(),
            };
            for id in ids {
                if self.image_used(id) {
                    // The id is still on another screen: placements elsewhere
                    // keep it referenced.
                    continue;
                }
                self.remove_image_data(id);
                changed = true;
            }
            let unused: Vec<u32> = self
                .images
                .iter()
                .map(|im| im.id)
                .filter(|&id| !self.image_used(id))
                .collect();
            for id in unused {
                self.remove_image_data(id);
                changed = true;
            }
        }
        changed
    }

    fn finish_upload(
        &mut self,
        upload: &Upload,
        screen: Screen,
        cursor: Coord,
        outcome: &mut Outcome,
    ) {
        let control = &upload.control;
        let Some(action) = control.action else {
            return;
        };

        if action == b'p' {
            let Some(id) = self.referred_image(control) else {
                self.reply(control, "ENOENT");
                return;
            };
            if !self.images.iter().any(|im| im.id == id) {
                self.reply(control, "ENOENT");
                return;
            }
            let mut reply = control.clone();
            reply.id = Some(id);
            let placed = if control.unicode_placeholder == Some(1) {
                // A virtual placement is invisible: it only supplies the cell
                // box and image for later placeholder cells, so the cursor
                // does not move.
                self.add_virtual(&reply, screen)
            } else if self.add_placement(&reply, screen, cursor) {
                self.advance_cursor(&reply, id, outcome);
                true
            } else {
                false
            };
            self.reply(&reply, if placed { "OK" } else { "EPLACE" });
            return;
        }
        if action != b't' && action != b'T' {
            return;
        }

        // `I` always creates a new image, even when an older one carries the
        // same number; only `i` names an existing image to replace.
        let id = control.id.unwrap_or_else(|| {
            // Wrapping: a session that uploads ids for long enough must not
            // panic in a debug build. 0 is "no id", so never hand it out.
            let id = self.next_id.max(1);
            self.next_id = id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            id
        });
        let number = control.number;
        let mut reply = control.clone();
        reply.id = Some(id);

        // `t=f`/`t=t` carry a path whose contents replace the payload.
        let decoded = base64::decode(&upload.text);
        let Some(mut data) = decoded else {
            self.reply(&reply, "EDECODE");
            return;
        };
        if matches!(control.medium, Some(b'f' | b't')) {
            let path = String::from_utf8_lossy(&data).into_owned();
            let Some(contents) = read_transfer_file(
                &path,
                control.file_offset,
                control.file_size,
                control.medium == Some(b't'),
            ) else {
                self.reply(&reply, "EBADF");
                return;
            };
            data = contents;
        }

        let format = control.format.unwrap_or(100);
        let image = match format {
            100 => decode_png(&data),
            24 | 32 => decode_raw(control, &data),
            _ => None,
        };
        let Some((pixels, width, height)) = image else {
            self.reply(&reply, "EDECODE");
            return;
        };
        if !self.store_image(id, number, pixels, width, height) {
            self.reply(&reply, "ENOSPC");
            return;
        }
        let mut ok = true;
        if action == b'T' {
            let mut place = reply.clone();
            place.id = Some(id);
            if control.unicode_placeholder == Some(1) {
                ok = self.add_virtual(&place, screen);
            } else {
                ok = self.add_placement(&place, screen, cursor);
                if ok {
                    self.advance_cursor(&place, id, outcome);
                }
            }
        }
        self.reply(&reply, if ok { "OK" } else { "EPLACE" });
    }

    /// Move the cursor past a placement unless the client asked it not to
    /// (`placement_cursor_moved`).
    fn advance_cursor(&self, control: &Control, image_id: u32, outcome: &mut Outcome) {
        outcome.dirty = true;
        if control.cursor == Some(1) {
            return;
        }
        let pid = control.placement_id.unwrap_or(0);
        // Newest first: with `p=0` several placements can share the pair, and the
        // one just added is the one the cursor follows.
        let Some(p) = self
            .placements
            .iter()
            .rev()
            .find(|p| p.image_id == image_id && p.placement_id == pid)
        else {
            return;
        };
        // The cursor advances by the placement rectangle's columns/rows. When
        // the client specified `c`/`r` those are the rectangle, even if `X`/`Y`
        // push the painted pixels into an extra cell.
        let cols = if p.cols > 0 { p.cols } else { p.span_cols };
        let rows = if p.rows > 0 { p.rows } else { p.span_rows };
        outcome.moved = Some(Coord {
            col: p.col + cols,
            row: p.row + rows,
        });
    }
}

impl Gfx {
    /// Whether the visible screen has any image to composite. The GPU text
    /// renderer does not draw graphics yet, so the backend keeps the CPU path
    /// for frames that do; a frame without images stays on the GPU.
    #[must_use]
    pub fn has_visible(&self, alt_screen: bool) -> bool {
        let screen = Screen::of(alt_screen);
        self.placements.iter().any(|p| p.screen == screen)
            || self.virtuals.iter().any(|v| v.screen == screen)
    }
}

/// Bytes to send back to the application, drained by the terminal after each APC.
impl Gfx {
    /// Take the reply bytes accumulated by `a=q`/`a=d`.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_reply)
    }
}

impl super::Terminal {
    /// Dispatch the APC payload just collected. Mirrors the fork's
    /// `strescseq.type == '_' && buf[0] == 'G'` branch plus the `res.move` /
    /// `res.dirty` handling that follows it (`st.c` `strdump`'s caller).
    pub(super) fn apc_dispatch(&mut self) {
        self.vt.apc_active = false;
        if self.vt.apc.first() != Some(&b'G') {
            // Any other APC (and every SOS/PM) is ignored, as in foot.
            return;
        }
        let screen = Screen::of(self.alt_screen);
        let cursor = self.grid.cursor.point;
        let Some(outcome) = self.gfx.apc(&self.vt.apc, screen, cursor) else {
            return;
        };
        let replies = self.gfx.take_replies();
        if !replies.is_empty() {
            self.to_slave(&replies);
        }
        if let Some(moved) = outcome.moved {
            // The protocol's cursor advance may land one past the last column,
            // which wraps to the next row (st's `tmoveto` caller does the same
            // LIMIT after its own wrap).
            let (mut col, mut row) = (moved.col, moved.row);
            if col >= self.cols {
                col = 0;
                row += 1;
            }
            col = col.clamp(0, self.cols - 1);
            row = row.clamp(0, self.rows - 1);
            self.cursor_to(row, col);
        }
        if outcome.dirty {
            // A placement is composited over whatever the cells painted, so
            // every cell it covers (and every cell it just left) has to be
            // repainted for the image, or its absence, to show.
            self.mark_all_dirty();
            self.render.damage_all();
        }
    }

    /// Move the placements with a scroll of `region` (`gfx_scroll`). A changed
    /// placement set means the frame must be repainted whole: the composited
    /// pixels are not cells, so nothing else knows where they are.
    pub(super) fn gfx_scroll(&mut self, region: super::ScrollRegion, lines: i32) {
        if self.gfx.scroll(
            Screen::of(self.alt_screen),
            region.start,
            region.end - 1,
            lines,
        ) {
            self.render.damage_all();
        }
    }

    /// Drop the placements on the active screen (ED 2).
    pub(super) fn gfx_clear_screen(&mut self) {
        if self.gfx.clear_screen(Screen::of(self.alt_screen)) {
            self.render.damage_all();
        }
    }

    /// Drop the alternate screen's placements. The fork's `tswapscreen` calls
    /// `gfx_clear_screen(1)` on every switch, either way: the alt screen is
    /// cleared on entry and discarded on exit, while the normal screen's
    /// placements survive both and simply stay unshown while alt is active.
    pub(super) fn gfx_clear_alt_screen(&mut self) {
        if self.gfx.clear_screen(Screen::Alt) {
            self.render.damage_all();
        }
    }

    /// Drop every image and placement (RIS).
    pub(super) fn gfx_reset(&mut self) {
        self.gfx.reset();
    }

    /// Composite this screen's placements over a composed frame, after the
    /// cells painted. `buf` is the frame's ARGB8888 pixels.
    /// Whether a kitty placement (or placeholder prototype) is visible on the
    /// current screen. The GPU backend falls back to the CPU compositor for such
    /// a frame.
    pub fn gfx_visible(&self) -> bool {
        self.gfx.has_visible(self.alt_screen)
    }

    pub(crate) fn draw_graphics(
        &mut self,
        buf: &mut [u8],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
    ) {
        let screen = Screen::of(self.alt_screen);
        self.gfx.draw(
            buf,
            width,
            height,
            margin_x,
            margin_y,
            screen,
            &self.grid,
            self.rows,
            &self.composed,
        );
    }
}

/// The placeholder sequence of a cell, or `None` when it is not a placeholder.
/// A bare `U+10EEEE` (no diacritics) has an empty sequence; a composed cluster
/// starts with `U+10EEEE` and carries the row/column/id-high diacritics after
/// it.
fn placeholder_sequence(wc: u32, composed: &Composed) -> Option<&[char]> {
    if wc == IMAGE_PLACEHOLDER_CHAR {
        return Some(&[]);
    }
    if !(super::CELL_COMB_CHARS_LO..super::CELL_SPACER).contains(&wc) {
        return None;
    }
    composed.lookup(wc).filter(|seq| {
        seq.first()
            .is_some_and(|&c| c as u32 == IMAGE_PLACEHOLDER_CHAR)
    })
}

/// Whether a cell displays an image placeholder, so the renderer must leave its
/// glyph undrawn (the image layer covers it; transparent parts show the cell's
/// background).
pub fn is_placeholder(wc: u32, composed: &Composed) -> bool {
    placeholder_sequence(wc, composed).is_some()
}

/// The effective cell box of a virtual placement: `c`/`r`, or the image's
/// natural size rounded up to whole cells when the client left them zero.
fn virtual_box(
    cols: i32,
    rows: i32,
    image_width: i32,
    image_height: i32,
    cell_width: i32,
    cell_height: i32,
) -> (i32, i32) {
    let auto_cols = || (image_width + cell_width - 1) / cell_width;
    let auto_rows = || (image_height + cell_height - 1) / cell_height;
    match (cols > 0, rows > 0) {
        (true, true) => (cols, rows),
        (true, false) => {
            let width_px = i64::from(cols) * i64::from(cell_width);
            let height_px = width_px as f64 * f64::from(image_height) / f64::from(image_width);
            (cols, (height_px / f64::from(cell_height)).ceil() as i32)
        }
        (false, true) => {
            let height_px = i64::from(rows) * i64::from(cell_height);
            let width_px = height_px as f64 * f64::from(image_width) / f64::from(image_height);
            ((width_px / f64::from(cell_width)).ceil() as i32, rows)
        }
        (false, false) => (auto_cols(), auto_rows()),
    }
}

/// Fit an image into a `cols` x `rows` cell box, preserving aspect ratio and
/// centring the spare room (kitty's `grman_put_cell_image` geometry).
fn fit_into_box(
    image_width: i32,
    image_height: i32,
    cols: i32,
    rows: i32,
    cell_width: i32,
    cell_height: i32,
) -> (i32, i32, i32, i32) {
    let box_width = cols.max(1) * cell_width;
    let box_height = rows.max(1) * cell_height;
    let scale = (f64::from(box_width) / f64::from(image_width.max(1)))
        .min(f64::from(box_height) / f64::from(image_height.max(1)));
    let dest_width = f64::from(image_width).mul_add(scale, 0.5) as i32;
    let dest_height = f64::from(image_height).mul_add(scale, 0.5) as i32;
    let dest_width = dest_width.clamp(1, box_width);
    let dest_height = dest_height.clamp(1, box_height);
    (
        dest_width,
        dest_height,
        (box_width - dest_width) / 2,
        (box_height - dest_height) / 2,
    )
}

/// The source rectangle and destination size of a placement (`placement_dims`).
fn placement_geometry(
    placement: &Placement,
    image: &Image,
    cell_width: i32,
    cell_height: i32,
) -> ((i32, i32, i32, i32), i32, i32, i32, i32) {
    let mut source_x = placement.sx.clamp(0, image.width);
    let mut source_y = placement.sy.clamp(0, image.height);
    let mut source_width = if placement.sw > 0 {
        placement.sw
    } else {
        image.width - source_x
    }
    .max(1);
    let mut source_height = if placement.sh > 0 {
        placement.sh
    } else {
        image.height - source_y
    }
    .max(1);
    if source_x + source_width > image.width {
        source_width = (image.width - source_x).max(1);
    }
    if source_y + source_height > image.height {
        source_height = (image.height - source_y).max(1);
    }
    if source_x + source_width > image.width {
        source_x = 0;
    }
    if source_y + source_height > image.height {
        source_y = 0;
    }

    let (mut dest_width, mut dest_height, mut pad_x, mut pad_y) =
        (source_width, source_height, 0, 0);
    if placement.cols > 0 && placement.rows > 0 {
        let requested_width = placement.cols * cell_width;
        let requested_height = placement.rows * cell_height;
        let scale = f64::from(requested_width) / f64::from(source_width);
        let scale = (f64::from(requested_height) / f64::from(source_height)).min(scale);
        dest_width = (f64::from(source_width) * scale + 0.5) as i32;
        dest_height = (f64::from(source_height) * scale + 0.5) as i32;
        dest_width = dest_width.min(requested_width);
        dest_height = dest_height.min(requested_height);
        pad_x = (requested_width - dest_width) / 2;
        pad_y = (requested_height - dest_height) / 2;
    } else if placement.cols > 0 {
        dest_width = placement.cols * cell_width;
        dest_height = (f64::from(source_height) * f64::from(dest_width) / f64::from(source_width)
            + 0.5) as i32;
    } else if placement.rows > 0 {
        dest_height = placement.rows * cell_height;
        dest_width = (f64::from(source_width) * f64::from(dest_height) / f64::from(source_height)
            + 0.5) as i32;
    }
    (
        (source_x, source_y, source_width, source_height),
        dest_width.max(1),
        dest_height.max(1),
        pad_x,
        pad_y,
    )
}

/// Resample `source` out of `pixels` to `dest_w` x `dest_h`, premultiplied.
///
/// Downscaled axes average the whole source footprint (a terminal scales a
/// full-resolution image down to a few cells, where point sampling turns detail
/// into blocks); upscaled axes bilinearly interpolate. Alpha is premultiplied so
/// transparent pixels do not darken edges - the fork's `scale_rgba`.
fn scale_rgba(
    pixels: &[u8],
    width: i32,
    source: (i32, i32, i32, i32),
    dest_w: i32,
    dest_h: i32,
    generation: u64,
) -> Scaled {
    let (sx, sy, sw, sh) = source;
    let mut out = vec![0u8; (dest_w * dest_h * 4) as usize];
    let y_down = dest_h <= sh;
    let x_down = dest_w <= sw;
    // The horizontal footprint of every destination column depends only on
    // `x`, so resolve it once instead of once per row: the span products are
    // two f64 divisions each, which dominated a downscale of a large image.
    let mut columns = Vec::with_capacity(dest_w as usize);
    for x in 0..dest_w {
        let (x0, x1, tx) = if x_down {
            let start = f64::from(x) * f64::from(sw) / f64::from(dest_w);
            let end = f64::from(x + 1) * f64::from(sw) / f64::from(dest_w);
            (
                (start.floor() as i32),
                (end.ceil() as i32 - 1),
                (start, end),
            )
        } else {
            let f = (f64::from(x) + 0.5) * f64::from(sw) / f64::from(dest_w) - 0.5;
            let raw = f.floor() as i32;
            let x0 = raw.max(0);
            let t = if raw < 0 { 0.0 } else { f - f64::from(raw) };
            (x0, (x0 + 1).min(sw - 1), (t, 0.0))
        };
        columns.push((x0, x1, tx));
    }
    for y in 0..dest_h {
        let (y0, y1, ty) = if y_down {
            let start = f64::from(y) * f64::from(sh) / f64::from(dest_h);
            let end = f64::from(y + 1) * f64::from(sh) / f64::from(dest_h);
            (
                (start.floor() as i32),
                (end.ceil() as i32 - 1),
                (start, end),
            )
        } else {
            let f = (f64::from(y) + 0.5) * f64::from(sh) / f64::from(dest_h) - 0.5;
            let raw = f.floor() as i32;
            let y0 = raw.max(0);
            let t = if raw < 0 { 0.0 } else { f - f64::from(raw) };
            (y0, (y0 + 1).min(sh - 1), (t, 0.0))
        };
        for (x, &(x0, x1, tx)) in columns.iter().enumerate() {
            let (mut ar, mut ag, mut ab, mut aa, mut wsum) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for yy in y0..=y1 {
                if yy < 0 || yy >= sh {
                    continue;
                }
                let wy = if y_down {
                    (f64::from(yy) + 1.0).min(ty.1) - f64::from(yy).max(ty.0)
                } else if y0 == y1 {
                    1.0
                } else if yy == y0 {
                    1.0 - ty.0
                } else {
                    ty.0
                };
                if wy <= 0.0 {
                    continue;
                }
                for xx in x0..=x1 {
                    if xx < 0 || xx >= sw {
                        continue;
                    }
                    let wx = if x_down {
                        (f64::from(xx) + 1.0).min(tx.1) - f64::from(xx).max(tx.0)
                    } else if x0 == x1 {
                        1.0
                    } else if xx == x0 {
                        1.0 - tx.0
                    } else {
                        tx.0
                    };
                    if wx <= 0.0 {
                        continue;
                    }
                    let at = (((sy + yy) * width + sx + xx) * 4) as usize;
                    let px = &pixels[at..at + 4];
                    let sa = f64::from(px[3]) / 255.0;
                    let w = wx * wy;
                    ar = (w * f64::from(px[0])).mul_add(sa, ar);
                    ag = (w * f64::from(px[1])).mul_add(sa, ag);
                    ab = (w * f64::from(px[2])).mul_add(sa, ab);
                    aa += w * f64::from(px[3]);
                    wsum += w;
                }
            }
            let index = ((y * dest_w + x as i32) * 4) as usize;
            if aa > 0.0 && wsum > 0.0 {
                out[index] = (255.0 * ar / aa + 0.5) as u8;
                out[index + 1] = (255.0 * ag / aa + 0.5) as u8;
                out[index + 2] = (255.0 * ab / aa + 0.5) as u8;
                out[index + 3] = (aa / wsum + 0.5) as u8;
            }
        }
    }
    Scaled {
        width: dest_w,
        height: dest_h,
        generation,
        pixels: out,
    }
}

/// Alpha-blend a scaled placement over the frame at `(x0, y0)`, clipped.
///
/// The clip is resolved once per row and once for the row span, rather than
/// tested per pixel: a placement is commonly wider than the frame's edge or
/// starts partly off-screen, and the per-pixel `x < 0 || x >= width` test was a
/// branch (plus a multiply for `dst`) in the inner loop.
fn blit(buf: &mut [[u8; 4]], width: i32, height: i32, x0: i32, y0: i32, scaled: &Scaled) {
    let first_col = (-x0).max(0);
    let last_col = scaled.width.min(width - x0);
    let first_row = (-y0).max(0);
    let last_row = scaled.height.min(height - y0);
    if first_col >= last_col || first_row >= last_row {
        return;
    }
    let frame_width = width as usize;
    let scaled_width = scaled.width as usize;
    for row in first_row..last_row {
        let y = y0 + row;
        // Both ranges are already clipped: iterate pixels rather than offsets,
        // so the inner loop has no bounds check and no per-pixel `x` rebuild.
        let dst_row = &mut buf[y as usize * frame_width + x0 as usize + first_col as usize..]
            [..(last_col - first_col) as usize];
        let src_row = &scaled.pixels[row as usize * scaled_width * 4 + first_col as usize * 4..]
            [..(last_col - first_col) as usize * 4];
        for (dst, src) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
            let alpha = u32::from(src[3]);
            if alpha == 0 {
                continue;
            }
            // The buffer is little-endian ARGB, the scaled copy is `[R,G,B,A]`.
            if alpha == 0xff {
                *dst = [src[2], src[1], src[0], 0xff];
                continue;
            }
            // Division by 255 in its shift-add form, exact for every sum a
            // blend can make (see `render::pixels::blend`).
            for (channel, source) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let sum = u32::from(src[source]) * alpha + u32::from(dst[channel]) * (255 - alpha);
                dst[channel] = ((sum + 1 + (sum >> 8)) >> 8) as u8;
            }
            dst[3] = 0xff;
        }
    }
}

/// Alpha-blend the `src_w` x `src_h` rectangle at `(src_x, src_y)` of `scaled`
/// over the frame at `(x0, y0)`, clipping both the source window (whose origin
/// may be negative when the image is letterboxed) and the frame.
#[allow(clippy::too_many_arguments)]
fn blit_region(
    buf: &mut [[u8; 4]],
    width: i32,
    height: i32,
    x0: i32,
    y0: i32,
    scaled: &Scaled,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
) {
    let first_col = (-x0).max(0).max(-src_x);
    let last_col = src_w.min(width - x0).min(scaled.width - src_x);
    let first_row = (-y0).max(0).max(-src_y);
    let last_row = src_h.min(height - y0).min(scaled.height - src_y);
    if first_col >= last_col || first_row >= last_row {
        return;
    }
    let frame_width = width as usize;
    let scaled_width = scaled.width as usize;
    for row in first_row..last_row {
        let y = y0 + row;
        let src_row_start = (src_y + row) as usize * scaled_width;
        let dst_row = &mut buf[y as usize * frame_width + (x0 + first_col) as usize..]
            [..(last_col - first_col) as usize];
        let src_start = (src_row_start + (src_x + first_col) as usize) * 4;
        let src_row = &scaled.pixels[src_start..][..(last_col - first_col) as usize * 4];
        for (dst, src) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
            let alpha = u32::from(src[3]);
            if alpha == 0 {
                continue;
            }
            if alpha == 0xff {
                *dst = [src[2], src[1], src[0], 0xff];
                continue;
            }
            for (channel, source) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let sum = u32::from(src[source]) * alpha + u32::from(dst[channel]) * (255 - alpha);
                dst[channel] = ((sum + 1 + (sum >> 8)) >> 8) as u8;
            }
            dst[3] = 0xff;
        }
    }
}

/// Split an APC payload into its control string and Base64 data.
fn parse_apc(payload: &[u8]) -> Option<(Control, &[u8])> {
    let rest = payload.strip_prefix(b"G")?;
    Some(rest.iter().position(|&b| b == b';').map_or_else(
        || (parse_control(rest), &rest[rest.len()..]),
        |semi| (parse_control(&rest[..semi]), &rest[semi + 1..]),
    ))
}

/// Parse `k=v,k=v,...` into a [`Control`] (`parse_control`).
fn parse_control(text: &[u8]) -> Control {
    let mut control = Control::default();
    for field in text.split(|&b| b == b',') {
        let Some(eq) = field.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, value) = (&field[..eq], &field[eq + 1..]);
        if value.is_empty() {
            continue;
        }
        let number = |v: &[u8]| -> Option<i32> { std::str::from_utf8(v).ok()?.parse().ok() };
        let unsigned = |v: &[u8]| -> Option<u32> { std::str::from_utf8(v).ok()?.parse().ok() };
        match key {
            b"a" => control.action = Some(value[0]),
            // Ids and placement ids are full 32-bit unsigned values, not i32.
            b"i" => control.id = unsigned(value),
            b"I" => control.number = unsigned(value),
            b"p" => control.placement_id = unsigned(value),
            b"f" => control.format = number(value),
            b"t" => control.medium = Some(value[0]),
            b"o" => control.compression = Some(value[0]),
            b"S" => {
                control.file_size = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
            }
            b"O" => {
                control.file_offset = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
            }
            b"s" => control.width = number(value),
            b"v" => control.height = number(value),
            b"c" => control.cols = number(value),
            b"r" => control.rows = number(value),
            b"x" => control.sx = number(value),
            b"y" => control.sy = number(value),
            b"w" => control.sw = number(value),
            b"h" => control.sh = number(value),
            b"X" => control.x_off = number(value),
            b"Y" => control.y_off = number(value),
            b"z" => control.z = number(value),
            b"C" => control.cursor = number(value),
            b"U" => control.unicode_placeholder = number(value),
            b"q" => control.quiet = number(value),
            b"m" => control.more = number(value),
            b"d" => control.delete_what = Some(value[0]),
            _ => {}
        }
    }
    control
}

/// Merge a chunk's keys over the upload in progress, keeping the earlier value
/// where the chunk repeats none.
fn merge_control(into: &mut Control, from: &Control) {
    if from.action.is_some() {
        into.action = from.action;
    }
    if from.id.is_some() {
        into.id = from.id;
    }
    if from.number.is_some() {
        into.number = from.number;
    }
    if from.placement_id.is_some() {
        into.placement_id = from.placement_id;
    }
    if from.format.is_some() {
        into.format = from.format;
    }
    if from.medium.is_some() {
        into.medium = from.medium;
    }
    if from.compression.is_some() {
        into.compression = from.compression;
    }
    if from.file_size.is_some() {
        into.file_size = from.file_size;
    }
    if from.file_offset.is_some() {
        into.file_offset = from.file_offset;
    }
    if from.unicode_placeholder.is_some() {
        into.unicode_placeholder = from.unicode_placeholder;
    }
    if from.quiet.is_some() {
        into.quiet = from.quiet;
    }
    if from.width.is_some() {
        into.width = from.width;
    }
    if from.height.is_some() {
        into.height = from.height;
    }
    if from.cols.is_some() {
        into.cols = from.cols;
    }
    if from.rows.is_some() {
        into.rows = from.rows;
    }
    if from.sx.is_some() {
        into.sx = from.sx;
    }
    if from.sy.is_some() {
        into.sy = from.sy;
    }
    if from.sw.is_some() {
        into.sw = from.sw;
    }
    if from.sh.is_some() {
        into.sh = from.sh;
    }
    if from.x_off.is_some() {
        into.x_off = from.x_off;
    }
    if from.y_off.is_some() {
        into.y_off = from.y_off;
    }
    if from.z.is_some() {
        into.z = from.z;
    }
    if from.cursor.is_some() {
        into.cursor = from.cursor;
    }
    if from.quiet.is_some() {
        into.quiet = from.quiet;
    }
}

/// Decode a PNG into straight RGBA (`decode_png`). Images over the size caps are
/// rejected before anything is allocated.
fn decode_png(data: &[u8]) -> Option<(Vec<u8>, i32, i32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info().clone();
    let width = i32::try_from(info.width).ok()?;
    let height = i32::try_from(info.height).ok()?;
    if width <= 0
        || height <= 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || u64::from(info.width) * u64::from(info.height) > MAX_IMAGE_PIXELS
    {
        return None;
    }
    let size = reader.output_buffer_size()?;
    // `info` describes the file's original colour type; after
    // `normalize_to_color8` the decoder may hand back a different one (indexed
    // expands to RGB, grayscale-with-alpha stays two samples). The conversion
    // below indexes by the samples actually written, not by the header's.
    let (output_type, _) = reader.output_color_type();
    let samples = output_type.samples();
    // `normalize_to_color8` leaves at most four eight-bit samples per pixel, so a
    // declared buffer larger than that allows is a malformed header asking for an
    // allocation the image cannot justify.
    if size > (width as usize) * (height as usize) * samples {
        return None;
    }
    let mut buf = vec![0u8; size];
    let frame = reader.next_frame(&mut buf).ok()?;
    // A decoder must not hand back more bytes than it was given room for; clamp
    // rather than trust it, since the loop below indexes without a check.
    let filled = frame.buffer_size().min(buf.len());
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for chunk in buf[..filled].chunks_exact(samples) {
        match samples {
            4 => pixels.extend_from_slice(chunk),
            3 => {
                pixels.extend_from_slice(chunk);
                pixels.push(0xff);
            }
            2 => {
                pixels.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            _ => {
                pixels.extend_from_slice(&[chunk[0], chunk[0], chunk[0], 0xff]);
            }
        }
    }
    pixels.truncate((width * height * 4) as usize);
    Some((pixels, width, height))
}

/// Read a `t=f`/`t=t` transfer file. The path comes from the program on the PTY,
/// so only a regular file inside the upload cap is read: a device or FIFO would
/// otherwise allocate without end or block the terminal forever.
fn read_transfer_file(
    path: &str,
    offset: Option<i64>,
    size: Option<i64>,
    delete_after: bool,
) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    // Refuse sensitive trees before opening: opening a file can itself have
    // side effects, and a symlink could point into one. `/dev/shm` stays
    // allowed because `t=t` temp files legitimately live there.
    fn sensitive(path: &std::path::Path) -> bool {
        let p = path.to_string_lossy();
        p == "/proc"
            || p.starts_with("/proc/")
            || p == "/sys"
            || p.starts_with("/sys/")
            || (p.starts_with("/dev/") && !p.starts_with("/dev/shm/"))
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if sensitive(&canonical) {
        return None;
    }
    let mut file = std::fs::File::open(&canonical).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_UPLOAD_BYTES as u64 {
        return None;
    }
    let offset = offset.unwrap_or(0);
    if offset < 0 {
        return None;
    }
    if file.seek(SeekFrom::Start(offset as u64)).is_err() {
        return None;
    }
    // `metadata` is advisory: the file may grow before or during the read, so
    // bound the read itself too.
    let cap = MAX_UPLOAD_BYTES as u64;
    let mut data = Vec::new();
    if let Some(size) = size {
        if size < 0 || size as u64 > cap {
            return None;
        }
        let size = size as u64;
        (&mut file).take(size).read_to_end(&mut data).ok()?;
        if data.len() as u64 != size {
            // The protocol requires one identical error when a file is smaller
            // than the client claimed.
            return None;
        }
    } else {
        (&mut file).take(cap + 1).read_to_end(&mut data).ok()?;
        if data.len() as u64 > cap {
            return None;
        }
    }
    if delete_after {
        // Only remove a file the protocol's own client put in a temporary
        // directory with the agreed marker in its path.
        let text = canonical.to_string_lossy();
        let temp = text.starts_with("/tmp/")
            || text.starts_with("/var/tmp/")
            || text.starts_with("/dev/shm/")
            || std::env::var_os("TMPDIR").is_some_and(|dir| {
                std::path::Path::new(&dir).is_absolute() && canonical.starts_with(dir)
            });
        if temp && text.contains("tty-graphics-protocol") {
            let _ = std::fs::remove_file(&canonical);
        }
    }
    Some(data)
}

/// Decode a raw `f=24`/`f=32` payload into straight RGBA (`raw_to_rgba`).
fn decode_raw(control: &Control, data: &[u8]) -> Option<(Vec<u8>, i32, i32)> {
    let width = control.width?;
    let height = control.height?;
    if width <= 0
        || height <= 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || u64::try_from(width).ok()? * u64::try_from(height).ok()? > MAX_IMAGE_PIXELS
    {
        return None;
    }
    let bpp = if control.format == Some(24) { 3 } else { 4 };
    let need = width as usize * height as usize * bpp;
    if data.len() < need {
        return None;
    }
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for chunk in data[..need].chunks_exact(bpp) {
        if bpp == 4 {
            pixels.extend_from_slice(chunk);
        } else {
            pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 0xff]);
        }
    }
    Some((pixels, width, height))
}

#[cfg(test)]
#[path = "kitty_gfx_tests.rs"]
mod tests;
