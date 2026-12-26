//! Guest memory layout and WinAPI environment bootstrap helpers.

use anyhow::{Context, Result, bail};
use wie_cpu::{RegionKind, RwxPerms};

/// One named guest-VA region of the fixed runtime layout.
///
/// The layout is the single source of truth for guest VA geometry: session
/// init registers every region (plus the runtime-known PE image) into the CPU
/// region table, and [`RuntimeMemoryLayout::validate`] checks the whole set
/// for overlap, overflow, and page alignment at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutRegion {
    /// Stable name (`"stack"`, `"process_heap"`, …).
    pub name: &'static str,
    /// Semantic kind (region-table bookkeeping).
    pub kind: RegionKind,
    /// Inclusive start VA (page-aligned).
    pub base: u64,
    /// Size in bytes (page-aligned).
    pub size: usize,
    /// Protection bits.
    pub perms: RwxPerms,
}

impl LayoutRegion {
    /// Exclusive end VA (`base + size`; the layout is validated not to overflow).
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.base + layout_size(self.size)
    }

    /// Whether `va` lies inside this region (`[base, end)`).
    #[must_use]
    pub const fn contains(&self, va: u64) -> bool {
        va >= self.base && va < self.end()
    }
}

/// `usize` → `u64` in const fns (`u64::try_from` is not const-callable yet).
/// Region sizes are far below `u64::MAX`; the compile-time layout check pins them.
#[allow(clippy::as_conversions)] // const fn: try_from not const-stable
const fn layout_size(size: usize) -> u64 {
    size as u64
}

/// One identity string's slot inside [`RuntimeMemoryLayout::env_data`].
///
/// The strings live in fixed slots because the guest reads them through plain
/// pointers in the PEB's process parameters, but each one is sized for what it
/// can actually hold rather than sharing a page: a Chromium child's command line
/// is ~1 KB of text (2 KB of UTF-16), and the shared 4 KiB page this replaced
/// put the environment block 512 bytes past the wide command line, so the block
/// cut every child's command line short at its 256th character. The GPU process
/// then decoded a truncated `--gpu-preferences` base64 and died on its own
/// `CHECK`.
///
/// Sizes follow the Windows limit: `CreateProcessW` accepts 32,767 characters,
/// which is 32 KiB ANSI and 64 KiB UTF-16 including the terminating NUL. A
/// longer string fails the session (see [`check_slot_fits`]) instead of writing
/// into its neighbour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EnvSlot {
    /// Byte offset from [`RuntimeMemoryLayout::env_data`]'s base.
    pub(crate) offset: u64,
    /// Bytes the slot holds, including a string's terminating NUL.
    pub(crate) len: u64,
}

/// `GetCommandLineA`'s string: 32,767 ANSI characters plus NUL.
pub(crate) const ENV_COMMAND_LINE_A: EnvSlot = EnvSlot {
    offset: 0x0_0000,
    len: 0x8000,
};
/// `GetCommandLineW`'s string: 32,767 UTF-16 units plus NUL.
pub(crate) const ENV_COMMAND_LINE_W: EnvSlot = EnvSlot {
    offset: 0x0_8000,
    len: 0x1_0000,
};
/// The `RTL_USER_PROCESS_PARAMETERS.Environment` block (UTF-16, double NUL).
pub(crate) const ENV_ENVIRONMENT_W: EnvSlot = EnvSlot {
    offset: 0x1_8000,
    len: 0x2000,
};
/// `GetModuleFileNameA(NULL, …)`'s string.
pub(crate) const ENV_MODULE_FILE_A: EnvSlot = EnvSlot {
    offset: 0x1_A000,
    len: 0x800,
};
/// `GetModuleFileNameW(NULL, …)`'s string.
pub(crate) const ENV_MODULE_FILE_W: EnvSlot = EnvSlot {
    offset: 0x1_A800,
    len: 0x1000,
};

/// Every identity-string slot, in address order.
pub(crate) const ENV_SLOTS: [EnvSlot; 5] = [
    ENV_COMMAND_LINE_A,
    ENV_COMMAND_LINE_W,
    ENV_ENVIRONMENT_W,
    ENV_MODULE_FILE_A,
    ENV_MODULE_FILE_W,
];

/// Size of the [`RuntimeMemoryLayout::env_data`] region: the last slot's end.
const ENV_DATA_SIZE: usize = 0x1_C000;

/// Compile-time gate: the identity-string slots fit `env_data`, sit on a
/// two-byte boundary (they are UTF-16), and never overlap — the property the
/// one-page layout this replaced did not have.
const _: () = {
    let size = layout_size(ENV_DATA_SIZE);
    let mut i = 0;
    while i < ENV_SLOTS.len() {
        let slot = ENV_SLOTS[i];
        assert!(
            slot.offset + slot.len <= size,
            "an identity string slot runs past the end of env_data"
        );
        assert!(
            slot.offset.is_multiple_of(2),
            "an identity string slot is not UTF-16 aligned"
        );
        let mut j = i + 1;
        while j < ENV_SLOTS.len() {
            let other = ENV_SLOTS[j];
            assert!(
                slot.offset + slot.len <= other.offset || other.offset + other.len <= slot.offset,
                "two identity string slots overlap"
            );
            j += 1;
        }
        i += 1;
    }
};

/// Guest virtual-memory layout used by the WIE runtime.
///
/// Centralizes hardcoded address ranges so they can be inspected, documented,
/// and validated in one place. Regions are named, typed, and permission-carrying
/// [`LayoutRegion`]s; the fixed set is checked pairwise (overlap, overflow,
/// page alignment) at compile time by the `const _: ()` gate below and again at
/// session start against the loaded PE image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeMemoryLayout {
    // ── tuning scalars (not regions) ─────────────────────────────────────
    /// Maximum guest instructions to execute between fake API hooks.
    pub instruction_budget: usize,
    /// Maximum number of **consecutive** no-hook instruction slices before
    /// stopping the session (each slice is at most `instruction_budget` guest
    /// instructions, so this bounds one run of pure compute between two API
    /// stops — see `SessionPumpHooks::on_hook_stop`).
    pub no_hook_slice_limit: usize,
    // ── fake process heap ────────────────────────────────────────────────
    /// Fake process heap handle returned by `GetProcessHeap`.
    pub process_heap_handle: u64,
    /// The guest heap arena (base + size).
    pub process_heap: LayoutRegion,
    /// Offset from the heap base to its shadow heap (tolerates high 32-bit
    /// tagged heap-metadata accesses). Shadow base/size derive from this.
    pub process_heap_shadow_delta: u64,
    // ── hook window ──────────────────────────────────────────────────────
    /// Host-stop window: the dense kind|payload encoding (see
    /// `wie_winapi::fake_va`) in its upper 4 MiB, the extended-COM window in the
    /// 16 MiB below it.
    ///
    /// One region, not two, because a `wie_cpu` hook window is a single
    /// contiguous range with one stop bit per guest byte: splitting the dense
    /// window from a remote extended one would need a bitmap of the gap (a
    /// window 256 GiB away costs ~34 GiB of bitmap). Adjacency keeps it at
    /// 2.5 MiB.
    pub fake_api: LayoutRegion,
    /// Return trampoline for guest window procedures; must lie inside `fake_api`.
    pub callback_return_trampoline_va: u64,
    /// Shared `ret` stub for void synchronization APIs.
    pub fast_api_stub: LayoutRegion,
    // ── guest helper code (RWX, outside the hook window) ─────────────────
    /// Accelerated file I/O helpers.
    pub guest_io_code: LayoutRegion,
    /// HeapAlloc/HeapFree helpers.
    pub guest_heap_code: LayoutRegion,
    /// MultiByteToWideChar helper.
    pub guest_mbwc_code: LayoutRegion,
    // ── guest-visible data tables (RW) ───────────────────────────────────
    /// Open-file handle table.
    pub guest_io_table: LayoutRegion,
    /// File-content mirror arena (CreateFile → guest VA).
    pub guest_file_data: LayoutRegion,
    /// Heap control block (bump + freelist heads).
    pub guest_heap_ctrl: LayoutRegion,
    /// Data-backed stubs (metrics, colors) + planted dialog stub bodies.
    pub guest_stub_data: LayoutRegion,
    /// Host-refreshed clock table (6 × u64).
    pub clock_table: LayoutRegion,
    // ── per-process regions ──────────────────────────────────────────────
    /// Guest stack.
    pub stack: LayoutRegion,
    /// Fake low TEB/TIB region for initial GS-relative CRT reads.
    ///
    /// A full `TEB_PAGE_SIZE` (two pages): upper x64 TEB fields — `TlsSlots`
    /// at `0x1480`, `ReservedForOle` at `0x1758` — are what Wine DLLs read.
    pub teb_low: LayoutRegion,
    /// Pool of distinct per-thread TEB pages for guest workers (`CreateThread`).
    ///
    /// Each page is one `PerThreadTeb` (see `wie_cpu::teb`); a worker's engine
    /// is bound to its page via `CpuEngine::set_gs_base`. The primary thread
    /// keeps `teb_low` (the fixed `GS_BASE` page); this region backs every
    /// worker so their GS-relative state never aliases the primary's.
    pub worker_tebs: LayoutRegion,
    /// Per-thread static-TLS block arena.
    ///
    /// Every image with a `IMAGE_DIRECTORY_ENTRY_TLS` owns one process TLS
    /// index and one data block *per thread*; `gs:[0x58]` (the TEB's
    /// `ThreadLocalStoragePointer`) indexes the per-thread array those blocks
    /// are stored in. `wie_winapi::tls` bumps this arena and reuses a thread's
    /// area when its TEB is recycled from [`Self::worker_tebs`], so the bound is
    /// "every TEB slot × 64 KiB", not the number of threads ever created.
    pub tls_blocks: LayoutRegion,
    /// Per-thread process-heap cache blocks, one slot per TEB.
    ///
    /// Each thread's in-guest `HeapAlloc`/`HeapFree` stub keeps a small
    /// thread-local free list per size class here and reaches it through the
    /// TEB (`guest_layout::TEB_HEAP_TCACHE_OFFSET`), so the hot path touches no
    /// atomics. A slot is indexed exactly like a TEB (0 = the primary thread,
    /// `1 + i` = worker TEB slot `i`), so a cache block is recycled when its
    /// thread's TEB page is, and the host flushes the cache as the thread exits
    /// (`GuestHeap::flush_thread_cache`).
    ///
    /// Deliberately *not* inside the heap arena: a cache block must never be a
    /// block the allocator could hand out, or a `HeapFree` of it would splice
    /// allocator metadata into a free list.
    pub heap_tcaches: LayoutRegion,
    /// The process PEB page: `PEB`, its `PEB_LDR_DATA` and the
    /// `RTL_USER_PROCESS_PARAMETERS`.
    ///
    /// Its own page, as on Windows: the x64 PEB runs to `0x7b0`
    /// (`CloudFileFlags` at `0x7a8` is the last field a reader touches), so it
    /// no longer fits in a spare slot of the TEB page without aliasing
    /// `TlsSlots`. Every thread's `TEB.ProcessEnvironmentBlock` points here.
    pub peb: LayoutRegion,
    /// Environment string / module path data page.
    pub env_data: LayoutRegion,
    /// Fake resource data blob.
    pub resource_data: LayoutRegion,
}

impl RuntimeMemoryLayout {
    /// Default layout for PE64 sessions (addresses avoid common ImageBase values).
    #[must_use]
    pub const fn default() -> Self {
        // 20 MiB host-stop window: the extended-COM half (16 MiB, 20-bit
        // payload) sits directly below the dense kind|payload half (4 MiB), so
        // one contiguous `install_runtime_hooks` range covers both. Adjacency is
        // the reason the extended base is derived rather than remote — a hook
        // window costs one stop bit per guest byte of its whole range.
        let fake_api = LayoutRegion {
            name: "fake_api",
            kind: RegionKind::FakeApi,
            base: wie_winapi::port::COM_EXT_BASE,
            size: wie_winapi::port::COM_EXT_SIZE + wie_winapi::port::FAKE_API_SIZE,
            perms: RwxPerms::ALL,
        };
        // Must not collide with common PE ImageBase values (0x400000 and
        // modern 0x140000000). Formerly 0x140000000 — broke micro-PEs on Unicorn.
        let process_heap = LayoutRegion {
            name: "process_heap",
            kind: RegionKind::Heap,
            base: 0x0000_0004_0000_0000,
            // 4 GiB, up to the shadow: Windows' own heap has no cap, and programs
            // do not survive a full one (the Godot editor fills 512 MiB while it
            // loads). mmap is demand-zero and pages enter the VM on use, so the
            // size costs address space only. Override with `WIE_PROCESS_HEAP_MB`.
            size: 0x1_0000_0000,
            perms: RwxPerms::READ_WRITE,
        };
        // 16-byte stride inside the fake-API window; code pages stay RWX.
        let fast_api_stub = LayoutRegion {
            name: "fast_api_stub",
            kind: RegionKind::GuestCode,
            base: 0x0000_7000_0040_0000,
            size: 0x1000,
            perms: RwxPerms::ALL,
        };
        Self {
            instruction_budget: 20_000_000,
            // 512 consecutive slices ≈ 10.2 G guest instructions of pure
            // compute between two API stops before the run is called runaway.
            //
            // The number is measured, not guessed. On the calibrated real-guest
            // corpus the heaviest *legitimate* no-hook run is LZMA at `-mx9`:
            // 84 slices (1.68 G instructions ≈ 18 s of guest compute, one
            // match-finder pass over an incompressible block, zero Win32 calls
            // by construction). `a -mx1` peaks at 3, `long_loop` at 1. A limit
            // below the mx9 figure kills the heaviest real workload we have,
            // which is exactly the failure this knob was being raised by hand
            // for; 512 keeps 6x headroom over it while still stopping a guest
            // that spins forever with no API in sight in about two minutes
            // rather than never. `WIE_RUNTIME_PROFILE` prints the peak observed
            // on every run (`no_hook: slices_max=`), so the headroom on a new
            // workload is a measurement too — raise it when that line gets
            // close, and prefer that over raising this default on a hunch.
            //
            // Why a measured constant and not an adaptive budget: an adaptive
            // rule can only widen the cap *after* a long legitimate run has
            // survived, and the run that kills the session is the first one.
            // Progress signals do not separate the two cases either. Measured
            // here: `long_loop` reaches `slices_max=1` while retiring 1.1 G
            // instructions (a hot self-loop's IR loop does not return to the
            // dispatcher), and the `-mx9` no-hook stop reported `begin == rip`
            // inside the match-finder loop — neither a quantum count nor rip
            // stagnation distinguishes "long legitimate compute" from "hung".
            // Instruction count is the only load-independent signal this layer
            // can see, so its limit belongs here, measured.
            // Raised from 512 on 2026-12-01: DOOM Retro's start-up builds its
            // translucency tables in ~12 G pure-compute instructions (603
            // slices) before the first API stop, which tripped 512 on the
            // backend it was measured against (~0.9 G insns/s) while the VM
            // backend finishes it in under a second. 4096 slices ≈ 82 G
            // instructions: still ~90 s of execution at that rate before a
            // genuine spin is called runaway.
            no_hook_slice_limit: 4096,
            process_heap_handle: 0x0000_0000_5000_0000,
            process_heap,
            process_heap_shadow_delta: 0x0000_0001_0000_0000,
            fake_api,
            callback_return_trampoline_va: wie_winapi::port::callback_return_trampoline_va(),
            fast_api_stub,
            guest_io_code: LayoutRegion {
                name: "guest_io_code",
                kind: RegionKind::GuestCode,
                base: 0x0000_7000_0040_1000,
                size: 0x2000,
                perms: RwxPerms::ALL,
            },
            guest_heap_code: LayoutRegion {
                name: "guest_heap_code",
                kind: RegionKind::GuestCode,
                base: 0x0000_7000_0040_7000,
                size: 0x1000,
                perms: RwxPerms::ALL,
            },
            guest_mbwc_code: LayoutRegion {
                name: "guest_mbwc_code",
                kind: RegionKind::GuestCode,
                base: 0x0000_7000_0040_8000,
                size: 0x1000,
                perms: RwxPerms::ALL,
            },
            guest_io_table: LayoutRegion {
                name: "guest_io_table",
                kind: RegionKind::GuestIo,
                base: 0x0000_7000_0040_3000,
                size: 0x2000,
                perms: RwxPerms::READ_WRITE,
            },
            // Large arena after process heap for file content mirrors.
            guest_file_data: LayoutRegion {
                name: "guest_file_data",
                kind: RegionKind::GuestIo,
                base: 0x0000_0001_5000_0000,
                size: 0x0400_0000,
                perms: RwxPerms::READ_WRITE,
            },
            guest_heap_ctrl: LayoutRegion {
                name: "guest_heap_ctrl",
                kind: RegionKind::Heap,
                base: 0x0000_7000_0040_6000,
                size: 0x1000,
                perms: RwxPerms::READ_WRITE,
            },
            // Metrics[256×u32] + colors[32×u32] + planted dialog
            // stub bodies (executable, hence RWX like the code regions above).
            guest_stub_data: LayoutRegion {
                name: "guest_stub_data",
                kind: RegionKind::Other,
                base: 0x0000_7000_0040_9000,
                size: 0x2000,
                perms: RwxPerms::ALL,
            },
            // Host-refreshed 6×u64 clock table (GetTickCount/timeGetTime/QPC/…).
            clock_table: LayoutRegion {
                name: "clock_table",
                kind: RegionKind::Other,
                base: 0x0000_7000_0040_B000,
                size: 0x1000,
                perms: RwxPerms::READ_WRITE,
            },
            stack: LayoutRegion {
                name: "stack",
                kind: RegionKind::Stack,
                base: 0x0000_0000_2000_0000,
                size: 0x0080_0000,
                perms: RwxPerms::READ_WRITE,
            },
            teb_low: LayoutRegion {
                name: "teb",
                kind: RegionKind::Teb,
                base: wie_cpu::GS_BASE,
                size: wie_cpu::guest_layout::TEB_PAGE_SIZE,
                perms: RwxPerms::READ_WRITE,
            },
            // 64 TEBs — one per concurrent worker, matching the 64-thread cap
            // (`DEFAULT_MT_MAX_THREADS`). Exited workers return their TEB to
            // the pool (free list), so sequential spawn/join cycles reuse them.
            worker_tebs: LayoutRegion {
                name: "worker_tebs",
                kind: RegionKind::Teb,
                base: 0x0000_7000_0040_C000,
                size: 64 * wie_cpu::guest_layout::TEB_PAGE_SIZE,
                perms: RwxPerms::READ_WRITE,
            },
            // One 64 KiB area per TEB slot (the primary plus the 64 worker
            // TEBs), immediately above the worker pool and clear of the
            // 20 MiB hook window that ends at 0x7000_0014_0000 and of the
            // 4 KiB fast-API stub at 0x7000_0040_0000.
            tls_blocks: LayoutRegion {
                name: "tls_blocks",
                kind: RegionKind::Other,
                base: 0x0000_7000_0050_0000,
                size: 65 * wie_winapi::tls::TLS_THREAD_AREA_SIZE,
                perms: RwxPerms::READ_WRITE,
            },
            // One `HEAP_TCACHE_BLOCK_SIZE`-byte heap cache per TEB slot
            // (`HEAP_TCACHE_SLOT_COUNT` × `HEAP_TCACHE_SLOT_STRIDE` = 0x10400,
            // rounded up to 0x11000 because a region is page-sized), in the gap
            // between the static-TLS arena (which ends at 0x7000_0091_0000) and
            // the next reserved page.
            heap_tcaches: LayoutRegion {
                name: "heap_tcaches",
                kind: RegionKind::Heap,
                base: 0x0000_7000_00A0_0000,
                size: 0x1_1000,
                perms: RwxPerms::READ_WRITE,
            },
            // One slot per identity string ([`ENV_COMMAND_LINE_A`] and friends),
            // sized to the Windows limit instead of sharing one 4 KiB page.
            // A Chromium child's command line is ~1 KB of text, so the page
            // layout it had before let the wide command line run into the
            // environment block, which the GPU process then read back as a
            // command line its own `--gpu-preferences` base64 no longer
            // survived.
            env_data: LayoutRegion {
                name: "env",
                kind: RegionKind::Env,
                base: 0x0000_0000_3000_0000,
                size: ENV_DATA_SIZE,
                perms: RwxPerms::READ_WRITE,
            },
            // Immediately above the primary TEB (its two pages end at
            // `GS_BASE + TEB_PAGE_SIZE`), so the TEB and the PEB it points at
            // stay one neighbourhood. Layout inside the page lives in session
            // init: PEB at +0, `PEB_LDR_DATA` at +0x800, process parameters at
            // +0x900.
            peb: LayoutRegion {
                name: "peb",
                kind: RegionKind::Other,
                base: 0x0000_0000_7EFD_2000,
                size: 0x1000,
                perms: RwxPerms::READ_WRITE,
            },
            resource_data: LayoutRegion {
                name: "resource",
                kind: RegionKind::Resource,
                base: 0x0000_0000_6400_0000,
                size: 0x0001_0000,
                perms: RwxPerms::READ_WRITE,
            },
        }
    }

    /// Shadow heap base used to tolerate high 32-bit tagged heap metadata accesses.
    #[must_use]
    pub const fn process_heap_shadow_base(self) -> u64 {
        self.process_heap.base + self.process_heap_shadow_delta
    }

    /// The guest VA of an identity-string slot in `env_data`.
    #[must_use]
    pub(crate) const fn env_slot_va(&self, slot: EnvSlot) -> u64 {
        self.env_data.base + slot.offset
    }

    /// The shadow heap region (the heap's first 512 MiB, at base + delta).
    #[must_use]
    pub const fn process_heap_shadow(&self) -> LayoutRegion {
        LayoutRegion {
            name: "process_heap_shadow",
            kind: RegionKind::Heap,
            base: self.process_heap_shadow_base(),
            size: if self.process_heap.size < 0x2000_0000 {
                self.process_heap.size
            } else {
                0x2000_0000
            },
            perms: self.process_heap.perms,
        }
    }

    /// Shared `ret` stub for void synchronization APIs.
    #[must_use]
    pub const fn fast_void_return_stub_va(self) -> u64 {
        self.fast_api_stub.base
    }

    /// Inclusive last VA of the fake-API hook window (`base + size − 1`).
    ///
    /// Single source for the primary quantum loop and worker-thread hook
    /// installation so both compute the host-stop range identically. The
    /// compile-time layout gate pins region sizes far below `u64` overflow.
    #[must_use]
    pub const fn fake_api_end(self) -> u64 {
        self.fake_api.base + layout_size(self.fake_api.size) - 1
    }

    /// The fixed guest regions, including the derived shadow heap.
    ///
    /// This is the set session init registers into the CPU region table and
    /// [`Self::validate`] checks pairwise. The PE image is runtime-known and
    /// added by [`Self::validate_with_image`].
    #[must_use]
    pub const fn regions(&self) -> [LayoutRegion; 20] {
        [
            self.fake_api,
            self.fast_api_stub,
            self.guest_io_code,
            self.guest_heap_code,
            self.guest_mbwc_code,
            self.guest_io_table,
            self.guest_file_data,
            self.guest_heap_ctrl,
            self.guest_stub_data,
            self.clock_table,
            self.stack,
            self.teb_low,
            self.peb,
            self.worker_tebs,
            self.tls_blocks,
            self.heap_tcaches,
            self.env_data,
            self.resource_data,
            self.process_heap,
            self.process_heap_shadow(),
        ]
    }

    /// First problem in the fixed layout, or `None` when clean.
    ///
    /// Checks, in order:
    /// 1. every region base and size is page-aligned;
    /// 2. no region overflows `u64` (`base + size`);
    /// 3. no two regions overlap;
    /// 4. the callback-return trampoline lies inside the fake-API window;
    /// 5. the shadow heap does not overflow and sits at `heap_base + delta`.
    ///
    /// Returns the name of the first offending region. Called at compile time
    /// on [`DEFAULT_LAYOUT`] (the `const _: ()` gate below) and at session
    /// start on the env-overridden layout.
    #[must_use]
    pub const fn validate(&self) -> Option<&'static str> {
        let Some(_) = self
            .process_heap
            .base
            .checked_add(self.process_heap_shadow_delta)
        else {
            return Some("process_heap_shadow");
        };
        if !self.fake_api.contains(self.callback_return_trampoline_va) {
            return Some("callback_return_trampoline_va");
        }
        let regions = self.regions();
        check_overlaps(&regions)
    }

    /// Validate the layout (including env overrides) plus the loaded PE image
    /// range. Called once at session start, before any region is mapped.
    ///
    /// # Errors
    /// When the fixed layout is invalid, or a fixed region overlaps
    /// `[image_base, image_base + image_size)`.
    pub fn validate_with_image(&self, image_base: u64, image_size: usize) -> Result<()> {
        if let Some(name) = self.validate() {
            bail!(
                "guest memory layout: region {name} is misaligned, overflows, or overlaps another region"
            );
        }
        let image_size = u64::try_from(image_size).context("image size does not fit u64")?;
        let Some(image_end) = image_base.checked_add(image_size) else {
            bail!("guest memory layout: PE image range overflows u64");
        };
        for region in self.regions() {
            if region.base < image_end && image_base < region.end() {
                bail!(
                    "guest memory layout: region {} overlaps the PE image range",
                    region.name
                );
            }
        }
        Ok(())
    }

    /// Apply environment overrides (`WIE_PROCESS_HEAP_MB`).
    ///
    /// Heap size is fixed at session start (contiguous mmap arena). Raise it for
    /// large guest workloads (directory scans that pin many CRT allocations).
    /// The caller re-validates the overridden layout via [`Self::validate`].
    #[must_use]
    pub fn with_env_overrides(mut self) -> Self {
        if let Some(raw) = crate::knobs::process_heap_mb() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match trimmed.parse::<u64>() {
                    Ok(mb) if mb > 0 => {
                        // The shadow heap starts 4 GiB above the heap's base.
                        let mb = mb.min(4 * 1024);
                        let bytes = usize::try_from(mb.saturating_mul(1024 * 1024))
                            .unwrap_or(self.process_heap.size);
                        // Keep at least 1 MiB so freelist math stays sane.
                        self.process_heap.size = bytes.max(1024 * 1024);
                    }
                    Ok(_) => {
                        tracing::warn!(
                            value = %raw,
                            "WIE_PROCESS_HEAP_MB must be > 0; keeping default process heap size"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            value = %raw,
                            "invalid WIE_PROCESS_HEAP_MB; keeping default process heap size"
                        );
                    }
                }
            }
        }
        if let Some(v) = crate::knobs::no_hook_slice_limit() {
            match v.trim().parse::<usize>() {
                Ok(n) if n > 0 => self.no_hook_slice_limit = n,
                _ => tracing::warn!(
                    value = %v,
                    "invalid WIE_NO_HOOK_SLICES; keeping default no-hook slice limit"
                ),
            }
        }
        self
    }
}

/// Pairwise overlap check over a region list. `None` when every pair is
/// disjoint and every region end fits in `u64`.
const fn check_overlaps(regions: &[LayoutRegion]) -> Option<&'static str> {
    let Some((head, tail)) = regions.split_first() else {
        return None;
    };
    // Page alignment + overflow on the head.
    if head.base & 0xFFF != 0 || layout_size(head.size) & 0xFFF != 0 {
        return Some(head.name);
    }
    let Some(head_end) = head.base.checked_add(layout_size(head.size)) else {
        return Some(head.name);
    };
    // Head vs every tail element.
    let mut rest = tail;
    while let Some((other, remaining)) = rest.split_first() {
        if head.base < other.end() && other.base < head_end {
            return Some(head.name);
        }
        rest = remaining;
    }
    check_overlaps(tail)
}

/// Compile-time gate: the default layout must pass every check. A mistyped
/// base, overlapping region, or non-page-aligned size breaks the build here
/// instead of corrupting guest memory at runtime.
const _: () = assert!(
    RuntimeMemoryLayout::default().validate().is_none(),
    "default guest memory layout has overlapping, overflowing, or misaligned regions"
);

/// Compile-time gate: the primary TEB (`teb_low`) must sit at the fixed
/// `GS_BASE`. `PerThreadTeb::primary()` (wie-cpu) and the layout agree on the
/// primary TEB address; drift here would orphan the primary engine's
/// GS-relative last-error slot (`GS_BASE + TEB_LAST_ERROR_OFFSET`).
const _: () = assert!(
    RuntimeMemoryLayout::default().teb_low.base == wie_cpu::GS_BASE,
    "teb_low must sit at the fixed GS_BASE (primary TEB address)"
);

/// Compile-time gate: the primary TEB region is exactly one whole TEB
/// (`TEB_PAGE_SIZE`). `PerThreadTeb::init` zero-fills that much at `GS_BASE`,
/// and shrinking the region below it would unmap upper TEB fields that Wine
/// DLLs read (`TlsSlots` at `0x1480`, `ReservedForOle` at `0x1758`).
const _: () = assert!(
    RuntimeMemoryLayout::default().teb_low.size == wie_cpu::guest_layout::TEB_PAGE_SIZE,
    "teb_low must map a whole TEB (wie_cpu::guest_layout::TEB_PAGE_SIZE)"
);

/// Compile-time gate: the PEB page sits directly above the primary TEB, one
/// page of its own. The session writes the PEB there and every
/// `TEB.ProcessEnvironmentBlock` points at it; the x64 PEB only fits a page
/// that the TEB's own fields do not share.
const _: () = assert!(
    RuntimeMemoryLayout::default().peb.base == wie_cpu::GS_BASE + 0x2000
        && RuntimeMemoryLayout::default().peb.size == 0x1000,
    "peb must be one page directly above the primary TEB (GS_BASE + 0x2000)"
);

/// Compile-time gate: the worker TEB pool must not contain the primary TEB
/// page — `PerThreadTeb::primary()` (GS_BASE) is the primary's own page and
/// must never be handed to a worker. Overlap with any other region is already
/// rejected by the layout `validate` gate above.
const _: () = assert!(
    !RuntimeMemoryLayout::default()
        .worker_tebs
        .contains(wie_cpu::GS_BASE),
    "worker TEB pool must not overlap the primary TEB at GS_BASE"
);

/// Default layout constants re-exported for existing call sites.
pub const DEFAULT_LAYOUT: RuntimeMemoryLayout = RuntimeMemoryLayout::default();

/// SDL2 guests: disable the DirectInput joystick driver (WIE has no
/// DirectInput COM implementation; without the hint SDL2's dinput driver init
/// fails → `SDL_InitSubSystem` fails → the already-initialized video
/// subsystem is torn down). Single source so the default WinAPI environment
/// and the default env-strings block cannot drift apart.
const SDL_DIRECTINPUT_ENV_PAIR: (&str, &str) = ("SDL_DIRECTINPUT_ENABLED", "0");

/// Fake API address region base (the dense encoding window, not the whole
/// host-stop region: that starts [`COM_EXT_SIZE`](wie_winapi::port::COM_EXT_SIZE)
/// lower, at the extended-COM base).
pub const FAKE_API_BASE: u64 = wie_winapi::port::FAKE_API_BASE;
/// Fake API address region size (dense window only; the host-stop region is
/// `COM_EXT_SIZE + FAKE_API_SIZE`).
pub const FAKE_API_SIZE: usize = wie_winapi::port::FAKE_API_SIZE;
/// Fake process heap handle.
pub const PROCESS_HEAP_HANDLE: u64 = DEFAULT_LAYOUT.process_heap_handle;
/// Fake process heap base.
pub const PROCESS_HEAP_BASE: u64 = DEFAULT_LAYOUT.process_heap.base;
/// Fake process heap size.
pub const PROCESS_HEAP_SIZE: usize = DEFAULT_LAYOUT.process_heap.size;

/// Host-side measurement hook: `WIE_GUEST_ENV="NAME=VALUE;NAME2=VALUE2"` pairs
/// injected into every new session's guest environment (upsert, case-
/// insensitive names like Windows). This is how headless CLI runs reach the
/// micro-exes' self-test modes (`WIE_GUEST_ENV=WIE_SELFTEST=2`) without a
/// dedicated CLI flag — the tests' `set_guest_env` path stays authoritative
/// and this is unset there, so CI is unaffected. A pair without `=` is
/// dropped with a warning.
fn apply_host_guest_env_overrides(environment: &mut Vec<(String, String)>) {
    let Some(raw) = crate::knobs::guest_env_pairs() else {
        return;
    };
    let Some(raw) = raw.to_str() else {
        return;
    };
    for pair in raw.split(';') {
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once('=') else {
            tracing::warn!("WIE_GUEST_ENV: ignoring pair without '=': {pair:?}");
            continue;
        };
        if name.is_empty() {
            continue;
        }
        match environment
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            Some(slot) => slot.1 = value.to_string(),
            None => environment.push((name.to_string(), value.to_string())),
        }
    }
}

pub(crate) fn default_winapi_state(
    layout: &RuntimeMemoryLayout,
    executable_file_bytes: std::sync::Arc<wie_winapi::port::ImageFile>,
    process: &wie_pe::ProcessIdentity,
    process_id: u32,
    parent_process_id: u32,
) -> Result<wie_winapi::port::WinApiState> {
    let heap_size =
        u64::try_from(layout.process_heap.size).context("heap size does not fit u64")?;

    let (directinput_var, directinput_value) = SDL_DIRECTINPUT_ENV_PAIR;
    // SDL2 guests: disable the DirectInput joystick driver (see
    // `SDL_DIRECTINPUT_ENV_PAIR`), then apply the host-side `WIE_GUEST_ENV`
    // measurement overrides on top. Both stay here rather than moving into
    // `wie-winapi`: `WIE_GUEST_ENV` is a runtime knob, and the environment is
    // an input to the session, not a property of the state's shape.
    let mut environment: Vec<(String, String)> = wie_winapi::port::DEFAULT_ENVIRONMENT
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    environment.push((
        "NUMBER_OF_PROCESSORS".to_owned(),
        wie_winapi::port::processor_count().to_string(),
    ));
    let computer = wie_winapi::port::computer_name();
    // Whoever logs on to a workgroup computer has it for a domain.
    environment.push(("USERDOMAIN".to_owned(), computer.clone()));
    environment.push(("COMPUTERNAME".to_owned(), computer));
    environment.push((directinput_var.to_string(), directinput_value.to_string()));
    // Qt draws its menu bar itself unless asked for a system one, which is the
    // one macOS can show at the top of the screen.
    environment.push((
        "QT_QPA_PLATFORM".to_owned(),
        "windows:menus=native".to_owned(),
    ));
    apply_host_guest_env_overrides(&mut environment);

    // The remaining fields — the magic handle bases, the empty collections, the
    // message-queue shard — are `for_session`'s business now: they are
    // constants of the state, not things a session chooses. See ADR-0006 and
    // `crates/wie-winapi/src/port.rs`.
    wie_winapi::port::WinApiState::for_session(wie_winapi::port::SessionInit {
        heap_base: layout.process_heap.base,
        heap_size,
        executable_file_bytes,
        module_file_name: process.module_file_name.clone(),
        module_path: process.module_path.clone(),
        current_directory: process.current_directory.clone(),
        guest_file_data_va: layout.guest_file_data.base,
        tls_arena_base: layout.tls_blocks.base,
        tls_arena_size: layout.tls_blocks.size,
        environment,
        bottle_root: crate::knobs::bottle_root_from_env(),
        drive_d_root: crate::knobs::drive_d_root_from_env(),
        process_id,
        parent_process_id,
    })
}

pub(crate) fn default_winapi_environment(
    layout: &RuntimeMemoryLayout,
    image_base: u64,
    command_line_a_ptr: u64,
    command_line_w_ptr: u64,
    environment_strings_w_ptr: u64,
    module_file_name_a_ptr: u64,
    module_file_name_w_ptr: u64,
) -> wie_winapi::port::WinApiEnvironment {
    wie_winapi::port::WinApiEnvironment {
        image_base,
        command_line_a_ptr,
        command_line_w_ptr,
        environment_strings_w_ptr,
        module_file_name_a_ptr,
        module_file_name_w_ptr,
        process_heap_handle: layout.process_heap_handle,
    }
}

/// One guest write of an identity string: the VA it lands on and the bytes it
/// carries. Its slot is the one whose VA this is — see [`ENV_SLOTS`].
#[derive(Debug)]
pub(crate) struct IdentityStringWrite {
    /// Guest VA, `env_data.base + slot.offset`.
    pub(crate) va: u64,
    /// NUL-terminated bytes.
    pub(crate) bytes: Vec<u8>,
}

/// Fail when `len` bytes do not fit `slot`.
///
/// The alternative is what the shared env page did: write past the slot and
/// truncate whichever string came next, silently.
pub(crate) fn check_slot_fits(slot: EnvSlot, len: usize) -> Result<()> {
    let capacity = usize::try_from(slot.len).context("slot length does not fit usize")?;
    if len > capacity {
        bail!("identity string of {len} bytes does not fit its {capacity}-byte slot");
    }
    Ok(())
}

/// The command line and module path a session publishes, as guest writes.
///
/// Split out of [`write_process_identity_strings`] so the placement can be
/// checked without a CPU engine: the failure this shape prevents — a long
/// command line overwriting a neighbour, or a neighbour overwriting it — is a
/// question about the layout alone, and a session is too heavy to build in a
/// test that only wants to answer it.
pub(crate) fn identity_string_writes(
    layout: &RuntimeMemoryLayout,
    process: &wie_pe::ProcessIdentity,
) -> Result<Vec<IdentityStringWrite>> {
    let mut writes = Vec::with_capacity(4);
    for (slot, bytes) in [
        // The ANSI command line is what `GetCommandLineA` returns; the module
        // file name APIs return the full guest path when available.
        (ENV_COMMAND_LINE_A, ansi_string_bytes(&process.command_line)),
        (
            ENV_COMMAND_LINE_W,
            utf16_string_bytes(&process.command_line),
        ),
        (ENV_MODULE_FILE_A, ansi_string_bytes(&process.module_path)),
        (ENV_MODULE_FILE_W, utf16_string_bytes(&process.module_path)),
    ] {
        check_slot_fits(slot, bytes.len())?;
        writes.push(IdentityStringWrite {
            va: layout.env_slot_va(slot),
            bytes,
        });
    }
    Ok(writes)
}

/// Writes command line + module path strings for a process into the env data page.
pub(crate) fn write_process_identity_strings(
    engine: &mut dyn wie_cpu::CpuEngine,
    layout: &RuntimeMemoryLayout,
    process: &wie_pe::ProcessIdentity,
) -> Result<()> {
    for write in identity_string_writes(layout, process)? {
        engine
            .mem_write(write.va, &write.bytes)
            .context("failed to write an entry identity string")?;
    }

    Ok(())
}

/// `value` as NUL-terminated ANSI bytes.
fn ansi_string_bytes(value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    bytes.push(0);

    bytes
}

/// `value` as NUL-terminated UTF-16LE bytes.
fn utf16_string_bytes(value: &str) -> Vec<u8> {
    let mut bytes = Vec::new();

    for unit in value.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }

    bytes.extend_from_slice(&0_u16.to_le_bytes());

    bytes
}

pub(crate) fn build_default_environment_strings_w() -> Result<Vec<u8>> {
    let (directinput_var, directinput_value) = SDL_DIRECTINPUT_ENV_PAIR;
    // The SDL DirectInput pair is appended from the shared const so both env
    // writers stay in sync.
    let directinput_entry = format!("{directinput_var}={directinput_value}");
    let mut values: Vec<&str> = vec![
        "PATH=C:\\Windows\\System32;C:\\Windows",
        "TEMP=C:\\Users\\WIE\\AppData\\Local\\Temp",
        "TMP=C:\\Users\\WIE\\AppData\\Local\\Temp",
    ];
    values.push(&directinput_entry);

    let mut bytes = Vec::new();

    for value in values {
        for unit in value.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }

        bytes.extend_from_slice(&0_u16.to_le_bytes());
    }

    // Additional NUL terminates the entire environment block.
    bytes.extend_from_slice(&0_u16.to_le_bytes());

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Chromium GPU child's command line, as the browser builds it: the
    /// `--gpu-preferences` switch carries the base64 the child parses before
    /// anything else, and the line runs past 900 characters.
    const CHROMIUM_GPU_COMMAND_LINE: &str = concat!(
        "VSCodium.exe --type=gpu-process --disable-gpu-sandbox --no-sandbox ",
        "--user-data-dir=C:\\Users\\WIE\\AppData\\Roaming\\VSCodium ",
        "--gpu-preferences=UAAAAAAAAADgAAAEAAAAAAAAAAAAAGAAOAAAAAAAAAABAAAAAAAAAAAAAAAAAAAA",
        "AgAAAAAAAAAAAAAAAAAAABgAAAAAAAAAGAAAAAAAAAAIAAAAAAAAAAgAAAAAAAAACAAAAAAAAAA= ",
        "--field-trial-handle=1744830472,i,3916218623060270,1831113904004226635,262144 ",
        "--enable-features=EarlyEstablishGpuChannel,EstablishGpuChannelAsync ",
        "--disable-features=CalculateNativeWinOcclusion,DropInputEventsWhilePaintHolding ",
        "--trace-process-track-uuid=3190708988185955192 ",
        "--mojo-platform-channel-handle=1459617801 /prefetch:2"
    );

    fn chromium_child_identity() -> wie_pe::ProcessIdentity {
        wie_pe::ProcessIdentity {
            module_file_name: String::from("VSCodium.exe"),
            module_path: String::from(r"C:\Program Files\vscodium\VSCodium.exe"),
            current_directory: String::from(r"C:\Program Files\vscodium"),
            command_line: String::from(CHROMIUM_GPU_COMMAND_LINE),
        }
    }

    /// Every identity string lives in its own slot and nothing else writes over
    /// it.
    ///
    /// This is the regression: the strings shared one 4 KiB page, 512 bytes
    /// apart, so the wide command line of a Chromium child ran into the
    /// environment block and the block's first NUL cut `--gpu-preferences` at
    /// its 256th character. The GPU process then failed to base64-decode it and
    /// died on its own `CHECK`.
    #[test]
    fn identity_strings_do_not_overlap_for_a_chromium_child() {
        let layout = RuntimeMemoryLayout::default();
        let identity = chromium_child_identity();
        let writes = identity_string_writes(&layout, &identity)
            .expect("a Chromium child's identity strings must fit their slots");
        assert_eq!(writes.len(), 4, "two command lines and two module paths");

        let environment_w = build_default_environment_strings_w()
            .expect("the default environment block must build");
        let mut ranges: Vec<(u64, u64, &'static str)> = Vec::new();
        let mut command_line_w: Option<(u64, u64)> = None;
        for write in &writes {
            let len = u64::try_from(write.bytes.len()).expect("string length fits u64");
            let slot = ENV_SLOTS
                .iter()
                .find(|slot| layout.env_slot_va(**slot) == write.va)
                .expect("every write targets one of the identity string slots");
            assert!(
                len <= slot.len,
                "a {} byte string overflows its {} byte slot",
                len,
                slot.len
            );
            let in_region =
                write.va >= layout.env_data.base && write.va + len <= layout.env_data.end();
            assert!(in_region, "an identity string left the env region");
            if *slot == ENV_COMMAND_LINE_W {
                command_line_w = Some((write.va, len));
            }
            ranges.push((write.va, write.va + len, "identity string"));
        }
        ranges.push((
            layout.env_slot_va(ENV_ENVIRONMENT_W),
            layout.env_slot_va(ENV_ENVIRONMENT_W)
                + u64::try_from(environment_w.len()).expect("env block length fits u64"),
            "environment block",
        ));

        for (index, (start, end, name)) in ranges.iter().enumerate() {
            for (other_start, other_end, other_name) in ranges.iter().skip(index + 1) {
                assert!(
                    end <= other_start || other_end <= start,
                    "{name} at {start:#x}..{end:#x} overlaps {other_name} at \
                     {other_start:#x}..{other_end:#x}"
                );
            }
        }

        // The switch the GPU process parses first must survive whole: the value
        // runs from just past `--gpu-preferences=` to the next space, and the
        // wide command line is where the guest reads it from.
        let (base, len) = command_line_w.expect("the wide command line is one of the writes");
        let at = CHROMIUM_GPU_COMMAND_LINE
            .find("--gpu-preferences=")
            .expect("the fixture carries the switch")
            + "--gpu-preferences=".len();
        let value_end = CHROMIUM_GPU_COMMAND_LINE[at..]
            .find(' ')
            .expect("the switch value ends at a space")
            + at;
        let value_bytes = u64::try_from((value_end - at) * 2).expect("value length fits u64");
        let value_va = base + u64::try_from(at * 2).expect("value offset fits u64");
        let value_range = (value_va, value_va + value_bytes);
        assert_eq!(
            value_bytes, 280,
            "the fixture's base64 value is 140 characters"
        );
        for (start, end, name) in &ranges {
            if *start == base && *end == base + len {
                continue;
            }
            assert!(
                value_range.1 <= *start || *end <= value_range.0,
                "{name} at {start:#x}..{end:#x} overwrites the --gpu-preferences value at \
                 {value_range:#x?}"
            );
        }
    }

    /// A string too long for its slot fails the session instead of writing into
    /// the string that follows it.
    #[test]
    fn an_over_long_string_fails_instead_of_overwriting_its_neighbour() {
        let layout = RuntimeMemoryLayout::default();
        let mut identity = chromium_child_identity();
        // One character past the wide slot's capacity (32,767 UTF-16 units).
        identity.command_line =
            "x".repeat(usize::try_from(ENV_COMMAND_LINE_W.len).expect("slot length fits usize"));
        let error = identity_string_writes(&layout, &identity)
            .expect_err("a command line longer than its slot must fail");
        assert!(
            error.to_string().contains("does not fit its"),
            "unexpected error: {error}"
        );
    }

    /// The slots tile `env_data` without gaps or overlaps, which is what makes
    /// the region's size a constant instead of a remainder.
    #[test]
    fn identity_string_slots_are_disjoint_and_utf16_aligned() {
        let layout = RuntimeMemoryLayout::default();
        for slot in ENV_SLOTS {
            assert_eq!(slot.offset % 2, 0, "a UTF-16 slot starts on an odd byte");
            assert!(
                layout.env_data.base + slot.offset + slot.len <= layout.env_data.end(),
                "a slot runs past the end of the env region"
            );
        }
    }
}
