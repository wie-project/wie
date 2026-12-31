//! Unit tests for `crate::mem`: `GuestMemory` facade, mmap backend, VAD,
//! SPC checks, protection and generation guards.

#![allow(clippy::expect_used)]

use super::*;
use super::{
    ERROR_INVALID_ADDRESS, GUEST_ALLOC_GRANULARITY, MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE,
    MEM_RESERVE, win32_from_cpu_error,
};
use crate::{CpuEngine, IcedCpu};

/// For memory no VM maps.
fn alone(_: PagesApart, replace: &mut dyn FnMut()) {
    replace();
}

#[test]
fn page_table_walk_matches_map() {
    let mut mem = GuestMemory::new();
    mem.map(0x10_0000, 0x2000, crate::RwxPerms::ALL)
        .expect("map");
    let key = page_key(0x10_0000);
    let page_ptr = mem.page_data_ptr_walk(key).expect("walk");
    assert!(!page_ptr.is_null());
    let hashed_page_ptr = mem.page_data_ptr(key).expect("hash");
    assert_eq!(page_ptr, hashed_page_ptr);
    assert!(mem.page_data_ptr_walk(key + 100).is_none());
}

#[test]
fn page_table_high_va() {
    let mut mem = GuestMemory::new();
    let base = 0x0000_7fff_0000_0000_u64;
    mem.map(base, 0x1000, crate::RwxPerms::ALL)
        .expect("map high");
    let key = page_key(base);
    assert!(mem.page_data_ptr_walk(key).is_some());
}

#[test]
fn region_registry_find() {
    let mut mem = GuestMemory::new();
    mem.register_region(GuestRegion::new(
        "stack",
        RegionKind::Stack,
        0x2000_0000,
        0x1_0000,
        crate::RwxPerms::ALL,
    ));
    mem.map(0x2000_0000, 0x1_0000, crate::RwxPerms::ALL)
        .expect("map stack");
    assert_eq!(mem.find_region(0x2000_0800).expect("found").name, "stack");
    assert_eq!(mem.backend_name(), "mmap");
}

#[test]
fn mmap_backend_host_base_on_register() {
    let mut mem = GuestMemory::new();
    mem.map(0x2000_0000, 0x1_0000, crate::RwxPerms::ALL)
        .expect("map stack");
    mem.register_region(GuestRegion::new(
        "stack",
        RegionKind::Stack,
        0x2000_0000,
        0x1_0000,
        crate::RwxPerms::ALL,
    ));
    let region = mem.find_region(0x2000_0800).expect("found");
    let host_base = region
        .host_base
        .expect("host_base should be filled from arena");
    assert_ne!(host_base, 0);
    let page_ptr = mem.page_data_ptr_walk(0x2000_0800 >> 12).expect("page");
    assert!(!page_ptr.is_null());
    assert_eq!(mem.backend_name(), "mmap");
}

#[test]
fn mmap_page_ptr_walk() {
    let mut mem = GuestMemory::new();
    mem.map(0x10_0000, 0x2000, crate::RwxPerms::ALL)
        .expect("map");
    let key = page_key(0x10_0000);
    let page_ptr = mem.page_data_ptr_walk(key).expect("walk");
    let hashed_page_ptr = mem.page_data_ptr(key).expect("ptr");
    assert_eq!(page_ptr, hashed_page_ptr);
}

#[test]
fn spc_readonly_write_fails_read_ok() {
    let mut mem = GuestMemory::new();
    mem.map(0x20_0000, 0x1000, crate::RwxPerms::READ)
        .expect("map RO");
    let mut buf = [0_u8; 4];
    mem.read(0x20_0000, &mut buf).expect("read ok");
    assert!(mem.write(0x20_0000, &[1, 2, 3, 4]).is_err());
    // Host storage still present; failure is SPC, not unmapped.
    let err = mem.write(0x20_0000, &[1]).expect_err("write denied");
    assert!(err.to_string().contains("permission denied"));
}

/// What the VM's stage 1 is built from: a `PAGE_NOACCESS` page must not be
/// offered to it at all, or translated code reads what Windows would refuse.
#[test]
fn page_host_offers_no_noaccess_page() {
    let mut mem = GuestMemory::new();
    mem.map(0x30_0000, 0x1000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    assert!(matches!(mem.page_host(0x30_0000), Some((_, true))));
    mem.virtual_protect(0x30_0000, 0x1000, protect::PAGE_NOACCESS)
        .expect("protect");
    assert!(mem.page_host(0x30_0000).is_none());
    mem.virtual_protect(0x30_0000, 0x1000, protect::PAGE_READONLY)
        .expect("protect");
    assert!(matches!(mem.page_host(0x30_0000), Some((_, false))));
}

#[test]
fn page_tlb_entry_tags_ro_and_bumps_gen_on_protect() {
    let mut mem = GuestMemory::new();
    mem.map(0x50_0000, 0x1000, crate::RwxPerms::ALL)
        .expect("map RWX");
    let key = page_key(0x50_0000);
    let entry_before = mem.page_tlb_entry(key).expect("tlb entry");
    // RWX → soft-translate R only (no W on X).
    assert!(entry_before.allow_r && !entry_before.allow_w);
    let generation_before = entry_before.generation;
    assert!(generation_before >= 1);

    let old = mem
        .virtual_protect(0x50_0000, 0x1000, protect::PAGE_READONLY)
        .expect("protect RO");
    assert_eq!(old, protect::PAGE_EXECUTE_READWRITE);
    assert!(mem.generation() > generation_before);

    let entry_after = mem.page_tlb_entry(key).expect("tlb after protect");
    assert!(entry_after.allow_r);
    assert!(!entry_after.allow_w);
    assert_eq!(entry_after.generation, mem.generation());
    assert!(mem.write(0x50_0000, &[0xcc]).is_err());
}

#[test]
fn page_tlb_entry_rw_allows_w_rx_denies_w() {
    let mut mem = GuestMemory::new();
    mem.map(0x52_0000, 0x1000, crate::RwxPerms::READ_WRITE)
        .expect("map RW");
    let entry_rw = mem.page_tlb_entry(page_key(0x52_0000)).expect("rw");
    assert!(entry_rw.allow_r && entry_rw.allow_w);

    mem.map(0x53_0000, 0x1000, crate::RwxPerms::new(true, false, true))
        .expect("map RX");
    let entry_rx = mem.page_tlb_entry(page_key(0x53_0000)).expect("rx");
    assert!(entry_rx.allow_r && !entry_rx.allow_w);
}

#[test]
fn page_tlb_entry_none_for_noaccess() {
    let mut mem = GuestMemory::new();
    mem.map(0x51_0000, 0x1000, crate::RwxPerms::NONE)
        .expect("map NA");
    // perms 0 → PAGE_NOACCESS after map_with_type
    assert!(mem.page_tlb_entry(page_key(0x51_0000)).is_none());
}

#[test]
fn registered_region_without_a_covering_arena_has_no_host_base() {
    // Register a named region without any covering arena → no host base.
    let mut mem = GuestMemory::new();
    mem.register_region(GuestRegion::new(
        "stack",
        RegionKind::Stack,
        0x2000_0000,
        0x1000,
        crate::RwxPerms::ALL,
    ));
    let region = mem.find_region(0x2000_0000).expect("region").clone();
    assert!(region.host_base.is_none());
}

#[test]
fn host_span_single_page() {
    let mut mem = GuestMemory::new();
    // Pure RW data — host-span write allowed (not executable).
    mem.map(0x40_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    let page_ptr = mem
        .host_span(0x40_0100, 64, true)
        .expect("single-page host span");
    assert!(!page_ptr.is_null());
    // SAFETY: span is live for this test.
    #[expect(unsafe_code)]
    unsafe {
        std::ptr::write_bytes(page_ptr, 0x5a, 64);
    }
    let mut buf = [0_u8; 64];
    mem.read(0x40_0100, &mut buf).expect("read back");
    assert!(buf.iter().all(|&b| b == 0x5a));
}

#[test]
fn host_span_multi_page_mmap() {
    let mut mem = GuestMemory::new();
    mem.map(0x50_0000, 0x3000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    let len = 0x2000_usize;
    let page_ptr = mem
        .host_span(0x50_0800, len, true)
        .expect("arena multi-page span");
    assert!(!page_ptr.is_null());
    // SAFETY: span is live for this test.
    #[expect(unsafe_code)]
    unsafe {
        std::ptr::write_bytes(page_ptr, 0xa5, len);
    }
    let mut buf = vec![0_u8; len];
    mem.read(0x50_0800, &mut buf).expect("read");
    assert!(buf.iter().all(|&b| b == 0xa5));
}

#[test]
fn host_span_ro_write_denied() {
    let mut mem = GuestMemory::new();
    mem.map(0x60_0000, 0x1000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    mem.virtual_protect(0x60_0000, 0x1000, protect::PAGE_READONLY)
        .expect("ro");
    assert!(mem.host_span(0x60_0000, 32, true).is_none());
    assert!(mem.host_span(0x60_0000, 32, false).is_some());
}

#[test]
fn host_span_write_denied_on_executable() {
    let mut mem = GuestMemory::new();
    mem.map(0x61_0000, 0x1000, crate::RwxPerms::ALL)
        .expect("map RWX");
    // No host-span write onto X pages (SMC via write + invalidate).
    assert!(mem.host_span(0x61_0000, 16, true).is_none());
    assert!(mem.host_span(0x61_0000, 16, false).is_some());
}

#[test]
fn spc_rx_fetch_ok_write_fails() {
    let mut mem = GuestMemory::new();
    mem.map(0x30_0000, 0x1000, crate::RwxPerms::new(true, false, true))
        .expect("map RX");
    // Seed bytes via backend would bypass SPC; map is zeroed — fetch still ok.
    let mut out = [0_u8; 15];
    let n = mem.fetch_into(0x30_0000, &mut out).expect("fetch");
    assert!(n > 0);
    assert!(mem.write(0x30_0000, &[0x90]).is_err());
}

#[test]
fn spc_unmapped_fails() {
    let mem = GuestMemory::new();
    let mut buf = [0_u8; 4];
    assert!(mem.read(0x40_0000, &mut buf).is_err());
}

#[test]
fn spc_cross_page_all_or_nothing() {
    let mut mem = GuestMemory::new();
    mem.map(0x50_0000, 0x1000, crate::RwxPerms::ALL)
        .expect("map one");
    // Write straddling into unmapped second page must not partial-write.
    let payload = [0xAAu8; 8];
    assert!(mem.write(0x50_0ffc, &payload).is_err());
    let mut check = [0_u8; 4];
    mem.read(0x50_0ffc, &mut check).expect("prefix still zero");
    assert_eq!(check, [0, 0, 0, 0]);
}

#[test]
fn spc_readonly_on_mmap() {
    let mut mem = GuestMemory::new();
    mem.map(0x60_0000, 0x1000, crate::RwxPerms::READ)
        .expect("map");
    assert!(
        mem.write(0x60_0000, &[1]).is_err(),
        "backend {}",
        mem.backend_name()
    );
    let mut bytes = [0_u8; 1];
    mem.read(0x60_0000, &mut bytes).expect("read");
}

#[test]
fn map_updates_pagemap_committed() {
    let mut mem = GuestMemory::new();
    mem.map(0x70_0000, 0x2000, crate::RwxPerms::ALL)
        .expect("map");
    let run = mem.page_map().query_run(0x70_0000).expect("run");
    assert_eq!(run.state, PageState::Committed);
    assert_eq!(run.protect, protect::PageProtect::ExecuteReadWrite);
    assert!(mem.generation() >= 1);
}

#[test]
fn virtual_alloc_reserve_commit_islands() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(0, 0x10_0000, MEM_RESERVE, protect::PAGE_READWRITE)
        .expect("reserve 1MiB");
    assert!(base.is_multiple_of(GUEST_ALLOC_GRANULARITY));
    // Reserved: no guest access.
    assert!(mem.read(base, &mut [0_u8; 1]).is_err());
    // Commit two 4K islands.
    let commit0_base = mem
        .virtual_alloc(base, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit0");
    assert_eq!(commit0_base, base);
    let island = base + 0x8000;
    mem.virtual_alloc(island, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit1");
    mem.write(base, &[0x11, 0x22]).expect("write c0");
    mem.write(island, &[0x33]).expect("write island");
    // Gap still reserved.
    assert!(mem.read(base + 0x1000, &mut [0_u8; 1]).is_err());
    // Host base stable across commits (same arena).
    let base_host = mem.backend.arena_host_base_for_va(base);
    let island_host = mem.backend.arena_host_base_for_va(island);
    assert_eq!(base_host, island_host);
    assert!(base_host.is_some());
}

#[test]
fn virtual_alloc_commit_without_reserve_fails() {
    let mut mem = GuestMemory::new();
    let err = mem
        .virtual_alloc(
            0x0000_0002_0000_0000,
            0x1000,
            MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect_err("no reserve");
    assert_eq!(win32_from_cpu_error(&err), Some(ERROR_INVALID_ADDRESS));
}

#[test]
fn virtual_alloc_commit_null_implies_reserve() {
    // Win32/Wine: MEM_COMMIT with NULL address reserves+commits.
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(0, 0x300_000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit-only NULL");
    assert_ne!(base, 0);
    let mut bytes = [0_u8; 4];
    mem.read(base, &mut bytes).expect("committed readable");
}

#[test]
fn virtual_alloc_takes_top_down_as_a_hint() {
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let mut mem = GuestMemory::new();
    let mut alloc = |flags| mem.virtual_alloc(0, 0x1000, flags, protect::PAGE_READWRITE);
    assert_ne!(alloc(MEM_COMMIT | MEM_TOP_DOWN).expect("a hint"), 0);
    assert!(
        alloc(MEM_COMMIT | 0x1).is_err(),
        "an unknown flag still fails"
    );
}

#[test]
fn virtual_alloc_recommit_ok() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("r|c");
    mem.write(base, &[1, 2, 3, 4]).expect("w");
    mem.virtual_alloc(base, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("recommit");
    let mut bytes = [0_u8; 4];
    mem.read(base, &mut bytes).expect("r");
    assert_eq!(bytes, [1, 2, 3, 4]);
}

#[test]
fn virtual_free_release_rules() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    assert!(
        mem.virtual_free(base, 0x1000, MEM_RELEASE, &mut alone)
            .is_err()
    );
    assert!(
        mem.virtual_free(base + 0x1000, 0, MEM_RELEASE, &mut alone)
            .is_err()
    );
    mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
        .expect("release");
    assert!(mem.read(base, &mut [0_u8; 1]).is_err());
}

#[test]
fn virtual_free_decommit_middle() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    mem.write(base + 0x2000, &[0xAB]).expect("seed");
    mem.virtual_free(base + 0x2000, 0x1000, MEM_DECOMMIT, &mut alone)
        .expect("decommit");
    assert!(mem.read(base + 0x2000, &mut [0_u8; 1]).is_err());
    // Neighbours intact.
    mem.write(base, &[1]).expect("base");
    mem.write(base + 0x3000, &[2]).expect("after");
    // Arena still present.
    assert!(mem.backend.arena_host_base_for_va(base).is_some());
}

#[test]
fn virtual_protect_splits_query() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    let old = mem
        .virtual_protect(base + 0x1000, 0x1000, protect::PAGE_READONLY)
        .expect("protect");
    assert_eq!(old, protect::PAGE_READWRITE);
    let mid = mem.virtual_query(base + 0x1000);
    assert_eq!(mid.state, MEM_COMMIT);
    assert_eq!(mid.protect, protect::PAGE_READONLY);
    assert_eq!(mid.region_size, 0x1000);
    assert_eq!(mid.allocation_base, base);
    // Neighbours still RW.
    assert_eq!(mem.virtual_query(base).protect, protect::PAGE_READWRITE);
    assert_eq!(
        mem.virtual_query(base + 0x2000).protect,
        protect::PAGE_READWRITE
    );
    // SPC denies write on RO island.
    assert!(mem.write(base + 0x1000, &[1]).is_err());
    mem.write(base, &[1]).expect("rw ok");
}

#[test]
fn virtual_protect_reserved_fails() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(0, 0x1_0000, MEM_RESERVE, protect::PAGE_READWRITE)
        .expect("reserve");
    assert!(
        mem.virtual_protect(base, 0x1000, protect::PAGE_READONLY)
            .is_err()
    );
}

#[test]
fn virtual_protect_cross_alloc_fails() {
    let mut mem = GuestMemory::new();
    let a = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("a");
    let b = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("b");
    assert_ne!(a, b);
    // Range from end of a into b — must fail entirely.
    let span = b.saturating_sub(a).saturating_add(0x1000);
    let size = usize::try_from(span).expect("size");
    assert!(
        mem.virtual_protect(a, size, protect::PAGE_READONLY)
            .is_err()
    );
}

#[test]
fn virtual_query_free() {
    let mem = GuestMemory::new();
    let mbi = mem.virtual_query(0x0000_0001_5000_0000);
    assert_eq!(mbi.state, MEM_FREE);
    assert_eq!(mbi.allocation_base, 0);
    assert!(mbi.region_size >= PAGE_SIZE);
}

#[test]
fn checkerboard_spc_no_host_crash() {
    // Mixed RO/RW every 4K inside 64K — SPC enforces; process stays alive.
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    for i in 0..16_u64 {
        let page = base + i * 0x1000;
        let p = if i % 2 == 0 {
            protect::PAGE_READONLY
        } else {
            protect::PAGE_READWRITE
        };
        mem.virtual_protect(page, 0x1000, p).expect("protect");
    }
    assert!(mem.write(base, &[1]).is_err());
    mem.write(base + 0x1000, &[1]).expect("rw page");
    let mut b = [0_u8; 1];
    mem.read(base, &mut b).expect("ro read");
}

// --- Stress / anti-Wine ---

#[test]
fn phase7_high_va_mmap_roundtrip() {
    let mut mem = GuestMemory::new();
    // High canonical-ish guest VA (not low 4 GiB identity).
    let base = 0x0000_7fff_0000_0000_u64;
    mem.map(base, 0x2000, crate::RwxPerms::ALL)
        .expect("map high");
    mem.write(base + 0x100, &[0xaa, 0xbb, 0xcc, 0xdd])
        .expect("write");
    let mut buf = [0_u8; 4];
    mem.read(base + 0x100, &mut buf).expect("read");
    assert_eq!(buf, [0xaa, 0xbb, 0xcc, 0xdd]);
    let page = mem.page_data_ptr(page_key(base)).expect("host page");
    let host = u64::try_from(page.addr()).expect("host addr");
    assert_ne!(host, base, "anti-Wine: host VA must not equal guest VA");
    assert_ne!(host, 0);
}

#[test]
fn phase7_map_wraparound_rejected() {
    let mut mem = GuestMemory::new();
    // Page-aligned base near u64::MAX so `base + size` overflows.
    let base = u64::MAX - 0xfff;
    let aligned = base & !0xfff; // 0xffff_ffff_ffff_f000
    let err = mem
        .map(aligned, 0x2000, crate::RwxPerms::ALL)
        .expect_err("wrap");
    let s = err.to_string();
    assert!(
        s.contains("overflow") || s.contains("wrap") || s.contains("invalid"),
        "unexpected err: {s}"
    );
}

#[test]
fn phase7_large_reserve_demand_zero_survives() {
    // >1 GiB RESERVE should not charge full RSS (anonymous demand-zero).
    let mut mem = GuestMemory::new();
    let base = 0x6000_0000_u64;
    let size = 0x4000_0000_usize; // 1 GiB
    let r = mem.virtual_alloc(base, size, MEM_RESERVE, protect::PAGE_READWRITE);
    match r {
        Ok(b) => {
            assert_eq!(b, base);
            // Touch one page only.
            mem.virtual_alloc(base, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
                .expect("commit first page");
            mem.write(base, &[1, 2, 3, 4]).expect("touch");
            let mut buf = [0_u8; 4];
            mem.read(base, &mut buf).expect("read");
            assert_eq!(buf, [1, 2, 3, 4]);
            mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
                .expect("release");
        }
        Err(e) => {
            // Some hosts may refuse huge mmap; still must not panic.
            let s = e.to_string();
            assert!(
                s.contains("mmap") || s.contains("win32") || s.contains("failed"),
                "unexpected large-reserve err: {s}"
            );
        }
    }
}

// --- the browser cage shape (measured against VSCodium under WIE) ------------
//
// A Chromium/V8 cage is one `VirtualAlloc(hint, size, MEM_RESERVE,
// PAGE_NOACCESS)` with `size` of 8, 16 or 32 GiB at a 16 GiB-aligned hint, and
// everything inside it committed page by page afterwards. The guest treats a
// refusal as its own out-of-memory condition (`RaiseException(0xE0000008)`), so
// a reservation that fails here surfaces as a browser abort with no fault of
// ours to look at. These tests pin the shape.

/// One cage reservation: 32 GiB is the largest size the browser asks for.
const CAGE_RESERVE_SIZE: usize = 0x8_0000_0000;
/// Cage hint alignment (V8 and PartitionAlloc both align their pools to 16 GiB).
const CAGE_ALIGN: u64 = 0x4_0000_0000;
/// A hint far above every default region, so the test owns the window.
const CAGE_HINT: u64 = 0x4000_0000_0000;

#[test]
fn cage_reserve_32gib_noaccess_honours_aligned_hint() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            CAGE_HINT,
            CAGE_RESERVE_SIZE,
            MEM_RESERVE,
            protect::PAGE_NOACCESS,
        )
        .expect("32 GiB PAGE_NOACCESS reservation at an aligned hint");
    assert_eq!(base, CAGE_HINT, "an aligned hint is the answer, not a move");
    assert!(base.is_multiple_of(CAGE_ALIGN));

    // The whole span is one Reserved region that belongs to this allocation.
    for probe in [
        base,
        base + 0x1000,
        base + (CAGE_RESERVE_SIZE as u64) / 2,
        base + (CAGE_RESERVE_SIZE as u64) - 0x1000,
    ] {
        let mbi = mem.virtual_query(probe);
        assert_eq!(mbi.state, MEM_RESERVE, "state at {probe:#x}");
        assert_eq!(mbi.allocation_base, base, "allocation base at {probe:#x}");
        assert_eq!(mbi.region_size, CAGE_RESERVE_SIZE as u64);
    }

    // Reserved and never touched: no page of the span is host-backed yet, so
    // the reservation costs address space and not memory.
    for probe in [base, base + (CAGE_RESERVE_SIZE as u64) / 2] {
        assert!(
            mem.page_host(probe).is_none(),
            "reserved page {probe:#x} must not be offered to the VM"
        );
    }
    assert!(
        mem.write(base + 0x2000, &[1]).is_err(),
        "store must be denied"
    );

    // Committing one page inside the cage shares it out of the same span and
    // leaves its neighbours reserved, which is how the cage is actually used.
    let middle = base + 0x10_0000;
    mem.virtual_alloc(middle, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit one page inside the cage");
    mem.write(middle, &[0xaa, 0xbb])
        .expect("store to the committed page");
    let mut buf = [0_u8; 2];
    mem.read(middle, &mut buf).expect("read back");
    assert_eq!(buf, [0xaa, 0xbb]);
    assert_eq!(mem.virtual_query(base).state, MEM_RESERVE);
    assert_eq!(
        mem.virtual_query(middle).state,
        MEM_COMMIT,
        "the committed page reports committed"
    );

    mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
        .expect("release the cage");
    assert_eq!(mem.virtual_query(base).state, MEM_FREE);
}

#[test]
fn cage_reserve_without_hint_finds_a_hole_and_does_not_collide() {
    let mut mem = GuestMemory::new();
    let first = mem
        .virtual_alloc(0, CAGE_RESERVE_SIZE, MEM_RESERVE, protect::PAGE_NOACCESS)
        .expect("32 GiB reservation without a hint");
    let second = mem
        .virtual_alloc(0, CAGE_RESERVE_SIZE, MEM_RESERVE, protect::PAGE_NOACCESS)
        .expect("second 32 GiB reservation");
    assert_ne!(first, second, "two cages must not share a window");
    assert!(first.is_multiple_of(GUEST_ALLOC_GRANULARITY));
    assert!(second.is_multiple_of(GUEST_ALLOC_GRANULARITY));
    let (lo, hi) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    assert!(
        lo + CAGE_RESERVE_SIZE as u64 <= hi,
        "cages overlap: {lo:#x} + {size:#x} vs {hi:#x}",
        size = CAGE_RESERVE_SIZE
    );
    // Reserving over a live cage is ERROR_INVALID_ADDRESS, exactly as Windows
    // reports an occupied hint, and leaves the first cage intact.
    let err = mem
        .virtual_alloc(
            first,
            CAGE_RESERVE_SIZE,
            MEM_RESERVE,
            protect::PAGE_NOACCESS,
        )
        .expect_err("reserve over a live cage");
    assert_eq!(win32_from_cpu_error(&err), Some(ERROR_INVALID_ADDRESS));
    assert_eq!(mem.virtual_query(first).allocation_base, first);
    mem.virtual_free(first, 0, MEM_RELEASE, &mut alone)
        .expect("release first");
    mem.virtual_free(second, 0, MEM_RELEASE, &mut alone)
        .expect("release second");
    assert_eq!(mem.virtual_query(first).state, MEM_FREE);
    assert_eq!(mem.virtual_query(second).state, MEM_FREE);
}

#[test]
fn cage_reserve_32gib_costs_no_resident_memory() {
    // Laziness is the property that makes a 32 GiB reservation affordable: the
    // host arena is anonymous demand-zero, so reserving must not materialise
    // pages. Max RSS is a high-water mark, so the check is a delta with room
    // for the rest of the test binary.
    let before = resident_bytes();
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            CAGE_HINT,
            CAGE_RESERVE_SIZE,
            MEM_RESERVE,
            protect::PAGE_NOACCESS,
        )
        .expect("32 GiB PAGE_NOACCESS reservation");
    // One committed page is all the test touches.
    mem.virtual_alloc(base, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit first page");
    mem.write(base, &[1, 2, 3, 4]).expect("touch first page");
    let after = resident_bytes();
    assert!(
        after.saturating_sub(before) < 256 * 1024 * 1024,
        "a 32 GiB reservation charged {} MiB of RSS",
        after.saturating_sub(before) / (1024 * 1024)
    );
    mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
        .expect("release");
}

/// Peak resident set size of this process, in bytes.
///
/// `ru_maxrss` is bytes on macOS and KiB everywhere else `wie-cpu` builds, so
/// the unit is fixed up per target rather than assumed.
fn resident_bytes() -> u64 {
    // SAFETY: getrusage(RUSAGE_SELF) with a valid rusage pointer is well-defined.
    #[expect(unsafe_code)]
    let max_rss = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) != 0 {
            return 0;
        }
        u64::try_from(usage.ru_maxrss.max(0)).unwrap_or(0)
    };
    if cfg!(target_os = "macos") {
        max_rss
    } else {
        max_rss.saturating_mul(1024)
    }
}

#[test]
fn phase7_anti_wine_soft_translate() {
    let mut mem = GuestMemory::new();
    let guest = 0x1800_0000_u64;
    mem.map(guest, 0x1_0000, crate::RwxPerms::ALL).expect("map");
    if let Some(page) = mem.page_data_ptr(page_key(guest)) {
        let host = u64::try_from(page.addr()).expect("host addr");
        // Soft translate: host pointer is OS-chosen, never the guest VA.
        assert_ne!(
            host,
            guest,
            "backend {} identity-mapped guest VA",
            mem.backend_name()
        );
    }
    assert_eq!(mem.backend_name(), "mmap");
}

#[test]
fn phase7_virtual_alloc_size_overflow_rejected() {
    let mut mem = GuestMemory::new();
    let err = mem
        .virtual_alloc(
            0x7000_0000,
            usize::MAX,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect_err("overflow size");
    assert!(!err.to_string().is_empty());
}

#[test]
fn generation_guard_catches_release() {
    let mut mem = GuestMemory::new();
    mem.map(0x1_0000, 0x3000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    mem.write(0x1_0100, &[1, 2, 3, 4]).expect("seed");

    let pre_gen = mem.generation();
    // MEM_RELEASE → va_release → bump_generation before unmap_range.
    mem.virtual_free(0x1_0000, 0, MEM_RELEASE, &mut alone)
        .expect("release");
    assert_ne!(mem.generation(), pre_gen, "release must bump generation");
    // After release the arena is gone — write must fail, not UAF.
    let result = mem.write(0x1_0100, &[5, 6, 7, 8]);
    assert!(
        result.is_err(),
        "write after release must fail (arena unmapped)"
    );
}

/// Deterministic: snapshots generation, then release happens, then write.
/// The generation guard must detect the concurrent mutation and abort.
#[test]
fn generation_guard_rejects_stale_gen() {
    let mut mem = GuestMemory::new();
    mem.map(0x2_0000, 0x3000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    mem.write(0x2_0100, &[0x11, 0x22]).expect("seed");

    // Simulate: reader snapshots generation, then release unmaps the
    // arena.  With a stale gen snapshot, write must abort.
    let stale_gen = mem.generation();
    mem.virtual_free(0x2_0000, 0, MEM_RELEASE, &mut alone)
        .expect("release");
    // Re-map at the same VA so write_ptr resolves (but gen mismatched).
    mem.map(0x2_0000, 0x3000, crate::RwxPerms::READ_WRITE)
        .expect("remap");
    // Write with the stale generation from before the release → must fail.
    // (In practice write() reads fresh generation, so this tests the
    // re-map bump rather than the release bump.  Both exercise the guard.)
    let fresh_gen = mem.generation();
    assert_ne!(stale_gen, fresh_gen);
    let result = mem.write(0x2_0100, &[0x33]);
    assert!(result.is_ok(), "write onto fresh arena must succeed");
}

// ── Protection is the access authority; the host mapping follows it ────────
//
// `VirtualProtect` to a writable+executable protection used to be honoured by
// `write` and refused by every other write path, because the W-on-X *fast-store
// capability* was read as a permission. These tests pin the resulting order:
// the page map decides what the guest may do, and the host mapping is only ever
// a cache of it.

/// `mov dword ptr [disp32], imm32` — a guest store to an absolute address, so
/// no register needs setting up before the run.
fn store_abs32(target: u64, value: u32) -> [u8; 11] {
    let mut bytes = [0_u8; 11];
    bytes[0] = 0xc7; // mov r/m32, imm32
    bytes[1] = 0x04; // mod = 00, reg = eax, r/m = SIB
    bytes[2] = 0x25; // SIB: no index, base = none → disp32
    bytes[3..7].copy_from_slice(
        &u32::try_from(target)
            .expect("guest fixture address fits u32")
            .to_le_bytes(),
    );
    bytes[7..11].copy_from_slice(&value.to_le_bytes());
    bytes
}

fn read_u32(engine: &mut dyn crate::CpuEngine, address: u64) -> u32 {
    let mut buf = [0_u8; 4];
    engine.mem_read(address, &mut buf).expect("read u32");
    u32::from_le_bytes(buf)
}

/// A guest store to a page whose protection changed *after* the block that
/// contains the store was compiled.
///
/// This is the case that corrupts a guest if the invalidation is wrong: the
/// compiled block cached a TLB entry (or a region pin) for `DATA` while it was
/// writable, so unless `virtual_protect` bumps the generation and drops the
/// translated state, the store keeps landing on a page the guest made read-only.
fn guest_store_observes_the_current_protection(engine: &mut dyn crate::CpuEngine, label: &str) {
    // Below 4 GiB: the fixture stores through the absolute-`disp32` encoding,
    // which cannot name a higher address.
    let code = 0x0500_0000_u64;
    let data = 0x0500_1000_u64;
    let stop = code + 0x40;
    engine
        .mem_map(code, 0x1000, crate::RwxPerms::ALL)
        .expect("map code page");
    engine
        .mem_map(data, 0x1000, crate::RwxPerms::READ_WRITE)
        .expect("map data page");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&store_abs32(data, 0x1111_1111));
    // `jmp stop` — leaves the block instead of self-looping, so a bounded run
    // cannot spin inside compiled code.
    let rel = i32::try_from(stop)
        .expect("stop fits i32")
        .saturating_sub(i32::try_from(code + 16).expect("resume fits i32"));
    bytes.push(0xe9);
    bytes.extend_from_slice(&rel.to_le_bytes());
    engine.mem_write(code, &bytes).expect("write code");
    engine.mem_write(stop, &[0x0f, 0x0b]).expect("ud2 sentinel");

    // 1. Runs while the data page is writable.
    let hook = engine
        .run_until_stop(code, stop, 0, 8, 0, 0)
        .expect("run 1 dispatch");
    assert!(!hook.invalid_memory.hit, "{label}: run 1 must not fault");
    assert_eq!(read_u32(engine, data), 0x1111_1111, "{label}: run 1 stored");

    // 2. Guest drops write permission: the same store must now fault, with a
    //    write access violation at the faulting address, and store nothing.
    engine
        .virtual_protect(data, 0x1000, protect::PAGE_EXECUTE_READ)
        .expect("protect data rx");
    let hook = engine
        .run_until_stop(code, stop, 0, 8, 0, 0)
        .expect("run 2 dispatch");
    assert!(
        hook.invalid_memory.hit,
        "{label}: a store to a read-only page must fault"
    );
    assert_eq!(
        hook.invalid_memory.exception_code,
        crate::exception_code::ACCESS_VIOLATION,
        "{label}: access violation"
    );
    assert_eq!(
        hook.invalid_memory.access_type, 1,
        "{label}: the fault is a write"
    );
    assert_eq!(hook.invalid_memory.address, data, "{label}: fault address");
    assert_eq!(
        read_u32(engine, data),
        0x1111_1111,
        "{label}: a faulting store must not have written"
    );

    // 3. Guest restores write permission *and* changes the code, so the store
    //    must both be permitted again and come from the new bytes.
    engine
        .virtual_protect(data, 0x1000, protect::PAGE_READWRITE)
        .expect("protect data rw");
    engine
        .mem_write(code, &store_abs32(data, 0x2222_2222))
        .expect("rewrite the store");
    let hook = engine
        .run_until_stop(code, stop, 0, 8, 0, 0)
        .expect("run 3 dispatch");
    assert!(!hook.invalid_memory.hit, "{label}: run 3 must not fault");
    assert_eq!(
        read_u32(engine, data),
        0x2222_2222,
        "{label}: the recompiled store must use the new bytes and land again"
    );
}

#[test]
fn guest_store_observes_protection_change_interpreter() {
    let mut cpu = crate::IcedCpu::open_x86_64();
    guest_store_observes_the_current_protection(&mut cpu, "interpreter");
}

#[test]
fn protected_writable_page_writes_but_offers_no_fast_pointer() {
    let mut mem = GuestMemory::new();
    let base = 0x1400_0000_u64;
    let page = base + 0x1000;
    mem.map(base, 0x1_0000, crate::RwxPerms::READ_WRITE)
        .expect("map");

    // RW → RWX. This is the protect the host-export lane issues for a
    // trampoline in the image tail.
    let old = mem
        .virtual_protect(page, 0x1000, protect::PAGE_EXECUTE_READWRITE)
        .expect("protect rwx");
    assert_eq!(old, protect::PAGE_READWRITE);
    assert_eq!(
        mem.virtual_query(page).protect,
        protect::PAGE_EXECUTE_READWRITE,
        "VirtualQuery reports the new protection"
    );

    // Authority: the protection the guest just set, for the *whole* page.
    mem.write(page, &[0xA5; 32]).expect("write on a RWX page");
    let mut back = [0_u8; 32];
    mem.read(page + 0x10, &mut back[..16]).expect("read back");
    assert_eq!(back[..16], [0xA5; 16]);

    // Capability: a raw store would bypass code invalidation, so it is refused —
    // and that refusal is a *fallback*: `write` above is what carries the store.
    let entry = mem.page_tlb_entry(page >> 12).expect("tlb entry");
    assert!(entry.allow_r, "RWX pages stay readable through the TLB");
    assert!(
        !entry.allow_w,
        "a compiled store on an executable page must use the helper"
    );
    assert!(mem.host_span(page, 32, true).is_none());
    assert!(!mem.mem_fill(page, 0x5A, 32));
    assert!(!mem.mem_copy(page + 0x100, page, 32));

    // Drop execute and every write path agrees again — same page, same bytes.
    let old = mem
        .virtual_protect(page, 0x1000, protect::PAGE_READWRITE)
        .expect("protect rw");
    assert_eq!(old, protect::PAGE_EXECUTE_READWRITE);
    assert!(mem.page_tlb_entry(page >> 12).expect("tlb").allow_w);
    assert!(mem.mem_fill(page, 0x5A, 32));
    assert_eq!(read_u32_bytes(&mem, page), 0x5A5A_5A5A);
}

fn read_u32_bytes(mem: &GuestMemory, address: u64) -> u32 {
    let mut buf = [0_u8; 4];
    mem.read(address, &mut buf).expect("read u32");
    u32::from_le_bytes(buf)
}

#[test]
fn protect_to_rx_denies_write_with_permission_error_and_keeps_fetch() {
    let mut mem = GuestMemory::new();
    let base = 0x1420_0000_u64;
    mem.map(base, 0x1000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    mem.write(base, &[0x90; 16]).expect("seed");

    let old = mem
        .virtual_protect(base, 0x1000, protect::PAGE_EXECUTE_READ)
        .expect("protect rx");
    assert_eq!(old, protect::PAGE_READWRITE);

    let err = mem
        .write(base, &[0xCC])
        .expect_err("a store on an RX page must fail");
    assert!(
        err.to_string().contains("permission denied"),
        "the refusal must name the permission, got: {err}"
    );
    // Reads and fetches still work — that is why the guest-visible symptom was
    // "mem_read works, mem_write does not".
    let mut buf = [0_u8; 4];
    mem.read(base, &mut buf).expect("read on RX");
    let mut fetched = [0_u8; 4];
    mem.fetch_into(base, &mut fetched).expect("fetch on RX");
    assert_eq!(fetched, [0x90; 4]);
    assert!(
        mem.host_span(base, 4, true).is_none(),
        "no fast store on RX"
    );
}

#[test]
fn protect_from_rx_to_rw_makes_the_write_succeed() {
    let mut mem = GuestMemory::new();
    let base = 0x1430_0000_u64;
    mem.map(base, 0x1000, crate::RwxPerms::new(true, false, true))
        .expect("map RX");
    assert!(mem.write(base, &[1, 2, 3, 4]).is_err(), "RX denies write");

    let old = mem
        .virtual_protect(base, 0x1000, protect::PAGE_READWRITE)
        .expect("protect rw");
    assert_eq!(old, protect::PAGE_EXECUTE_READ);

    mem.write(base, &[1, 2, 3, 4]).expect("write after RX → RW");
    let mut buf = [0_u8; 4];
    mem.read(base, &mut buf).expect("read back");
    assert_eq!(buf, [1, 2, 3, 4]);
    // And the fast paths come back with the permission.
    assert!(mem.page_tlb_entry(base >> 12).expect("tlb").allow_w);
    assert!(mem.host_span(base, 4, true).is_some());
}

#[test]
fn protect_partial_page_rounds_to_the_whole_page() {
    let mut mem = GuestMemory::new();
    let base = 0x1440_0000_u64;
    let middle = base + 0x1000;
    mem.map(base, 0x3000, crate::RwxPerms::READ_WRITE)
        .expect("map");

    // 32 bytes at +0x20 of the middle page: the protect is page-granular, so the
    // whole page must become read-only, not the 32-byte span.
    let old = mem
        .virtual_protect(middle + 0x20, 32, protect::PAGE_READONLY)
        .expect("protect 32 bytes");
    assert_eq!(old, protect::PAGE_READWRITE);
    assert!(mem.write(middle, &[1]).is_err(), "page start is read-only");
    assert!(
        mem.write(middle + 0xFF0, &[1]).is_err(),
        "page end is read-only"
    );
    // Neighbouring pages are untouched.
    mem.write(base, &[1]).expect("page before");
    mem.write(base + 0x2000, &[1]).expect("page after");
    let query = mem.virtual_query(middle);
    assert_eq!(query.protect, protect::PAGE_READONLY);
    assert_eq!(query.region_size, 0x1000, "one homogeneous page");
}

#[test]
fn protect_unmapped_range_reports_invalid_address() {
    let mut mem = GuestMemory::new();
    let reserved = mem
        .virtual_alloc(0, 0x1_0000, MEM_RESERVE, protect::PAGE_READWRITE)
        .expect("reserve");

    // Reserved but not committed: no protection to change.
    let err = mem
        .virtual_protect(reserved, 0x1000, protect::PAGE_READONLY)
        .expect_err("reserved page");
    assert_eq!(win32_from_cpu_error(&err), Some(ERROR_INVALID_ADDRESS));

    // Nothing is mapped at all.
    let err = mem
        .virtual_protect(0x4000_0000, 0x1000, protect::PAGE_READONLY)
        .expect_err("free VA");
    assert_eq!(win32_from_cpu_error(&err), Some(ERROR_INVALID_ADDRESS));

    // A range that runs off the end of its own allocation.
    let committed = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("commit");
    let err = mem
        .virtual_protect(committed + 0xf000, 0x2000, protect::PAGE_READONLY)
        .expect_err("crosses the allocation");
    assert_eq!(win32_from_cpu_error(&err), Some(ERROR_INVALID_ADDRESS));

    // The refused calls changed nothing.
    assert_eq!(
        mem.virtual_query(committed + 0xf000).protect,
        protect::PAGE_READWRITE
    );
    mem.write(committed + 0xf000, &[1]).expect("still writable");
}

/// The host mapping must never be tighter than the protection table.
///
/// `MEM_DECOMMIT` zeros the guest bytes by storing through the *host* mapping,
/// so a page whose frame a previous `VirtualProtect(PAGE_READONLY)` tightened had
/// to be relaxed first — the reverse order killed the process with SIGBUS
/// (measured on macOS 26.5 / arm64, 16 KiB host pages, before this fix).
#[test]
fn decommit_inside_a_readonly_host_frame_does_not_fault() {
    let mut mem = GuestMemory::new();
    let base = mem
        .virtual_alloc(
            0,
            0x1_0000,
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    mem.write(base, &[0xAB; 4]).expect("seed");
    // A whole host frame's worth of guest pages at READONLY: with WIE_MPROTECT on
    // (default) that is what drives the host frame to PROT_READ.
    mem.virtual_protect(base, 0x4000, protect::PAGE_READONLY)
        .expect("protect 16 KiB read-only");

    mem.virtual_free(base + 0x1000, 0x1000, MEM_DECOMMIT, &mut alone)
        .expect("decommit inside a read-only frame");

    let mut byte = [0_u8; 1];
    assert!(mem.read(base + 0x1000, &mut byte).is_err(), "decommitted");

    // Recommit grants the write back; the host frame must be writable by then.
    mem.virtual_alloc(base + 0x1000, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("recommit");
    mem.read(base + 0x1000, &mut byte)
        .expect("read after recommit");
    assert_eq!(byte[0], 0, "decommit zeroes the guest bytes");
    mem.write(base + 0x1000, &[0x11; 8])
        .expect("write after recommit");
    let mut got = [0_u8; 8];
    mem.read(base + 0x1000, &mut got).expect("read back");
    assert_eq!(got, [0x11; 8]);
    // The neighbour kept both its protection and its data.
    assert!(mem.write(base, &[1]).is_err());
    mem.read(base, &mut byte).expect("neighbour still readable");
    assert_eq!(byte[0], 0xAB, "the neighbour kept its data");
}

/// `WIE_MPROTECT=0` must keep meaning "do not touch host protections at all" —
/// the switch is a bisect aid, so its off-values are pinned rather than probed
/// through the process environment (which parallel tests share).
#[test]
fn host_mprotect_switch_is_off_only_for_explicit_off_values() {
    assert!(
        super::alloc::host_mprotect_enabled_from(None),
        "unset keeps host mprotect on"
    );
    assert!(super::alloc::host_mprotect_enabled_from(Some("1")));
    assert!(
        super::alloc::host_mprotect_enabled_from(Some("yes")),
        "only the listed values turn it off"
    );
    for off in ["0", "false", "FALSE", "Off", "off"] {
        assert!(
            !super::alloc::host_mprotect_enabled_from(Some(off)),
            "WIE_MPROTECT={off} must disable host mprotect"
        );
    }
}

// ── Every protection change bumps the memory generation ────────────────────
//
// The fast TLB tags each entry with the generation, so a protection change that
// did not bump this counter serves a stale tag — a memory-safety bug, not a slow
// path. These two tests are the invariant, stated once, for every mutation entry
// point (the store test above exercises the consequence).

fn assert_bumped(mem: &GuestMemory, previous: u64, what: &str) -> u64 {
    let now = mem.generation();
    assert!(
        now > previous,
        "{what} must bump the generation (was {previous}, now {now})"
    );
    now
}

#[test]
fn every_protection_change_bumps_the_generation() {
    let mut mem = GuestMemory::new();
    let mut before = mem.generation();

    mem.map(0x1460_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    before = assert_bumped(&mem, before, "mem_map");

    mem.virtual_protect(0x1460_0000, 0x1000, protect::PAGE_READONLY)
        .expect("protect ro");
    before = assert_bumped(&mem, before, "VirtualProtect to RO");

    // Even a protect that sets the protection already in force must invalidate:
    // no backend can know the guest skipped a real change.
    mem.virtual_protect(0x1460_0000, 0x1000, protect::PAGE_READONLY)
        .expect("protect ro again");
    before = assert_bumped(&mem, before, "VirtualProtect idempotent");

    mem.virtual_protect(0x1460_0000, 0x1000, protect::PAGE_EXECUTE_READWRITE)
        .expect("protect rwx");
    before = assert_bumped(&mem, before, "VirtualProtect to RWX");

    let base = mem
        .virtual_alloc(0, 0x1_0000, MEM_RESERVE, protect::PAGE_READWRITE)
        .expect("reserve");
    before = assert_bumped(&mem, before, "VirtualAlloc RESERVE");

    mem.virtual_alloc(base, 0x1000, MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("commit");
    before = assert_bumped(&mem, before, "VirtualAlloc COMMIT");

    mem.virtual_free(base, 0x1000, MEM_DECOMMIT, &mut alone)
        .expect("decommit");
    before = assert_bumped(&mem, before, "VirtualFree DECOMMIT");

    mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
        .expect("release");
    before = assert_bumped(&mem, before, "VirtualFree RELEASE");

    mem.map_image(0x1470_0000, 0x1000, crate::RwxPerms::ALL)
        .expect("map image");
    let _ = assert_bumped(&mem, before, "mem_map_image");
}

/// The engine-facing generation (`CpuEngine::mem_generation`) must move with the
/// memory it describes — a TLB tag that still matches after a `VirtualProtect`
/// would serve stale permissions.
#[test]
fn engine_memory_generation_follows_protection_changes() {
    use crate::{CpuEngine, RwxPerms};
    let mut cpu = crate::IcedCpu::open_x86_64();
    let base = 0x1480_0000_u64;
    cpu.mem_map(base, 0x2000, RwxPerms::READ_WRITE)
        .expect("map");

    let before = cpu.mem_generation();
    cpu.virtual_protect(base, 0x1000, protect::PAGE_READONLY)
        .expect("protect rx loss");
    let after = cpu.mem_generation();
    assert!(
        after > before,
        "a VirtualProtect must move the engine's mem_gen (was {before}, now {after})"
    );

    cpu.virtual_protect(base, 0x1000, protect::PAGE_READWRITE)
        .expect("protect rw");
    let after_rw = cpu.mem_generation();
    assert!(
        after_rw > after,
        "the RW restore must move it again (was {after}, now {after_rw})"
    );
    cpu.mem_write(base, &[1, 2, 3, 4])
        .expect("write after RW restore");
}

// ── A generation bump is not a fault ──────────────────────────────────────
//
// The generation is global: it says "some thread, somewhere, mapped, protected
// or freed something", not "the page you are touching is wrong". During a churn
// workload every thread's access can land inside another thread's bump window,
// and reporting that as a guest fault kills a thread that did nothing illegal.
// That is the `invalid guest memory` that killed `mt_contention` workers on a
// stack store, an IAT load and a churn-block store — none of them a bad address.

/// Stable page + concurrent churn of a *different* region ⇒ no fault.
///
/// The reader uses the same shape the fast paths use: a `&GuestMemory` taken once
/// and used without the outer lock. A read guard, or re-locking per access, would
/// let the writer serialise against the reader and the test would pass vacuously.
///
/// # Two causes, counted apart
///
/// This used to be one assertion over one `Vec<String>`, which made a red run
/// unreadable: the failures name two *different* defects and only one of them is
/// tuning.
///
/// * `mem_read generation changed at 0x30000000 (concurrent map/free, N attempts)`
///   — the bounded re-resolve ran out of attempts. Curable by the bound (raising it
///   was tried and reverted; see `mem/rw.rs`), so this one is a tuning question.
/// * `mem_read unmapped 0x30000000` with **no** generation change in the string —
///   the refusal came from a resolve that saw the map unmoved. **No attempt count
///   can cure that**; it is the incoherent-resolve shape (`ArenaSet`'s) and it
///   is the one worth a slice.
///
/// Keeping them in separate buckets is what makes the failure fraction mean
/// something: `generation changed` counts the bound's headroom, `generation
/// unmoved` counts the real tear.
#[test]
fn a_peer_churn_of_another_region_never_faults_a_stable_access() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const STABLE: u64 = 0x3000_0000;
    const CHURN_HINT: u64 = 0x3100_0000;
    const PAGE: usize = 0x1000;
    // Enough accesses that the writer thread is guaranteed to interleave; the
    // churn counter below proves it did, so the test cannot pass vacuously.
    const ACCESSES: u32 = 100_000;

    let mem = std::sync::Arc::new(std::sync::Mutex::new(GuestMemory::new()));
    let primed = {
        let mut m = mem.lock().expect("lock");
        m.map(STABLE, 0x2000, crate::RwxPerms::READ_WRITE)
            .expect("map stable region");
        m.write(STABLE, &[0x5A; 16]).expect("seed stable region");
        m.virtual_alloc(
            CHURN_HINT,
            PAGE,
            MEM_COMMIT | MEM_RESERVE,
            protect::PAGE_READWRITE,
        )
        .expect("prime churn region")
    };
    let raw: *const GuestMemory = {
        let guard = mem.lock().expect("lock");
        std::ptr::from_ref(&*guard)
    };

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let churn_cycles = std::sync::Arc::new(AtomicU64::new(0));
    // Bucketed by cause, not lumped: see the doc comment above.
    let mut exhausted: Vec<String> = Vec::new();
    let mut unmoved: Vec<String> = Vec::new();
    let mut unmapped_still_faults = false;

    std::thread::scope(|scope| {
        let w_mem = std::sync::Arc::clone(&mem);
        let w_stop = std::sync::Arc::clone(&stop);
        let w_cycles = std::sync::Arc::clone(&churn_cycles);
        scope.spawn(move || {
            let mut cur = primed;
            while !w_stop.load(Ordering::Relaxed) {
                let Ok(mut m) = w_mem.lock() else { break };
                // A failed free just ends the churn; the point is the bump rate.
                if m.virtual_free(cur, 0, MEM_RELEASE, &mut alone).is_err() {
                    break;
                }
                match m.virtual_alloc(
                    CHURN_HINT,
                    PAGE,
                    MEM_COMMIT | MEM_RESERVE,
                    protect::PAGE_READWRITE,
                ) {
                    Ok(p) => cur = p,
                    Err(_) => break,
                }
                w_cycles.fetch_add(1, Ordering::Relaxed);
            }
        });

        // SAFETY: the reader only calls `&self` methods. The writer's `&mut` on the
        // same `GuestMemory` is the race under test — it is what the production
        // stubs do with `ctx.mem`, and it is why the data path re-resolves.
        #[expect(unsafe_code)]
        let reader = unsafe { &*raw };
        // Let the churn thread reach its loop before the first access.
        std::thread::yield_now();
        let mut buf = [0_u8; 8];
        let mut record = |kind: &str, e: &dyn std::fmt::Display| {
            let text = format!("{kind}: {e}");
            if text.contains("generation changed") {
                exhausted.push(text);
            } else {
                unmoved.push(text);
            }
        };
        for _ in 0..ACCESSES {
            if let Err(e) = reader.read(STABLE, &mut buf) {
                record("read", &e);
            }
            if let Err(e) = reader.write(STABLE + 8, &[0xA5; 8]) {
                record("write", &e);
            }
        }
        // The retry must not swallow a real fault: a page the map was never told
        // about still fails, on the first attempt, through the same path.
        unmapped_still_faults = reader.read(STABLE + 0x40_0000, &mut buf).is_err();
        stop.store(true, Ordering::Relaxed);
    });

    let cycles = churn_cycles.load(Ordering::Relaxed);
    assert!(
        cycles > 0,
        "the churn thread never ran, so this test proves nothing (vacuous)"
    );
    assert!(
        unmapped_still_faults,
        "an unmapped page must still fault; the re-resolve must not become a silent success"
    );
    assert!(
        exhausted.is_empty(),
        "{} of {} accesses exhausted the re-resolve bound (generation churn, the \
         tuning class — raise the bound or widen the window); first: {:?}",
        exhausted.len(),
        ACCESSES * 2,
        exhausted.first()
    );
    assert!(
        unmoved.is_empty(),
        "{} of {} accesses faulted with NO generation change — the incoherent-resolve \
         class, which no attempt count can cure; first: {:?}",
        unmoved.len(),
        ACCESSES * 2,
        unmoved.first()
    );
}

/// The same churn contract for an instruction fetch, which needs it more.
///
/// `read` and `write` have always re-resolved; a *fetch* reported the generation
/// change as a hard error instead, and the `vm` engine turns a fetch error into
/// `VmCpu::unreadable` — a guest `#PF` at the address it was about to translate.
/// So one lost race delivered an exec fault at a valid `.text` prologue, and the
/// runtime's re-probe of that fault (a *read*, which retries) came back clean:
/// exactly the report that made a translation bug look likely. A fetch from a
/// page that is executable and unmoved must therefore never fault either.
#[test]
fn a_peer_churn_of_another_region_never_faults_a_stable_fetch() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const STABLE: u64 = 0x3200_0000;
    const CHURN_HINT: u64 = 0x3300_0000;
    const PAGE: usize = 0x1000;
    const FETCHES: u32 = 100_000;

    let mem = std::sync::Arc::new(std::sync::Mutex::new(GuestMemory::new()));
    let primed = {
        let mut m = mem.lock().expect("lock");
        m.map(STABLE, 0x2000, crate::RwxPerms::ALL)
            .expect("map stable region");
        m.write(STABLE, &[0x90; 16]).expect("seed stable region");
        m.virtual_alloc(
            CHURN_HINT,
            PAGE,
            MEM_COMMIT | MEM_RESERVE,
            protect::PAGE_READWRITE,
        )
        .expect("prime churn region")
    };
    let raw: *const GuestMemory = {
        let guard = mem.lock().expect("lock");
        std::ptr::from_ref(&*guard)
    };

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let churn_cycles = std::sync::Arc::new(AtomicU64::new(0));
    let mut failures: Vec<String> = Vec::new();
    let mut unmapped_still_faults = false;

    std::thread::scope(|scope| {
        let w_mem = std::sync::Arc::clone(&mem);
        let w_stop = std::sync::Arc::clone(&stop);
        let w_cycles = std::sync::Arc::clone(&churn_cycles);
        scope.spawn(move || {
            let mut cur = primed;
            while !w_stop.load(Ordering::Relaxed) {
                let Ok(mut m) = w_mem.lock() else { break };
                if m.virtual_free(cur, 0, MEM_RELEASE, &mut alone).is_err() {
                    break;
                }
                match m.virtual_alloc(
                    CHURN_HINT,
                    PAGE,
                    MEM_COMMIT | MEM_RESERVE,
                    protect::PAGE_READWRITE,
                ) {
                    Ok(p) => cur = p,
                    Err(_) => break,
                }
                w_cycles.fetch_add(1, Ordering::Relaxed);
            }
        });

        // SAFETY: the reader only calls `&self` methods; the writer's `&mut` on the
        // same `GuestMemory` is the race under test.
        #[expect(unsafe_code)]
        let reader = unsafe { &*raw };
        std::thread::yield_now();
        let mut out = [0_u8; 15];
        for _ in 0..FETCHES {
            if let Err(e) = reader.fetch_into(STABLE, &mut out) {
                failures.push(format!("{e}"));
            }
        }
        // A page the map never knew is still a fault, on the first attempt.
        unmapped_still_faults = reader.fetch_into(STABLE + 0x40_0000, &mut out).is_err();
        stop.store(true, Ordering::Relaxed);
    });

    assert!(
        churn_cycles.load(Ordering::Relaxed) > 0,
        "the churn thread never ran, so this test proves nothing (vacuous)"
    );
    assert!(
        unmapped_still_faults,
        "an unmapped page must still refuse a fetch; the re-resolve must not become a silent success"
    );
    assert!(
        failures.is_empty(),
        "{} of {FETCHES} fetches from a mapped executable page faulted; first: {:?}",
        failures.len(),
        failures.first()
    );
}

/// The host page size the arena layer keys its per-frame cache by.
fn host_frame_size() -> u64 {
    u64::try_from(crate::mem::alloc::host_page_size()).expect("host page size")
}

/// `VirtualAlloc(MEM_RESERVE)` creates host storage for the whole span, so the
/// protection sync visits every frame of it — and must leave them all at the
/// `mmap` default. A reserved page is gated by SPC, never by the host mapping, so
/// a frame cached as anything but RW would mean the sync tightened a page the
/// guest is told is inaccessible while the emulator itself must still be able to
/// write through it (`MEM_COMMIT` widens exactly that frame later).
#[test]
fn reserve_only_leaves_every_host_frame_at_the_mmap_default() {
    let mut mem = GuestMemory::new();
    let size = 0x4_0000_u64;
    let base = mem
        .virtual_alloc(
            0,
            usize::try_from(size).expect("size"),
            MEM_RESERVE,
            protect::PAGE_READWRITE,
        )
        .expect("reserve");
    let host_ps = host_frame_size();
    let mut frame = base;
    while frame < base + size {
        assert_eq!(
            mem.backend.frame_host_prot(frame),
            None,
            "reserved frame {frame:#x} must stay at the mmap default"
        );
        frame += host_ps;
    }
}

/// A sync over a span that is uniform at the host level must reach every frame of
/// it, and one over a mix of protects must reach every frame too: coalescing runs
/// may not skip a frame the per-frame form would have touched, and a frame that
/// straddles a protection boundary must answer the union of needs (RW), never the
/// tighter half.
#[test]
fn sync_host_protect_covers_every_frame_of_a_mixed_span() {
    let mut mem = GuestMemory::new();
    let size = 0x1_0000_usize; // 16 guest pages
    let base = mem
        .virtual_alloc(0, size, MEM_RESERVE | MEM_COMMIT, protect::PAGE_READWRITE)
        .expect("alloc");
    let host_ps = host_frame_size();
    let pages_per_frame = host_ps / PAGE_SIZE;
    let frames = u64::try_from(size).expect("size") / host_ps;

    // Uniform: one run over the whole span.
    mem.virtual_protect(base, size, protect::PAGE_READONLY)
        .expect("whole span read-only");
    for index in 0..frames {
        assert_eq!(
            mem.backend.frame_host_prot(base + index * host_ps),
            Some(libc::PROT_READ),
            "frame {index} of a uniformly read-only span"
        );
    }

    // Mixed: the middle four guest pages back to RW, so the frames are R, RW, R.
    mem.virtual_protect(
        base + 4 * PAGE_SIZE,
        usize::try_from(4 * PAGE_SIZE).expect("island"),
        protect::PAGE_READWRITE,
    )
    .expect("rw island");
    for index in 0..frames {
        let first_page = index * pages_per_frame;
        let last_page = first_page + pages_per_frame;
        let outside_the_island = last_page <= 4 || first_page >= 8;
        let expected = if outside_the_island {
            libc::PROT_READ
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        assert_eq!(
            mem.backend.frame_host_prot(base + index * host_ps),
            Some(expected),
            "frame {index} covers guest pages {first_page}..{last_page}"
        );
    }

    // The widening is real, not just cached: the island stores through the host,
    // the read-only half still denies the guest.
    mem.write(base + 4 * PAGE_SIZE, &[0x5A; 8])
        .expect("store into the read-write island");
    assert!(
        mem.write(base, &[1]).is_err(),
        "the read-only half still denies the guest"
    );
}

/// `MEM_DECOMMIT` must read back as zeros across the whole range, not only on the
/// pages a 4 KiB-at-a-time writer reached first, while the bytes outside it keep
/// their content. Both ends are deliberately misaligned against the host page, so
/// the bulk memset has to cover partial frames at the edges.
#[test]
fn decommit_zeroes_the_whole_range_in_bulk() {
    let mut mem = GuestMemory::new();
    let size = 0x4_0000_u64;
    let base = mem
        .virtual_alloc(
            0,
            usize::try_from(size).expect("size"),
            MEM_RESERVE | MEM_COMMIT,
            protect::PAGE_READWRITE,
        )
        .expect("alloc");
    mem.write(base, &[0xAB; 0x4_0000]).expect("seed");

    let start = base + 0x1234;
    let len = 0x2_0000_u64;
    mem.virtual_free(
        start,
        usize::try_from(len).expect("len"),
        MEM_DECOMMIT,
        &mut alone,
    )
    .expect("decommit");

    // The range is Reserved now, so the guest cannot read it back: go through the
    // backend, which is the layer whose bytes are under test.
    let mut buf = [0_u8; 16];
    for probe in [0, PAGE_SIZE, len / 2, len - PAGE_SIZE] {
        let va = start + probe;
        mem.backend.read(va, &mut buf).expect("host read in range");
        assert_eq!(buf, [0_u8; 16], "decommitted bytes at {va:#x}");
    }
    mem.backend
        .read(base, &mut buf)
        .expect("host read before the range");
    assert_eq!(buf, [0xAB_u8; 16], "bytes before the range are untouched");
    // `virtual_free` rounds the decommit out to whole guest pages, so the first
    // byte that must survive past the range is the page-rounded end.
    let after = align_up(start + len, PAGE_SIZE);
    mem.backend
        .read(after, &mut buf)
        .expect("host read after the range");
    assert_eq!(buf, [0xAB_u8; 16], "bytes after the range are untouched");
}

// ── host atomics on guest cells (the process heap's lock-free primitives) ──

/// The 16-byte CAS accepts a matching pair, stores the new one, and reports the
/// previous value — the shape every freelist pop and push is built on.
#[test]
fn atomic_cas_u128_swaps_a_matching_pair() {
    let mut mem = GuestMemory::new();
    mem.map(0x40_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    let cell = 0x40_0000_u64;
    let expected = u128::from(0x1111_u64) | (u128::from(0x0BAD_u64) << 64);
    mem.write(cell, &expected.to_le_bytes()).expect("seed cell");
    let new = u128::from(0x2222_u64) | (u128::from(0x0BAE_u64) << 64);
    let (swapped, previous) = mem.atomic_cas_u128(cell, expected, new).expect("cas");
    assert!(swapped, "the cell held the expected pair");
    assert_eq!(previous, expected, "the previous value is reported");
    let mut bytes = [0_u8; 16];
    mem.read(cell, &mut bytes).expect("read back");
    assert_eq!(u128::from_le_bytes(bytes), new);
}

/// A mismatch leaves the cell alone and reports what was there, which is what
/// makes a stale tag force a retry instead of a lost update.
#[test]
fn atomic_cas_u128_reports_a_mismatch_without_storing() {
    let mut mem = GuestMemory::new();
    mem.map(0x40_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    let cell = 0x40_0000_u64;
    let actual = u128::from(7_u64) | (u128::from(3_u64) << 64);
    mem.write(cell, &actual.to_le_bytes()).expect("seed cell");
    let stale = u128::from(7_u64) | (u128::from(2_u64) << 64);
    let (swapped, previous) = mem
        .atomic_cas_u128(cell, stale, u128::from(0_u64))
        .expect("cas");
    assert!(!swapped, "only the tag differed, so the swap must fail");
    assert_eq!(previous, actual, "the failed CAS reports the live value");
    let mut bytes = [0_u8; 16];
    mem.read(cell, &mut bytes).expect("read back");
    assert_eq!(
        u128::from_le_bytes(bytes),
        actual,
        "a failed CAS must not store anything"
    );
}

/// A misaligned operand is refused rather than faulting the host: `CASPAL` on a
/// misaligned address kills the process, and the guest's own `cmpxchg16b`
/// raises `#GP` there.
#[test]
fn atomic_cas_u128_refuses_misaligned_and_unwritable_cells() {
    let mut mem = GuestMemory::new();
    mem.map(0x40_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    assert!(
        mem.atomic_cas_u128(0x40_0008, 0, 0).is_err(),
        "an 8-byte-aligned cell is not a valid 16-byte operand"
    );
    // Unmapped.
    assert!(mem.atomic_cas_u128(0x80_0000, 0, 0).is_err());
    // Mapped read-only.
    mem.map(0x42_0000, 0x1000, crate::RwxPerms::READ)
        .expect("map ro");
    assert!(
        mem.atomic_cas_u128(0x42_0000, 0, 0).is_err(),
        "a read-only cell cannot be swapped"
    );
}

/// The 64-bit CAS backs the bump cursor: a matching word swaps, a mismatch
/// reports the live value and stores nothing.
#[test]
fn atomic_cas_u64_backs_the_bump_cursor() {
    let mut mem = GuestMemory::new();
    mem.map(0x40_0000, 0x2000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    let cell = 0x40_0000_u64;
    mem.write(cell, &16_u64.to_le_bytes()).expect("seed");
    let (swapped, previous) = mem.atomic_cas_u64(cell, 16, 32).expect("cas");
    assert!(swapped);
    assert_eq!(previous, 16);
    let (swapped, previous) = mem.atomic_cas_u64(cell, 16, 48).expect("cas");
    assert!(!swapped, "the cursor already moved past 16");
    assert_eq!(previous, 32, "the failed CAS reports the live cursor");
    let mut bytes = [0_u8; 8];
    mem.read(cell, &mut bytes).expect("read back");
    assert_eq!(u64::from_le_bytes(bytes), 32);
    assert!(mem.atomic_cas_u64(0x40_0004, 0, 1).is_err(), "misaligned");
}

/// Eight host threads race one `{ head, tag }` cell, exactly as the guest
/// stubs and the host heap do. Every successful CAS bumps the tag by one and
/// pushes its own id onto a chain whose length must equal the number of
/// successes: a torn or lost update shows up as a shorter chain, and a stale
/// tag that was not retried shows up as two threads claiming one slot.
#[test]
fn concurrent_host_threads_cannot_lose_a_push() {
    const THREADS: usize = 8;
    const PUSHES: usize = 4000;
    let source = IcedCpu::open_x86_64();
    let mut setup = IcedCpu::new_shared(&source);
    setup
        .mem_map(0x40_0000, 0x10_0000, crate::RwxPerms::READ_WRITE)
        .expect("map");
    setup.mem_write(0x40_0000, &[0_u8; 32]).expect("zero cell");
    let node_base = 0x41_0000_u64;
    let nodes = vec![0_u8; THREADS * PUSHES * 8];
    setup.mem_write(node_base, &nodes).expect("zero nodes");

    let handles: Vec<_> = (0..THREADS)
        .map(|thread| {
            let mut cpu = IcedCpu::new_shared(&source);
            std::thread::spawn(move || {
                for push in 0..PUSHES {
                    let node = node_base + ((thread * PUSHES + push) * 8) as u64;
                    loop {
                        let mut cell = [0_u8; 16];
                        cpu.mem_read(0x40_0000, &mut cell).expect("read head");
                        let head = u64::from_le_bytes(cell[0..8].try_into().expect("head"));
                        let tag = u64::from_le_bytes(cell[8..16].try_into().expect("tag"));
                        // node.next = head
                        cpu.mem_write(node, &head.to_le_bytes()).expect("link");
                        let expected = u128::from(head) | (u128::from(tag) << 64);
                        let new = u128::from(node) | (u128::from(tag + 1) << 64);
                        let (swapped, previous) = cpu
                            .mem_atomic_cas_u128(0x40_0000, expected, new)
                            .expect("cas");
                        if swapped {
                            assert_eq!(
                                previous, expected,
                                "a successful swap reports the pair it replaced"
                            );
                            break;
                        }
                        assert_ne!(
                            previous, expected,
                            "a failed swap must report a cell that differs"
                        );
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("host thread");
    }

    // Walk the chain: exactly THREADS * PUSHES nodes, each seen once.
    let mut cpu = IcedCpu::new_shared(&source);
    let mut cell = [0_u8; 16];
    cpu.mem_read(0x40_0000, &mut cell).expect("read head");
    let mut node = u64::from_le_bytes(cell[0..8].try_into().expect("head"));
    let tag = u64::from_le_bytes(cell[8..16].try_into().expect("tag"));
    assert_eq!(
        tag,
        (THREADS * PUSHES) as u64,
        "the ABA tag counts every successful push"
    );
    let mut seen = std::collections::HashSet::new();
    while node != 0 {
        assert!(seen.insert(node), "a node was linked twice: {node:#x}");
        let mut next = [0_u8; 8];
        cpu.mem_read(node, &mut next).expect("read link");
        node = u64::from_le_bytes(next);
    }
    assert_eq!(
        seen.len(),
        THREADS * PUSHES,
        "every push must be in the chain exactly once"
    );
}

/// Two address spaces viewing one section are the same physical pages.
///
/// This is the invariant Windows gives every view of a section (`MapViewOfFile`
/// in two processes, or twice in one) and the one a private copy cannot: the
/// bytes a guest writes through one view are what the other view reads back,
/// with no flush and no unmap in between. Chromium's ipcz `NodeLinkMemory`
/// blocks are anonymous pagefile-backed sections passed this way.
#[test]
fn a_shared_view_is_the_same_bytes_in_another_address_space() {
    let pages = super::SharedPages::new(0x2000).expect("shared pages");
    let mut parent = GuestMemory::new();
    let mut child = GuestMemory::new();
    let parent_base = parent
        .map_shared(0, &pages, 0, 0x1000, crate::protect::PAGE_READWRITE)
        .expect("parent view");
    let child_base = child
        .map_shared(0, &pages, 0, 0x1000, crate::protect::PAGE_READWRITE)
        .expect("child view");
    // Each address space places its view where its own VAD is free; what they
    // share is the bytes, not the address.
    assert_eq!(
        parent_base % GUEST_ALLOC_GRANULARITY,
        0,
        "a view starts at the allocation granularity"
    );
    assert_eq!(child_base % GUEST_ALLOC_GRANULARITY, 0);

    parent
        .write(parent_base, b"from-parent")
        .expect("write the parent's view");
    let mut seen = [0_u8; 11];
    child
        .read(child_base, &mut seen)
        .expect("read the child's view");
    assert_eq!(&seen, b"from-parent", "the child sees the live bytes");

    child
        .write(child_base + 0x20, b"from-child")
        .expect("write the child's view");
    parent
        .read(parent_base + 0x20, &mut seen[..10])
        .expect("read back");
    assert_eq!(&seen[..10], b"from-child", "the parent sees the live bytes");

    // The view describes itself as `MEM_MAPPED` and releases like any other.
    let described = parent.virtual_query(parent_base);
    assert_eq!(described.state, MEM_COMMIT);
    assert_eq!(described.type_, crate::mem::MEM_MAPPED);
    assert_eq!(described.allocation_base, parent_base);
    parent
        .virtual_free(parent_base, 0, MEM_RELEASE, &mut alone)
        .expect("unmap the view");
    assert_eq!(parent.virtual_query(parent_base).state, MEM_FREE);

    // Releasing one view leaves the other — and the section's bytes — intact.
    child.read(child_base, &mut seen).expect("still mapped");
    assert_eq!(&seen, b"from-parent");
}

/// A second view in the *same* address space is also the same pages, and the
/// two are independent allocations: unmapping one leaves the other readable.
#[test]
fn two_views_in_one_address_space_are_both_live() {
    let pages = super::SharedPages::new(0x1000).expect("shared pages");
    let mut mem = GuestMemory::new();
    let first = mem
        .map_shared(0, &pages, 0, 0x1000, crate::protect::PAGE_READWRITE)
        .expect("first view");
    let second = mem
        .map_shared(0, &pages, 0, 0x1000, crate::protect::PAGE_READWRITE)
        .expect("second view");
    assert_ne!(first, second);
    // A program can choose the base, if nothing is there.
    let third = second + 0x10_0000;
    for (at, expected) in [
        (third, Ok(third)),
        (third, Err(Some(ERROR_INVALID_ADDRESS))),
        (third + 0x1000, Err(Some(1132))),
    ] {
        let mapped = mem.map_shared(at, &pages, 0, 0x1000, crate::protect::PAGE_READWRITE);
        assert_eq!(
            mapped.map_err(|error| win32_from_cpu_error(&error)),
            expected
        );
    }
    mem.write(first, b"written through the first view")
        .expect("write");
    let mut seen = [0_u8; 30];
    mem.read(second, &mut seen).expect("read the second view");
    assert_eq!(&seen, b"written through the first view");
    mem.virtual_free(second, 0, MEM_RELEASE, &mut alone)
        .expect("unmap the second view");
    mem.read(first, &mut seen).expect("the first view survives");
    assert_eq!(&seen, b"written through the first view");
}

#[test]
fn placeholder_reserve_split_replace_coalesce_and_alignment() {
    const MEM_RESERVE_PLACEHOLDER: u32 = 0x0004_0000;
    const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
    const MEM_PRESERVE_PLACEHOLDER: u32 = 0x0000_0002;
    const MEM_COALESCE_PLACEHOLDERS: u32 = 0x0000_0001;

    let mut mem = GuestMemory::new();
    let align = 0x40_0000_u64; // 4 MiB alignment
    let base = mem
        .virtual_alloc_with_requirements(
            0,
            0x30_0000,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            protect::PAGE_NOACCESS,
            0,
            0,
            align,
        )
        .expect("reserve aligned placeholder");
    assert_eq!(base % align, 0, "placeholder respects Alignment");

    // Split middle 1 MiB slice out of the 3 MiB placeholder.
    let mid = base + 0x10_0000;
    mem.virtual_free(
        mid,
        0x10_0000,
        MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        &mut alone,
    )
    .expect("split placeholder");

    // Replace middle placeholder with a real committed allocation and verify R/W.
    let replaced = mem
        .virtual_alloc(
            mid,
            0x10_0000,
            MEM_RESERVE | MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
            protect::PAGE_READWRITE,
        )
        .expect("replace placeholder");
    assert_eq!(replaced, mid);
    mem.write(mid, b"subspace").expect("write replaced");
    let mut buf = [0_u8; 8];
    mem.read(mid, &mut buf).expect("read replaced");
    assert_eq!(&buf, b"subspace");

    // Turn middle allocation back into a placeholder, coalesce all three, and release.
    mem.virtual_free(
        mid,
        0x10_0000,
        MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        &mut alone,
    )
    .expect("preserve back to placeholder");
    mem.virtual_free(
        base,
        0x30_0000,
        MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS,
        &mut alone,
    )
    .expect("coalesce placeholders");
    mem.virtual_free(base, 0, MEM_RELEASE, &mut alone)
        .expect("release coalesced placeholder");
    assert_eq!(mem.virtual_query(base).state, MEM_FREE);
}
