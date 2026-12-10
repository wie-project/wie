//! In-guest process-heap acceleration (program-agnostic).
//!
//! ## Design
//!
//! KERNEL32 `HeapAlloc` / `HeapFree` for the process heap are hot on every PE that
//! uses the CRT. Rather than a Lunar Magic special case we accelerate the common
//! Win32 pattern:
//!
//! 1. A **control block** in guest memory holds the bump cursor and 24 freelist heads
//!    (same size classes as `wie_winapi::GuestHeap`).
//! 2. Every block has an 8-byte **size header** immediately before the payload.
//! 3. Guest helpers service class-sized alloc/free without a host stop.
//! 4. Host `GuestHeap` uses the same control block when an engine is available so
//!    GDI/D3D allocations cannot collide with guest-side ones.
//! 5. Large sizes / wrong heap handle / exotic flags fall back to the hooked host path.

use crate::asm_utils::patch_rel32;
use crate::hooks::RuntimeFakeApiEntry;
use crate::memory::RuntimeMemoryLayout;
use anyhow::{Context, Result};
use wie_winapi::port::{HEAP_SIZE_CLASS_COUNT, LARGE_THRESHOLD, SIZE_CLASSES};
use wie_winapi::port::{WinApiId, encode_alias};

/// Control block: bump (u64) + freelist heads (24 × u64).
pub(crate) const HEAP_CTRL_SIZE: usize = 8 + HEAP_SIZE_CLASS_COUNT * 8;
/// Byte offset of the 32-bit spinlock word in `guest_heap_ctrl` (immediately
/// after the bump cursor and freelist heads, within the 4 KiB control page).
///
/// Shared with the host path ([`wie_winapi`]'s `GuestHeap`), which takes the
/// same word with a host atomic: the two sides mutate one freelist, so the
/// offset is a single constant rather than two that happen to agree.
const HEAP_LOCK_OFFSET: i32 = wie_winapi::port::HEAP_CTRL_LOCK_OFFSET as i32;

/// Layout of the in-guest heap control block and helper code region.
#[derive(Debug, Clone)]
pub(crate) struct GuestHeapAccelConfig {
    /// Guest VA of the control block (bump cursor + freelist heads).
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
    /// Hooked fake VA the alloc helper jumps to for large/exotic requests.
    pub alloc_fallback_va: u64,
    /// Hooked fake VA the free helper jumps to for unhandled pointers.
    pub free_fallback_va: u64,
}

impl GuestHeapAccelConfig {
    #[must_use]
    pub(crate) fn from_layout(layout: &RuntimeMemoryLayout) -> Self {
        let code = layout.guest_heap_code.base;
        let heap_end = layout
            .process_heap
            .base
            .saturating_add(layout.process_heap.size as u64);
        Self {
            ctrl_va: layout.guest_heap_ctrl.base,
            heap_base: layout.process_heap.base,
            heap_end,
            process_heap_handle: layout.process_heap_handle,
            alloc_impl_va: code,
            free_impl_va: code + 0x400,
            alloc_fallback_va: encode_alias(WinApiId::Kernel32Heapalloc),
            free_fallback_va: encode_alias(WinApiId::Kernel32Heapfree),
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

    // Zero control block (bump + freelist heads + spinlock word); bump starts at heap_base.
    let mut ctrl = vec![0_u8; HEAP_CTRL_SIZE + 8];
    ctrl[0..8].copy_from_slice(&config.heap_base.to_le_bytes());
    engine
        .mem_write(config.ctrl_va, &ctrl)
        .context("failed to init guest heap control block")?;

    emit_heap_alloc_stub(engine, &config)?;
    emit_heap_free_stub(engine, &config)?;

    // Default ON: one host stop per allocation is the expensive part, and
    // DOOM Retro gains a third of its frame rate from keeping it in guest code
    // ([`crate::knobs::guest_heap_rewire`]). Control block planted either way,
    // so `WIE_GUEST_HEAP=0` returns to the host freelist coherently.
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
    }

    tracing::debug!(
        rewire,
        ctrl = format_args!("{:#x}", config.ctrl_va),
        "installed guest heap acceleration"
    );
    Ok(config)
}

// --- HeapAlloc guest implementation ------------------------------------------------

fn emit_heap_alloc_stub(
    engine: &mut dyn wie_cpu::CpuEngine,
    config: &GuestHeapAccelConfig,
) -> Result<()> {
    // RCX = hHeap, RDX = flags, R8 = size
    // Preserve: RBX, RBP, RSI, RDI (Win64 non-volatile)
    let mut code_bytes = Vec::new();
    code_bytes.extend_from_slice(&[0x53, 0x55, 0x56, 0x57]); // push rbx,rbp,rsi,rdi

    // Save args: r10=heap, r11=flags, use r8 size later as eax
    code_bytes.extend_from_slice(&[0x49, 0x89, 0xca]); // mov r10, rcx
    code_bytes.extend_from_slice(&[0x49, 0x89, 0xd3]); // mov r11, rdx

    // if heap != process_heap_handle → fallback
    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.process_heap_handle.to_le_bytes());
    code_bytes.extend_from_slice(&[0x4c, 0x39, 0xd0]); // cmp rax, r10
    let jne_fb1 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x85, 0, 0, 0, 0]); // jne fallback

    // size == 0 → allocate the minimum block. `HeapAlloc(h, 0, 0)` returns a
    // freeable pointer on Windows, and the host `GuestHeap` does the same, so a
    // NULL here would be a silent divergence the guest can see.
    code_bytes.extend_from_slice(&[0x4d, 0x85, 0xc0]); // test r8, r8
    let jnz_sized = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x85, 0, 0, 0, 0]); // jnz sized
    code_bytes.extend_from_slice(&[0x41, 0xb8, 0x01, 0x00, 0x00, 0x00]); // mov r8d, 1
    let sized = code_bytes.len();

    // rbx = rounded size (max(size,1) then class)
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xc3]); // mov rbx, r8
    // if size > LARGE_THRESHOLD → fallback (host handles large)
    code_bytes.extend_from_slice(&[0x48, 0x81, 0xfb]);
    code_bytes.extend_from_slice(&(LARGE_THRESHOLD as u32).to_le_bytes());
    let ja_large = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x87, 0, 0, 0, 0]); // ja fallback

    // Round up to size class into rbx; class index into ebp.
    // Use jbe rel32 — the unrolled table is larger than rel8 range.
    let mut class_jcc_sites: Vec<(usize, usize)> = Vec::new(); // (imm_at, class_i)
    let mut set_sites: Vec<usize> = Vec::new();
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        code_bytes.extend_from_slice(&[0x49, 0x81, 0xf8]); // cmp r8, imm32
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes());
        let jbe = code_bytes.len();
        code_bytes.extend_from_slice(&[0x0f, 0x86, 0, 0, 0, 0]); // jbe rel32 set_i
        class_jcc_sites.push((jbe + 2, i));
    }
    let ja_no_class = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]); // jmp fallback

    let mut set_labels = [0_usize; HEAP_SIZE_CLASS_COUNT];
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        if let Some(slot) = set_labels.get_mut(i) {
            *slot = code_bytes.len();
        }
        code_bytes.extend_from_slice(&[0xbb]);
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes()); // mov ebx, class_size
        code_bytes.extend_from_slice(&[0xbd]);
        code_bytes.extend_from_slice(&(i as u32).to_le_bytes()); // mov ebp, class_index
        let jmp_done = code_bytes.len();
        code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]); // jmp rounded_done
        set_sites.push(jmp_done);
    }
    for (imm_at, i) in &class_jcc_sites {
        if let Some(&target) = set_labels.get(*i) {
            patch_rel32(&mut code_bytes, *imm_at, *imm_at + 4, target);
        }
    }

    let rounded_done = code_bytes.len();
    for jmp in &set_sites {
        patch_rel32(&mut code_bytes, jmp + 1, jmp + 5, rounded_done);
    }

    // rbp/ctrl: mov rsi, ctrl_va
    code_bytes.extend_from_slice(&[0x48, 0xbe]);
    code_bytes.extend_from_slice(&config.ctrl_va.to_le_bytes());
    // Acquire spinlock at [rsi + HEAP_LOCK_OFFSET] so concurrent guest threads
    // cannot race on the freelist heads or bump cursor.
    emit_spin_acquire(&mut code_bytes);

    // head = freelist[class] at ctrl+8+ebp*8
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xe8]); // mov rax, rbp
    code_bytes.extend_from_slice(&[0x48, 0xc1, 0xe0, 0x03]); // shl rax, 3
    code_bytes.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x06, 0x08]); // mov rcx, [rsi+rax+8]
    // if head == 0 → bump
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xc9]); // test rcx, rcx
    let jz_bump = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]); // jz bump

    // Validate head ∈ [heap_base, heap_end) before dereferencing.
    code_bytes.extend_from_slice(&[0x48, 0xba]);
    code_bytes.extend_from_slice(&config.heap_base.to_le_bytes());
    code_bytes.extend_from_slice(&[0x48, 0x39, 0xd1]); // cmp rcx, base
    let jb_bad_head = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x82, 0, 0, 0, 0]); // jb bump (corrupt head)
    code_bytes.extend_from_slice(&[0x48, 0xba]);
    code_bytes.extend_from_slice(&config.heap_end.to_le_bytes());
    code_bytes.extend_from_slice(&[0x48, 0x39, 0xd1]); // cmp rcx, end
    let jae_bad_head = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x83, 0, 0, 0, 0]); // jae bump

    // pop freelist: next = [head]; freelist[class]=next; rdi=head
    code_bytes.extend_from_slice(&[0x48, 0x8b, 0x11]); // mov rdx, [rcx]
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x54, 0x06, 0x08]); // mov [rsi+rax+8], rdx
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xcf]); // mov rdi, rcx
    // ensure header size
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x5f, 0xf8]); // mov [rdi-8], rbx
    emit_spin_release(&mut code_bytes);
    let jmp_ret = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]); // jmp ret_pos

    // bump path
    let bump_pos = code_bytes.len();
    // rax = bump = [rsi]
    code_bytes.extend_from_slice(&[0x48, 0x8b, 0x06]); // mov rax, [rsi]
    // payload = align16(bump + 8)
    code_bytes.extend_from_slice(&[0x48, 0x83, 0xc0, 0x08]); // add rax, 8
    code_bytes.extend_from_slice(&[0x48, 0x83, 0xc0, 0x0f]); // add rax, 15
    code_bytes.extend_from_slice(&[0x48, 0x83, 0xe0, 0xf0]); // and rax, ~15
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xc7]); // mov rdi, rax  ; payload
    // end = payload + rounded
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xf9]); // mov rcx, rdi
    code_bytes.extend_from_slice(&[0x48, 0x01, 0xd9]); // add rcx, rbx
    // if end > heap_end → release lock and fallback (OOM)
    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.heap_end.to_le_bytes());
    code_bytes.extend_from_slice(&[0x48, 0x39, 0xc1]); // cmp rcx, heap_end
    let ja_oom = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x87, 0, 0, 0, 0]); // ja oom_unlock
    // write bump = end
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x0e]); // mov [rsi], rcx
    // write size header
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x5f, 0xf8]); // mov [rdi-8], rbx
    emit_spin_release(&mut code_bytes);

    // Zero payload when HEAP_ZERO_MEMORY (0x08) is set (outside the lock).
    // `rbx` is a size-class multiple of 16 (>= 16), so qword `rep stosq` is exact.
    let ret_pos = code_bytes.len();
    code_bytes.extend_from_slice(&[0x41, 0xf6, 0xc3, 0x08]); // test r11b, 0x08
    let jz_no_zero = code_bytes.len();
    code_bytes.extend_from_slice(&[0x74, 0]); // jz no_zero
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xfa]); // mov rdx, rdi
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xd9]); // mov rcx, rbx
    code_bytes.extend_from_slice(&[0x48, 0xc1, 0xe9, 0x03]); // shr rcx, 3
    code_bytes.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax
    code_bytes.extend_from_slice(&[0xfc]); // cld
    code_bytes.extend_from_slice(&[0xf3, 0x48, 0xab]); // rep stosq
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xd7]); // mov rdi, rdx
    let no_zero = code_bytes.len();
    code_bytes[jz_no_zero + 1] = (no_zero - (jz_no_zero + 2)) as u8;

    code_bytes.extend_from_slice(&[0x48, 0x89, 0xf8]); // mov rax, rdi
    code_bytes.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b, 0xc3]); // pop; ret

    let oom_unlock = code_bytes.len();
    emit_spin_release(&mut code_bytes);

    let fallback = code_bytes.len();
    code_bytes.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b]); // pop
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xd1]); // mov rcx, r10
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xda]); // mov rdx, r11
    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.alloc_fallback_va.to_le_bytes());
    code_bytes.extend_from_slice(&[0xff, 0xe0]);

    patch_rel32(&mut code_bytes, jne_fb1 + 2, jne_fb1 + 6, fallback);
    patch_rel32(&mut code_bytes, jnz_sized + 2, jnz_sized + 6, sized);
    patch_rel32(&mut code_bytes, ja_large + 2, ja_large + 6, fallback);
    patch_rel32(&mut code_bytes, ja_no_class + 1, ja_no_class + 5, fallback);
    patch_rel32(&mut code_bytes, jz_bump + 2, jz_bump + 6, bump_pos);
    patch_rel32(&mut code_bytes, jb_bad_head + 2, jb_bad_head + 6, bump_pos);
    patch_rel32(
        &mut code_bytes,
        jae_bad_head + 2,
        jae_bad_head + 6,
        bump_pos,
    );
    patch_rel32(&mut code_bytes, jmp_ret + 1, jmp_ret + 5, ret_pos);
    patch_rel32(&mut code_bytes, ja_oom + 2, ja_oom + 6, oom_unlock);

    engine
        .mem_write(config.alloc_impl_va, &code_bytes)
        .context("failed to write guest HeapAlloc impl")?;
    if code_bytes.len() >= 0x400 {
        anyhow::bail!("HeapAlloc guest impl too large: {} bytes", code_bytes.len());
    }
    Ok(())
}

fn emit_heap_free_stub(
    engine: &mut dyn wie_cpu::CpuEngine,
    config: &GuestHeapAccelConfig,
) -> Result<()> {
    // RCX=hHeap, RDX=flags, R8=mem — r8 kept intact for host fallback.
    let mut code_bytes = Vec::new();
    code_bytes.extend_from_slice(&[0x53, 0x55, 0x56, 0x57]); // push rbx,rbp,rsi,rdi
    code_bytes.extend_from_slice(&[0x49, 0x89, 0xca]); // r10=heap
    code_bytes.extend_from_slice(&[0x49, 0x89, 0xd3]); // r11=flags
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xc7]); // rdi=mem

    code_bytes.extend_from_slice(&[0x48, 0x85, 0xff]); // test rdi,rdi
    let jz_ok = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]); // jz success

    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.process_heap_handle.to_le_bytes());
    code_bytes.extend_from_slice(&[0x4c, 0x39, 0xd0]); // cmp rax, r10
    let jne_fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x85, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.heap_base.to_le_bytes());
    code_bytes.extend_from_slice(&[0x48, 0x39, 0xc7]); // cmp rdi, base
    let jb_fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x82, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.heap_end.to_le_bytes());
    code_bytes.extend_from_slice(&[0x48, 0x39, 0xc7]);
    let jae_fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x83, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x48, 0x8b, 0x5f, 0xf8]); // rbx = [rdi-8] size
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xdb]);
    let jz_fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x48, 0x81, 0xfb]);
    code_bytes.extend_from_slice(&(LARGE_THRESHOLD as u32).to_le_bytes());
    let ja_fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x87, 0, 0, 0, 0]);

    // Exact size-class match only (je) — refuse free of non-heap headers.
    let mut jbes: Vec<(usize, usize)> = Vec::new();
    for (i, &sz) in SIZE_CLASSES.iter().enumerate() {
        code_bytes.extend_from_slice(&[0x48, 0x81, 0xfb]);
        code_bytes.extend_from_slice(&(sz as u32).to_le_bytes());
        let je = code_bytes.len();
        code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]); // je rel32
        jbes.push((je + 2, i));
    }
    let jmp_fb2 = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]);

    let mut setc = [0_usize; HEAP_SIZE_CLASS_COUNT];
    let mut jmp_push = Vec::new();
    for (i, slot) in setc.iter_mut().enumerate() {
        *slot = code_bytes.len();
        code_bytes.extend_from_slice(&[0xbd]);
        code_bytes.extend_from_slice(&(u32::try_from(i).unwrap_or(0)).to_le_bytes());
        let j = code_bytes.len();
        code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]); // jmp push_free rel32
        jmp_push.push(j);
    }
    for (imm, i) in &jbes {
        if let Some(&target) = setc.get(*i) {
            patch_rel32(&mut code_bytes, *imm, *imm + 4, target);
        }
    }

    let push_free = code_bytes.len();
    for j in &jmp_push {
        patch_rel32(&mut code_bytes, j + 1, j + 5, push_free);
    }

    code_bytes.extend_from_slice(&[0x48, 0xbe]);
    code_bytes.extend_from_slice(&config.ctrl_va.to_le_bytes());
    emit_spin_acquire(&mut code_bytes);
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xe8]); // mov rax, rbp
    code_bytes.extend_from_slice(&[0x48, 0xc1, 0xe0, 0x03]); // shl rax, 3
    code_bytes.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x06, 0x08]); // mov rcx, [rsi+rax+8]
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x0f]); // mov [rdi], rcx
    code_bytes.extend_from_slice(&[0x48, 0x89, 0x7c, 0x06, 0x08]); // mov [rsi+rax+8], rdi
    // Zero size header so a second free (or host free_coherent) sees double-free.
    code_bytes.extend_from_slice(&[0x48, 0xc7, 0x47, 0xf8, 0x00, 0x00, 0x00, 0x00]); // mov qword [rdi-8], 0
    emit_spin_release(&mut code_bytes);

    let success = code_bytes.len();
    code_bytes.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]);
    code_bytes.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b, 0xc3]);

    // A zeroed size header is this block's freed marker ([rdi-8] is written in
    // the push path above and by the allocator), so a second free of the same
    // pointer lands here. Windows reports that as ERROR_INVALID_HANDLE and
    // returns FALSE, and the host handler this stub stands in for does the
    // same — it cannot be left to the fallback, because the fallback heap has
    // no record of a block this stub allocated and would accept the double free.
    let double_free = code_bytes.len();
    code_bytes.extend_from_slice(&[0xb8]);
    code_bytes.extend_from_slice(&wie_winapi::port::ERROR_INVALID_HANDLE.to_le_bytes()); // mov eax, err
    code_bytes.extend_from_slice(&[0x65, 0x89, 0x04, 0x25]); // mov [gs:disp32], eax
    code_bytes.extend_from_slice(
        &u32::try_from(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    code_bytes.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax
    code_bytes.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b, 0xc3]);

    let fallback = code_bytes.len();
    code_bytes.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b]);
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xd1]); // rcx = heap
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xda]); // rdx = flags
    // r8 still original mem
    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.free_fallback_va.to_le_bytes());
    code_bytes.extend_from_slice(&[0xff, 0xe0]);

    patch_rel32(&mut code_bytes, jz_ok + 2, jz_ok + 6, success);
    patch_rel32(&mut code_bytes, jne_fb + 2, jne_fb + 6, fallback);
    patch_rel32(&mut code_bytes, jb_fb + 2, jb_fb + 6, fallback);
    patch_rel32(&mut code_bytes, jae_fb + 2, jae_fb + 6, fallback);
    patch_rel32(&mut code_bytes, jz_fb + 2, jz_fb + 6, double_free);
    patch_rel32(&mut code_bytes, ja_fb + 2, ja_fb + 6, fallback);
    patch_rel32(&mut code_bytes, jmp_fb2 + 1, jmp_fb2 + 5, fallback);

    engine
        .mem_write(config.free_impl_va, &code_bytes)
        .context("failed to write guest HeapFree impl")?;
    if code_bytes.len() >= 0x400 {
        anyhow::bail!("HeapFree guest impl too large: {} bytes", code_bytes.len());
    }
    Ok(())
}

/// Emit a spinlock acquire on `[rsi + HEAP_LOCK_OFFSET]` (clobbers `eax`).
fn emit_spin_acquire(code_bytes: &mut Vec<u8>) {
    let loop_start = code_bytes.len();
    code_bytes.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    code_bytes.extend_from_slice(&[0x87, 0x86]); // xchg [rsi + disp32], eax (implicitly locked)
    code_bytes.extend_from_slice(&HEAP_LOCK_OFFSET.to_le_bytes());
    code_bytes.extend_from_slice(&[0x85, 0xc0]); // test eax, eax
    code_bytes.extend_from_slice(&[0x74, 0x04]); // jz +4 (past pause + jmp)
    code_bytes.extend_from_slice(&[0xf3, 0x90]); // pause
    // The loop back to `loop_start` spans a fixed handful of bytes (mov, xchg,
    // test, jz, pause, jmp), so the displacement always fits rel8 — the same
    // hand-computed patch as the `jz` above, and no fallible conversion.
    let jmp_back = loop_start as i32 - (code_bytes.len() as i32 + 2);
    code_bytes.extend_from_slice(&[0xeb, (jmp_back as i8) as u8]); // jmp loop_start
}

/// Emit a spinlock release on `[rsi + HEAP_LOCK_OFFSET]`.
fn emit_spin_release(code_bytes: &mut Vec<u8>) {
    code_bytes.extend_from_slice(&[0xc7, 0x86]); // mov dword ptr [rsi + disp32], 0
    code_bytes.extend_from_slice(&HEAP_LOCK_OFFSET.to_le_bytes());
    code_bytes.extend_from_slice(&0_u32.to_le_bytes());
}
