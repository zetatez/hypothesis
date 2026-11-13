// SPDX-License-Identifier: MIT

//! The render threads: foot's `term->render.workers`.
//!
//! foot paints the dirty rows of a frame on a pool of worker threads. Its
//! `grid_render` pushes each dirty row number onto `render.workers.queue`, posts
//! the `start` semaphore once per worker and then pushes one `-1` sentinel per
//! worker; each `render_worker_thread` pops rows, calls `render_row` with its
//! own pixman image over the same pixels (`buf->pix[my_id]`) and its own damage
//! region (`buf->dirty[my_id]`), and posts `done` when it reaches its sentinel.
//! `grid_render` waits for one `done` per worker, then unions the per-worker
//! damage regions into the frame's. With `workers.count == 0` it renders the
//! rows itself, in the same loop.
//!
//! This is that structure. What differs is first what Rust needs stated:
//!
//! * A row's paint gets the scanlines it owns (a [`Bands`] slice), not an image
//!   over the whole frame. Both rest on the same property - every draw is
//!   clipped to the cell box (`Surface::set_cell_clip`), so a row's ink stays
//!   inside its own rows - but here it is the type that carries it.
//! * foot's `sem_t start` / `sem_t done` are a condvar apiece on the queue's own
//!   mutex, std having no semaphore; [`Queue::to_join`] is `start`'s count. The
//!   `-1` sentinels are a count of workers still inside the frame
//!   ([`Queue::running`]) rather than entries in the queue itself.
//! * The rows, the frame, the painted-cell record and the frame state are
//!   borrowed, not global, so the pool holds them with their lifetimes erased
//!   for exactly as long as [`Frame::finish`] blocks. That is the one unsafe
//!   idea in this file; the [`Frame`] doc states it.
//! * foot's workers take three other things off that queue besides a row: `-1`
//!   ends a frame, `-2` ends the thread, and `-3` is the one job that is not a
//!   frame at all - the pre-applied frame damage, which a released buffer is
//!   brought up to date by while the main thread is back in its event loop. The
//!   first two are the counts above; the third is [`Task`], which is a job that
//!   knows how to run itself rather than a number the worker knows the meaning
//!   of, because a thread here has no terminal in hand to read the work off.
//!
//! And then two things it deliberately does not follow foot in. Both are
//! invisible in the pixels - the rows painted, what each paints and the
//! bookkeeping it writes are the same either way - and both were measured:
//!
//! * Who is woken, and who is waited for. foot posts `start` to every worker on
//!   every frame and waits there, which costs a frame of one dirty row more in
//!   wake-ups than in painting. A frame here posts one worker per row beyond the
//!   first and paints from the queue on the calling thread as well, so a one-row
//!   frame wakes nobody; and it waits out only the workers that took a row,
//!   taking back the slots the rest were woken for. See [`Frame::finish`] and
//!   [`Frame::join`] (port.rst: render-workers-wake-per-row).
//! * Where a glyph comes from. foot's cells all reach the one cache and take
//!   its lock; each thread here keeps what it has resolved in a
//!   [`GlyphView`], which is what lets a text frame scale at all past a handful
//!   of threads (port.rst: glyph-cache-per-thread).
//!
//! [`Surface::set_cell_clip`]: super::Surface::set_cell_clip

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use super::{FrameCtx, PaintedRow, paint_row};
use crate::font::GlyphView;
use crate::region::BoxI;
use crate::terminal::Row;

/// One row for a worker: which screen row it is, the row object it paints from
/// (whose cell bookkeeping the paint writes in place) and the scanlines of the
/// frame it owns.
///
/// foot hands its workers the row *number* alone and lets them resolve the row
/// through the ring and paint into a shared image; carrying the two borrows
/// instead is what makes "each row is painted by one worker, and paints only its
/// own rows" a fact the compiler checks rather than a convention.
pub(super) struct RowJob<'a> {
    pub row_no: i32,
    pub row: &'a mut Row,
    pub band: &'a mut [u8],
    /// The absolute y of `band`'s first scanline, which the paint rebases its
    /// writes onto. Carried rather than re-derived from `row_no` at the paint:
    /// the two derivations would have to agree down to the margin term, and a
    /// disagreement is invisible - the band is still the right length, so the
    /// row simply lands on another row's scanlines with its damage pointing at
    /// its own.
    pub y: i32,
    /// What each cell of the screen row was last painted from, which the paint
    /// reads and rewrites (see `PaintedCells`).
    pub painted: &'a mut PaintedRow,
    /// What the row's paint reads and no row's paint changes. foot's workers
    /// read it off `term`, which outlives every frame; here it rides with the
    /// row, which is what carries it across the thread boundary - a shared
    /// reference the compiler can check, rather than a pointer it cannot.
    pub ctx: &'a FrameCtx<'a>,
}

/// Work a render thread does outside a frame: foot's `-3` queue entry, whose
/// one user is the pre-applied frame damage that `render_buffer_release_callback`
/// posts (render.c).
///
/// foot's worker knows that job by heart, reading what it needs off `term`. A
/// thread here has no terminal to read it off - the same gap [`FrameCtx`] fills
/// for a row - so the job arrives knowing how to run itself. What it must not
/// do is reach back into whatever posted it: it runs while the main thread is
/// in its event loop, so the bookkeeping foot's worker finishes with
/// (`buf->age = 0`, `last_buf = buf`) is left to the poster, once it has waited
/// ([`Workers::wait_task`]).
pub trait Task: Send {
    /// Run the job, once, on a render thread with no lock held.
    fn run(self: Box<Self>);
}

/// Where the out-of-frame job is: foot's `preapplied_damage.buf`, which is the
/// job while one is waiting and NULL either side of that. Told apart here
/// because a job being run is not a job a thread can be handed.
enum TaskSlot {
    /// Nothing outstanding.
    Idle,
    /// Posted, waiting for a thread to take it.
    Queued(Box<dyn Task>),
    /// A thread is inside it.
    Running,
}

impl TaskSlot {
    /// Whether a thread is wanted for this slot, which is the wake-up condition
    /// it adds to the worker's wait.
    const fn is_queued(&self) -> bool {
        matches!(self, Self::Queued(_))
    }

    /// Whether the job is still to be run or is being run, which is what a wait
    /// on it has to outlast.
    const fn is_outstanding(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// The job if one is waiting, marking it as being run.
    fn take_queued(&mut self) -> Option<Box<dyn Task>> {
        match std::mem::replace(self, Self::Running) {
            Self::Queued(task) => Some(task),
            // Not a job after all: put back what was there.
            slot => {
                *self = slot;
                None
            }
        }
    }
}

/// A dirty row still waiting for its band ([`Frame::push`] takes these,
/// [`Frame::finish`] turns them into [`RowJob`]s).
struct Pending<'a> {
    row_no: i32,
    row: &'a mut Row,
}

/// The frame's rows, cut into the scanline band each one paints into.
///
/// The bands are disjoint, which is what lets the rows be painted at once. They
/// are cut in one forward pass, so [`Bands::take`] must be called with rows in
/// increasing order - which is why [`Frame::finish`] sorts.
struct Bands<'a> {
    /// The frame from `y` down; each `take` cuts off the front.
    rest: &'a mut [u8],
    /// The absolute y of `rest`'s first scanline.
    y: i32,
    /// Bytes per scanline.
    stride: usize,
}

impl<'a> Bands<'a> {
    fn new(buf: &'a mut [u8], width: i32) -> Self {
        Self {
            rest: buf,
            y: 0,
            stride: width as usize * 4,
        }
    }

    /// The `height` scanlines at absolute `y`. Rows must arrive in increasing
    /// order, and within the frame - which is `compute_layout`'s to guarantee,
    /// by never fitting a grid taller than the buffer it is painted into.
    fn take(&mut self, y: i32, height: i32) -> &'a mut [u8] {
        debug_assert!(y >= self.y && height > 0);
        // `split_off_mut` hands back the frame's own lifetime rather than a
        // reborrow of `self`, which is what lets the bands outlive this call and
        // be live all at once; it also hands out every byte at most once.
        //
        // Both splits fail loudly rather than assert in debug alone: a split past
        // the end leaves `rest` where it was, so a release build would go on to
        // hand this row a band it does not own.
        self.rest
            .split_off_mut(..(y - self.y) as usize * self.stride)
            .expect("band starts within the frame");
        self.y = y + height;
        self.rest
            .split_off_mut(..height as usize * self.stride)
            .expect("band ends within the frame")
    }
}

/// The render threads and the queue they take rows from: foot's
/// `term->render.workers`.
///
/// One pool serves the window for its lifetime, as foot's threads live from
/// `term_init` to `term_destroy`; a frame is [`Workers::frame`], and no two can
/// be in flight at once (it takes `&mut self`).
pub struct Workers {
    threads: Vec<JoinHandle<()>>,
    shared: Arc<Shared>,
    /// The list a frame collects its rows in, parked here between frames so a
    /// steady stream of them allocates nothing. A [`Frame`] takes it and hands
    /// it back, so what is here is always empty - and a frame that never hands
    /// it back leaves an empty `Vec` rather than one holding erased rows.
    pending: Vec<Pending<'static>>,
    /// The calling thread's glyph view, for the rows it paints itself. Each
    /// worker keeps its own; see [`GlyphView`].
    view: GlyphView,
    /// Whether a reclaim request is still outstanding on some worker, and so
    /// whether the next frame must wake the whole pool. A mirror of
    /// [`Queue::reclaim_todo`] being non-zero, kept here so the wake decision
    /// costs no lock. See [`Workers::reclaim`].
    announce: bool,
}

/// What the pool and its threads share.
struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when a frame wants workers, and on teardown. Paired with
    /// [`Queue::to_join`], the two are foot's `start` semaphore: the count is
    /// what `sem_post` raises and `sem_wait` takes.
    work: Condvar,
    /// Signalled by the last worker out of a frame: foot's `done`, which
    /// `grid_render` waits on once per worker.
    done: Condvar,
    /// Signalled by the worker that finishes the out-of-frame job: foot's
    /// `preapplied_damage.cond`, which `render_wait_for_preapply_damage` waits
    /// on. Its own condvar rather than `done`, as it is in foot, so a frame's
    /// wait and this one cannot wake each other.
    task_done: Condvar,
}

/// The queue proper, foot's `workers.lock` + `workers.queue` + `workers.buf`.
struct Queue {
    /// Rows not yet taken by a worker, each carrying the frame state its paint
    /// reads.
    jobs: VecDeque<RowJob<'static>>,
    /// Workers asked to join this frame that have not yet done so - foot's
    /// `start` semaphore's count, raised by a post and taken by a wait. A worker
    /// takes one to join, which is what makes a spurious or late wake-up
    /// harmless: it finds nothing to take and parks again.
    ///
    /// foot raises it once per worker on every frame. Here it is raised once per
    /// row beyond the first, so a frame never wakes more threads than it has
    /// work for - see [`Frame::finish`].
    to_join: usize,
    /// Workers that have joined this frame and not yet left it. foot pushes one
    /// `-1` sentinel per worker and counts `done` posts; counting here is the
    /// same bookkeeping without the sentinels in the queue.
    running: usize,
    /// Teardown, foot's `-2`.
    quit: bool,
    /// The out-of-frame job, foot's `workers.preapplied_damage.buf` and its
    /// `-3` queue entry rolled together. See [`TaskSlot`].
    task: TaskSlot,
    /// The reclaim request the pool is on ([`Workers::reclaim`]): a worker
    /// joining a frame whose number it has not seen lets its per-thread state go
    /// first. A number rather than a flag because a worker can take two of a
    /// frame's join slots and leave another without one, so the request has to
    /// outlive the frame that carried it.
    reclaim: u64,
    /// How many workers have yet to act on `reclaim`. Counted down by the
    /// workers themselves, because the join slots a frame hands out are *not* a
    /// thread apiece: one worker quick enough to drain the queue and come back
    /// can take slot after slot, leaving the threads the request was meant for
    /// parked. So the frames keep waking the whole pool until this reaches zero,
    /// which is what makes the reclaim reach a worker that a grid smaller than
    /// the pool would otherwise never wake again.
    reclaim_todo: usize,
    /// Where the workers merge what they painted, for the main thread to pick up
    /// once they are all out: foot unions `buf->dirty[i + 1]` into the frame's
    /// damage after its wait.
    damage: Vec<BoxI>,
    /// Whether any cell painted this frame carried the blink attribute (see
    /// `render`). foot arms the timer from `render_cell` on the worker thread
    /// itself.
    blink: bool,
}

impl Workers {
    /// A pool of `count` threads. foot starts its threads in `term_init`
    /// (`initialize_render_workers`) and they live until `term_destroy`.
    pub fn new(count: usize) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                to_join: 0,
                running: 0,
                quit: false,
                task: TaskSlot::Idle,
                reclaim: 0,
                reclaim_todo: 0,
                damage: Vec::new(),
                blink: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            task_done: Condvar::new(),
        });
        // foot names its threads `foot:render:<n>`; std truncates to what
        // `pthread_setname_np` takes (16 bytes including the NUL).
        //
        // A spawn that fails leaves the pool at the threads already started
        // rather than propagating. foot logs the `thrd_create` error and fails
        // `term_init` outright, which ST/RS cannot do as cheaply here - and does
        // not need to: a smaller pool paints the same pixels, and a pool of none
        // is foot's own `workers.count == 0` branch. What is *not* an option is
        // panicking, which would drop the handles of the threads already started
        // and leave them parked on a queue nothing will ever set `quit` on.
        // Unlikely in the first place (a hit RLIMIT_NPROC, or a container
        // pids.max, against a pool sized by `available_parallelism`).
        let threads: Vec<_> = (0..count)
            .map_while(|id| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("st-rs:render:{id}"))
                    .spawn(move || run_worker(&shared))
                    .ok()
            })
            .collect();
        Self {
            threads,
            shared,
            pending: Vec::new(),
            view: GlyphView::new(),
            announce: false,
        }
    }

    /// Whether a reclaim request is still outstanding on a worker, so the next
    /// frame wakes the whole pool again ([`Workers::reclaim`]).
    #[cfg(test)]
    pub(super) const fn reclaim_pending(&self) -> bool {
        self.announce
    }

    /// foot's `workers.count`. Zero paints every row on the calling thread,
    /// foot's `workers.count == 0` branches, and starts no threads at all - so
    /// it is also what says whether there is anywhere to post a [`Task`], which
    /// foot tests the same way (`render_buffer_release_callback`).
    pub fn count(&self) -> usize {
        self.threads.len()
    }

    /// Hand `task` to a render thread: foot's `-3` push and the `sem_post` that
    /// goes with it (`render_buffer_release_callback`).
    ///
    /// Posted between frames. foot asserts its queue is empty here, and the
    /// same holds for the same reason - the job runs while the main thread is
    /// back in its event loop, which is exactly where no frame is in flight -
    /// so the two never want the same thread. The caller must
    /// [`wait`](Workers::wait_task) before it touches anything the job was
    /// given, and tracks for itself whether it has yet made use of the result -
    /// the slot is empty again the moment the thread is out of the job.
    //
    // `&mut self` states the invariant the caller has to keep rather than the
    // access this needs: a `Frame` borrows the pool exclusively, so taking it
    // that way is what makes "between frames" a thing the compiler checks
    // instead of a rule in the doc above.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn post_task(&mut self, task: Box<dyn Task>) {
        // A pool of none would leave the job queued and the wait below hanging
        // on it. foot's caller tests `workers.count > 0` before posting, and so
        // does ST/RS's.
        debug_assert!(self.count() > 0, "no thread to run the job");
        {
            let q = &mut *lock(&self.shared.queue);
            debug_assert!(q.jobs.is_empty() && q.running == 0 && q.to_join == 0);
            debug_assert!(matches!(q.task, TaskSlot::Idle), "one job at a time");
            q.task = TaskSlot::Queued(task);
        }
        self.shared.work.notify_one();
    }

    /// Wait until no thread is inside the posted job: foot's
    /// `render_wait_for_preapply_damage`. A no-op when nothing is out, as
    /// foot's early-out on a NULL `preapplied_damage.buf` is.
    //
    // `&mut self` as `post_task` takes it, and for the same reason.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn wait_task(&mut self) {
        let shared = &self.shared;
        let mut q = lock(&shared.queue);
        while q.task.is_outstanding() {
            q = shared
                .task_done
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        // Nothing to read off the queue afterwards, unlike `Frame::join`: what
        // the job did it did to what it was given.
        drop(q);
    }

    /// Let the per-thread state go: the window or the font changed under the
    /// pool, so each worker's glyph view holds entries for a size that is no
    /// longer painted and its damage buffer is sized for a grid that is no
    /// longer shown. Each worker drops what it holds the next time it joins a
    /// frame, and the frames keep waking the whole pool until every one of them
    /// has - so a worker that a grid smaller than the pool would not wake again
    /// is reached too (see [`Queue::reclaim_todo`]).
    ///
    /// This is what [`RenderScratch::resize`] does for the frame-wide scratch -
    /// idle memory follows the current window rather than the largest ever - for
    /// the buffers that live on the threads instead, where the calling thread
    /// cannot reach them. Both kinds of state go at once, on a font change and a
    /// grid change alike: a glyph view survives a resize intact (nothing about
    /// the cell box moved), but re-filling one costs a probe per *distinct* key
    /// rather than per cell, and a resize is exactly where the pool's memory
    /// should stop describing the window that has gone.
    ///
    /// [`RenderScratch::resize`]: super::RenderScratch::resize
    pub fn reclaim(&mut self) {
        // This thread's own share of it, which needs no waking: the view it
        // paints from, and the list a frame's rows are collected in.
        self.view.clear();
        self.pending.shrink_to_fit();
        let q = &mut *lock(&self.shared.queue);
        q.reclaim += 1;
        q.reclaim_todo = self.threads.len();
        // The queue the rows go through and the buffer the workers merge their
        // damage into: both are empty between frames, so this hands back the
        // whole of what the largest frame so far needed.
        q.jobs.shrink_to_fit();
        q.damage.shrink_to_fit();
        self.announce = q.reclaim_todo > 0;
    }

    /// The pool the configuration asks for.
    ///
    /// foot's `workers.count` comes from `[main] workers=` in foot.ini,
    /// defaulting to `sysconf(_SC_NPROCESSORS_ONLN)` (`config.c`). ST/RS takes
    /// it from `render_workers` in `config/user.rs` and defaults the same way -
    /// `available_parallelism` is that call, minus the cgroup and affinity
    /// blindness foot's has.
    pub fn from_config() -> Self {
        let count = crate::defaults::resolve().render_workers.map_or_else(
            || std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            usize::from,
        );
        Self::new(count)
    }

    /// Start a frame. The rows pushed to it are painted when it finishes, into
    /// `buf` - the whole frame, `ctx.width` pixels wide.
    pub(super) fn frame<'w, 'a>(
        &'w mut self,
        ctx: &'a FrameCtx<'a>,
        buf: &'a mut [u8],
    ) -> Frame<'w, 'a> {
        let pending = std::mem::take(&mut self.pending);
        debug_assert!(pending.is_empty());
        Frame {
            workers: self,
            ctx,
            buf,
            pending,
            published: false,
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        // foot's `term_destroy` pushes one `-2` per worker and joins them.
        lock(&self.shared.queue).quit = true;
        self.shared.work.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// One frame's worth of rows, on their way to the workers.
///
/// # The lifetime erasure
///
/// The rows, the frame and the painted-cell record are borrowed from the
/// terminal, the shm buffer and the window, so they cannot be stored in a pool
/// that outlives them. They are held with their lifetimes erased for as
/// long as this value lives, which is sound because:
///
/// * `'a` outlives the `Frame` (it is in its type), so every row, the frame, the
///   record and the frame state are alive for as long as it is.
/// * [`Frame::finish`] returns only once the queue is empty and no worker can
///   reach it any more: the ones that joined the frame have left, and the join
///   slots the rest were woken for are gone, so a worker still on its way finds
///   nothing to take ([`Frame::join`]). No erased borrow outlives the call that
///   published it.
/// * That wait is [`Frame::join`], which [`Drop`] runs as well, so a frame
///   abandoned part-way - the calling thread paints rows itself, and a paint can
///   panic - still waits before the stack holding the rows and the frame state
///   unwinds. The wait itself cannot be skipped in turn: the mutex is taken
///   poison-tolerantly, and a worker aborts rather than unwinds.
/// * Rows collected but not yet published are held here rather than in the pool,
///   so the one thing that could outlive a frame that is leaked rather than
///   dropped holds nothing erased. Leaking is safe, so the argument above cannot
///   rest on the destructor for the rows the way it does for the wait - a
///   published frame is only ever the `self` inside [`Frame::finish`], which no
///   caller can get at to leak.
pub(super) struct Frame<'w, 'a> {
    workers: &'w mut Workers,
    ctx: &'a FrameCtx<'a>,
    /// The frame, cut into bands by `finish`.
    buf: &'a mut [u8],
    /// The dirty rows so far, with their lifetimes erased ([`Frame::push`]).
    /// Borrowed from the pool for the frame's lifetime and given back by `Drop`;
    /// see the erasure above for why it is not simply left there.
    pending: Vec<Pending<'static>>,
    /// Whether anything erased has reached the shared queue, and so whether
    /// [`Frame::join`] has a wait to do. Set before the first such write rather
    /// than after the last, so a panic in between is still joined.
    published: bool,
}

impl<'a> Frame<'_, 'a> {
    /// Add a dirty row - foot's `tll_push_back(term->render.workers.queue, r)`.
    pub(super) fn push(&mut self, row_no: i32, row: &'a mut Row) {
        // SAFETY: the erasure this type's doc vouches for. `row` lives for `'a`,
        // which outlives `self`, and the list it goes into is `self`'s own - so
        // nothing erased here is left anywhere that outlives the borrow.
        // `finish` moves these on to the shared queue, where the wait covers
        // them instead.
        let row: &'static mut Row = unsafe { std::mem::transmute(row) };
        self.pending.push(Pending { row_no, row });
    }

    /// Paint the rows against `painted`, the record of the screen's rows, and
    /// collect what they painted: their damage into `damage`, their blink
    /// attribute as the return value (see `render`).
    ///
    /// This is foot's `grid_render` from the row loop to the damage union - the
    /// waiting half of it, with `workers.count == 0` rendering here instead.
    pub(super) fn finish(mut self, damage: &mut Vec<BoxI>, painted: &'a mut [PaintedRow]) -> bool {
        let ctx = self.ctx;
        let height = ctx.font.metrics.cell_height;
        // Back into screen order: `render` walks the row objects, not the view,
        // so the rows arrive permuted by the ring, and the bands below are cut
        // in one forward pass. Cheap - a frame's dirty rows are few, and a full
        // repaint hands over an already-sorted list.
        self.pending.sort_unstable_by_key(|p| p.row_no);
        // Read before the rows below borrow the list.
        let row_count = self.pending.len();
        let count = self.workers.count();
        let mut bands = Bands::new(&mut *self.buf, ctx.width);
        // The record's rows, taken in the same forward pass: each row is handed
        // its own, so no two jobs share one.
        let mut painted = painted.iter_mut();
        let mut next_row = 0;
        let rows = self.pending.drain(..).map(|p| {
            let entries = painted
                .nth((p.row_no - next_row) as usize)
                .expect("a row on screen has its entries");
            next_row = p.row_no + 1;
            // The grid origin: foot offsets every cell by the window margins
            // (render.c `render_cell` adds `term->margins.left`/`top`). Derived
            // here, where the band is cut, and carried with the row from there.
            let y = ctx.margin_y + p.row_no * height;
            RowJob {
                row_no: p.row_no,
                band: bands.take(y, height),
                y,
                painted: entries,
                row: p.row,
                ctx,
            }
        });

        // Who paints. foot posts `start` to every worker on every frame and
        // waits there, painting nothing itself, which costs more in wake-ups
        // than in painting as soon as a frame is small - and a terminal's frames
        // are small. So wake one worker per row *beyond the first* and paint
        // from the same queue here as well: a one-row frame then wakes nobody,
        // and a full repaint has a painter per row up to the pool's size, this
        // thread included. The calling thread is idle in foot only because it
        // has nothing else to do with it
        // (port.rst: render-workers-wake-per-row).
        //
        // A frame carrying a new reclaim request is the exception: every worker
        // is woken, whatever the row count, so that one a small grid would not
        // wake again drops what it holds too (see `Workers::reclaim`).
        let announcing = self.workers.announce;
        let helpers = if announcing {
            count
        } else {
            count.min(row_count.saturating_sub(1))
        };
        if helpers == 0 {
            // Nothing worth waking for: paint the rows here, which is also
            // foot's `workers.count == 0` branch.
            let mut blink = false;
            let view = &mut self.workers.view;
            for job in rows {
                blink |= paint_row(ctx, job, view, damage);
            }
            return blink;
        }

        let shared = &self.workers.shared;
        {
            let q = &mut *lock(&shared.queue);
            debug_assert!(q.jobs.is_empty() && q.running == 0 && q.to_join == 0);
            // Set before the first erased row goes in, so a panic anywhere from
            // here to the end of `finish` is still joined (see the type's doc).
            self.published = true;
            // SAFETY: the erasure this type's doc vouches for, for all a job
            // borrows alike: its row, its band of the frame, its row of the
            // painted-cell record and the frame state. Each outlives the wait
            // below, which is the only stretch in which a worker can reach them.
            q.jobs.extend(
                rows.map(|job| unsafe { std::mem::transmute::<RowJob<'_>, RowJob<'static>>(job) }),
            );
            q.to_join = helpers;
            q.running = helpers;
        }
        // One wake per slot asked for, foot's `sem_post(&start)` per worker;
        // `notify_all` is the same wake in one call where every worker is
        // wanted.
        //
        // A wake that finds a worker already awake is not lost: a worker re-reads
        // `to_join` under the lock before parking, so what it joins on is the
        // count, not the signal. The reverse is why the frame waits on a count
        // too: a worker quick enough to drain the queue and come back can take a
        // second slot, leaving one that was woken to find nothing and park. The
        // frame still completes - joins are counted, not threads - it just runs
        // on fewer painters than it asked for, which foot's `sem_wait` is no
        // more able to prevent.
        if helpers == count {
            shared.work.notify_all();
        } else {
            for _ in 0..helpers {
                shared.work.notify_one();
            }
        }

        // Paint here too, from the same queue: the row a worker has not taken
        // yet is one this thread can be painting meanwhile. Scoped, so the
        // borrows it holds are done with before the join below.
        let blink = {
            let Workers { shared, view, .. } = &mut *self.workers;
            paint_queue(shared, view, damage)
        };

        // Then wait for the workers still in the frame - only those, unless
        // this frame is out to reach the whole pool.
        self.join(!announcing);

        let q = &mut *lock(&self.workers.shared.queue);
        // The per-worker damage, merged: foot's
        // `pixman_region32_union(&damage, &damage, &buf->dirty[i + 1])`. Boxes
        // arrive grouped by worker rather than in row order, which `coalesce_rects`
        // (the region pass every frame's damage goes through) does not care about.
        damage.append(&mut q.damage);
        // Whether a reclaim request is still outstanding, read where the lock is
        // already held. A frame that wakes nobody never gets here, which is what
        // keeps the request alive for the next one to carry.
        self.workers.announce = q.reclaim_todo > 0;
        blink | std::mem::take(&mut q.blink)
    }

    /// Wait until no worker is inside the frame any more: foot's
    /// `sem_wait(&done)` once per worker.
    ///
    /// What they painted is left in the queue for [`Frame::finish`] to pick up;
    /// this is the wait alone, so that [`Drop`] can share it. Idempotent, and a
    /// no-op for a frame that published nothing.
    ///
    /// `take_back_slots` drops the join slots no worker has claimed, so that the
    /// wait covers the workers that did join and no others. [`Frame::finish`]
    /// reaches here with the queue drained by the painters that did claim one,
    /// this thread among them, so a slot still outstanding belongs to a worker
    /// that has not woken yet - and there is nothing left for it to paint.
    /// Waiting for it to wake, take the slot and find the queue empty is a
    /// scheduler round-trip for no work, and the frame is not out until the last
    /// of them has made it. That is what a small frame spends nearly all of
    /// itself on: a two-row frame that repaints a handful of cells went
    /// ~24 -> ~2.5 us in my tests, whatever the pool size.
    /// A worker that reaches the lock afterwards finds no slot and parks, as it
    /// does for any wake-up it is too late for.
    ///
    /// False for a frame announcing a reclaim, which is woken pool-wide *to*
    /// reach every worker: taking the slots back would leave the request
    /// undelivered on most of them, and an undelivered request is what has every
    /// frame after it waking the whole pool again (see [`Workers::reclaim`]).
    fn join(&mut self, take_back_slots: bool) {
        if !self.published {
            return;
        }
        self.published = false;
        let shared = &self.workers.shared;
        let mut q = lock(&shared.queue);
        if take_back_slots {
            // The caller drained the queue, which is what leaves a slot nobody
            // took worth nothing. Taking one back with rows still queued would
            // leave those rows unpainted, and the clear below would drop them
            // without a trace.
            debug_assert!(
                q.jobs.is_empty(),
                "the queue is drained before the slots are taken back"
            );
            // `running` is the workers still inside the frame and `to_join` the
            // slots not yet taken, so the difference is the workers that took
            // one and have not left: exactly what is left to wait for. Never
            // negative - a worker takes its slot before it leaves.
            q.running -= q.to_join;
            q.to_join = 0;
        }
        while q.running > 0 {
            q = shared
                .done
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        // Rows a panic left unpainted: dropping them releases the erased borrows
        // - to the rows, the frame and the frame state alike - while what they
        // point at is still alive. Nothing may reach any of it once this
        // returns.
        q.jobs.clear();
    }
}

impl Drop for Frame<'_, '_> {
    fn drop(&mut self) {
        // Rows collected but never published: dropping them is all there is to
        // do for those. The list itself goes back to the pool, for the next
        // frame's rows to be collected in.
        self.pending.clear();
        self.workers.pending = std::mem::take(&mut self.pending);
        // Rows that did reach a worker: a panic on the calling thread - which
        // paints rows too, and a paint can panic - would otherwise unwind past
        // the wait in `finish`, leaving workers painting into a frame, and
        // reading a `FrameCtx`, that go away with the stack. So wait here too.
        //
        // Every slot waited out rather than taken back: the queue may still hold
        // rows a worker is wanted for, this thread having stopped painting them.
        self.join(false);
        if std::thread::panicking() {
            // Leave the queue as a frame expects to find it. Only reached while
            // unwinding, where another frame is unlikely to come.
            let q = &mut *lock(&self.workers.shared.queue);
            q.damage.clear();
            q.blink = false;
        }
    }
}

/// Paint rows from the queue until it runs dry, on whichever thread calls: a
/// worker, or the one inside [`Frame::finish`], which is a painter too. Returns
/// whether any cell painted here carried the blink attribute.
fn paint_queue(shared: &Shared, view: &mut GlyphView, damage: &mut Vec<BoxI>) -> bool {
    let mut blink = false;
    loop {
        // The guard has to die before the paint: holding it across a row - which
        // is what a `while let` over `pop_front` would do - would leave every
        // other painter waiting on the queue for the length of a row.
        let job = lock(&shared.queue).jobs.pop_front();
        let Some(job) = job else {
            return blink;
        };
        blink |= paint_row(job.ctx, job, view, damage);
    }
}

/// A worker thread: foot's `render_worker_thread`.
fn run_worker(shared: &Shared) {
    // A worker's panic must not unwind out of here. The main thread is inside
    // `Frame::finish` waiting for this thread to leave the frame, and a thread
    // that dies never does - a hang in place of a crash. foot cannot get here (a
    // C crash takes the process with it), so take that outcome: the default hook
    // has already printed the panic, so abort.
    struct AbortOnPanic;
    impl Drop for AbortOnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                std::process::abort();
            }
        }
    }
    let _abort = AbortOnPanic;

    // Every signal blocked on the worker, foot's `sigfillset` +
    // `pthread_sigmask(SIG_SETMASK, ..)` at the head of `render_worker_thread`:
    // a process-directed signal is then delivered to the main thread, which is
    // where the event loop that would act on it runs. ST/RS installs no handler
    // of its own today, so this only decides which thread a default-disposition
    // signal interrupts - but it is what makes the answer "the main one" for
    // whatever handler is added next.
    //
    // SAFETY: `mask` is a fresh `sigset_t` filled by `sigfillset`, and the call
    // reaches no further than this thread.
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&raw mut mask);
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const mask, std::ptr::null_mut());
    }

    // This worker's damage, foot's `buf->dirty[my_id]`: filled while it paints,
    // merged into the frame's when it leaves. Kept across frames for its
    // capacity, as the main thread keeps the frame's.
    let mut damage = Vec::new();
    // And its view of the font's glyph caches, which is what keeps a painted
    // cell off the font's lock (see `GlyphView`). Per worker, as foot's pixman
    // image and damage region are.
    let mut view = GlyphView::new();
    // The reclaim request this thread has acted on (`Workers::reclaim`).
    let mut seen_reclaim = 0;
    loop {
        let mut q = lock(&shared.queue);
        while !q.quit && q.to_join == 0 && !q.task.is_queued() {
            q = shared
                .work
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if q.quit {
            // A job still queued at teardown is dropped with the queue, never
            // run. Nothing is waiting on it: the pool is being dropped, so its
            // owner is gone too.
            return;
        }
        // The out-of-frame job before the frame, foot's worker popping one
        // queue entry per pass. The two cannot both be here in any case: a job
        // is posted only between frames (see `Workers::post_task`).
        if let Some(task) = q.task.take_queued() {
            drop(q);
            // `run` takes the job by value, so what it held goes back here: off
            // the main thread, and outside the lock the waiter needs to see the
            // slot empty.
            task.run();
            lock(&shared.queue).task = TaskSlot::Idle;
            shared.task_done.notify_one();
            continue;
        }
        // Join the frame, foot's `sem_wait(&start)`. A frame asks for as many
        // workers as it has rows to spare (`Frame::finish`), so a worker that
        // wakes to find the count already taken - by a thread the last frame
        // woke and that has not parked again - simply parks.
        q.to_join -= 1;
        // The window or the font changed under the pool: what this thread holds
        // is sized for the old one (`Workers::reclaim`). Acknowledged under the
        // lock, since that is what the pool counts; acted on below without it,
        // because dropping a view is a free() per glyph it was the last owner of
        // and this is the one mutex every painter takes once per row.
        let reclaim = q.reclaim != seen_reclaim;
        if reclaim {
            seen_reclaim = q.reclaim;
            debug_assert!(q.reclaim_todo > 0);
            q.reclaim_todo -= 1;
        }
        // Take rows until the queue runs dry - foot's worker loop, whose `-1`
        // sentinel this exit stands in for.
        drop(q);
        if reclaim {
            view.clear();
            damage.shrink_to_fit();
        }
        let blink = paint_queue(shared, &mut view, &mut damage);
        q = lock(&shared.queue);

        // Out of the frame: hand back what was painted and let the main thread
        // know (foot: `sem_post(done)`).
        q.damage.append(&mut damage);
        q.blink |= blink;
        q.running -= 1;
        if q.running == 0 {
            drop(q);
            shared.done.notify_one();
        }
    }
}

/// The queue, poison-tolerantly: a worker aborts rather than unwinds, so a
/// poisoned queue can only come from a panic on the main thread, in which case
/// the frame's state is being torn down anyway and the lock still guards it.
fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
