//! The process's one Hypervisor.framework VM, and the guest-physical span each
//! session gets inside it.
//!
//! # Why one VM for the whole process
//!
//! Hypervisor.framework allows exactly one VM per host process: a second
//! `hv_vm_create` fails with `HV_BUSY` (`0xfae94002`) whatever the caller does.
//! WIE spawns guest child processes *in process*
//! (`crates/wie-runtime/src/session/child_spawn.rs`), so a child's
//! `RuntimeSession` used to open a machine of its own, fail, and silently fall
//! back to the iced interpreter — a Chromium GPU process then takes seconds to
//! boot instead of milliseconds. [`machine`] therefore creates the VM once and
//! hands the same [`Machine`] to every session after it.
//!
//! # How the sessions share it
//!
//! What a session needs of its own is *where* in the VM's intermediate-physical
//! (IPA) space its memory lives, not a VM. So each session draws a span from
//! [`IpaAllocator`] and every guest-physical address it maps is
//! `span + offset` ([`hv::VmShared`] carries the base):
//!
//! - the guest arena at offset 0, the translator's half (vectors, per-vCPU
//!   lookup tables, shadow stacks, code caches, stage-1 tables) at
//!   [`hv::MEM_SIZE`], the image window at [`hv::IMAGE_IPA`] — the same layout
//!   inside every span, so one set of offsets serves them all;
//! - the **first** session keeps span 0. A process with no children therefore
//!   maps exactly what it mapped before this module existed, at the same
//!   addresses, and pays nothing for the abstraction;
//! - a later session gets a span from the high region ([`SESSION_REGION`]),
//!   above the first span and above the shared `GuestMemory` window.
//!
//! Guest *virtual* addresses stay identical in every session, because stage 1
//! is per session: `TTBR0_EL1`/`TTBR1_EL1` point at the session's own tables,
//! so the same `UPPER + n` address resolves to a different IPA in two sessions
//! and a vCPU only ever runs under its own session's tables. Guest memory
//! never leaves [`crate::GuestMemory`]: the mirror still points stage-1
//! descriptors at host pages, whose IPAs come from [`Machine`]'s shared
//! `GuestMemory` window.
//!
//! Dropping a session's last vCPU unmaps its span (`hv_vm_unmap`) and hands it
//! back to the allocator, so a child that exits leaves nothing behind and the
//! next child reuses the span — including the case where the child never ran a
//! single instruction.
//!
//! # What is per session and what is per VM
//!
//! Per session (in [`hv::VmShared`]): the guest and translator arenas, the
//! stage-1 tables and what they point at, the vCPU slots and their kick
//! registry, and the translation-drop generation with its event log. Sharing
//! the last three across sessions would be *correct* (dropping a translation is
//! always safe) but not free: one session patching its own code would throw
//! away every other session's cache. Per VM (here): the hypervisor VM itself
//! and the two IPA allocators.
//!
//! One rule the framework adds on top: a vCPU belongs to the thread that
//! created it, so a session must be *built* on the thread that will run it.
//! That is why `child_spawn` builds the child session inside the child's host
//! thread rather than on its parent's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::hv;

/// Everything one session maps, as offsets from the start of its span: the
/// guest arena at 0, the translator's half at [`hv::MEM_SIZE`], the image
/// window at [`hv::IMAGE_IPA`] (which is clear of [`hv::PHYSICAL_SIZE`]).
pub(crate) const SESSION_SPAN: u64 = hv::IMAGE_IPA + hv::IMAGE_WINDOW;

/// Guest-physical region that sessions after the first draw their spans from,
/// rounded up to a whole number of spans so every span starts on a multiple of
/// [`SESSION_SPAN`]. Above the first session's span (`0..SESSION_SPAN`) and
/// above the shared `GuestMemory` window that starts at [`hv::HOST_IPA`].
const SESSION_REGION: u64 = (128_u64 << 30).next_multiple_of(SESSION_SPAN);

/// Concurrent sessions beyond the first — guest children of one process. A
/// Chromium app runs a handful (GPU, renderer, utility); the cap is what the
/// allocator region can hold, not a limit guests should meet.
pub(crate) const SESSIONS: u64 = 64;

const _: () = assert!(SESSION_SPAN.is_multiple_of(hv::IPA_GRANULE));
const _: () = assert!(SESSION_SPAN >= hv::MEM_SIZE + hv::PHYSICAL_SIZE);
const _: () = assert!(hv::HOST_IPA + hv::HOST_WINDOW <= SESSION_REGION);
const _: () = assert!(SESSION_REGION + SESSIONS * SESSION_SPAN <= 1 << 40);

/// One free run of guest-physical addresses.
#[derive(Clone, Copy)]
struct Run {
    at: u64,
    len: u64,
}

/// Hands out aligned, non-overlapping runs of guest-physical addresses, and
/// takes them back.
///
/// First-fit over a sorted, coalesced free list rather than a bump pointer,
/// because a session's span has to be *reusable*: a process that spawns and
/// reaps guest children in a loop must not use the IPA space up. A single
/// allocation is a handful of runs long, so the linear scan costs nothing.
pub(crate) struct IpaAllocator {
    free: Mutex<Vec<Run>>,
}

impl IpaAllocator {
    fn new(base: u64, len: u64) -> Self {
        Self {
            free: Mutex::new(vec![Run { at: base, len }]),
        }
    }

    /// The lowest free run of `len` bytes, rounded up to [`hv::IPA_GRANULE`],
    /// or `None` when the region is exhausted.
    fn alloc(&self, len: u64) -> Option<u64> {
        let len = len.next_multiple_of(hv::IPA_GRANULE);
        if len == 0 {
            return None;
        }
        let mut free = crate::lock::lock_unpoisoned(&self.free);
        let index = free.iter().position(|run| run.len >= len)?;
        let at = free.get(index)?.at;
        let rest = free.get(index)?.len - len;
        if rest == 0 {
            free.remove(index);
        } else if let Some(run) = free.get_mut(index) {
            run.at = at + len;
            run.len = rest;
        }
        Some(at)
    }

    /// Give `[at, at + len)` back, merging it with whatever it now touches.
    fn free(&self, at: u64, len: u64) {
        let len = len.next_multiple_of(hv::IPA_GRANULE);
        if len == 0 {
            return;
        }
        let mut free = crate::lock::lock_unpoisoned(&self.free);
        let index = free.partition_point(|run| run.at < at);
        free.insert(index, Run { at, len });
        // Normalise the whole list: putting the freed run back and merging
        // neighbours keeps it sorted and disjoint, which is what makes the
        // first-fit scan above correct without a second check.
        let mut merged: Vec<Run> = Vec::with_capacity(free.len());
        for run in free.drain(..) {
            match merged.last_mut() {
                Some(prev) if prev.at + prev.len >= run.at => {
                    let end = (prev.at + prev.len).max(run.at + run.len);
                    prev.len = end - prev.at;
                }
                _ => merged.push(run),
            }
        }
        *free = merged;
    }
}

/// The parts of the machine that belong to the whole process: the hypervisor
/// VM, the spans its sessions occupy, and the window [`crate::GuestMemory`]
/// pages are given guest-physical addresses from.
pub(crate) struct Machine {
    /// Spans for the sessions after the first.
    sessions: IpaAllocator,
    /// Taken while the first session holds the low span (`base == 0`).
    low: AtomicBool,
    /// One window shared by every session: a `GuestMemory` page belongs to one
    /// session, so only the *addresses* are shared, never the bytes.
    host: IpaAllocator,
}

/// The process's VM, or why it could not be created.
static MACHINE: OnceLock<Result<Arc<Machine>, String>> = OnceLock::new();

/// The process's one VM, created on first use.
///
/// The error is cached with the VM: `hv_vm_create` is not worth retrying (a
/// process without the hypervisor entitlement fails it every time), and every
/// session after the first must report the same reason.
pub(crate) fn machine() -> Result<Arc<Machine>, String> {
    MACHINE
        .get_or_init(Machine::create)
        .as_ref()
        .map(Arc::clone)
        .map_err(Clone::clone)
}

/// Whether the process has a VM at all, for the backend report: a session that
/// fails to attach to an existing VM is not evidence that the VM is missing.
pub(crate) fn machine_opened() -> bool {
    MACHINE.get().is_some_and(Result::is_ok)
}

impl Machine {
    fn create() -> Result<Arc<Self>, String> {
        hv::create_vm()?;
        Ok(Arc::new(Self {
            sessions: IpaAllocator::new(SESSION_REGION, SESSIONS * SESSION_SPAN),
            low: AtomicBool::new(false),
            host: IpaAllocator::new(hv::HOST_IPA, hv::HOST_WINDOW),
        }))
    }

    /// Reserve a session's span of guest-physical addresses.
    pub(super) fn alloc_span(&self) -> Result<u64, String> {
        // The first session keeps the layout WIE had before the VM was shared;
        // swapping rather than comparing keeps two sessions that start at once
        // from both taking it.
        if !self.low.swap(true, Ordering::AcqRel) {
            return Ok(0);
        }
        self.sessions.alloc(SESSION_SPAN).ok_or_else(|| {
            format!("no free guest-physical span ({SESSIONS} concurrent guest sessions at most)")
        })
    }

    pub(super) fn free_span(&self, base: u64) {
        if base == 0 {
            self.low.store(false, Ordering::Release);
        } else {
            self.sessions.free(base, SESSION_SPAN);
        }
    }

    pub(super) fn alloc_host(&self, len: u64) -> Option<u64> {
        self.host.alloc(len)
    }

    pub(super) fn free_host(&self, ipa: u64, len: u64) {
        self.host.free(ipa, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPAN: u64 = 0x10_0000;
    const BASE: u64 = 0x10_0000_0000;

    /// What every allocation has to satisfy: disjoint, granule-aligned runs of
    /// the requested size, all inside the region.
    fn assert_disjoint(runs: &[(u64, u64)]) {
        for (i, (at, len)) in runs.iter().enumerate() {
            assert_eq!(at % hv::IPA_GRANULE, 0, "{at:#x} is not granule aligned");
            assert_eq!(len % hv::IPA_GRANULE, 0, "{len:#x} is not granule sized");
            assert!(*at >= BASE && at + len <= BASE + SPAN * 8);
            for (other_at, other_len) in runs.iter().skip(i + 1) {
                assert!(
                    *at + len <= *other_at || *other_at + other_len <= *at,
                    "{at:#x}+{len:#x} overlaps {other_at:#x}+{other_len:#x}"
                );
            }
        }
    }

    #[test]
    fn allocations_are_disjoint_and_run_out_where_the_region_ends() {
        let pool = IpaAllocator::new(BASE, 4 * SPAN);
        let mut runs = Vec::new();
        for _ in 0..4 {
            let at = pool.alloc(SPAN).expect("a span is free");
            runs.push((at, SPAN));
        }
        assert_eq!(runs.first().map(|(at, _)| *at), Some(BASE));
        assert_disjoint(&runs);
        assert_eq!(pool.alloc(SPAN), None, "the region is exhausted");
    }

    #[test]
    fn a_freed_run_is_handed_out_again() {
        let pool = IpaAllocator::new(BASE, 3 * SPAN);
        let first = pool.alloc(SPAN).expect("first");
        let middle = pool.alloc(SPAN).expect("second");
        let last = pool.alloc(SPAN).expect("third");
        assert_eq!((first, middle, last), (BASE, BASE + SPAN, BASE + 2 * SPAN));
        pool.free(middle, SPAN);
        assert_eq!(pool.alloc(SPAN), Some(middle), "reuse before growing");
        // Freeing the rest and asking for the whole region back proves the
        // freed runs merged instead of piling up as fragments.
        pool.free(first, SPAN);
        pool.free(last, SPAN);
        pool.free(middle, SPAN);
        assert_eq!(pool.alloc(3 * SPAN), Some(BASE));
        assert_eq!(pool.alloc(1), None);
    }

    #[test]
    fn neighbouring_runs_merge_and_a_split_leaves_the_tail() {
        let pool = IpaAllocator::new(BASE, 4 * SPAN);
        assert_eq!(
            pool.alloc(4 * SPAN + hv::IPA_GRANULE),
            None,
            "a region is not over-allocated"
        );
        let whole = pool.alloc(4 * SPAN - hv::IPA_GRANULE).expect("most of it");
        assert_eq!(whole, BASE);
        pool.free(whole, 4 * SPAN - hv::IPA_GRANULE);
        // Two halves freed in the opposite order still coalesce.
        let a = pool.alloc(2 * SPAN).expect("a");
        let b = pool.alloc(2 * SPAN).expect("b");
        assert_eq!((a, b), (BASE, BASE + 2 * SPAN));
        pool.free(b, 2 * SPAN);
        pool.free(a, 2 * SPAN);
        assert_eq!(pool.alloc(4 * SPAN), Some(BASE));
    }

    #[test]
    fn a_length_rounds_up_to_the_mapping_granule() {
        let pool = IpaAllocator::new(BASE, SPAN);
        let at = pool.alloc(0x1000).expect("one page");
        assert_eq!(at, BASE);
        assert_eq!(
            pool.alloc(SPAN - hv::IPA_GRANULE + 1),
            None,
            "a 4 KiB request takes a whole 16 KiB granule"
        );
        pool.free(at, 0x1000);
        assert_eq!(pool.alloc(hv::IPA_GRANULE), Some(BASE));
    }
}
