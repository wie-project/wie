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
//! # What a sync does
//!
//! For `[va, va + len)` it reads every guest page's host address and rights
//! from `GuestMemory`, attaches host runs it has not mapped into the VM yet
//! (one `hv_vm_map` per contiguous run, which is one per arena), writes the
//! page descriptors whose target or `AP[2]` changed, and flushes the TLB once
//! if anything moved. A page `GuestMemory` does not map is left unmapped, so a
//! guest access to it faults and becomes an `InvalidMemoryAccess`.

use ahash::HashMap;

use super::hv::Vm;
use crate::mem::GuestMemory;

const PAGE: u64 = 0x1000;
/// The granule `hv_vm_map` works in; see [`Vm::attach_host`].
const IPA_GRANULE: u64 = super::hv::IPA_GRANULE;

/// One guest page as stage 1 holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// Guest-physical address of the page, `None` when it is not mapped.
    pa: Option<u64>,
    /// `AP[2]`: writable from the guest, or read-only.
    read_only: bool,
}

/// A host range that has been given guest-physical addresses.
struct Attached {
    host: usize,
    ipa: u64,
    len: u64,
}

#[derive(Default)]
pub struct Mirror {
    attached: Vec<Attached>,
    pages: HashMap<u64, Entry>,
}

impl Mirror {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pages currently mapped, for diagnostics.
    #[must_use]
    pub fn mapped_pages(&self) -> usize {
        self.pages
            .values()
            .filter(|entry| entry.pa.is_some())
            .count()
    }

    /// Bring stage 1 for `[va, va + len)` in line with `mem`.
    ///
    /// # Errors
    /// A host range could not be given guest-physical addresses, or the VM's
    /// physical window is full.
    pub fn sync(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        len: u64,
    ) -> Result<(), String> {
        if len == 0 {
            return Ok(());
        }
        let first = va & !(PAGE - 1);
        let end = (va.saturating_add(len) + PAGE - 1) & !(PAGE - 1);
        let mut changed = false;
        // Host address and rights of every page in the range, so host-contiguous
        // neighbours can be attached as one run.
        // `(first host page, next host page, bytes so far)` of the run being
        // collected.
        let mut run: Option<(usize, usize, u64)> = None;
        let mut pages: Vec<(u64, usize, bool)> = Vec::new();
        let mut at = first;
        while at < end {
            match mem.page_host(at) {
                Some((host, writable)) => {
                    let page = host;
                    pages.push((at, page, writable));
                    run = match run {
                        Some((start, next, len)) if next == page => {
                            Some((start, next + PAGE as usize, len + PAGE))
                        }
                        Some(done) => {
                            self.attach(vm, done.0, done.2)?;
                            Some((page, page + PAGE as usize, PAGE))
                        }
                        None => Some((page, page + PAGE as usize, PAGE)),
                    };
                }
                None => {
                    // No host storage: leave it unmapped so a guest access
                    // faults and becomes an `InvalidMemoryAccess`.
                    if let Some(done) = run.take() {
                        self.attach(vm, done.0, done.2)?;
                    }
                    pages.push((at, 0, false));
                }
            }
            at += PAGE;
        }
        if let Some(done) = run.take() {
            self.attach(vm, done.0, done.2)?;
        }

        for (at, host, writable) in pages {
            let entry = if host == 0 {
                Entry {
                    pa: None,
                    read_only: false,
                }
            } else {
                let ipa = self
                    .ipa_of(host)
                    .ok_or_else(|| format!("mirror: {host:#x} is not attached"))?;
                Entry {
                    pa: Some(ipa),
                    read_only: !writable,
                }
            };
            if self.pages.get(&at) != Some(&entry) {
                self.pages.insert(at, entry);
                vm.set_page_pa(at, entry.pa, entry.read_only);
                changed = true;
            }
        }
        if changed {
            vm.invalidate_stage1()?;
        }
        Ok(())
    }

    /// Give a host run guest-physical addresses, once.
    ///
    /// `hv_vm_map` works in intermediate-physical granules, so the run has to
    /// *start* on a granule boundary as well as end on one — the first page of
    /// a section is usually not the first page of its arena. Aligning down is
    /// always inside the mapping, because the arena began there.
    fn attach(&mut self, vm: &mut Vm, host: usize, len: u64) -> Result<(), String> {
        if self
            .attached
            .iter()
            .any(|run| (run.host..run.host + run.len as usize).contains(&host))
        {
            return Ok(());
        }
        let granule = IPA_GRANULE as usize;
        let start = host & !(granule - 1);
        let len =
            (u64::try_from(host - start).unwrap_or(0) + len + IPA_GRANULE - 1) & !(IPA_GRANULE - 1);
        let ipa = vm.attach_host(start as *mut u8, len)?;
        self.attached.push(Attached {
            host: start,
            ipa,
            len,
        });
        Ok(())
    }

    /// Guest-physical address of a host page already [`Self::attach`]ed.
    fn ipa_of(&self, host: usize) -> Option<u64> {
        self.attached
            .iter()
            .find(|run| (run.host..run.host + run.len as usize).contains(&host))
            .map(|run| run.ipa + (host - run.host) as u64)
    }
}
