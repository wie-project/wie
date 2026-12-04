//! Stage 1, derived from [`GuestMemory`].
//!
//! The VM's guest pages do not live in the VM: they are the mmap arenas
//! [`GuestMemory`] already owns, and the only thing the VM needs is a stage-1
//! page table that points at them. That keeps one memory authority — regions,
//! page rights, `VirtualAlloc`/`Protect`/`Free`/`Query` and the mapping
//! generation are all `GuestMemory`'s — so the iced interpreter can run on the
//! same bytes the translated code does. Without that, an unsupported
//! instruction has no way to execute.
//!
//! # Pages are mapped when the guest touches them
//!
//! A committed page gets no descriptor until translated code faults on it:
//! [`Mirror::fault_in`] maps the pages around the fault and the access runs
//! again. Mapping at commit time instead cost the whole of a small guest's
//! start-up — the guest heap alone commits 1 GiB, 262 144 descriptors, most of
//! it never touched. So a change to guest memory only has to
//! [`Mirror::refresh`] what is already mapped.
//!
//! Host memory gets guest-physical addresses in [`ATTACH_WINDOW`] pieces of its
//! arena, one `hv_vm_map` per piece. A page `GuestMemory` does not map is left
//! unmapped, so a guest access to it faults and becomes an
//! `InvalidMemoryAccess`.

use std::collections::BTreeMap;

use super::hv::Vm;
use crate::mem::GuestMemory;

const PAGE: u64 = 0x1000;
/// How much one fault maps, aligned: a sequential walk over fresh memory then
/// exits once per 256 KiB, not once per page.
const FAULT_AROUND: u64 = 64 * PAGE;
/// How much of an arena one `hv_vm_map` covers. Whole windows never overlap, and
/// a large reservation does not spend the physical window all at once.
const ATTACH_WINDOW: usize = 16 << 20;
/// The granule `hv_vm_map` works in; see [`Vm::attach_host`].
const IPA_GRANULE: u64 = super::hv::IPA_GRANULE;

/// One mapped guest page as stage 1 holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// Guest-physical address of the page.
    pa: u64,
    /// `AP[2]`: writable from the guest, or read-only.
    read_only: bool,
}

/// A piece of an arena that has been given guest-physical addresses.
struct Attached {
    /// A guest address inside the arena, to ask whether it still exists.
    va: u64,
    /// [`crate::mem`]'s serial of the arena: its host address is no identity,
    /// because the next `mmap` after a release can return it again, and a hit
    /// on the address alone hands the guest the dead arena's pages.
    arena: u64,
    host: usize,
    ipa: u64,
    len: u64,
}

#[derive(Default)]
pub struct Mirror {
    /// Attached arena windows by their host start. Keyed, not scanned: a
    /// guest-sized process attaches dozens of windows and every faulted-in
    /// page asks which one holds it. The windows never overlap (they are
    /// 16 MiB chunks of distinct arena mappings), so the nearest key at or
    /// below a host address is the only candidate.
    attached: BTreeMap<usize, Attached>,
    /// `(ipa, len)` given back by dead arenas, so a guest that allocates and
    /// releases in a loop does not use the physical window up.
    free: Vec<(u64, u64)>,
    /// Mapped pages only, ordered so a sync can find the ones in its range
    /// that stopped being committed.
    pages: BTreeMap<u64, Entry>,
}

impl Mirror {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pages currently mapped, for diagnostics.
    #[must_use]
    pub fn mapped_pages(&self) -> usize {
        self.pages.len()
    }

    /// Map every committed page of `[va, va + len)` and unmap the rest.
    ///
    /// # Errors
    /// A host range could not be given guest-physical addresses, or the VM's
    /// physical window is full.
    pub fn map(&mut self, vm: &mut Vm, mem: &GuestMemory, va: u64, len: u64) -> Result<(), String> {
        let (first, end) = pages_of(va, len);
        // Only committed pages are walked: a reservation costs nothing here.
        let wanted: Vec<u64> = mem
            .committed_ranges(first, end)
            .into_iter()
            .flat_map(|(from, to)| (from..to).step_by(PAGE as usize))
            .collect();
        // `wanted` is in address order.
        let gone: Vec<u64> = self
            .mapped_in(first, end)
            .filter(|at| wanted.binary_search(at).is_err())
            .collect();
        self.apply(vm, mem, gone.into_iter().chain(wanted))?;
        self.detach_dead(vm, mem)
    }

    /// Bring the pages of `[va, va + len)` that are already mapped in line with
    /// `mem`, after a protect, a decommit or a release.
    ///
    /// # Errors
    /// As [`Self::map`].
    pub fn refresh(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        len: u64,
    ) -> Result<(), String> {
        let (first, end) = pages_of(va, len);
        let mapped: Vec<u64> = self.mapped_in(first, end).collect();
        self.apply(vm, mem, mapped.into_iter())?;
        self.detach_dead(vm, mem)
    }

    /// Handle a data abort at `va`. `true` when the access is one the guest may
    /// make, and stage 1 now allows it: run the instruction again.
    ///
    /// The decision is made from `mem`, not from what is mapped here: a peer
    /// vCPU may have mapped the page between this one's fault and now.
    ///
    /// # Errors
    /// As [`Self::map`].
    pub fn fault_in(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        write: bool,
    ) -> Result<bool, String> {
        let page = va & !(PAGE - 1);
        match mem.page_host(page) {
            Some((_, writable)) if writable || !write => {}
            _ => return Ok(false),
        }
        let from = va & !(FAULT_AROUND - 1);
        let around: smallvec::SmallVec<[u64; 64]> = (from..from.saturating_add(FAULT_AROUND))
            .step_by(PAGE as usize)
            .filter(|&at| at == page || !self.pages.contains_key(&at))
            .collect();
        self.apply(vm, mem, around.into_iter())?;
        Ok(true)
    }

    /// Unmap what belongs to arenas that no longer exist, which also lets the
    /// host have their memory back.
    fn detach_dead(&mut self, vm: &mut Vm, mem: &GuestMemory) -> Result<(), String> {
        let dead: Vec<usize> = self
            .attached
            .iter()
            .filter(|(_, run)| {
                !mem.host_extent(run.va)
                    .is_some_and(|e| e.serial == run.arena)
            })
            .map(|(&host, _)| host)
            .collect();
        for host in dead {
            if let Some(run) = self.attached.remove(&host) {
                vm.detach_host(run.ipa, run.len)?;
                self.free.push((run.ipa, run.len));
            }
        }
        Ok(())
    }

    fn mapped_in(&self, first: u64, end: u64) -> impl Iterator<Item = u64> + '_ {
        self.pages.range(first..end.max(first)).map(|(&at, _)| at)
    }

    /// Write the descriptor of each page of `at` as `mem` has it now, and flush
    /// the TLB if a descriptor that was already valid changed. A fresh one needs
    /// no flush: the TLB does not hold invalid entries.
    fn apply(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        at: impl Iterator<Item = u64>,
    ) -> Result<(), String> {
        let mut stale = false;
        for at in at {
            let entry = match mem.page_host(at) {
                Some((host, writable)) => Some(Entry {
                    pa: match self.ipa_of(mem, at, host) {
                        Some(ipa) => ipa,
                        None => self.attach(vm, mem, at, host)?,
                    },
                    read_only: !writable,
                }),
                None => None,
            };
            let old = match entry {
                Some(entry) => self.pages.insert(at, entry),
                None => self.pages.remove(&at),
            };
            if old != entry {
                vm.set_page_pa(at, entry.map(|e| e.pa), entry.is_some_and(|e| e.read_only));
                stale |= old.is_some();
            }
        }
        if stale {
            vm.invalidate_stage1()?;
        }
        Ok(())
    }

    /// Give the arena window holding `host` (the page of guest `va`)
    /// guest-physical addresses, and return the page's.
    ///
    /// `hv_vm_map` works in intermediate-physical granules; an arena starts on
    /// one, and [`Vm::attach_host`] rounds the length up.
    fn attach(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        host: usize,
    ) -> Result<u64, String> {
        let arena = mem
            .host_extent(va)
            .ok_or_else(|| format!("mirror: {va:#x} has no arena"))?;
        let from = (host - arena.base) / ATTACH_WINDOW * ATTACH_WINDOW;
        let len = ATTACH_WINDOW.min(arena.size - from) as u64;
        let len = (len + IPA_GRANULE - 1) & !(IPA_GRANULE - 1);
        let start = arena.base + from;
        let ipa = match self.free.iter().position(|&(_, free)| free == len) {
            Some(at) => {
                let (ipa, _) = self.free.swap_remove(at);
                vm.attach_host_at(start as *mut u8, ipa, len)?;
                ipa
            }
            None => vm.attach_host(start as *mut u8, len)?,
        };
        self.attached.insert(
            start,
            Attached {
                va,
                arena: arena.serial,
                host: start,
                ipa,
                len,
            },
        );
        Ok(ipa + (host - start) as u64)
    }

    /// Guest-physical address of the host page behind `va`, if its arena has
    /// been [`Self::attach`]ed there.
    fn ipa_of(&self, mem: &GuestMemory, va: u64, host: usize) -> Option<u64> {
        let arena = mem.host_extent(va)?.serial;
        self.attached
            .range(..=&host)
            .next_back()
            .filter(|&(_, run)| run.arena == arena && host < run.host + run.len as usize)
            .map(|(_, run)| run.ipa + (host - run.host) as u64)
    }
}

/// `[va, va + len)` widened to whole pages.
fn pages_of(va: u64, len: u64) -> (u64, u64) {
    if len == 0 {
        return (va, va);
    }
    let end = va.saturating_add(len).saturating_add(PAGE - 1) & !(PAGE - 1);
    (va & !(PAGE - 1), end)
}
