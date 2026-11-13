// SPDX-License-Identifier: MIT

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
//! Deliberately not implemented:
//!
//! - `o=z` compression (`i=32`): raw payloads are taken as sent.
//! - Shared-memory transmission (`t=s`, `i=33`).
//! - Unicode placeholder placements (`U=1`): they need a per-cell image
//!   attribute (`ATTR_IMAGE` + `U+10EEEE` in the fork), which [`Cell`] has no
//!   room for.
//!
//! The first two are what the `a=q` capability query asks about, so they answer
//! `ENOTSUP` rather than claiming support a client would then rely on.
//! Placeholders are a placement mode, not a query, so no reply mentions them.
//!
//! [`Cell`]: super::Cell

use std::fmt::Write as _;

use super::Coord;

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

/// The parsed `key=value` control string of one APC command.
#[derive(Debug, Clone, Default)]
struct Control {
    action: Option<u8>,
    id: Option<u32>,
    placement_id: Option<u32>,
    format: Option<i32>,
    medium: Option<u8>,
    width: Option<i32>,
    height: Option<i32>,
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
        had_placements
    }

    /// Drop every image and placement (RIS, the fork's `gfx_reset`).
    pub fn reset(&mut self) {
        self.placements.clear();
        self.images.clear();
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
        let before = self.placements.len();
        self.placements.retain(|p| p.screen != screen);
        before != self.placements.len()
    }

    /// Handle one APC payload. `payload` starts with the `G` that introduces a
    /// kitty graphics command. Returns `None` when it is not one, so the caller
    /// can keep ignoring other APC strings.
    pub fn apc(&mut self, payload: &[u8], screen: Screen, cursor: Coord) -> Option<Outcome> {
        let (control, data) = parse_apc(payload)?;
        let mut outcome = Outcome::default();

        // Immediate commands: queries, and the no-op action/frame forms.
        if let Some(action) = control.action {
            match action {
                b'q' => {
                    // Answer honestly: `i=32` (compression) and `i=33` (shared
                    // memory) are not implemented, so neither may claim `OK`.
                    let ok = !matches!(control.id, Some(32 | 33));
                    self.reply(&control, if ok { "OK" } else { "ENOTSUP" });
                    return Some(outcome);
                }
                b'a' | b'f' => return Some(outcome),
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

        // A chunk continuation may carry no control keys at all.
        if control.action.is_none() && self.upload.is_none() {
            return Some(outcome);
        }

        // Merge the new keys into the pending upload, keeping earlier ones where
        // this chunk repeats none (the fork's field-by-field merge).
        let upload = self.upload.get_or_insert_with(Upload::default);
        merge_control(&mut upload.control, &control);
        if upload.text.len() + data.len() > MAX_UPLOAD_BYTES {
            self.reply(&control, "ETOOBIG");
            self.upload = None;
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
    pub fn draw(
        &mut self,
        buf: &mut [u8],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
        screen: Screen,
    ) {
        // z-order, stable so equal z keep their placement order (the fork sorts
        // its array the same way with a comparator on z alone).
        let mut order: Vec<usize> = (0..self.placements.len())
            .filter(|&i| self.placements[i].screen == screen)
            .collect();
        order.sort_by_key(|&i| self.placements[i].z);
        if order.is_empty() {
            return;
        }
        let mut scaled_bytes = 0usize;
        let (cell_width, cell_height) = (self.cell_width, self.cell_height);
        for index in order {
            let p = self.placements[index].clone();
            let Some(image) = self.images.iter().find(|im| im.id == p.image_id) else {
                continue;
            };
            let (source, dest_w, dest_h, pad_x, pad_y) =
                placement_geometry(&p, image, cell_width, cell_height);
            // The scale buffer is `dest_w * dest_h * 4` bytes: a placement sized in
            // cells makes `dest` remote-controlled, so bound what one may allocate.
            if i64::from(dest_w) * i64::from(dest_h) > MAX_IMAGE_PIXELS as i64 {
                continue;
            }
            let bytes = (dest_w as usize) * (dest_h as usize) * 4;
            if scaled_bytes + bytes > MAX_SCALED_BYTES {
                continue;
            }
            scaled_bytes += bytes;
            let x0 = margin_x + p.col * cell_width + p.x_off + pad_x;
            let y0 = margin_y + p.row * cell_height + p.y_off + pad_y;
            // Rebuild the scaled copy only when what it was made from changed:
            // a repaint of the same screen must not rescale every frame.
            let stale = self.placements[index].scaled.width != dest_w
                || self.placements[index].scaled.height != dest_h
                || self.placements[index].scaled.generation != image.generation;
            if stale {
                self.placements[index].scaled = scale_rgba(
                    &image.pixels,
                    image.width,
                    source,
                    dest_w,
                    dest_h,
                    image.generation,
                );
            }
            let scaled = &self.placements[index].scaled;
            blit(buf, width, height, x0, y0, scaled);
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
        let cw = self.cell_width;
        let ch = self.cell_height;
        p.span_cols = ((p.x_off + pad_x + dest_w + cw - 1) / cw).max(1);
        p.span_rows = ((p.y_off + pad_y + dest_h + ch - 1) / ch).max(1);
    }

    fn reply(&mut self, control: &Control, message: &str) {
        let quiet = control.quiet.unwrap_or(0);
        if quiet >= 2 || (quiet == 1 && message == "OK") {
            return;
        }
        let mut out = String::from("\x1b_G");
        if let Some(id) = control.id {
            let _ = write!(out, "i={id}");
            if let Some(pid) = control.placement_id {
                let _ = write!(out, ",p={pid}");
            }
        } else if let Some(pid) = control.placement_id {
            let _ = write!(out, "p={pid}");
        }
        let _ = write!(out, ";{message}\x1b\\");
        self.pending_reply.extend_from_slice(out.as_bytes());
    }

    fn store_image(&mut self, id: u32, pixels: Vec<u8>, width: i32, height: i32) -> bool {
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
        self.remove_image_data(id);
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
        self.remove_image_data(id);
    }

    fn image_used(&self, id: u32) -> bool {
        self.placements.iter().any(|p| p.image_id == id)
    }

    fn add_placement(&mut self, control: &Control, screen: Screen, cursor: Coord) -> bool {
        let Some(image_id) = control.id else {
            return false;
        };
        if !self.images.iter().any(|im| im.id == image_id) {
            return false;
        }
        let placement_id = control.placement_id.unwrap_or(0);
        // A placement is identified by (image id, placement id); re-placing it
        // replaces the old geometry in place.
        if let Some(i) = self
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
            if let Some(id) = control.id {
                self.remove_image(id);
                return true;
            }
            let before = self.placements.len();
            self.placements.retain(|p| p.screen != screen);
            return changed || before != self.placements.len();
        };
        // Uppercase forms additionally drop the images left unused.
        let upper = raw.is_ascii_uppercase();
        let op = raw.to_ascii_lowercase();
        let before = self.placements.len();
        match op {
            b'a' => self.placements.retain(|p| p.screen != screen),
            b'i' => self.placements.retain(|p| {
                let hit = p.screen == screen
                    && control.id.is_none_or(|id| p.image_id == id)
                    && control.placement_id.is_none_or(|pid| p.placement_id == pid);
                !hit
            }),
            b'r' => {
                let lo = control.sx.unwrap_or(0).max(0) as u32;
                let hi = control.sy.map_or(u32::MAX, |sy| sy.max(0) as u32);
                self.placements
                    .retain(|p| !(p.screen == screen && (lo..=hi).contains(&p.image_id)));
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
            _ => {}
        }
        changed |= before != self.placements.len();
        if upper {
            if op == b'i'
                && let Some(id) = control.id
            {
                self.remove_image(id);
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
            let Some(id) = control.id else {
                self.reply(control, "ENOIMG");
                return;
            };
            if !self.images.iter().any(|im| im.id == id) {
                self.reply(control, "ENOIMG");
            } else if self.add_placement(control, screen, cursor) {
                self.reply(control, "OK");
                self.advance_cursor(control, id, outcome);
            } else {
                self.reply(control, "EPLACE");
            }
            return;
        }
        if action != b't' && action != b'T' {
            return;
        }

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

        // `t=f`/`t=t` carry a path whose contents replace the payload.
        let decoded = base64::decode(&upload.text);
        let Some(mut data) = decoded else {
            self.reply(control, "EDECODE");
            return;
        };
        if matches!(control.medium, Some(b'f' | b't')) {
            let path = String::from_utf8_lossy(&data).into_owned();
            let Some(contents) = read_transfer_file(&path) else {
                self.reply(control, "ENOFILE");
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
            self.reply(control, "EDECODE");
            return;
        };
        if !self.store_image(id, pixels, width, height) {
            self.reply(control, "EDECODE");
            return;
        }
        let mut ok = true;
        if action == b'T' {
            let mut place = control.clone();
            place.id = Some(id);
            ok = self.add_placement(&place, screen, cursor);
            if ok {
                self.advance_cursor(control, id, outcome);
            }
        }
        self.reply(control, if ok { "OK" } else { "EPLACE" });
    }

    /// Move the cursor past a placement unless the client asked it not to
    /// (`placement_cursor_moved`).
    fn advance_cursor(&self, control: &Control, image_id: u32, outcome: &mut Outcome) {
        outcome.dirty = true;
        if control.cursor == Some(1) {
            return;
        }
        let pid = control.placement_id.unwrap_or(0);
        let Some(p) = self
            .placements
            .iter()
            .find(|p| p.image_id == image_id && p.placement_id == pid)
        else {
            return;
        };
        outcome.moved = Some(Coord {
            col: p.col + p.span_cols,
            row: p.row + p.span_rows,
        });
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
    pub(crate) fn draw_graphics(
        &mut self,
        buf: &mut [u8],
        width: i32,
        height: i32,
        margin_x: i32,
        margin_y: i32,
    ) {
        self.gfx.draw(
            buf,
            width,
            height,
            margin_x,
            margin_y,
            Screen::of(self.alt_screen),
        );
    }
}

/// The source rectangle and destination size of a placement (`placement_dims`).
fn placement_geometry(
    p: &Placement,
    image: &Image,
    cell_width: i32,
    cell_height: i32,
) -> ((i32, i32, i32, i32), i32, i32, i32, i32) {
    let mut sx = p.sx.clamp(0, image.width);
    let mut sy = p.sy.clamp(0, image.height);
    let mut sw = if p.sw > 0 { p.sw } else { image.width - sx }.max(1);
    let mut sh = if p.sh > 0 { p.sh } else { image.height - sy }.max(1);
    if sx + sw > image.width {
        sw = (image.width - sx).max(1);
    }
    if sy + sh > image.height {
        sh = (image.height - sy).max(1);
    }
    if sx + sw > image.width {
        sx = 0;
    }
    if sy + sh > image.height {
        sy = 0;
    }

    let (mut dw, mut dh, mut pad_x, mut pad_y) = (sw, sh, 0, 0);
    if p.cols > 0 && p.rows > 0 {
        let rw = p.cols * cell_width;
        let rh = p.rows * cell_height;
        let scale = f64::from(rw) / f64::from(sw);
        let scale = (f64::from(rh) / f64::from(sh)).min(scale);
        dw = (f64::from(sw) * scale + 0.5) as i32;
        dh = (f64::from(sh) * scale + 0.5) as i32;
        dw = dw.min(rw);
        dh = dh.min(rh);
        pad_x = (rw - dw) / 2;
        pad_y = (rh - dh) / 2;
    } else if p.cols > 0 {
        dw = p.cols * cell_width;
        dh = (f64::from(sh) * f64::from(dw) / f64::from(sw) + 0.5) as i32;
    } else if p.rows > 0 {
        dh = p.rows * cell_height;
        dw = (f64::from(sw) * f64::from(dh) / f64::from(sh) + 0.5) as i32;
    }
    ((sx, sy, sw, sh), dw.max(1), dh.max(1), pad_x, pad_y)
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
            let index = ((y * dest_w + x) * 4) as usize;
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
fn blit(buf: &mut [u8], width: i32, height: i32, x0: i32, y0: i32, scaled: &Scaled) {
    for row in 0..scaled.height {
        let y = y0 + row;
        if y < 0 || y >= height {
            continue;
        }
        for col in 0..scaled.width {
            let x = x0 + col;
            if x < 0 || x >= width {
                continue;
            }
            let src = ((row * scaled.width + col) * 4) as usize;
            let alpha = u32::from(scaled.pixels[src + 3]);
            if alpha == 0 {
                continue;
            }
            let dst = ((y * width + x) * 4) as usize;
            if alpha == 0xff {
                buf[dst] = scaled.pixels[src + 2];
                buf[dst + 1] = scaled.pixels[src + 1];
                buf[dst + 2] = scaled.pixels[src];
                buf[dst + 3] = 0xff;
                continue;
            }
            for (channel, offset) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let s = u32::from(scaled.pixels[src + offset]);
                let d = u32::from(buf[dst + channel]);
                buf[dst + channel] = ((s * alpha + d * (255 - alpha)) / 255) as u8;
            }
            buf[dst + 3] = 0xff;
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
        match key {
            b"a" => control.action = Some(value[0]),
            b"i" => control.id = number(value).and_then(|n| u32::try_from(n).ok()),
            b"p" => control.placement_id = number(value).and_then(|n| u32::try_from(n).ok()),
            b"f" => control.format = number(value),
            b"t" => control.medium = Some(value[0]),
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
    if from.placement_id.is_some() {
        into.placement_id = from.placement_id;
    }
    if from.format.is_some() {
        into.format = from.format;
    }
    if from.medium.is_some() {
        into.medium = from.medium;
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
    let samples = info.color_type.samples();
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
fn read_transfer_file(path: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_UPLOAD_BYTES as u64 {
        return None;
    }
    // `metadata` is advisory: the file may grow before or during the read, so
    // bound the read itself too.
    let mut data = Vec::new();
    file.take(MAX_UPLOAD_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= MAX_UPLOAD_BYTES).then_some(data)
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
