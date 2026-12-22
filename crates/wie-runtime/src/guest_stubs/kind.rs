//! Stub kinds and their classification metadata.

use super::config::GuestStubConfig;
use super::encode::{
    StubCtx, encode_clock_from_counter, encode_clock_pointer_from_counter, encode_copy_u64_to_ptr,
    encode_load_u32_table,
};
use wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET;
use wie_winapi::port::{FakeVa, decode_fake_va};

/// Kind of in-guest stub to plant at a fake API VA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum GuestStubKind {
    /// `ret` — void stdcall/win64 return.
    VoidRet,
    /// `mov rax, rcx; ret` — identity pointer (Encode/DecodePointer).
    IdentityRcxToRax,
    /// `xor eax, eax; ret` — return 0 / FALSE / NULL.
    ReturnZero,
    /// `mov eax, imm32; ret` — fixed 32-bit return in RAX zero-extended.
    ReturnImm32(u32),
    /// `mov rax, imm64; ret` — full 64-bit RAX (fits in 16-byte IAT stride).
    ReturnImm64(u64),
    /// `mov rax, imm64; mov eax, [rax]; ret` — load DWORD from fixed guest VA.
    LoadZx32FromVa(u64),
    /// `mov rax, imm64; mov rax, [rax]; ret` — load QWORD from fixed guest VA.
    LoadZx64FromVa(u64),
    /// `mov eax, [gs:TEB_LAST_ERROR_OFFSET]; ret` — per-thread TEB last-error
    /// load (`GetLastError`). GS-relative on purpose: the GS base resolves per
    /// engine at run time, so a worker thread reads ITS TEB page, never the
    /// primary's fixed `TEB_LAST_ERROR_VA`.
    LoadLastError,
    /// `mov [gs:TEB_LAST_ERROR_OFFSET], ecx; ret` — per-thread TEB last-error
    /// store (`SetLastError`). Same GS-relative rationale as [`Self::LoadLastError`].
    StoreLastError,
    /// `*rcx = qword[slot_va]` — copy one u64 table slot through a guest
    /// pointer (`GetSystemTimeAsFileTime`; NULL pointer skipped, void return).
    CopyU64FromVaToRcxPtr { slot_va: u64 },
    /// `*rcx = qword[slot_va]; return 1` (`QueryPerformanceCounter` /
    /// `QueryPerformanceFrequency` — Microsoft returns BOOL TRUE).
    CopyU64FromVaToRcxPtrRetOne { slot_va: u64 },
    /// `rdtsc` scaled to milliseconds (`GetTickCount`, `timeGetTime`,
    /// `GetTickCount64`): the clock advances inside the guest, so a spin or
    /// `Sleep`-and-poll wait on it ends within microseconds instead of at the
    /// next host stop.
    ///
    /// `multiplier` is [`wie_cpu::clock::counter_scale`]'s tick-to-ms scale;
    /// `wide` keeps all 64 bits of the result (the 32-bit ABI returns the low
    /// dword, zero-extended).
    ClockMsFromCounter { multiplier: u64, wide: bool },
    /// `*rcx = rdtsc` scaled to `QueryPerformanceFrequency` units; return TRUE.
    /// Same in-guest rationale as [`Self::ClockMsFromCounter`].
    ClockQpcFromCounter { multiplier: u64 },
    /// `GetCurrentThreadId`: the running thread's own tid, read from
    /// `TEB.ClientId.UniqueThread` (`gs:[0x48]`).
    ///
    /// It cannot be a constant: every thread must see a distinct id, or a guest
    /// that keys per-thread tables by `GetCurrentThreadId` (V8's
    /// `PerIsolateThreadData`, Chromium's `ThreadIdNameManager`) hands one
    /// thread another thread's data.
    LoadCurrentThreadId,
    /// `GetCurrentProcessId`: this process's own pid, read from
    /// `TEB.ClientId.UniqueProcess` (`gs:[0x40]`).
    ///
    /// Not a constant, for the same reason as [`Self::LoadCurrentThreadId`] and
    /// with a harder failure mode: WIE runs a guest child process as its own
    /// `RuntimeSession`, and Chromium/Electron name mojo channels and shared
    /// memory by pid, then compare the child's `GetCurrentProcessId()` with the
    /// `dwProcessId` the parent got back. Reading the TEB means the in-guest
    /// answer and the host handler's `ProcessState::process_id` cannot drift —
    /// one value written at session init serves both.
    LoadCurrentProcessId,
    /// `FlsGetValue`: index in RCX, this thread's TEB slot array. OOR → NULL.
    ///
    /// FLS is per thread, so the body is GS-relative: it reads the *running*
    /// thread's own slots, never a process-wide table.
    FlsGetValue { max_slots: u32 },
    /// `FlsSetValue`: RCX=index, RDX=value; returns TRUE. OOR → FALSE.
    /// Per-thread TEB slots, for the same reason as [`Self::FlsGetValue`].
    FlsSetValue { max_slots: u32 },
    /// `TlsGetValue`: TEB slot of the running thread; indices past the TEB
    /// slots jump to the host handler at `fallback_va`.
    TlsGetValue { fallback_va: u64 },
    /// `AcquireSRWLockExclusive`: takes a free lock (0 → the running thread's
    /// TID) in the guest. Anything else, contention first of all, jumps to the
    /// host handler, which owns the word's other states.
    SrwAcquireExclusive { fallback_va: u64 },
    /// `TryAcquireSRWLockExclusive`: the same, returning TRUE.
    SrwTryAcquireExclusive { fallback_va: u64 },
    /// `ReleaseSRWLockExclusive`: frees a lock nobody waits for. A word marked
    /// with `SRW_WAITERS_BIT` is released by the host, which wakes the waiter.
    SrwReleaseExclusive { fallback_va: u64 },
    /// `GetSystemMetrics` / `GetSysColor`: load `u32` from table\[rcx\] if rcx < max.
    LoadU32FromTable { table_va: u64, max_index: u32 },
    /// `GetSysColorBrush`: return `base + color_index` (Microsoft: HBRUSH handle).
    SysColorBrush { base: u64 },
    /// `GetCurrentDirectoryW` — Microsoft Learn buffer / return-value rules.
    GetCurrentDirectoryW { cwd_blob_va: u64 },
    /// `DialogBoxParamA/W` / `DialogBoxIndirectParamW` — the modal dialog loop,
    /// run entirely in-guest.
    ///
    /// Calls the paired create API (`CreateDialogParamA/W`, or
    /// `CreateDialogIndirectParamW` for the indirect box; the host builds the
    /// dialog + controls and sends `WM_INITDIALOG`), then loops `GetMessageA`
    /// → `IsDialogMessageA` → `DispatchMessageA` until `WM_QUIT`, then returns
    /// the value stored in the fixed dialog-result slot. All callees are
    /// fake-VA host stops. The two families have identical argument shapes, so
    /// the body is shared.
    DialogBoxParam {
        /// Fake-VA of the create call the loop runs
        /// (`CreateDialogParamA`, `CreateDialogParamW`, or
        /// `CreateDialogIndirectParamW`).
        create_dialog_va: u64,
        /// Fake-VA of `GetMessageA`.
        get_message_va: u64,
        /// Fake-VA of `IsDialogMessageA`.
        is_dialog_message_va: u64,
        /// Fake-VA of `DispatchMessageA`.
        dispatch_message_va: u64,
        /// Guest VA of the `u32` dialog-result slot.
        dialog_result_va: u64,
    },
}

impl GuestStubKind {
    /// This kind for the soft-table entry at `entry_va`: a kind that falls back
    /// to the host gets the alias of that entry.
    #[must_use]
    pub(super) fn at(self, entry_va: u64) -> Self {
        let Some(FakeVa::Unresolved(index)) = decode_fake_va(entry_va) else {
            return self;
        };
        let fallback_va = FakeVa::UnresolvedAlias(index).encode();
        match self {
            Self::SrwAcquireExclusive { .. } => Self::SrwAcquireExclusive { fallback_va },
            Self::SrwTryAcquireExclusive { .. } => Self::SrwTryAcquireExclusive { fallback_va },
            Self::SrwReleaseExclusive { .. } => Self::SrwReleaseExclusive { fallback_va },
            other => other,
        }
    }

    /// Encodes the stub body. Most stubs fit the 16-byte IAT stride; longer ones
    /// are planted outside the hooked range with a 12-byte `jmp` at the IAT.
    #[must_use]
    pub(crate) fn encode(self, cfg: &GuestStubConfig) -> Vec<u8> {
        match self {
            Self::VoidRet => vec![0xc3],
            Self::IdentityRcxToRax => vec![0x48, 0x89, 0xc8, 0xc3],
            Self::ReturnZero => vec![0x31, 0xc0, 0xc3],
            Self::ReturnImm32(imm) => {
                let mut buf = vec![0xb8, 0, 0, 0, 0, 0xc3];
                buf[1..5].copy_from_slice(&imm.to_le_bytes());
                buf
            }
            Self::ReturnImm64(imm) => {
                let mut buf = vec![0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0xc3];
                buf[2..10].copy_from_slice(&imm.to_le_bytes());
                buf
            }
            Self::LoadZx32FromVa(va) => {
                let mut buf = vec![0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0x8b, 0x00, 0xc3];
                buf[2..10].copy_from_slice(&va.to_le_bytes());
                buf
            }
            Self::LoadZx64FromVa(va) => {
                // mov rax, imm64 ; mov rax, [rax] ; ret (14 bytes — fits IAT stride)
                let mut buf = vec![0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0x48, 0x8b, 0x00, 0xc3];
                buf[2..10].copy_from_slice(&va.to_le_bytes());
                buf
            }
            Self::LoadLastError => {
                // mov eax, [gs:disp32]; ret — per-thread via the engine's GS
                // base. ModRM 04 + SIB 25 forces the base-less disp32 form
                // (mod=00 rm=101 would decode as RIP-relative in x86-64).
                let mut buf = vec![0x65, 0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc3];
                buf[4..8].copy_from_slice(&last_error_disp32().to_le_bytes());
                buf
            }
            Self::StoreLastError => {
                // mov [gs:disp32], ecx; ret — same SIB-forced base-less form.
                let mut buf = vec![0x65, 0x89, 0x0c, 0x25, 0, 0, 0, 0, 0xc3];
                buf[4..8].copy_from_slice(&last_error_disp32().to_le_bytes());
                buf
            }
            Self::ClockMsFromCounter { multiplier, wide } => {
                encode_clock_from_counter(multiplier, wide)
            }
            Self::ClockQpcFromCounter { multiplier } => {
                encode_clock_pointer_from_counter(multiplier)
            }
            Self::CopyU64FromVaToRcxPtr { slot_va } => encode_copy_u64_to_ptr(slot_va, false),
            Self::CopyU64FromVaToRcxPtrRetOne { slot_va } => encode_copy_u64_to_ptr(slot_va, true),
            Self::LoadCurrentThreadId => super::encode::encode_current_thread_id(),
            Self::LoadCurrentProcessId => super::encode::encode_current_process_id(),
            Self::FlsGetValue { max_slots } => {
                encode_with(cfg, |ctx| ctx.encode_fls_get(max_slots))
            }
            Self::FlsSetValue { max_slots } => {
                encode_with(cfg, |ctx| ctx.encode_fls_set(max_slots))
            }
            Self::TlsGetValue { fallback_va } => super::encode::encode_tls_get(fallback_va),
            Self::SrwAcquireExclusive { fallback_va } => {
                super::encode::encode_srw_acquire(fallback_va, false)
            }
            Self::SrwTryAcquireExclusive { fallback_va } => {
                super::encode::encode_srw_acquire(fallback_va, true)
            }
            Self::SrwReleaseExclusive { fallback_va } => {
                super::encode::encode_srw_release(fallback_va)
            }
            Self::LoadU32FromTable {
                table_va,
                max_index,
            } => encode_load_u32_table(table_va, max_index),
            Self::SysColorBrush { base } => {
                // mov rax, base ; add rax, rcx ; ret  (14 bytes — fits IAT stride)
                let mut buf = vec![0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0];
                buf[2..10].copy_from_slice(&base.to_le_bytes());
                buf.extend_from_slice(&[0x48, 0x01, 0xc8, 0xc3]);
                buf
            }
            Self::GetCurrentDirectoryW { .. } => {
                encode_with(cfg, |ctx| ctx.encode_get_current_directory_w())
            }
            Self::DialogBoxParam {
                create_dialog_va, ..
            } => encode_with(cfg, |ctx| ctx.encode_dialog_box_param(create_dialog_va)),
        }
    }

    /// Whether the body must be planted outside the IAT slot (jmp trampoline at entry).
    ///
    /// Uses an **exhaustive `match`** — every variant must be listed.  When a new
    /// variant is added to [`GuestStubKind`], the compiler forces the developer
    /// to consider whether it needs an out-of-line helper.
    #[must_use]
    pub(crate) fn needs_out_of_line_helper(self) -> bool {
        // Exhaustive match: every variant must be listed.  No catch-all `_` arm.
        match self {
            Self::VoidRet => false,
            Self::IdentityRcxToRax => false,
            Self::ReturnZero => false,
            Self::ReturnImm32(_) => false,
            Self::ReturnImm64(_) => false,
            Self::LoadZx32FromVa(_) => false,
            Self::LoadZx64FromVa(_) => false,
            Self::LoadLastError => false,
            Self::TlsGetValue { .. } => true,
            Self::SrwAcquireExclusive { .. } => true,
            Self::SrwTryAcquireExclusive { .. } => true,
            Self::SrwReleaseExclusive { .. } => true,
            Self::StoreLastError => false,
            Self::CopyU64FromVaToRcxPtr { .. } => true,
            Self::CopyU64FromVaToRcxPtrRetOne { .. } => true,
            Self::ClockMsFromCounter { .. } => true, // 25 bytes
            Self::ClockQpcFromCounter { .. } => true, // 31 bytes
            Self::LoadCurrentThreadId => false,      // 9 bytes: fits the IAT slot
            Self::LoadCurrentProcessId => false,     // 9 bytes: fits the IAT slot
            Self::FlsGetValue { .. } => true,
            Self::FlsSetValue { .. } => true,
            Self::LoadU32FromTable { .. } => true,
            Self::SysColorBrush { .. } => false,
            Self::GetCurrentDirectoryW { .. } => true,
            Self::DialogBoxParam { .. } => true,
        }
    }

    /// Whether this kind embeds a guest address from the runtime config.
    ///
    /// When `true`, the cached `stub_kind` from `fake_api_entry` (computed with
    /// `CLASSIFY_ONLY` — all VAs zero) must be re-derived with the real config
    /// before its body can be encoded.  Simple stubs (`VoidRet`, `ReturnZero`,
    /// …) never need re-classification.
    ///
    /// Uses an **exhaustive `match`** — every variant must be listed.  When a new
    /// variant is added to [`GuestStubKind`], the compiler forces the developer
    /// to choose whether it needs re-classification.  There is no catch-all
    /// `_` arm, so forgetting is a compile error, not a runtime bug.
    #[must_use]
    pub(crate) fn needs_real_guest_addresses(&self) -> bool {
        // Exhaustive match: every variant must be listed.  No catch-all `_` arm.
        match self {
            Self::VoidRet => false,
            Self::IdentityRcxToRax => false,
            Self::ReturnZero => false,
            Self::ReturnImm32(_) => false,
            Self::ReturnImm64(_) => true, // GetCommandLineA/W, GetProcessHeap, GetDesktopWindow
            Self::LoadZx32FromVa(_) => true, // clock-table slot VA (config-derived)
            Self::LoadZx64FromVa(_) => true, // clock-table slot VA (config-derived)
            Self::LoadLastError => false, // GS-relative: no embedded guest VA
            Self::StoreLastError => false, // GS-relative: no embedded guest VA
            Self::CopyU64FromVaToRcxPtr { .. } => true, // clock-table slot VA
            Self::CopyU64FromVaToRcxPtrRetOne { .. } => true, // clock-table slot VA
            Self::ClockMsFromCounter { .. } => false, // counter multiplier only
            Self::ClockQpcFromCounter { .. } => false,
            Self::LoadCurrentThreadId => false, // GS-relative: no embedded guest VA
            Self::LoadCurrentProcessId => false, // GS-relative: no embedded guest VA
            Self::FlsGetValue { .. } => false,  // GS-relative: no embedded guest VA
            Self::FlsSetValue { .. } => false,  // GS-relative: no embedded guest VA
            Self::TlsGetValue { .. } => false,  // constant alias VA
            Self::SrwAcquireExclusive { .. } => false, // alias VA, from the entry
            Self::SrwTryAcquireExclusive { .. } => false,
            Self::SrwReleaseExclusive { .. } => false,
            Self::LoadU32FromTable { .. } => true,
            Self::SysColorBrush { .. } => true, // FAKE_SYSCOLOR_BRUSH_BASE constant — harmless re-classify
            Self::GetCurrentDirectoryW { .. } => true,
            Self::DialogBoxParam { .. } => true,
        }
    }
}

/// Encodes a [`StubCtx`]-based stub body into a fresh buffer.
///
/// The ctx-based encoders append into the buffer they hold, so a caller that
/// wants a self-contained `Vec<u8>` body (plant-time, tests) hands the config
/// in and takes the buffer back.
fn encode_with(cfg: &GuestStubConfig, encode: impl FnOnce(&mut StubCtx<'_>)) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut ctx = StubCtx::new(&mut buf, cfg);
    encode(&mut ctx);
    buf
}

/// The `TEB.LastErrorValue` offset as a `u32` x86 disp32 (`0x68`; fixed
/// constant, so this cannot fail).
fn last_error_disp32() -> u32 {
    u32::try_from(TEB_LAST_ERROR_OFFSET).unwrap_or(0)
}
