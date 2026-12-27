//! How much RAM each guest address space takes.
//!
//! The kernel's own numbers do not say. It charges a page to the VM when the
//! guest touches it and to the process when WIE does: a page both touched counts
//! twice in the footprint, and one only the guest touched is missing from
//! `footprint(1)` and `vmmap(1)`. `mincore` asks about the memory itself.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, RwLock, Weak};

use super::GuestMemory;
use super::vad::MemType;
use crate::lock::lock_unpoisoned;

/// Guest process ids and their address spaces.
static SPACES: Mutex<Vec<(u32, Weak<RwLock<GuestMemory>>)>> = Mutex::new(Vec::new());

/// Have [`guest_bytes`] count `memory` as that of guest process `pid`.
pub fn count_for(pid: u32, memory: &Arc<RwLock<GuestMemory>>) {
    let mut spaces = lock_unpoisoned(&SPACES);
    spaces.retain(|(_, memory)| memory.strong_count() > 0);
    spaces.push((pid, Arc::downgrade(memory)));
}

/// Bytes in RAM or compressed, by guest process and by what they are for. Pages
/// that are a file's do not count. Pages of a section several processes map
/// count for the first.
#[must_use]
pub fn guest_bytes() -> Vec<(u32, BTreeMap<String, u64>)> {
    let spaces = lock_unpoisoned(&SPACES).clone();
    let mut shared = HashSet::new();
    let open = spaces
        .iter()
        .filter_map(|(pid, memory)| Some((*pid, memory.upgrade()?)));
    open.map(|(pid, memory)| {
        let memory = crate::lock::read_unpoisoned(&memory);
        (pid, memory.bytes_in_use(&mut shared))
    })
    .collect()
}

impl GuestMemory {
    /// See [`guest_bytes`]. `shared` has the host pages of sections already counted.
    pub(crate) fn bytes_in_use(&self, shared: &mut HashSet<usize>) -> BTreeMap<String, u64> {
        let host_page = super::alloc::host_page_size();
        let mut found: BTreeMap<String, u64> = BTreeMap::new();
        for (guest, host, len, borrowed) in self.backend.arenas() {
            for page in private_pages(host, len, host_page) {
                let at = page * host_page;
                if borrowed && !shared.insert(host + at) {
                    continue;
                }
                let bytes = found.entry(self.purpose(guest + at as u64)).or_default();
                *bytes += host_page as u64;
            }
        }
        found
    }

    fn purpose(&self, va: u64) -> String {
        match self.vad.find(va).map(|node| (node.mem_type, node.size)) {
            Some((MemType::Image, _)) => "program files".to_owned(),
            Some((MemType::Mapped, _)) => "sections".to_owned(),
            Some((MemType::Private, _)) if self.regions.find(va).is_none() => {
                "VirtualAlloc".to_owned()
            }
            _ => self
                .regions
                .find(va)
                .map_or_else(|| "other".to_owned(), |region| region.name.clone()),
        }
    }
}

/// The host pages of `[host, host + len)` that take memory of their own.
fn private_pages(host: usize, len: usize, host_page: usize) -> Vec<usize> {
    // `sys/mman.h`; libc has only the first.
    const INCORE: u8 = 0x1;
    const PAGED_OUT: u8 = 0x20;
    const ANONYMOUS: u8 = 0x80;
    let mut pages = vec![0_u8; len.div_ceil(host_page)];
    // SAFETY: `pages` has one byte per page of the range, which is an arena of a
    // set that is borrowed.
    let answered = unsafe { libc::mincore(host as *const _, len, pages.as_mut_ptr().cast()) } == 0;
    let held = |state: u8| state & ANONYMOUS != 0 && state & (INCORE | PAGED_OUT) != 0;
    let pages = pages.iter().enumerate();
    pages
        .filter(|&(_, &state)| answered && held(state))
        .map(|(page, _)| page)
        .collect()
}
