//! Per-frame scratch buffers, reused across frames so a steady stream of
//! frames allocates nothing.

use super::NOT_ON_SCREEN;
use crate::region::BoxI;

/// Reusable per-frame scratch the renderer writes into, hoisted out of [`super::render`]
/// so a steady stream of frames allocates nothing - foot keeps its damage region
/// and per-buffer dirty regions across frames rather than mallocing each one.
/// Owned by the windowing layer and passed in by `&mut`. [`super::render`] clears it and
/// refills it each call; the caller reads `damage` afterwards. What does carry
/// from one frame to the next is kept apart ([`super::PaintedCells`]).
/// Capacities are reclaimed to the grid on resize ([`RenderScratch::resize`]) so
/// idle memory tracks the window down as well as up, matching foot's
/// realloc-on-resize (no process-lifetime high-water mark).
#[derive(Default)]
pub struct RenderScratch {
    /// Device-pixel boxes painted this frame, for damage.
    pub damage: Vec<BoxI>,
    /// The ring read backwards: the screen row each row object is showing at,
    /// or [`NOT_ON_SCREEN`]. Rebuilt each frame (see [`super::render`]).
    pub screen_row: Vec<i32>,
}

impl RenderScratch {
    /// Reclaim/right-size the scratch to a `rows`x`cols` grid: release any
    /// high-water capacity left by a previously larger window and re-reserve a
    /// grid-derived baseline. Called from the resize path so idle memory follows
    /// the current window size, the way foot reallocates its size-dependent
    /// buffers on resize instead of keeping the largest-ever allocation.
    pub fn resize(&mut self, rows: i32, cols: i32) {
        debug_assert!(rows >= 1 && cols >= 1);
        let rows = rows as usize;
        let cols = cols as usize;
        // A row emits one rect per run of painted cells (at most one per
        // column); damage also carries the scroll-region rects (<= rows). These
        // are baselines - a pathological frame may still grow them, but the next
        // resize reclaims the excess.
        self.damage = Vec::with_capacity(rows + cols);
        // Exactly one entry per row object, so this one is a fit, not a baseline.
        self.screen_row = vec![NOT_ON_SCREEN; rows];
    }
}
