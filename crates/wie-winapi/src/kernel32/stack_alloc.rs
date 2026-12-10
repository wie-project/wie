//! Guest-VA allocator for per-thread stacks.
//!
//! # Why an allocator and not a cursor
//!
//! Every guest thread needs a stack, and a thread pool churns threads: create,
//! touch 6 MiB, exit, repeat. A monotone cursor over a fixed window therefore
//! ran out of window in exactly the processes WIE is built to run — Chromium
//! asks for 8 MiB stacks and recycles its pool for the life of the process —
//! and the VA (plus the host mapping behind it) was never handed back. This
//! module is the thing the cursor was standing in for: a first-fit allocator
//! over one VA window with coalescing on free, so a stack that exits returns
//! its range and the next thread gets it again.
//!
//! # Shape of one allocation
//!
//! ```text
//!   stack_base ────────► ┌──────────────────┐  exclusive top of the stack
//!                        │ stack (committed)│  the requested size, rounded up
//!   stack_limit ───────► ├──────────────────┤  to STACK_ALLOC_GRANULARITY
//!                        │ guard (reserved) │  STACK_GUARD_SIZE, never committed
//!   base ──────────────► └──────────────────┘  DeallocationStack = AllocationBase
//! ```
//!
//! The whole span is one `VirtualAlloc(MEM_RESERVE)`, so the range has a single
//! allocation base — `TEB.DeallocationStack`, and what `VirtualQuery` reports
//! as `AllocationBase` for every page of the stack. Only the stack part is
//! committed: an overflow runs off the bottom into reserved, unmapped pages and
//! faults as `InvalidMemoryAccess` instead of corrupting the stack below it.
//!
//! Releasing is a `MEM_RELEASE` of the whole span, which unmaps the arena and
//! hands its host memory back, and then an insert-and-coalesce here: a freed
//! stack is one free run again, and two freed neighbours are one bigger run.

use wie_cpu::guest_layout::{
    DEFAULT_THREAD_STACK_SIZE, STACK_ALLOC_GRANULARITY, STACK_GUARD_SIZE, STACK_WINDOW_BASE,
    STACK_WINDOW_SIZE,
};

/// One free run of guest VA inside the stack window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// First VA of the run (allocation-granularity aligned).
    base: u64,
    /// Length in bytes (a multiple of the granularity).
    len: u64,
}

impl Run {
    /// One past this run's last byte.
    fn end(self) -> u64 {
        self.base.saturating_add(self.len)
    }
}

/// A stack the allocator handed out, and the only thing the session needs to
/// give it back.
///
/// Copied into the [`crate::PendingSpawn`] of the thread that owns it, so the
/// host thread that runs the guest can release it on the way out without
/// naming the allocator, the TID, or the state lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackAllocation {
    /// Lowest VA of the span: the guard gap's first byte, and the value
    /// `TEB.DeallocationStack` carries.
    base: u64,
    /// Bytes of reserved-but-uncommitted VA below the stack.
    guard: u64,
    /// Bytes of committed stack above the guard.
    commit: u64,
}

impl StackAllocation {
    /// Lowest VA of the allocation — its `AllocationBase`, guard included.
    #[must_use]
    pub const fn base(self) -> u64 {
        self.base
    }

    /// Guest VA of `NT_TIB.StackLimit`: the low end of the committed stack.
    #[must_use]
    pub const fn stack_limit(self) -> u64 {
        self.base.saturating_add(self.guard)
    }

    /// Guest VA of `NT_TIB.StackBase`: one past the stack's top.
    #[must_use]
    pub const fn stack_top(self) -> u64 {
        self.stack_limit().saturating_add(self.commit)
    }

    /// Bytes the whole span occupies, guard included.
    #[must_use]
    pub const fn span(self) -> u64 {
        self.guard.saturating_add(self.commit)
    }

    /// Bytes of committed stack.
    #[must_use]
    pub const fn commit(self) -> u64 {
        self.commit
    }
}

/// First-fit allocator over [`STACK_WINDOW_BASE`]..[`STACK_WINDOW_END`].
///
/// Lives in `SyncState` behind the WinAPI lock: both ends of a thread's life
/// (`CreateThread`, and the host thread exiting) already hold it, so no extra
/// lock, and the run list is small — one run per live allocation plus the
/// coalesced holes.
#[derive(Debug, Clone)]
pub struct StackArena {
    /// Free runs, sorted by base and never touching (adjacent runs are merged
    /// on free, so two runs that meet would be one).
    free: Vec<Run>,
    /// Whether `free` has been seeded with the whole window. Lazy so that a
    /// session which never creates a thread touches nothing (and so `Default`
    /// is a valid empty arena).
    seeded: bool,
    /// The image's `SizeOfStackReserve`: what a `CreateThread` that passes 0
    /// gets, as on Windows.
    default_size: usize,
}

impl Default for StackArena {
    fn default() -> Self {
        Self {
            free: Vec::new(),
            seeded: false,
            default_size: DEFAULT_THREAD_STACK_SIZE,
        }
    }
}

impl StackArena {
    /// An arena handing out `default_size`-byte stacks for a request of 0.
    #[must_use]
    pub fn new(default_size: usize) -> Self {
        Self {
            default_size: if default_size == 0 {
                DEFAULT_THREAD_STACK_SIZE
            } else {
                default_size
            },
            ..Self::default()
        }
    }

    /// The size a `CreateThread(..., 0, ...)` stack gets.
    #[must_use]
    pub fn default_size(&self) -> usize {
        self.default_size
    }

    /// Set the size a `CreateThread(..., 0, ...)` stack gets — the image's
    /// `SizeOfStackReserve`, which the session reads once at start-up.
    ///
    /// Only affects allocations made after it, so it is safe to call at any
    /// point; the session calls it before the guest can create a thread.
    pub fn set_default_size(&mut self, bytes: u64) {
        let bytes = usize::try_from(bytes).unwrap_or(DEFAULT_THREAD_STACK_SIZE);
        if bytes != 0 {
            self.default_size = bytes;
        }
    }

    /// Commit the whole window to the arena on first use.
    fn seed(&mut self) {
        if self.seeded {
            return;
        }
        self.seeded = true;
        self.free.push(Run {
            base: STACK_WINDOW_BASE,
            len: STACK_WINDOW_SIZE,
        });
    }

    /// Bytes of committed stack a request of `requested` bytes implies.
    ///
    /// Windows reads `dwStackSize` differently depending on
    /// `STACK_SIZE_PARAM_IS_A_RESERVATION`:
    ///
    /// - with the flag, it is the whole reservation, and the stack never grows
    ///   past it;
    /// - without it, it is only the *initial commit* — the stack grows on
    ///   demand up to the image's `SizeOfStackReserve`.
    ///
    /// WIE has no grow-a-stack-on-fault path (a committed stack is the only
    /// thing a guest can touch), so a request without the flag is granted the
    /// ceiling it would eventually have reached: the larger of the request and
    /// the image default. That is the same decision the old slot scheme made
    /// implicitly by never growing; it is now stated, and it costs nothing
    /// because the pages are committed in the page map, not touched in the
    /// host's memory.
    fn commit_span(&self, requested: u64, is_reservation: bool) -> u64 {
        let default = u64::try_from(self.default_size).unwrap_or(STACK_ALLOC_GRANULARITY);
        let want = if requested == 0 { default } else { requested };
        let want = if is_reservation {
            want
        } else {
            want.max(default)
        };
        want.next_multiple_of(STACK_ALLOC_GRANULARITY)
    }

    /// Reserve a stack of `requested` bytes (0 = the session default), or
    /// `None` when the window cannot hold it.
    ///
    /// The span is the guard gap plus the committed stack; the caller maps it
    /// with `MEM_RESERVE` and commits the upper part.
    pub fn reserve(&mut self, requested: u64, is_reservation: bool) -> Option<StackAllocation> {
        // A guest can pass anything in `dwStackSize`; reject a request the
        // window cannot possibly satisfy before doing arithmetic on it, so the
        // rounding below cannot overflow.
        if requested > STACK_WINDOW_SIZE {
            return None;
        }
        let commit = self.commit_span(requested, is_reservation);
        let needed = STACK_GUARD_SIZE.checked_add(commit)?;
        if needed > STACK_WINDOW_SIZE {
            return None;
        }
        self.seed();
        // `release` coalesces, so the list has no two runs that could serve
        // together: one scan over sorted, maximal runs is first-fit.
        let index = self.free.iter().position(|run| run.len >= needed)?;
        let run = *self.free.get(index)?;
        if run.len == needed {
            let _ = self.free.remove(index);
        } else {
            let rest = Run {
                base: run.base.saturating_add(needed),
                len: run.len.saturating_sub(needed),
            };
            if let Some(slot) = self.free.get_mut(index) {
                *slot = rest;
            }
        }
        Some(StackAllocation {
            base: run.base,
            guard: STACK_GUARD_SIZE,
            commit,
        })
    }

    /// Return a stack's span to the window, merging it with its neighbours.
    pub fn release(&mut self, alloc: StackAllocation) {
        self.seed();
        let run = Run {
            base: alloc.base,
            len: alloc.span(),
        };
        // Insert keeping `free` sorted by base. A release of a range that is
        // already free (a double release) would break the invariant that runs
        // never overlap; `insert` refuses rather than corrupting the list.
        let at = self
            .free
            .iter()
            .position(|other| other.base > run.base)
            .unwrap_or(self.free.len());
        if at > 0
            && self
                .free
                .get(at - 1)
                .is_some_and(|prev| prev.end() > run.base)
        {
            tracing::error!(
                base = format_args!("{:#x}", run.base),
                "releasing a stack range that is already free"
            );
            return;
        }
        if self.free.get(at).is_some_and(|next| run.end() > next.base) {
            tracing::error!(
                base = format_args!("{:#x}", run.base),
                "releasing a stack range that overlaps a free run"
            );
            return;
        }
        self.free.insert(at, run);
        self.coalesce();
    }

    /// Merge every pair of adjacent runs, keeping the list sorted.
    fn coalesce(&mut self) {
        let mut merged: Vec<Run> = Vec::with_capacity(self.free.len());
        for run in self.free.drain(..) {
            match merged.last_mut() {
                Some(prev) if prev.end() == run.base => {
                    prev.len = prev.len.saturating_add(run.len);
                }
                _ => merged.push(run),
            }
        }
        self.free = merged;
    }

    /// Bytes of stack window not currently allocated.
    #[must_use]
    pub fn free_bytes(&self) -> u64 {
        self.free.iter().map(|run| run.len).sum()
    }

    /// Largest stack (guard included) the window could still hand out.
    #[must_use]
    pub fn largest_free_run(&self) -> u64 {
        self.free.iter().map(|run| run.len).max().unwrap_or(0)
    }

    /// Total bytes of the window.
    #[must_use]
    pub fn window_bytes(&self) -> u64 {
        STACK_WINDOW_SIZE
    }
}

/// Hand a thread's stack back to the window.
///
/// Called from the host thread that ran the guest, once that thread has left
/// guest code for good (see `wie-runtime`'s `worker_main`: it runs after the
/// last quantum, with the engine still alive so it can unmap, and before the
/// engine is dropped). Freeing there is safe because a guest stack has exactly
/// one user — its own thread — and that thread is the caller; nothing else ever
/// reads it, `TEB.StackBase`/`StackLimit` live in the TEB page rather than on
/// the stack, and a joiner waiting on the thread object reads the object, not
/// the stack.
///
/// # Errors
/// When the range cannot be released. The VA is then *not* returned to the
/// window: it stays owned by its reservation, because handing it out twice is
/// worse than stranding it.
pub fn release_thread_stack(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::state::WinApiState,
    stack: StackAllocation,
) -> anyhow::Result<()> {
    if let Err(error) = engine.virtual_free(stack.base(), 0, wie_cpu::MEM_RELEASE) {
        // A stack that cannot be unmapped leaks rather than being reused.
        return Err(anyhow::anyhow!(
            "failed to release the stack at {:#x}: {error}",
            stack.base()
        ));
    }
    state.kernel.sync.stacks.release(stack);
    Ok(())
}

/// Retire a worker thread: hand its stack back and drop its thread body.
///
/// Called from the worker's own host thread once it has left guest code for
/// good, and from the spawn-failure path for a thread that never started.
///
/// What is dropped: the saved CPU context, which nothing may restore once the
/// thread is gone. What stays: the waitable [`crate::KernelObject::Thread`] (a
/// joiner waits on it and `GetExitCodeThread` reads it) and the
/// [`crate::thread::ThreadState`] body (a joiner may still be inside a wait
/// that names this tid). Neither is a per-churn cost — a thread object is one
/// small struct and the handle table is what Windows keeps too.
///
/// # Errors
/// When the stack cannot be released; the body is dropped either way, since the
/// thread is gone regardless.
pub fn retire_worker(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::state::WinApiState,
    tid: u32,
    stack: Option<StackAllocation>,
) -> anyhow::Result<()> {
    let _context = state.kernel.sync.thread_cpu.remove(&tid);
    match stack {
        Some(stack) => release_thread_stack(engine, state, stack),
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    const EIGHT_MIB: u64 = 0x80_0000;

    /// A 0 request gets the image default, and the span is the guard plus that
    /// size — never smaller than the guest asked for, always granularity
    /// aligned.
    #[test]
    fn a_default_request_gets_the_image_reserve() {
        let mut arena = StackArena::new(0x20_0000);
        let stack = arena.reserve(0, false).expect("a default stack");
        assert_eq!(stack.commit(), 0x20_0000);
        assert_eq!(stack.stack_limit(), stack.base() + STACK_GUARD_SIZE);
        assert_eq!(
            stack.stack_top(),
            stack.base() + STACK_GUARD_SIZE + 0x20_0000
        );
        assert_eq!(stack.span(), STACK_GUARD_SIZE + 0x20_0000);
        assert_eq!(arena.default_size(), 0x20_0000);
    }

    /// An unaligned request is rounded UP to the allocation granularity, so the
    /// next allocation starts on a granularity boundary.
    #[test]
    fn an_unaligned_request_rounds_up_to_the_granularity() {
        let mut arena = StackArena::new(0x10_0000);
        let first = arena.reserve(0x1234, true).expect("a small stack");
        assert_eq!(first.commit(), STACK_ALLOC_GRANULARITY);
        let second = arena.reserve(0x1234, true).expect("another small stack");
        assert_eq!(
            second.base(),
            first.base() + first.span(),
            "the second stack starts right after the first"
        );
        assert!(second.stack_limit() > second.base(), "a guard gap is left");
    }

    /// Without `STACK_SIZE_PARAM_IS_A_RESERVATION` the request is an initial
    /// commit that Windows would grow up to the image reserve, so it is granted
    /// at least the reserve.
    #[test]
    fn a_growable_request_is_granted_the_image_reserve() {
        let mut arena = StackArena::new(0x10_0000);
        let small = arena.reserve(0x1000, false).expect("a growable stack");
        assert_eq!(small.commit(), 0x10_0000);
        let big = arena
            .reserve(EIGHT_MIB, false)
            .expect("a big growable stack");
        assert_eq!(big.commit(), EIGHT_MIB);
    }

    /// Every allocation is disjoint from every other one, and each keeps a
    /// guard gap below its committed range — that gap is what makes an
    /// overflow fault instead of landing in the neighbour.
    #[test]
    fn allocations_are_disjoint_and_guard_gapped() {
        let mut arena = StackArena::new(0x10_0000);
        let requests = [EIGHT_MIB, EIGHT_MIB, 0x10_0000, 0x1000, 0x30_0000];
        let mut taken: Vec<StackAllocation> = Vec::new();
        for size in requests {
            taken.push(arena.reserve(size, true).expect("stack"));
        }
        for (i, a) in taken.iter().enumerate() {
            // The guard gap is real VA that belongs to this allocation only.
            assert_eq!(a.stack_limit() - a.base(), STACK_GUARD_SIZE);
            assert_eq!(a.span(), STACK_GUARD_SIZE + a.commit());
            // A stack never commits anything inside its own guard gap.
            assert!(a.stack_limit() >= a.base() + STACK_GUARD_SIZE);
            for b in taken.iter().skip(i + 1) {
                let (a_lo, a_hi) = (a.base(), a.base() + a.span());
                let (b_lo, b_hi) = (b.base(), b.base() + b.span());
                assert!(a_hi <= b_lo || b_hi <= a_lo, "{a:?} overlaps {b:?}");
            }
        }
        // Consecutive stacks leave the guard gap between them: the lower one's
        // top never reaches the upper one's committed range.
        let mut sorted = taken.clone();
        sorted.sort_by_key(|stack| stack.base());
        for pair in sorted.windows(2) {
            let (lower, upper) = (pair[0], pair[1]);
            assert!(
                lower.stack_top() <= upper.base(),
                "stack {lower:?} runs into {upper:?}"
            );
        }
    }

    /// A freed stack's range is handed out again — that reuse is the whole
    /// point: a churning thread pool must not consume the window.
    #[test]
    fn a_freed_stack_is_reused_by_the_next_allocation() {
        let mut arena = StackArena::new(0x10_0000);
        let first = arena.reserve(EIGHT_MIB, true).expect("first");
        let second = arena.reserve(EIGHT_MIB, true).expect("second");
        assert_ne!(first.base(), second.base());
        arena.release(first);
        let third = arena.reserve(EIGHT_MIB, true).expect("third");
        assert_eq!(third, first, "the freed range is handed out again");
        assert_eq!(arena.free_bytes(), arena.window_bytes() - 2 * first.span());
    }

    /// Free neighbours coalesce, so a long-lived allocation that needs more
    /// than either hole can serve still fits once both are free.
    #[test]
    fn freed_neighbours_coalesce_into_one_run() {
        let mut arena = StackArena::new(0x10_0000);
        let a = arena.reserve(EIGHT_MIB, true).expect("a");
        let b = arena.reserve(EIGHT_MIB, true).expect("b");
        let c = arena.reserve(EIGHT_MIB, true).expect("c");
        arena.release(a);
        arena.release(c);
        // `b` still splits the free space: the hole below it and the hole above
        // it are each smaller than the whole window.
        assert!(arena.largest_free_run() < arena.window_bytes());
        arena.release(b);
        assert_eq!(
            arena.largest_free_run(),
            arena.window_bytes(),
            "every hole is one run again"
        );
        let big = arena.reserve(2 * EIGHT_MIB, true).expect("a wide stack");
        assert_eq!(big.base(), STACK_WINDOW_BASE);
    }

    /// The window is finite: a request the largest free run cannot hold is
    /// refused, and how much is left is answerable (the session turns that into
    /// `ERROR_NOT_ENOUGH_MEMORY`).
    #[test]
    fn an_exhausted_window_refuses_new_stacks() {
        let mut arena = StackArena::new(0x10_0000);
        let mut handed_out = Vec::new();
        // 253 × 8 MiB + guard fits in the 2 GiB window; the 254th does not.
        while let Some(stack) = arena.reserve(EIGHT_MIB, true) {
            handed_out.push(stack);
            assert!(
                handed_out.len() <= 254,
                "the window handed out more than it has: {}",
                handed_out.len()
            );
        }
        assert_eq!(handed_out.len(), 254);
        assert!(
            arena.free_bytes() < STACK_GUARD_SIZE + EIGHT_MIB,
            "the leftover {} still holds a whole stack",
            arena.free_bytes()
        );
        // A request bigger than the whole window is refused, not truncated.
        assert!(arena.reserve(STACK_WINDOW_SIZE + 1, true).is_none());
        // Freeing one gives exactly one 8 MiB stack's worth back.
        let freed = handed_out.pop().expect("one live stack");
        arena.release(freed);
        let again = arena.reserve(EIGHT_MIB, true).expect("the freed stack");
        assert_eq!(again, freed);
    }

    /// A request far outside the window (a guest can pass any `u64`) is refused
    /// rather than overflowing the rounding arithmetic.
    #[test]
    fn a_request_beyond_the_window_is_refused() {
        let mut arena = StackArena::new(0x10_0000);
        assert!(arena.reserve(u64::MAX, true).is_none());
        assert!(arena.reserve(u64::MAX & !0xfff, false).is_none());
        assert!(arena.reserve(STACK_WINDOW_SIZE, true).is_none());
        // The window is still intact: nothing was consumed by the refusals, and
        // the first valid request still lands at its base.
        let first = arena.reserve(0x10_0000, true).expect("a valid request");
        assert_eq!(first.base(), STACK_WINDOW_BASE);
        assert_eq!(arena.free_bytes(), arena.window_bytes() - first.span());
    }

    /// Releasing the same range twice is a bug in the caller, not a way to
    /// grow the window: the second release is refused.
    #[test]
    fn a_double_release_is_refused() {
        let mut arena = StackArena::new(0x10_0000);
        let stack = arena.reserve(EIGHT_MIB, true).expect("a stack");
        arena.release(stack);
        let after_one = arena.free_bytes();
        arena.release(stack);
        assert_eq!(arena.free_bytes(), after_one);
        assert_eq!(arena.free_bytes(), arena.window_bytes());
    }
}
