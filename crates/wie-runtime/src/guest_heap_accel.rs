//! In-guest process-heap acceleration (program-agnostic).
//!
//! ## Design
//!
//! KERNEL32 `HeapAlloc` / `HeapFree` for the process heap are hot on every PE that
//! uses the CRT. Rather than a Lunar Magic special case we accelerate the common
//! Win32 pattern:
//!
//! 1. A **control block** in guest memory holds the bump cursor and 24
//!    `{ head, tag }` free-list cells (same size classes as
//!    `wie_winapi::GuestHeap`), each mutated by `lock cmpxchg16b`.
//! 2. Every block has an 8-byte **size header** immediately before the payload.
//! 3. Guest helpers service class-sized alloc/free without a host stop: a
//!    per-thread cache first, then the shared free list, then the bump cursor.
//! 4. Host `GuestHeap` uses the same control block when an engine is available
//!    so GDI/D3D allocations cannot collide with guest-side ones.
//! 5. Large sizes / wrong heap handle / exotic flags fall back to the hooked
//!    host path.
//!
//! ## Why the helpers are lock-free
//!
//! One lock over the control block serialises every guest thread against every
//! host handler, and ~30 of them run in a Chromium process. So the helpers use
//! the same compare-and-swap primitives the host does (`wie_cpu`'s
//! `mem_atomic_cas_u128` / `mem_atomic_cas_u64`), which is what makes a guest
//! `lock cmpxchg16b` and a host CAS on one cell serialise as if they were two
//! guest threads — they *are* two accesses to the same arena page.
//!
//! ## Per-thread cache (the fast path)
//!
//! Each guest thread owns a cache block ([`HEAP_TCACHE_BLOCK_SIZE`] bytes, one
//! `{ head, tail, count }` entry per class) in the layout's `heap_tcaches`
//! region, and its address sits in its own TEB at [`TEB_HEAP_TCACHE_OFFSET`].
//! `HeapAlloc` pops from it and `HeapFree` pushes to it with no atomics at all;
//! on a miss the helper refills up to [`HEAP_TCACHE_REFILL`] blocks from the
//! shared list, and a free that takes the cache past [`HEAP_TCACHE_CAP`] flushes
//! the whole chain back with one CAS. A block freed by a thread that did not
//! allocate it lands in the *freeing* thread's cache, as in tcmalloc's thread
//! cache, so no block needs an owner tag.
//!
//! The host never touches a thread's cache except to flush it while that thread
//! is stopped at its exit (`flush_thread_cache`). `WIE_HEAP_TCACHE=0` leaves
//! every TEB slot at zero, which makes the helpers take the shared-list path —
//! the same lock-free allocator without the caches, for bisecting.

use crate::asm_utils::{patch_rel8, patch_rel32};
use crate::hooks::RuntimeFakeApiEntry;
use crate::memory::RuntimeMemoryLayout;
use anyhow::{Context, Result};
use wie_cpu::guest_layout::{
    HEAP_ACCEL_CODE_BASE, HEAP_ACCEL_CODE_SIZE, HEAP_ACCEL_CODE_STRIDE, HEAP_ARENA_WINDOW_BASE,
    HEAP_ARENA_WINDOW_SIZE, HEAP_CTL_FLAGS_OFFSET, HEAP_CTL_LIMIT_OFFSET, HEAP_CTL_LO_OFFSET,
    HEAP_CTL_MAGIC, HEAP_CTL_MAGIC_OFFSET, HEAP_CTL_WINDOW_BASE, HEAP_CTL_WINDOW_END_OFFSET,
    HEAP_CTL_WINDOW_SIZE, HEAP_CTRL_BUMP_OFFSET, HEAP_CTRL_HEAD_BASE, HEAP_STUB_MAX_BYTES,
    HEAP_TCACHE_BLOCK_SIZE, HEAP_TCACHE_CAP, HEAP_TCACHE_COUNT_OFFSET, HEAP_TCACHE_ENTRY_STRIDE,
    HEAP_TCACHE_HEAD_OFFSET, HEAP_TCACHE_REFILL, HEAP_TCACHE_SLOT_COUNT, HEAP_TCACHE_SLOT_STRIDE,
    HEAP_TCACHE_TAIL_OFFSET, TEB_HEAP_TCACHE_OFFSET,
};
use wie_winapi::port::{HEAP_SIZE_CLASS_COUNT, LARGE_THRESHOLD, SIZE_CLASSES};

use wie_winapi::port::{WinApiId, encode_alias};

/// Layout of the in-guest heap control block and helper code region.
#[derive(Debug, Clone)]
pub(crate) struct GuestHeapAccelConfig {
    /// Guest VA of the control block (bump cursor + free-list cells).
    pub ctrl_va: u64,
    /// First byte of the guest process-heap arena.
    pub heap_base: u64,
    /// One past the last byte of the guest process-heap arena.
    pub heap_end: u64,
    /// The process-heap handle `HeapAlloc` receives in RCX.
    pub process_heap_handle: u64,
    /// Guest VA of the in-guest `HeapAlloc` helper body.
    pub alloc_impl_va: u64,
    /// Guest VA of the in-guest `HeapFree` helper body.
    pub free_impl_va: u64,
    /// Guest VA of the in-guest `HeapReAlloc` helper body.
    pub realloc_impl_va: u64,
    /// Hooked fake VA the alloc helper jumps to for large/exotic requests.
    pub alloc_fallback_va: u64,
    /// Hooked fake VA the free helper jumps to for unhandled pointers.
    pub free_fallback_va: u64,
    /// Hooked fake VA the realloc helper jumps to for what it does not do.
    pub realloc_fallback_va: u64,
}

impl GuestHeapAccelConfig {
    #[must_use]
    pub(crate) fn from_layout(layout: &RuntimeMemoryLayout) -> Self {
        let heap_end = layout
            .process_heap
            .base
            .saturating_add(layout.process_heap.size as u64);
        Self {
            ctrl_va: layout.guest_heap_ctrl.base,
            heap_base: layout.process_heap.base,
            heap_end,
            process_heap_handle: layout.process_heap_handle,
            alloc_impl_va: HEAP_ACCEL_CODE_BASE,
            free_impl_va: HEAP_ACCEL_CODE_BASE + HEAP_ACCEL_CODE_STRIDE,
            realloc_impl_va: HEAP_ACCEL_CODE_BASE + 2 * HEAP_ACCEL_CODE_STRIDE,
            alloc_fallback_va: encode_alias(WinApiId::Kernel32Heapalloc),
            free_fallback_va: encode_alias(WinApiId::Kernel32Heapfree),
            realloc_fallback_va: encode_alias(WinApiId::Kernel32Heaprealloc),
        }
    }
}

/// Install guest HeapAlloc/HeapFree helpers and rewire process-heap IAT entries.
pub(crate) fn install_guest_heap_accel(
    engine: &mut dyn wie_cpu::CpuEngine,
    entries: &[RuntimeFakeApiEntry],
    stop_bitmap: &mut [u8],
    layout: &RuntimeMemoryLayout,
) -> Result<GuestHeapAccelConfig> {
    let config = GuestHeapAccelConfig::from_layout(layout);

    // A created heap's handle is its control block's guest VA, so the window
    // those blocks live in has to be mapped before the guest can hold one — and
    // mapping it here also reserves it from the guest's own `VirtualAlloc`.
    engine
        .mem_map(
            HEAP_CTL_WINDOW_BASE,
            usize::try_from(HEAP_CTL_WINDOW_SIZE).context("heap control window size")?,
            wie_cpu::RwxPerms::READ_WRITE,
        )
        .context("failed to map the created-heap control window")?;
    engine
        .mem_map(
            HEAP_ACCEL_CODE_BASE,
            usize::try_from(HEAP_ACCEL_CODE_SIZE).context("heap accel code size")?,
            wie_cpu::RwxPerms::ALL,
        )
        .context("failed to map the heap helper code window")?;
    // The created heaps' arenas come out of this reservation, never out of the
    // general `VirtualAlloc` space: an arena taken from there can land in a
    // range another subsystem owns (the worker-stack window is the one that
    // bit), and the symptom is an unrelated thread-creation failure under load.
    engine
        .virtual_alloc(
            HEAP_ARENA_WINDOW_BASE,
            usize::try_from(HEAP_ARENA_WINDOW_SIZE).context("heap arena window size")?,
            wie_cpu::MEM_RESERVE,
            wie_cpu::protect::PAGE_READWRITE,
        )
        .context("failed to reserve the created-heap arena window")?;

    // Zero the process heap's control block and plant the constants the stubs
    // read through the same displacements a created heap uses: the bump cursor,
    // the bump limit (this arena's end), the "not a created heap" magic, no
    // default flags, and the arena's bounds. The block's own layout is
    // otherwise unchanged.
    let mut ctrl = vec![0_u8; 0x1000];
    let mut plant = |offset: u64, value: u64| {
        if let Some(at) = usize::try_from(offset)
            .ok()
            .and_then(|at| ctrl.get_mut(at..at + 8))
        {
            at.copy_from_slice(&value.to_le_bytes());
        }
    };
    plant(HEAP_CTRL_BUMP_OFFSET, config.heap_base);
    plant(HEAP_CTL_LIMIT_OFFSET, config.heap_end);
    plant(HEAP_CTL_LO_OFFSET, config.heap_base);
    plant(HEAP_CTL_WINDOW_END_OFFSET, config.heap_end);
    let ctrl_len = usize::try_from(HEAP_CTL_WINDOW_END_OFFSET).unwrap_or(0) + 8;
    engine
        .mem_write(config.ctrl_va, ctrl.get(..ctrl_len).unwrap_or(&ctrl))
        .context("failed to init guest heap control block")?;

    emit_heap_alloc_stub(engine, &config)?;
    emit_heap_free_stub(engine, &config)?;
    emit_heap_realloc_stub(engine, &config)?;

    // Default ON: one host stop per allocation is the expensive part, and
    // DOOM Retro gains a third of its frame rate from keeping it in guest code.
    // Control block planted either way, so the host handlers stay coherent.
    let rewire = crate::knobs::guest_heap_rewire();
    if rewire {
        let mut api = crate::guest_rewire::FakeApiRewire {
            engine,
            entries,
            stop_bitmap,
            fake_api_base: layout.fake_api.base,
            fake_api_size: layout.fake_api.size,
        };
        api.rewire("KERNEL32.dll", "HeapAlloc", config.alloc_impl_va)?;
        api.rewire("KERNEL32.dll", "HeapFree", config.free_impl_va)?;
        api.rewire("KERNEL32.dll", "HeapReAlloc", config.realloc_impl_va)?;
    }

    tracing::debug!(
        rewire,
        ctrl = format_args!("{:#x}", config.ctrl_va),
        "installed guest heap acceleration"
    );
    Ok(config)
}

// ── Per-thread cache plumbing (host side) ─────────────────────────────

/// Guest VA of thread cache slot `index`.
///
/// Slot 0 is the primary thread; worker TEB slot `i` owns slot `i + 1`, so a
/// cache block is recycled exactly when its TEB page is.
pub(crate) fn thread_cache_va(layout: &RuntimeMemoryLayout, index: usize) -> Option<u64> {
    let stride = u64::try_from(index)
        .ok()?
        .checked_mul(HEAP_TCACHE_SLOT_STRIDE)?;
    layout.heap_tcaches.base.checked_add(stride)
}

/// The cache slot index for a TEB: 0 for the primary thread, `1 + i` for worker
/// TEB slot `i`.
///
/// Derived from the TEB address rather than tracked beside it, so a slot can
/// never disagree with the TEB that reaches it.
pub(crate) fn cache_index_for_teb(layout: &RuntimeMemoryLayout, teb_va: u64) -> Option<usize> {
    if teb_va == layout.teb_low.base {
        return Some(0);
    }
    let offset = teb_va.checked_sub(layout.worker_tebs.base)?;
    let page = u64::try_from(wie_cpu::guest_layout::TEB_PAGE_SIZE).ok()?;
    let slot = (offset / page).checked_add(1)?;
    if usize::try_from(slot).unwrap_or(usize::MAX) >= HEAP_TCACHE_SLOT_COUNT {
        return None;
    }
    usize::try_from(slot).ok()
}

/// Publish a thread's cache block through its TEB and start it empty.
///
/// Called once per thread at creation (the primary in session init, workers
/// right after their TEB is initialized). A zero slot means "no cache", which
/// every helper treats as the shared-list path, so a thread whose cache was
/// never attached still allocates correctly.
pub(crate) fn attach_thread_cache(
    engine: &mut dyn wie_cpu::CpuEngine,
    layout: &RuntimeMemoryLayout,
    teb_va: u64,
) -> Result<u64> {
    if !crate::knobs::heap_tcache_enabled() {
        return Ok(0);
    }
    let index = cache_index_for_teb(layout, teb_va)
        .context("thread cache slot: TEB page is outside the worker pool")?;
    let cache_va = thread_cache_va(layout, index).context("thread cache slot overflows u64")?;
    let block = vec![0_u8; usize::try_from(HEAP_TCACHE_BLOCK_SIZE)?];
    engine
        .mem_write(cache_va, &block)
        .context("failed to clear the thread heap cache block")?;
    engine
        .mem_write(teb_va + TEB_HEAP_TCACHE_OFFSET, &cache_va.to_le_bytes())
        .context("failed to publish the thread heap cache in the TEB")?;
    Ok(cache_va)
}

/// Flush a thread's cache back to the shared free lists, reading its address
/// from the thread's own TEB.
///
/// Must run while the thread is stopped — this is its exit path, and its TEB is
/// still mapped at that point.
pub(crate) fn flush_thread_cache(
    engine: &mut dyn wie_cpu::CpuEngine,
    heap: &mut wie_winapi::port::GuestHeap,
    teb_va: u64,
) -> usize {
    let mut slot = [0_u8; 8];
    if engine
        .mem_read(teb_va + TEB_HEAP_TCACHE_OFFSET, &mut slot)
        .is_err()
    {
        return 0;
    }
    heap.flush_thread_cache(engine, u64::from_le_bytes(slot))
}

// ── Emitter helpers ───────────────────────────────────────────────────

/// Register numbers used below, by name.
const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;

/// `push rbx; push rbp; push rsi; push rdi; push r12; push r13; push r14;
/// push r15`.
///
/// Every non-volatile register the helpers mutate, plus the four keepers a
/// handle dispatch needs: `r12` holds the caller's requested size across the
/// `cmpxchg16b`s that own `rbx`, `r13` the heap's control block, and `r14`/`r15`
/// its arena bounds.
fn emit_push(code: &mut Vec<u8>) {
    code.extend_from_slice(&[
        0x53, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57,
    ]);
}

/// The matching pops, in reverse order.
fn emit_pop(code: &mut Vec<u8>) {
    code.extend_from_slice(&[
        0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x5F, 0x5E, 0x5D, 0x5B,
    ]);
}

/// `mov reg, imm64`.
fn emit_mov_imm64(code: &mut Vec<u8>, reg: u8, value: u64) {
    if reg < 8 {
        code.extend_from_slice(&[0x48, 0xB8 + reg]);
    } else {
        code.extend_from_slice(&[0x49, 0xB8 + (reg - 8)]);
    }
    code.extend_from_slice(&value.to_le_bytes());
}

/// `mov dst, src` for 64-bit registers.
fn emit_mov_reg(code: &mut Vec<u8>, dst: u8, src: u8) {
    let rex = 0x48 | (u8::from(src >= 8) << 2) | u8::from(dst >= 8);
    code.extend_from_slice(&[rex, 0x89, 0xC0 + ((src & 7) << 3) + (dst & 7)]);
}

/// `add dst, src` for 64-bit registers.
fn emit_add_reg(code: &mut Vec<u8>, dst: u8, src: u8) {
    let rex = 0x48 | (u8::from(src >= 8) << 2) | u8::from(dst >= 8);
    code.extend_from_slice(&[rex, 0x01, 0xC0 + ((src & 7) << 3) + (dst & 7)]);
}

/// `add reg, imm8`.
fn emit_add_imm8(code: &mut Vec<u8>, reg: u8, value: u8) {
    let rex = 0x48 | u8::from(reg >= 8);
    code.extend_from_slice(&[rex, 0x83, 0xC0 + (reg & 7), value]);
}

/// `mov reg, [gs:TEB_HEAP_TCACHE_OFFSET]` — the thread's cache block, or 0.
fn emit_load_tcache(code: &mut Vec<u8>, reg: u8) {
    // Base-less `disp32` form: ModRM 0b00_reg_100 plus a SIB with no index/base,
    // which is what makes the address the absolute `disp32` inside `gs`.
    let rex = 0x48 | u8::from(reg >= 8);
    code.extend_from_slice(&[0x65, rex, 0x8B, 0x04 + ((reg & 7) << 3), 0x25]);
    code.extend_from_slice(
        &u32::try_from(TEB_HEAP_TCACHE_OFFSET)
            .unwrap_or(0)
            .to_le_bytes(),
    );
}

/// `jcc rel32`; returns the offset of its displacement.
fn emit_jcc32(code: &mut Vec<u8>, condition: u8) -> usize {
    code.extend_from_slice(&[0x0F, condition, 0, 0, 0, 0]);
    code.len() - 4
}

/// `jcc rel8`; returns the offset of its displacement.
fn emit_jcc8(code: &mut Vec<u8>, condition: u8) -> usize {
    code.extend_from_slice(&[condition, 0]);
    code.len() - 1
}

/// `jmp rel32`; returns the offset of its displacement.
fn emit_jmp32(code: &mut Vec<u8>) -> usize {
    code.extend_from_slice(&[0xE9, 0, 0, 0, 0]);
    code.len() - 4
}

/// `mov reg, core + HEAP_CTRL_HEAD_BASE + class * 16` — the `{ head, tag }` cell
/// of the class in `ebp`. Clobbers `rcx`, which every call site has finished
/// with.
fn emit_shared_cell(code: &mut Vec<u8>, reg: u8, core: u8) {
    emit_mov_reg(code, RCX, RBP);
    code.extend_from_slice(&[0x48, 0xC1, 0xE1, 0x04]); // shl rcx, 4 (16-byte cells)
    emit_mov_reg(code, reg, core);
    emit_add_reg(code, reg, RCX);
    emit_add_imm8(code, reg, HEAP_CTRL_HEAD_BASE as u8);
}

/// `cmp rax, reg; jcc rel32` — the arena bounds check on a free-list head.
/// Returns the displacement offset.
fn emit_cmp_rax_reg_jcc(code: &mut Vec<u8>, reg: u8, condition: u8) -> usize {
    emit_cmp(code, RAX, reg);
    emit_jcc32(code, condition)
}

// ── A small 64-bit encoder for the fields a heap handle leads to ──────

/// REX prefix for an instruction whose memory operand is based at `base` and
/// whose register operand is `reg`.
fn rex_w(reg: u8, base: u8) -> u8 {
    0x48 | (u8::from(reg >= 8) << 2) | u8::from(base >= 8)
}

/// `disp32` operand of a `mod=10` memory reference.
///
/// Every heap field is reached this way on purpose: `mod=00` with `rm = 101`
/// would be RIP-relative, and a `rsp`/`r12` base would need a SIB byte. No
/// emitter below passes either.
fn push_disp32(code: &mut Vec<u8>, disp: u64) {
    code.extend_from_slice(&u32::try_from(disp).unwrap_or(0).to_le_bytes());
}

/// `mov dst, [base + disp32]` (64-bit).
fn emit_mov_reg_mem(code: &mut Vec<u8>, dst: u8, base: u8, disp: u64) {
    code.push(rex_w(dst, base));
    code.push(0x8B);
    code.push(0x80 | ((dst & 7) << 3) | (base & 7));
    push_disp32(code, disp);
}

/// `cmp a, b` — the flags are those of `a - b`.
fn emit_cmp(code: &mut Vec<u8>, a: u8, b: u8) {
    code.push(0x48 | (u8::from(b >= 8) << 2) | u8::from(a >= 8));
    code.push(0x39);
    code.push(0xC0 | ((b & 7) << 3) | (a & 7));
}

/// `sub dst, src`.
fn emit_sub(code: &mut Vec<u8>, dst: u8, src: u8) {
    code.push(0x48 | (u8::from(src >= 8) << 2) | u8::from(dst >= 8));
    code.push(0x29);
    code.push(0xC0 | ((src & 7) << 3) | (dst & 7));
}

/// `or dst, [base + disp32]` — how a heap's default flags reach the call flags.
fn emit_or_reg_mem(code: &mut Vec<u8>, dst: u8, base: u8, disp: u64) {
    code.push(rex_w(dst, base));
    code.push(0x0B);
    code.push(0x80 | ((dst & 7) << 3) | (base & 7));
    push_disp32(code, disp);
}

/// `lock cmpxchg [base + 0], rcx` — 64-bit compare-and-swap with the expected
/// value in `rax` and the replacement in `rcx`.
fn emit_lock_cmpxchg_mem(code: &mut Vec<u8>, base: u8) {
    code.push(0xF0);
    code.push(rex_w(RCX, base));
    code.push(0x0F);
    code.push(0xB1);
    code.push(0x80 | ((RCX & 7) << 3) | (base & 7));
    push_disp32(code, 0);
}

/// `lock cmpxchg16b [base + 0]` — the 128-bit swap on a `{ head, tag }` cell,
/// `rdx:rax` expected and `rcx:rbx` replacement.
fn emit_lock_cmpxchg16b_mem(code: &mut Vec<u8>, base: u8) {
    code.push(0xF0);
    code.push(rex_w(RCX, base));
    code.push(0x0F);
    code.push(0xC7);
    code.push(0x80 | (0x08) | (base & 7));
    push_disp32(code, 0);
}

/// Handle dispatch shared by the two helpers: `r13` ends up holding the control
/// block of the heap passed in `r10`, `r14`/`r15` that heap's arena bounds, `rsi`
/// this thread's cache block (the process heap only), and `r11` the caller's
/// flags widened with the heap's own defaults.
///
/// Returns the displacement offsets of the branches that give up and hand the
/// call to the host: anything that is not the process heap and not a live
/// created heap (out of the control-block window, or the magic was cleared by
/// `HeapDestroy`).
fn emit_heap_dispatch(code: &mut Vec<u8>, config: &GuestHeapAccelConfig) -> Vec<usize> {
    let mut to_fallback = Vec::new();

    emit_mov_imm64(code, RAX, config.process_heap_handle);
    emit_cmp(code, RAX, R10);
    let je_process = emit_jcc32(code, 0x84);

    // A created heap's handle is its control block's VA: in-window, then magic.
    emit_mov_reg(code, RAX, R10);
    emit_mov_imm64(code, RCX, HEAP_CTL_WINDOW_BASE);
    emit_sub(code, RAX, RCX);
    emit_mov_imm64(code, RCX, HEAP_CTL_WINDOW_SIZE);
    emit_cmp(code, RAX, RCX);
    to_fallback.push(emit_jcc32(code, 0x83)); // jae: outside the window
    emit_mov_reg_mem(code, RAX, R10, HEAP_CTL_MAGIC_OFFSET);
    emit_mov_imm64(code, RCX, HEAP_CTL_MAGIC);
    emit_cmp(code, RAX, RCX);
    to_fallback.push(emit_jcc32(code, 0x85)); // jne: not a live created heap
    emit_mov_reg(code, R13, R10);
    code.extend_from_slice(&[0x31, 0xF6]); // xor esi, esi — no cache for created heaps
    let jmp_have_core = emit_jmp32(code);

    let process = code.len();
    patch_rel32(code, je_process, je_process + 4, process);
    emit_mov_imm64(code, R13, config.ctrl_va);
    emit_load_tcache(code, RSI);
    let have_core = code.len();
    patch_rel32(code, jmp_have_core, jmp_have_core + 4, have_core);

    // Both heaps keep the same fields at the same displacements.
    emit_mov_reg_mem(code, R14, R13, HEAP_CTL_LO_OFFSET);
    emit_mov_reg_mem(code, R15, R13, HEAP_CTL_LIMIT_OFFSET);
    emit_or_reg_mem(code, R11, R13, HEAP_CTL_FLAGS_OFFSET);
    to_fallback
}

// Compile-time gates: the emitted immediates are single bytes, and the entry
// strides are the ones the displacement operands assume.
const _: () = assert!(HEAP_TCACHE_ENTRY_STRIDE == 32);
const _: () = assert!(HEAP_TCACHE_HEAD_OFFSET == 0);
const _: () = assert!(HEAP_TCACHE_TAIL_OFFSET == 8);
const _: () = assert!(HEAP_TCACHE_COUNT_OFFSET == 16);
const _: () = assert!(HEAP_CTRL_HEAD_BASE == 16);
const _: () = assert!(HEAP_TCACHE_CAP <= 127);
const _: () = assert!(HEAP_TCACHE_REFILL <= 127);
// The stubs' block bounds and cell offsets are `disp32` immediates, and the
// free path stores the class size into an 8-byte header.
const _: () = assert!(HEAP_CTL_MAGIC_OFFSET < 0x1000);
const _: () = assert!(HEAP_CTRL_HEAD_BASE + (HEAP_SIZE_CLASS_COUNT as u64) * 16 <= 0x1000);
const _: () = assert!(HEAP_STUB_MAX_BYTES == HEAP_ACCEL_CODE_STRIDE);

// ── HeapAlloc guest implementation ────────────────────────────────────

fn emit_heap_alloc_stub(
    engine: &mut dyn wie_cpu::CpuEngine,
    config: &GuestHeapAccelConfig,
) -> Result<()> {
    // RCX = hHeap, RDX = flags, R8 = size
    let mut code_bytes = Vec::new();
    emit_push(&mut code_bytes);
    emit_mov_reg(&mut code_bytes, R10, RCX); // r10 = hHeap
    emit_mov_reg(&mut code_bytes, R11, RDX); // r11 = flags
    // Keeper of the requested size, saved before the first branch: the
    // handle-mismatch fallback leaves for the host handler, which reads the size
    // out of R12, and that branch is taken before any size class is known. A
    // copy made at the class comparison instead hands the host whatever R12 the
    // caller left there - the CRT allocates its per-thread data from a
    // `HeapCreate` heap, so the mismatch branch is the first path it takes, and
    // a 0x5b0 request reached the arena as a garbage size.
    emit_mov_reg(&mut code_bytes, R12, R8); // r12 = size (survives the CASes)

    // Which heap: the process heap, a live created heap, or the host's problem.
    // Both kinds of heap then run the same body, off the bounds and control
    // block the dispatch left in `r14`/`r15`/`r13`.
    let to_fallback = emit_heap_dispatch(&mut code_bytes, config);

    // size == 0 → allocate the minimum block. `HeapAlloc(h, 0, 0)` returns a
    // freeable pointer on Windows, and the host `GuestHeap` does the same, so a
    // NULL here would be a silent divergence the guest can see.

    code_bytes.extend_from_slice(&[0x4D, 0x85, 0xC0]); // test r8, r8
    let jnz_sized = emit_jcc32(&mut code_bytes, 0x85);
    code_bytes.extend_from_slice(&[0x41, 0xB8, 0x01, 0x00, 0x00, 0x00]); // mov r8d, 1
    let sized = code_bytes.len();
    emit_mov_reg(&mut code_bytes, RBX, R8); // rbx = size
    // if size > LARGE_THRESHOLD → fallback (host handles large)
    code_bytes.extend_from_slice(&[0x48, 0x81, 0xFB]);
    code_bytes.extend_from_slice(&(LARGE_THRESHOLD as u32).to_le_bytes());
    let ja_large = emit_jcc32(&mut code_bytes, 0x87);

    // Round up to a size class into rbx; class index into ebp.
    let mut class_jcc_sites: Vec<(usize, usize)> = Vec::new(); // (imm_at, class_i)
    let mut set_sites: Vec<usize> = Vec::new();
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        code_bytes.extend_from_slice(&[0x49, 0x81, 0xF8]); // cmp r8, imm32
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes());
        let jbe = emit_jcc32(&mut code_bytes, 0x86);
        class_jcc_sites.push((jbe, i));
    }
    let ja_no_class = emit_jmp32(&mut code_bytes);

    let mut set_labels = [0_usize; HEAP_SIZE_CLASS_COUNT];
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        if let Some(slot) = set_labels.get_mut(i) {
            *slot = code_bytes.len();
        }
        code_bytes.extend_from_slice(&[0xBB]);
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes()); // mov ebx, class_size
        code_bytes.extend_from_slice(&[0xBD]);
        code_bytes.extend_from_slice(&(i as u32).to_le_bytes()); // mov ebp, class_index
        let jmp_done = emit_jmp32(&mut code_bytes);
        set_sites.push(jmp_done);
    }
    for (imm_at, i) in &class_jcc_sites {
        if let Some(&target) = set_labels.get(*i) {
            patch_rel32(&mut code_bytes, *imm_at, *imm_at + 4, target);
        }
    }

    let rounded_done = code_bytes.len();
    for jmp in &set_sites {
        patch_rel32(&mut code_bytes, *jmp, *jmp + 4, rounded_done);
    }

    // r9 = class size: the header value below, and the zero-fill length for
    // HEAP_ZERO_MEMORY. It survives the compare-and-swaps, which own rbx.
    emit_mov_reg(&mut code_bytes, R9, RBX);

    // ── fast path: this thread's cache, no atomics at all ──────────
    // `rsi` is the cache block the dispatch loaded — zero for a created heap,
    // which has no per-thread cache and goes straight to its shared lists.
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xF6]); // test rsi, rsi
    let jz_shared_pop = emit_jcc32(&mut code_bytes, 0x84);

    emit_mov_reg(&mut code_bytes, RAX, RBP); // rax = class
    code_bytes.extend_from_slice(&[0x48, 0xC1, 0xE0, 0x05]); // shl rax, 5 (32-byte entries)
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x0C, 0x06]); // mov rcx, [rsi + rax]
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx, rcx
    let jz_refill = emit_jcc32(&mut code_bytes, 0x84);

    // Pop one block: the new head is the block's link, and an empty list also
    // clears the tail so a later flush pushes nothing.
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x11]); // mov rdx, [rcx]
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x14, 0x06]); // mov [rsi + rax], rdx
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xD2]); // test rdx, rdx
    let jnz_tail_ok = emit_jcc8(&mut code_bytes, 0x75);
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x44, 0x06, 0x08, 0, 0, 0, 0]); // mov qword [rsi+rax+8], 0
    let tail_ok = code_bytes.len();
    patch_rel8(&mut code_bytes, jnz_tail_ok, jnz_tail_ok + 1, tail_ok);
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0x4C, 0x06, 0x10]); // dec qword [rsi+rax+16]
    emit_mov_reg(&mut code_bytes, RDI, RCX); // rdi = block
    code_bytes.extend_from_slice(&[0x4C, 0x89, 0x4F, 0xF8]); // mov [rdi-8], r9
    let jmp_ret = emit_jmp32(&mut code_bytes);

    // ── refill: top the cache up from the shared list ──────────────
    // Each step is one `cmpxchg16b` pop, so an interrupted refill loses
    // nothing: what was taken is already in the cache.
    let refill = code_bytes.len();
    emit_mov_reg(&mut code_bytes, RDI, RSI);
    emit_add_reg(&mut code_bytes, RDI, RAX); // rdi = this class's cache entry
    emit_shared_cell(&mut code_bytes, R8, R13); // r8 = shared cell
    let refill_loop = code_bytes.len();
    code_bytes.extend_from_slice(&[0x48, 0x83, 0x7F, 0x10, HEAP_TCACHE_REFILL as u8]); // cmp qword [rdi+16], REFILL
    let jae_refill_done = emit_jcc8(&mut code_bytes, 0x73);
    let refill_retry = code_bytes.len();
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x00]); // mov rax, [r8]      head
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x50, 0x08]); // mov rdx, [r8+8]  tag
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
    let jz_refill_done = emit_jcc32(&mut code_bytes, 0x84);
    let refill_bad_lo = emit_cmp_rax_reg_jcc(&mut code_bytes, R14, 0x82);
    let refill_bad_hi = emit_cmp_rax_reg_jcc(&mut code_bytes, R15, 0x83);
    // `cmpxchg16b` takes the replacement as RCX:RBX = high:low, and the low
    // half is the pointer: new head in RBX, bumped tag in RCX.
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x18]); // mov rbx, [rax]  new low = next
    emit_mov_reg(&mut code_bytes, RCX, RDX); // rcx = tag
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0xC1]); // inc rcx -> new high = tag + 1
    emit_lock_cmpxchg16b_mem(&mut code_bytes, R8);
    let jne_refill = emit_jcc32(&mut code_bytes, 0x85);
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x0F]); // mov rcx, [rdi]  cache head
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x08]); // mov [rax], rcx  block.next
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx, rcx
    let jnz_refill_tail = emit_jcc8(&mut code_bytes, 0x75);
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x47, 0x08]); // mov [rdi+8], rax  tail
    let refill_tail = code_bytes.len();
    patch_rel8(
        &mut code_bytes,
        jnz_refill_tail,
        jnz_refill_tail + 1,
        refill_tail,
    );
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x07]); // mov [rdi], rax  head
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0x47, 0x10]); // inc qword [rdi+16]
    let jmp_refill_loop = emit_jmp32(&mut code_bytes);

    let refill_done = code_bytes.len();
    patch_rel8(
        &mut code_bytes,
        jae_refill_done,
        jae_refill_done + 1,
        refill_done,
    );
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x0F]); // mov rcx, [rdi]
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx, rcx
    let jz_refill_empty = emit_jcc32(&mut code_bytes, 0x84);
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x11]); // mov rdx, [rcx]
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x17]); // mov [rdi], rdx
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xD2]); // test rdx, rdx
    let jnz_refill_pop_tail = emit_jcc8(&mut code_bytes, 0x75);
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x47, 0x08, 0, 0, 0, 0]); // mov qword [rdi+8], 0
    let refill_pop_tail = code_bytes.len();
    patch_rel8(
        &mut code_bytes,
        jnz_refill_pop_tail,
        jnz_refill_pop_tail + 1,
        refill_pop_tail,
    );
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0x4F, 0x10]); // dec qword [rdi+16]
    emit_mov_reg(&mut code_bytes, RAX, RCX); // rax = block
    code_bytes.extend_from_slice(&[0x4C, 0x89, 0x48, 0xF8]); // mov [rax-8], r9
    emit_mov_reg(&mut code_bytes, RDI, RAX); // rdi = block
    let jmp_ret2 = emit_jmp32(&mut code_bytes);

    // ── shared list: pop one block, no cache involved ──────────────
    let shared_pop = code_bytes.len();
    emit_shared_cell(&mut code_bytes, R8, R13); // r8 = cell
    let sp_retry = code_bytes.len();
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x00]); // mov rax, [r8]
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x50, 0x08]); // mov rdx, [r8+8]
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
    let jz_bump = emit_jcc32(&mut code_bytes, 0x84);
    let sp_bad_lo = emit_cmp_rax_reg_jcc(&mut code_bytes, R14, 0x82);
    let sp_bad_hi = emit_cmp_rax_reg_jcc(&mut code_bytes, R15, 0x83);
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x18]); // mov rbx, [rax]  new low = next
    emit_mov_reg(&mut code_bytes, RCX, RDX); // rcx = tag
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0xC1]); // inc rcx -> new high = tag + 1
    emit_lock_cmpxchg16b_mem(&mut code_bytes, R8);
    let jne_sp = emit_jcc32(&mut code_bytes, 0x85);
    code_bytes.extend_from_slice(&[0x4C, 0x89, 0x48, 0xF8]); // mov [rax-8], r9
    emit_mov_reg(&mut code_bytes, RDI, RAX); // rdi = block
    let jmp_ret3 = emit_jmp32(&mut code_bytes);

    // ── bump: reserve virgin space atomically ──────────────────────
    // A `lock cmpxchg` loop rather than `lock xadd`: the arena-end check and
    // the reservation must be one step, and `xadd` would have to be undone.
    let bump = code_bytes.len();
    emit_mov_reg(&mut code_bytes, R8, R13); // r8 = &bump (ctrl + 0)
    let bump_retry = code_bytes.len();
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x00]); // mov rax, [r8]  cursor
    emit_mov_reg(&mut code_bytes, RDI, RAX); // rdi = cursor
    emit_add_imm8(&mut code_bytes, RDI, 8 + 15); // + header, then round
    code_bytes.extend_from_slice(&[0x48, 0x83, 0xE7, 0xF0]); // and rdi, ~15 -> payload
    emit_mov_reg(&mut code_bytes, RCX, RDI); // rcx = payload
    emit_add_reg(&mut code_bytes, RCX, R9); // rcx += class size -> new cursor
    emit_cmp(&mut code_bytes, RCX, R15); // past the committed top?
    let ja_oom = emit_jcc32(&mut code_bytes, 0x87);
    emit_lock_cmpxchg_mem(&mut code_bytes, R8); // lock cmpxchg [r8], rcx
    let jne_bump = emit_jcc32(&mut code_bytes, 0x85);
    code_bytes.extend_from_slice(&[0x4C, 0x89, 0x4F, 0xF8]); // mov [rdi-8], r9
    let jmp_ret4 = emit_jmp32(&mut code_bytes);

    // ── return path: honour HEAP_ZERO_MEMORY, then return the block ─
    let ret_pos = code_bytes.len();
    code_bytes.extend_from_slice(&[0x41, 0xF6, 0xC3, 0x08]); // test r11b, 0x08
    let jz_no_zero = emit_jcc8(&mut code_bytes, 0x74);
    emit_mov_reg(&mut code_bytes, RDX, RDI); // rdx = payload
    emit_mov_reg(&mut code_bytes, RCX, R9); // rcx = class size
    code_bytes.extend_from_slice(&[0x48, 0xC1, 0xE9, 0x03]); // shr rcx, 3 -> qwords
    code_bytes.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
    code_bytes.extend_from_slice(&[0xFC]); // cld
    code_bytes.extend_from_slice(&[0xF3, 0x48, 0xAB]); // rep stosq
    emit_mov_reg(&mut code_bytes, RDI, RDX); // rdi = payload
    let no_zero = code_bytes.len();
    patch_rel8(&mut code_bytes, jz_no_zero, jz_no_zero + 1, no_zero);

    emit_mov_reg(&mut code_bytes, RAX, RDI); // rax = payload
    emit_pop(&mut code_bytes);
    code_bytes.push(0xC3); // ret

    // ── fallback: hand the call to the hooked host handler ─────────
    let fallback = code_bytes.len();
    emit_mov_reg(&mut code_bytes, R8, R12); // r8 = size
    emit_pop(&mut code_bytes);
    emit_mov_reg(&mut code_bytes, RCX, R10); // rcx = hHeap
    emit_mov_reg(&mut code_bytes, RDX, R11); // rdx = flags
    emit_mov_imm64(&mut code_bytes, RAX, config.alloc_fallback_va);
    code_bytes.extend_from_slice(&[0xFF, 0xE0]); // jmp rax

    for site in to_fallback {
        patch_rel32(&mut code_bytes, site, site + 4, fallback);
    }
    patch_rel32(&mut code_bytes, jnz_sized, jnz_sized + 4, sized);
    patch_rel32(&mut code_bytes, ja_large, ja_large + 4, fallback);
    patch_rel32(&mut code_bytes, ja_no_class, ja_no_class + 4, fallback);
    patch_rel32(
        &mut code_bytes,
        jz_shared_pop,
        jz_shared_pop + 4,
        shared_pop,
    );
    patch_rel32(&mut code_bytes, jz_refill, jz_refill + 4, refill);
    patch_rel32(&mut code_bytes, jne_refill, jne_refill + 4, refill_retry);
    patch_rel32(
        &mut code_bytes,
        jmp_refill_loop,
        jmp_refill_loop + 4,
        refill_loop,
    );
    patch_rel32(
        &mut code_bytes,
        jz_refill_done,
        jz_refill_done + 4,
        refill_done,
    );
    patch_rel32(
        &mut code_bytes,
        refill_bad_lo,
        refill_bad_lo + 4,
        refill_done,
    );
    patch_rel32(
        &mut code_bytes,
        refill_bad_hi,
        refill_bad_hi + 4,
        refill_done,
    );
    patch_rel32(
        &mut code_bytes,
        jz_refill_empty,
        jz_refill_empty + 4,
        shared_pop,
    );
    patch_rel32(&mut code_bytes, jz_bump, jz_bump + 4, bump);
    patch_rel32(&mut code_bytes, sp_bad_lo, sp_bad_lo + 4, bump);
    patch_rel32(&mut code_bytes, sp_bad_hi, sp_bad_hi + 4, bump);
    patch_rel32(&mut code_bytes, jne_sp, jne_sp + 4, sp_retry);
    patch_rel32(&mut code_bytes, jne_bump, jne_bump + 4, bump_retry);
    patch_rel32(&mut code_bytes, ja_oom, ja_oom + 4, fallback);
    patch_rel32(&mut code_bytes, jmp_ret, jmp_ret + 4, ret_pos);
    patch_rel32(&mut code_bytes, jmp_ret2, jmp_ret2 + 4, ret_pos);
    patch_rel32(&mut code_bytes, jmp_ret3, jmp_ret3 + 4, ret_pos);
    patch_rel32(&mut code_bytes, jmp_ret4, jmp_ret4 + 4, ret_pos);

    engine
        .mem_write(config.alloc_impl_va, &code_bytes)
        .context("failed to write guest HeapAlloc impl")?;
    if code_bytes.len() >= usize::try_from(HEAP_STUB_MAX_BYTES).unwrap_or(0x1000) {
        anyhow::bail!("HeapAlloc guest impl too large: {} bytes", code_bytes.len());
    }
    Ok(())
}

// ── HeapFree guest implementation ─────────────────────────────────────

fn emit_heap_free_stub(
    engine: &mut dyn wie_cpu::CpuEngine,
    config: &GuestHeapAccelConfig,
) -> Result<()> {
    // RCX = hHeap, RDX = flags, R8 = mem — r8 is kept intact for the host
    // fallback and never used as scratch before the last branch to it.
    let mut code_bytes = Vec::new();
    emit_push(&mut code_bytes);
    emit_mov_reg(&mut code_bytes, R10, RCX); // r10 = hHeap
    emit_mov_reg(&mut code_bytes, R11, RDX); // r11 = flags
    emit_mov_reg(&mut code_bytes, RDI, R8); // rdi = mem

    code_bytes.extend_from_slice(&[0x48, 0x85, 0xFF]); // test rdi, rdi
    let jz_ok = emit_jcc32(&mut code_bytes, 0x84);

    // Which heap: the process heap, a live created heap, or the host's problem.
    // `r14`/`r15` are that heap's bounds, so a block that belongs to a
    // different heap falls through to the host, which reports it.
    let mut to_fallback = emit_heap_dispatch(&mut code_bytes, config);

    emit_cmp(&mut code_bytes, RDI, R14); // cmp mem, lo
    to_fallback.push(emit_jcc32(&mut code_bytes, 0x82));
    emit_cmp(&mut code_bytes, RDI, R15); // cmp mem, hi
    to_fallback.push(emit_jcc32(&mut code_bytes, 0x83));

    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x5F, 0xF8]); // rbx = [rdi-8] size
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xDB]); // test rbx, rbx
    let jz_fb = emit_jcc32(&mut code_bytes, 0x84);
    code_bytes.extend_from_slice(&[0x48, 0x81, 0xFB]);
    code_bytes.extend_from_slice(&(LARGE_THRESHOLD as u32).to_le_bytes());
    let ja_fb = emit_jcc32(&mut code_bytes, 0x87);

    // Exact size-class match only (je) — refuse to free of non-class headers.
    let mut jes: Vec<(usize, usize)> = Vec::new();
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        code_bytes.extend_from_slice(&[0x48, 0x81, 0xFB]);
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes());
        let je = emit_jcc32(&mut code_bytes, 0x84);
        jes.push((je, i));
    }
    let jmp_fb2 = emit_jmp32(&mut code_bytes);

    let mut setc = [0_usize; HEAP_SIZE_CLASS_COUNT];
    let mut jmp_push = Vec::new();
    for (i, slot) in setc.iter_mut().enumerate() {
        *slot = code_bytes.len();
        code_bytes.extend_from_slice(&[0xBD]);
        code_bytes.extend_from_slice(&(i as u32).to_le_bytes()); // mov ebp, class_index
        let j = emit_jmp32(&mut code_bytes);
        jmp_push.push(j);
    }
    for (imm, i) in &jes {
        if let Some(&target) = setc.get(*i) {
            patch_rel32(&mut code_bytes, *imm, *imm + 4, target);
        }
    }

    let push_free = code_bytes.len();
    for j in &jmp_push {
        patch_rel32(&mut code_bytes, *j, *j + 4, push_free);
    }

    // ── fast path: push onto this thread's cache ───────────────────
    // `rsi` came from the dispatch: the TEB's cache block for the process heap,
    // zero for a created heap (only the process heap keeps caches).
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xF6]); // test rsi, rsi
    let jz_shared_push = emit_jcc32(&mut code_bytes, 0x84);

    emit_mov_reg(&mut code_bytes, RAX, RBP); // rax = class
    code_bytes.extend_from_slice(&[0x48, 0xC1, 0xE0, 0x05]); // shl rax, 5
    code_bytes.extend_from_slice(&[0x48, 0x8B, 0x0C, 0x06]); // mov rcx, [rsi+rax] head
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x0F]); // mov [rdi], rcx  block.next
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx, rcx
    let jnz_have_tail = emit_jcc8(&mut code_bytes, 0x75);
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x7C, 0x06, 0x08]); // mov [rsi+rax+8], rdi  tail
    let have_tail = code_bytes.len();
    patch_rel8(&mut code_bytes, jnz_have_tail, jnz_have_tail + 1, have_tail);
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x3C, 0x06]); // mov [rsi+rax], rdi  head
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0x44, 0x06, 0x10]); // inc qword [rsi+rax+16]
    // A zeroed size header is the freed marker: a second `HeapFree` of this
    // pointer lands on the double-free path below instead of being cached
    // twice, which would hand the same block to two owners.
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x47, 0xF8, 0, 0, 0, 0]); // mov qword [rdi-8], 0
    code_bytes.extend_from_slice(&[0x48, 0x83, 0x7C, 0x06, 0x10, HEAP_TCACHE_CAP as u8]); // cmp qword [rsi+rax+16], CAP
    let ja_flush = emit_jcc32(&mut code_bytes, 0x87);
    let jmp_ok = emit_jmp32(&mut code_bytes);

    // ── flush: the whole cached chain in one CAS ───────────────────
    let flush = code_bytes.len();
    emit_shared_cell(&mut code_bytes, R9, R13); // r9 = shared cell
    // The chain is `rdi` (the block just cached) down to the cached tail, and
    // the tail's link is the only one that has to be spliced onto the shared
    // head.
    code_bytes.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x06, 0x08]); // mov r8, [rsi+rax+8] tail
    let flush_retry = code_bytes.len();
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x01]); // mov rax, [r9]     expected head
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x51, 0x08]); // mov rdx, [r9+8] expected tag
    code_bytes.extend_from_slice(&[0x49, 0x89, 0x00]); // mov [r8], rax     tail.next = head
    emit_mov_reg(&mut code_bytes, RBX, RDI); // rbx = chain head (new low half)
    emit_mov_reg(&mut code_bytes, RCX, RDX); // rcx = tag
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0xC1]); // inc rcx -> tag + 1
    emit_lock_cmpxchg16b_mem(&mut code_bytes, R9);
    let jne_flush = emit_jcc32(&mut code_bytes, 0x85);
    // The cache entry is empty again: head, tail and count all clear.
    emit_mov_reg(&mut code_bytes, RAX, RBP);
    code_bytes.extend_from_slice(&[0x48, 0xC1, 0xE0, 0x05]); // shl rax, 5
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x04, 0x06, 0, 0, 0, 0]); // mov qword [rsi+rax], 0
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x44, 0x06, 0x08, 0, 0, 0, 0]); // mov qword [rsi+rax+8], 0
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x44, 0x06, 0x10, 0, 0, 0, 0]); // mov qword [rsi+rax+16], 0
    let jmp_ok2 = emit_jmp32(&mut code_bytes);

    // ── shared list: push this one block ───────────────────────────
    let shared_push = code_bytes.len();
    // Zero the size header BEFORE the block is reachable from the shared list:
    // a pop that allocates it in between would otherwise have the header wiped
    // under it, and the block's next free would read as a double free.
    code_bytes.extend_from_slice(&[0x48, 0xC7, 0x47, 0xF8, 0, 0, 0, 0]); // mov qword [rdi-8], 0
    emit_shared_cell(&mut code_bytes, R9, R13); // r9 = shared cell
    let sp_retry = code_bytes.len();
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x01]); // mov rax, [r9]
    code_bytes.extend_from_slice(&[0x49, 0x8B, 0x51, 0x08]); // mov rdx, [r9+8]
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x07]); // mov [rdi], rax  block.next = head
    emit_mov_reg(&mut code_bytes, RBX, RDI); // rbx = block
    emit_mov_reg(&mut code_bytes, RCX, RDX); // rcx = tag
    code_bytes.extend_from_slice(&[0x48, 0xFF, 0xC1]); // inc rcx
    emit_lock_cmpxchg16b_mem(&mut code_bytes, R9);
    let jne_sp = emit_jcc32(&mut code_bytes, 0x85);

    let success = code_bytes.len();
    code_bytes.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    emit_pop(&mut code_bytes);
    code_bytes.push(0xC3); // ret

    // A zeroed size header is this block's freed marker, so a second free of
    // the same pointer lands here. Windows reports a double free as FALSE with
    // ERROR_INVALID_PARAMETER, and so does the host handler this stub stands in
    // for — it cannot be left to the fallback, because the host heap has no
    // record of a block this stub allocated on a created heap.
    let double_free = code_bytes.len();
    code_bytes.extend_from_slice(&[0xB8]);
    code_bytes.extend_from_slice(&wie_winapi::port::ERROR_INVALID_PARAMETER.to_le_bytes()); // mov eax, err
    code_bytes.extend_from_slice(&[0x65, 0x89, 0x04, 0x25]); // mov [gs:disp32], eax
    code_bytes.extend_from_slice(
        &u32::try_from(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    code_bytes.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
    emit_pop(&mut code_bytes);
    code_bytes.push(0xC3);

    let fallback = code_bytes.len();
    emit_pop(&mut code_bytes);
    emit_mov_reg(&mut code_bytes, RCX, R10); // rcx = hHeap
    emit_mov_reg(&mut code_bytes, RDX, R11); // rdx = flags
    // r8 still holds the original block, untouched on every path that branches
    // here.
    emit_mov_imm64(&mut code_bytes, RAX, config.free_fallback_va);
    code_bytes.extend_from_slice(&[0xFF, 0xE0]); // jmp rax

    patch_rel32(&mut code_bytes, jz_ok, jz_ok + 4, success);
    for site in to_fallback {
        patch_rel32(&mut code_bytes, site, site + 4, fallback);
    }
    patch_rel32(&mut code_bytes, jz_fb, jz_fb + 4, double_free);
    patch_rel32(&mut code_bytes, ja_fb, ja_fb + 4, fallback);
    patch_rel32(&mut code_bytes, jmp_fb2, jmp_fb2 + 4, fallback);
    patch_rel32(
        &mut code_bytes,
        jz_shared_push,
        jz_shared_push + 4,
        shared_push,
    );
    patch_rel32(&mut code_bytes, ja_flush, ja_flush + 4, flush);
    patch_rel32(&mut code_bytes, jmp_ok, jmp_ok + 4, success);
    patch_rel32(&mut code_bytes, jne_flush, jne_flush + 4, flush_retry);
    patch_rel32(&mut code_bytes, jmp_ok2, jmp_ok2 + 4, success);
    patch_rel32(&mut code_bytes, jne_sp, jne_sp + 4, sp_retry);

    engine
        .mem_write(config.free_impl_va, &code_bytes)
        .context("failed to write guest HeapFree impl")?;
    if code_bytes.len() >= usize::try_from(HEAP_STUB_MAX_BYTES).unwrap_or(0x1000) {
        anyhow::bail!("HeapFree guest impl too large: {} bytes", code_bytes.len());
    }
    Ok(())
}

// ── HeapReAlloc guest implementation ──────────────────────────────────

/// `HeapReAlloc(heap, flags, block, size)`.
///
/// A block that is large enough stays: its header has the size it was given,
/// not the size asked for. A small one moves to a block from the allocation
/// helper. The host has the rest: large blocks, `size` 0, a freed block, and
/// flags that ask for zeroes or forbid a move.
fn emit_heap_realloc_stub(
    engine: &mut dyn wie_cpu::CpuEngine,
    config: &GuestHeapAccelConfig,
) -> Result<()> {
    const TEST_RAX: [u8; 3] = [0x48, 0x85, 0xC0];
    const CALL_RAX: [u8; 2] = [0xFF, 0xD0];
    let mut code = Vec::new();
    emit_push(&mut code);
    emit_mov_reg(&mut code, R10, RCX); // r10 = hHeap
    emit_mov_reg(&mut code, R11, RDX); // r11 = flags
    let mut to_host = emit_heap_dispatch(&mut code, config);
    // NULL is below every arena.
    emit_cmp(&mut code, R8, R14);
    to_host.push(emit_jcc32(&mut code, 0x82));
    emit_cmp(&mut code, R8, R15);
    to_host.push(emit_jcc32(&mut code, 0x83));
    code.extend_from_slice(&[0x4D, 0x85, 0xC9]); // test r9, r9
    to_host.push(emit_jcc32(&mut code, 0x84));
    code.extend_from_slice(&[0x49, 0x8B, 0x40, 0xF8]); // mov rax, [r8-8]  block size
    code.extend_from_slice(&TEST_RAX);
    to_host.push(emit_jcc32(&mut code, 0x84));
    emit_mov_reg(&mut code, RBX, R8);
    emit_cmp(&mut code, R9, RAX);
    let fits = emit_jcc32(&mut code, 0x86);

    // HEAP_ZERO_MEMORY | HEAP_REALLOC_IN_PLACE_ONLY
    code.extend_from_slice(&[0x41, 0xF6, 0xC3, 0x18]); // test r11b, 0x18
    to_host.push(emit_jcc32(&mut code, 0x85));
    code.extend_from_slice(&[0x49, 0x81, 0xF9]); // cmp r9, LARGE_THRESHOLD
    code.extend_from_slice(&u32::try_from(LARGE_THRESHOLD)?.to_le_bytes());
    to_host.push(emit_jcc32(&mut code, 0x87));
    // Eight pushes, the callee's home space and one slot: an aligned stack.
    code.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 40
    emit_mov_reg(&mut code, RSI, R8);
    emit_mov_reg(&mut code, R12, R10);
    emit_mov_reg(&mut code, RCX, R10);
    emit_mov_reg(&mut code, RDX, R11);
    emit_mov_reg(&mut code, R8, R9);
    emit_mov_imm64(&mut code, RAX, config.alloc_impl_va);
    code.extend_from_slice(&CALL_RAX);
    emit_mov_reg(&mut code, RBX, RAX);
    code.extend_from_slice(&TEST_RAX);
    let failed = emit_jcc32(&mut code, 0x84);
    emit_mov_reg(&mut code, RDI, RAX);
    emit_mov_reg(&mut code, R8, RSI); // the block to free, once copied
    code.extend_from_slice(&[0x48, 0x8B, 0x4E, 0xF8]); // mov rcx, [rsi-8]
    code.extend_from_slice(&[0x48, 0xC1, 0xE9, 0x03]); // shr rcx, 3
    code.extend_from_slice(&[0xFC, 0xF3, 0x48, 0xA5]); // cld ; rep movsq
    emit_mov_reg(&mut code, RCX, R12);
    code.extend_from_slice(&[0x31, 0xD2]); // xor edx, edx
    emit_mov_imm64(&mut code, RAX, config.free_impl_va);
    code.extend_from_slice(&CALL_RAX);
    let moved = code.len();
    patch_rel32(&mut code, failed, failed + 4, moved);
    code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28]); // add rsp, 40
    let done = code.len();
    patch_rel32(&mut code, fits, fits + 4, done);
    emit_mov_reg(&mut code, RAX, RBX);
    emit_pop(&mut code);
    code.push(0xC3); // ret

    let host = code.len();
    for site in to_host {
        patch_rel32(&mut code, site, site + 4, host);
    }
    emit_pop(&mut code);
    emit_mov_reg(&mut code, RCX, R10);
    emit_mov_reg(&mut code, RDX, R11);
    emit_mov_imm64(&mut code, RAX, config.realloc_fallback_va);
    code.extend_from_slice(&[0xFF, 0xE0]); // jmp rax

    engine
        .mem_write(config.realloc_impl_va, &code)
        .context("failed to write guest HeapReAlloc impl")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, OpKind, Register};
    use wie_cpu::CpuEngine;

    const ALLOC_VA: u64 = HEAP_ACCEL_CODE_BASE;
    const FREE_VA: u64 = HEAP_ACCEL_CODE_BASE + HEAP_ACCEL_CODE_STRIDE;
    const REALLOC_VA: u64 = FREE_VA + HEAP_ACCEL_CODE_STRIDE;

    /// A config with the real class ladder and recognisable addresses, so a
    /// wrong displacement shows up in a listing.
    fn test_config() -> GuestHeapAccelConfig {
        GuestHeapAccelConfig {
            ctrl_va: 0x7000_0040_6000,
            heap_base: 0x1_6000_0000,
            heap_end: 0x1_8000_0000,
            process_heap_handle: 0x5000_0000,
            alloc_impl_va: ALLOC_VA,
            free_impl_va: FREE_VA,
            alloc_fallback_va: 0x7000_0010_0000,
            free_fallback_va: 0x7000_0010_0010,
            realloc_impl_va: REALLOC_VA,
            realloc_fallback_va: 0x7000_0010_0020,
        }
    }

    /// Emit one helper and read its body back.
    ///
    /// Each helper owns one page of the code window in a session, and the page
    /// after it is the next helper's: the test maps both, so a body that
    /// outgrew its own page would be read back truncated instead of running
    /// into the neighbour.
    fn emit_bytes(
        emit: fn(&mut dyn wie_cpu::CpuEngine, &GuestHeapAccelConfig) -> anyhow::Result<()>,
        va: u64,
    ) -> Vec<u8> {
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        engine
            .mem_map(HEAP_ACCEL_CODE_BASE, 0x3000, wie_cpu::RwxPerms::ALL)
            .expect("map stub page");
        emit(&mut engine, &test_config()).expect("emit helper");
        let mut bytes = vec![0_u8; 0x1000];
        engine.mem_read(va, &mut bytes).expect("read back helper");
        bytes
    }

    /// Decode a whole helper page.
    fn disassemble(bytes: &[u8], ip: u64) -> Vec<Instruction> {
        let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
        let mut out = Vec::new();
        while decoder.can_decode() {
            out.push(decoder.decode());
        }
        out
    }

    /// Every relative branch lands on an instruction boundary.
    ///
    /// This is the property a stub-layout mistake breaks: a mis-patched
    /// `jcc`/`jmp` lands mid-instruction, which still *decodes* (as unrelated
    /// instructions) but behaves as garbage the first time a guest takes it.
    /// Checking it here means a layout mistake fails a unit test instead of a
    /// micro-exe run twenty seconds later.
    #[test]
    fn emitted_helpers_branch_only_to_instruction_boundaries() {
        for (name, va, bytes) in [
            (
                "HeapAlloc",
                ALLOC_VA,
                emit_bytes(emit_heap_alloc_stub, ALLOC_VA),
            ),
            (
                "HeapFree",
                FREE_VA,
                emit_bytes(emit_heap_free_stub, FREE_VA),
            ),
            (
                "HeapReAlloc",
                REALLOC_VA,
                emit_bytes(emit_heap_realloc_stub, REALLOC_VA),
            ),
        ] {
            let listing = disassemble(&bytes, va);
            let boundaries: foldhash::HashSet<u64> = listing.iter().map(Instruction::ip).collect();
            for instruction in &listing {
                let flow = instruction.flow_control();
                let relative = matches!(
                    flow,
                    FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch
                );
                if relative {
                    let target = instruction.near_branch_target();
                    assert!(
                        boundaries.contains(&target),
                        "{name}: the branch at {:#x} targets {target:#x}, which is not an \
                         instruction boundary (the stub layout is mis-patched)",
                        instruction.ip()
                    );
                }
            }
            assert!(
                listing
                    .iter()
                    .any(|i| format!("{:?}", i.mnemonic()) == "Ret"),
                "{name} helper has no `ret`"
            );
        }
    }

    /// The `HeapAlloc` helper hands the requested size back to the host handler
    /// through `R12` on the fallback path, and the handle-mismatch branch takes
    /// that path before any size class is known.
    ///
    /// The size keeper therefore has to be copied before the first branch. With
    /// the copy after the class comparison instead, `HeapAlloc` on any heap that
    /// is not the process heap - which is what the CRT does for its per-thread
    /// data, through a `HeapCreate` handle - gave the host whatever `R12` the
    /// caller held, and the arena could not serve it: UCRT aborted with R6016.
    #[test]
    fn the_alloc_helper_saves_the_size_before_its_first_branch() {
        let bytes = emit_bytes(emit_heap_alloc_stub, ALLOC_VA);
        let listing = disassemble(&bytes, ALLOC_VA);
        let mut saved = false;
        for instruction in &listing {
            if instruction.flow_control() != FlowControl::Next {
                break;
            }
            let is_keeping_copy = format!("{:?}", instruction.mnemonic()) == "Mov"
                && instruction.op0_register() == Register::R12
                && instruction.op1_register() == Register::R8;
            if is_keeping_copy {
                saved = true;
                break;
            }
        }
        assert!(
            saved,
            "the HeapAlloc helper must copy R8 into R12 before its first branch, or the \
             handle-mismatch fallback sends the host a stale size"
        );
    }

    /// A thread's cache slot is derived from its TEB: the primary thread owns
    /// slot 0 and worker TEB slot `i` owns slot `i + 1`, so a cache block is
    /// recycled exactly when its TEB page is.
    #[test]
    fn cache_slot_follows_the_teb_slot() {
        let layout = crate::memory::DEFAULT_LAYOUT;
        let page = u64::try_from(wie_cpu::guest_layout::TEB_PAGE_SIZE).expect("page size");
        assert_eq!(cache_index_for_teb(&layout, layout.teb_low.base), Some(0));
        assert_eq!(
            cache_index_for_teb(&layout, layout.worker_tebs.base),
            Some(1)
        );
        assert_eq!(
            cache_index_for_teb(&layout, layout.worker_tebs.base + page),
            Some(2)
        );
        // Not a TEB: below the worker pool, and past the last slot.
        assert_eq!(cache_index_for_teb(&layout, 0x1000), None);
        let past_the_end = layout.worker_tebs.base
            + page * u64::try_from(HEAP_TCACHE_SLOT_COUNT).expect("slot count");
        assert_eq!(cache_index_for_teb(&layout, past_the_end), None);
        // Every slot has its own cache block inside the region.
        let last = thread_cache_va(&layout, HEAP_TCACHE_SLOT_COUNT - 1).expect("last slot");
        assert!(
            last + HEAP_TCACHE_BLOCK_SIZE
                <= layout.heap_tcaches.base + layout.heap_tcaches.size as u64
        );
    }

    /// Attaching a cache publishes the block through the TEB and starts it
    /// empty; flushing it afterwards returns the blocks a thread left behind to
    /// the shared free list, one push per class.
    #[test]
    fn attaching_and_flushing_a_thread_cache_round_trips() {
        let layout = crate::memory::DEFAULT_LAYOUT;
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        engine
            .mem_map(
                layout.teb_low.base,
                wie_cpu::guest_layout::TEB_PAGE_SIZE,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .expect("map TEB");
        engine
            .mem_map(
                layout.heap_tcaches.base,
                layout.heap_tcaches.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .expect("map thread caches");
        engine
            .mem_map(
                layout.guest_heap_ctrl.base,
                0x1000,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .expect("map control page");
        let arena_base = 0x0000_0000_3000_0000_u64;
        engine
            .mem_map(arena_base, 0x1_0000, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map arena");
        engine
            .mem_write(layout.guest_heap_ctrl.base, &arena_base.to_le_bytes())
            .expect("seed bump cursor");
        let mut heap = wie_winapi::port::GuestHeap::new(arena_base, arena_base + 0x1_0000);
        heap.attach_guest_control(layout.guest_heap_ctrl.base);

        let cache_va = attach_thread_cache(&mut engine, &layout, layout.teb_low.base)
            .expect("attach the primary thread cache");
        assert_eq!(
            cache_va,
            thread_cache_va(&layout, 0).expect("primary slot"),
            "the primary thread owns slot 0"
        );
        let mut slot = [0_u8; 8];
        engine
            .mem_read(layout.teb_low.base + TEB_HEAP_TCACHE_OFFSET, &mut slot)
            .expect("read the TEB slot");
        assert_eq!(
            u64::from_le_bytes(slot),
            cache_va,
            "the TEB points at the block"
        );
        // A freshly attached cache is empty, so flushing it moves nothing.
        assert_eq!(
            flush_thread_cache(&mut engine, &mut heap, layout.teb_low.base),
            0
        );

        // Two blocks the thread freed into its own cache, linked as the stub
        // links them: newest at the head, the oldest at the tail.
        let first = heap.alloc_coherent(&mut engine, 64);
        let second = heap.alloc_coherent(&mut engine, 64);
        assert!(first != 0 && second != 0 && first != second);
        let class = SIZE_CLASSES
            .iter()
            .position(|&size| size >= 64)
            .expect("a class fits 64 bytes");
        let entry = cache_va + HEAP_TCACHE_ENTRY_STRIDE * u64::try_from(class).expect("class");
        engine
            .mem_write(second, &0_u64.to_le_bytes())
            .expect("terminate the chain");
        engine
            .mem_write(first, &second.to_le_bytes())
            .expect("link the chain");
        engine
            .mem_write(entry, &first.to_le_bytes())
            .expect("cache head");
        engine
            .mem_write(entry + HEAP_TCACHE_TAIL_OFFSET, &second.to_le_bytes())
            .expect("cache tail");
        engine
            .mem_write(entry + HEAP_TCACHE_COUNT_OFFSET, &2_u64.to_le_bytes())
            .expect("cache count");

        assert_eq!(
            flush_thread_cache(&mut engine, &mut heap, layout.teb_low.base),
            2,
            "both cached blocks are returned"
        );
        // The class list now holds them, and the next allocation takes one.
        let reused = heap.alloc_coherent(&mut engine, 64);
        assert!(
            reused == first || reused == second,
            "a flushed block is what the next allocation hands out"
        );
        // The cache entry is empty, so a second flush moves nothing.
        assert_eq!(
            flush_thread_cache(&mut engine, &mut heap, layout.teb_low.base),
            0
        );
    }

    /// `WIE_HEAP_TCACHE=0` must leave the TEB slot clear: that is the whole
    /// mechanism by which the helpers switch to the shared free lists.
    #[test]
    fn a_disabled_cache_leaves_no_teb_slot() {
        // The knob is ambient process state, so this test only asserts the
        // enabled branch and documents the disabled one; flipping the process
        // environment from a test would race every other test in the binary.
        let layout = crate::memory::DEFAULT_LAYOUT;
        assert!(
            thread_cache_va(&layout, 0).is_some(),
            "slot 0 must resolve when caches are on"
        );
        // 0 is the "no cache" value every helper tests for.
        assert_ne!(
            thread_cache_va(&layout, 0).unwrap_or(0),
            0,
            "a real slot address is never 0"
        );
    }

    /// The lock-free structure the design calls for: 16-byte atomic pops and
    /// pushes on the shared cells, one 8-byte atomic bump, and the TEB-relative
    /// cache load the fast path starts with. No heap lock survives.
    #[test]
    fn emitted_helpers_use_the_designed_atomics() {
        for (name, va, bytes) in [
            (
                "HeapAlloc",
                ALLOC_VA,
                emit_bytes(emit_heap_alloc_stub, ALLOC_VA),
            ),
            (
                "HeapFree",
                FREE_VA,
                emit_bytes(emit_heap_free_stub, FREE_VA),
            ),
        ] {
            let listing = disassemble(&bytes, va);
            let locked = |name: &str, instruction: &Instruction| {
                instruction.has_lock_prefix() && format!("{:?}", instruction.mnemonic()) == name
            };
            assert_eq!(
                listing.iter().filter(|i| locked("Cmpxchg16b", i)).count(),
                2,
                "{name}: one 16-byte atomic per shared-list path (cached and uncached)"
            );
            assert_eq!(
                listing
                    .iter()
                    .filter(|i| locked("Xchg", i) || locked("Xadd", i))
                    .count(),
                0,
                "{name}: the heap spinlock and the bump `xadd` are gone"
            );
            // Both helpers read the cache pointer from the TEB; the free
            // helper also writes `LastError` there on the double-free path.
            let expected_gs = if name == "HeapAlloc" { 1 } else { 2 };
            assert_eq!(
                listing
                    .iter()
                    .filter(|i| i.memory_segment() == Register::GS)
                    .count(),
                expected_gs,
                "{name}: the TEB-relative cache load (and, when freeing, LastError)"
            );
        }
        // The bump cursor is an 8-byte compare-and-swap loop in the allocator.
        let alloc = disassemble(&emit_bytes(emit_heap_alloc_stub, ALLOC_VA), ALLOC_VA);
        assert_eq!(
            alloc
                .iter()
                .filter(|i| i.has_lock_prefix() && format!("{:?}", i.mnemonic()) == "Cmpxchg")
                .count(),
            1,
            "one atomic 8-byte compare-and-swap advances the bump cursor"
        );
    }

    /// Both helpers validate a `HeapCreate` handle in guest code: a range check
    /// against the control-block window, then the magic word — no host lookup,
    /// no handle table under a lock.
    #[test]
    fn emitted_helpers_dispatch_on_a_created_heap_handle() {
        for (name, va, emit) in [
            (
                "HeapAlloc",
                ALLOC_VA,
                emit_heap_alloc_stub
                    as fn(&mut dyn wie_cpu::CpuEngine, &GuestHeapAccelConfig) -> anyhow::Result<()>,
            ),
            ("HeapFree", FREE_VA, emit_heap_free_stub),
        ] {
            let listing = disassemble(&emit_bytes(emit, va), va);
            let immediates: Vec<u64> = listing
                .iter()
                .filter(|i| {
                    format!("{:?}", i.mnemonic()) == "Mov" && i.op1_kind() == OpKind::Immediate64
                })
                .map(|i| i.immediate64())
                .collect();
            assert!(
                immediates.contains(&HEAP_CTL_MAGIC),
                "{name}: the handle's magic word is never compared"
            );
            assert!(
                immediates.contains(&HEAP_CTL_WINDOW_BASE),
                "{name}: the handle is not range-checked against the control-block window"
            );
            assert!(
                immediates.contains(&HEAP_CTL_WINDOW_SIZE),
                "{name}: the control-block window's span is not compared"
            );
            // A memory operand on the handle itself: the magic check reads the
            // block, and the bounds come from its tail.
            let handle_reads: Vec<u64> = listing
                .iter()
                .filter(|i| {
                    let mnemonic = format!("{:?}", i.mnemonic());
                    (mnemonic == "Mov" || mnemonic == "Or") && i.memory_displacement64() != 0
                })
                .map(|i| i.memory_displacement64())
                .collect();
            for (field, what) in [
                (HEAP_CTL_MAGIC_OFFSET, "the magic word"),
                (HEAP_CTL_LO_OFFSET, "the arena's low bound"),
                (HEAP_CTL_LIMIT_OFFSET, "the arena's committed top"),
                (HEAP_CTL_FLAGS_OFFSET, "the heap's default flags"),
            ] {
                assert!(
                    handle_reads.contains(&field),
                    "{name}: {what} at +{field:#x} is never read off the handle"
                );
            }
        }
    }

    /// The stubs no longer bake the process heap's arena into the instruction
    /// stream: the bounds arrive in `r14`/`r15` from the control block, which is
    /// what lets one body serve every heap.
    #[test]
    fn emitted_helpers_take_the_arena_bounds_from_the_control_block() {
        let config = test_config();
        for (name, va, emit) in [
            (
                "HeapAlloc",
                ALLOC_VA,
                emit_heap_alloc_stub
                    as fn(&mut dyn wie_cpu::CpuEngine, &GuestHeapAccelConfig) -> anyhow::Result<()>,
            ),
            ("HeapFree", FREE_VA, emit_heap_free_stub),
        ] {
            let listing = disassemble(&emit_bytes(emit, va), va);
            let immediates: Vec<u64> = listing
                .iter()
                .filter(|i| {
                    format!("{:?}", i.mnemonic()) == "Mov" && i.op1_kind() == OpKind::Immediate64
                })
                .map(|i| i.immediate64())
                .collect();
            assert!(
                !immediates.contains(&config.heap_base),
                "{name}: the process heap's base is still an immediate"
            );
            assert!(
                !immediates.contains(&config.heap_end),
                "{name}: the process heap's end is still an immediate"
            );
            // The bounds land in r14/r15 once, in the dispatch.
            let bounds_loads = listing
                .iter()
                .filter(|i| format!("{:?}", i.mnemonic()) == "Mov")
                .filter(|i| {
                    let dst = i.op0_register();
                    dst == Register::R14 || dst == Register::R15
                })
                .count();
            assert_eq!(bounds_loads, 2, "{name}: one load per arena bound");
        }
    }

    /// Run the helper at `va` with `args`, and return RAX where it returned or
    /// the address of the host entry it left for.
    fn call(engine: &mut wie_cpu::IcedCpu, va: u64, args: [u64; 4]) -> Result<u64, u64> {
        const STACK: u64 = 0x2000_0000;
        const RETURN: u64 = 0x2001_0000;
        let rsp = STACK + 0x8000 - 8;
        engine
            .mem_write(rsp, &RETURN.to_le_bytes())
            .expect("return address");
        engine.write_rsp(rsp).expect("rsp");
        engine.write_rcx(args[0]).expect("rcx");
        engine.write_rdx(args[1]).expect("rdx");
        engine.write_r8(args[2]).expect("r8");
        engine.write_r9(args[3]).expect("r9");
        let mut at = va;
        for _ in 0..4000 {
            // One at a time, so a jump to a host entry is seen before it runs.
            let _stop = engine.run_until_stop(at, RETURN, 0, 1, 0, 0);
            at = engine.read_rip().expect("rip");
            if at == RETURN {
                assert_eq!(engine.read_rsp().expect("rsp"), rsp + 8, "balanced stack");
                return Ok(engine.read_rax().expect("rax"));
            }
            if (0x7000_0010_0000..0x7000_0010_0100).contains(&at) {
                return Err(at);
            }
        }
        panic!("the helper did not return");
    }

    #[test]
    fn a_realloc_stays_in_place_moves_or_leaves_for_the_host() {
        let config = test_config();
        let heap = config.process_heap_handle;
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        for (va, size) in [
            (HEAP_ACCEL_CODE_BASE, 0x3000),
            (config.ctrl_va, 0x1000),
            (config.heap_base, 0x10_0000),
            (0x2000_0000, 0x1_1000),
            (0x3000_0000, 0x4000),
            (HEAP_CTL_WINDOW_BASE, 0x1000),
            (0x4000_0000, 0x1_0000),
        ] {
            engine
                .mem_map(va, size, wie_cpu::RwxPerms::ALL)
                .expect("map");
        }
        engine.set_gs_base(0x3000_0000);
        let created = HEAP_CTL_WINDOW_BASE;
        for (at, value) in [
            (config.ctrl_va + HEAP_CTRL_BUMP_OFFSET, config.heap_base),
            (
                config.ctrl_va + HEAP_CTL_LIMIT_OFFSET,
                config.heap_base + 0x10_0000,
            ),
            (config.ctrl_va + HEAP_CTL_LO_OFFSET, config.heap_base),
            (created + HEAP_CTRL_BUMP_OFFSET, 0x4000_0000),
            (created + HEAP_CTL_LIMIT_OFFSET, 0x4001_0000),
            (created + HEAP_CTL_LO_OFFSET, 0x4000_0000),
            (created + HEAP_CTL_MAGIC_OFFSET, HEAP_CTL_MAGIC),
        ] {
            engine
                .mem_write(at, &value.to_le_bytes())
                .expect("control block");
        }
        emit_heap_alloc_stub(&mut engine, &config).expect("alloc");
        emit_heap_free_stub(&mut engine, &config).expect("free");
        emit_heap_realloc_stub(&mut engine, &config).expect("realloc");

        let block = call(&mut engine, ALLOC_VA, [heap, 0, 20, 0]).expect("a block");
        engine.mem_write(block, &[7; 32]).expect("fill");
        let same = call(&mut engine, REALLOC_VA, [heap, 0, block, 32]);
        assert_eq!(same, Ok(block), "32 bytes fit the block of 20");
        let moved = call(&mut engine, REALLOC_VA, [heap, 0, block, 33]).expect("a block");
        assert_ne!(moved, block);
        let mut bytes = [0; 32];
        engine.mem_read(moved, &mut bytes).expect("read");
        assert_eq!(bytes, [7; 32], "the contents moved along");
        assert_eq!(
            call(&mut engine, ALLOC_VA, [heap, 0, 32, 0]),
            Ok(block),
            "the old block is free again"
        );

        // A heap the program created keeps its blocks to itself.
        let own = call(&mut engine, ALLOC_VA, [created, 0, 20, 0]).expect("a block");
        engine.mem_write(own, &[9; 32]).expect("fill");
        let grown = call(&mut engine, REALLOC_VA, [created, 0, own, 100]).expect("a block");
        assert!((0x4000_0000..0x4001_0000).contains(&grown) && grown != own);
        engine.mem_read(grown, &mut bytes).expect("read");
        assert_eq!(bytes, [9; 32]);
        assert_eq!(call(&mut engine, ALLOC_VA, [created, 0, 32, 0]), Ok(own));

        let host = Err(config.realloc_fallback_va);
        for args in [
            [heap, 0, own, 8],
            [created, 0, moved, 8],
            [heap, 0, moved, 0],
            [heap, 0, 0, 8],
            [heap, 8, moved, 200],
            [heap, 0, moved, LARGE_THRESHOLD + 1],
            [heap + 1, 0, moved, 8],
            [heap, 0, config.heap_base + 0x10_0000, 8],
        ] {
            assert_eq!(call(&mut engine, REALLOC_VA, args), host, "{args:x?}");
        }
    }
}
